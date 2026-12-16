//! Call deadlines: how each call's timeout is resolved against `hello.timeouts`,
//! armed on the Connection's Tokio runtime, and adjusted on queued dispatch.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::time::Duration;

use goodfetch_protocol::catalog::wire_millis;
use goodfetch_protocol::settings::{RunOrigin, SettingLimit, SettingsLayer};
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::time::DelayQueue;
use tokio_util::time::delay_queue::Key;

use super::admission::Ticket;
use crate::line;
use crate::write_queue::Frame;

/// The name of the params member an operation's own `timeout` travels in
/// (ADR 0080).
pub(crate) const WIRE_TIMEOUT: &str = "timeout";

/// How long a call may wait, from when the Connection takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Deadline {
    /// Kept by the Client's own timer, queued and in flight, for an
    /// operation that takes no wire `timeout` of its own.
    Client(Duration),
    /// The caller's explicit `timeout` on an operation that takes a wire
    /// `timeout` (named by `setting`, such as `timeout.navigation` or
    /// `timeout` on a raw call): bounds queued wait, subtracts wait on first
    /// dispatch (floored at 1 ms), and keeps its expiry across reconnects.
    ExplicitEngine {
        setting: &'static str,
        after: Duration,
    },
    /// No explicit timeout on a typed operation backed by `setting` (such as
    /// `timeout.navigation`): resolved against `hello.timeouts` when the
    /// Connection takes the call.
    ResolvedSetting(&'static str),
}

impl Deadline {
    /// The caller's explicit wait duration, if any, used alongside
    /// `timeout.connect` to bound a redirect handshake.
    pub(crate) fn explicit_after(self) -> Option<Duration> {
        match self {
            Self::Client(after) | Self::ExplicitEngine { after, .. } => Some(after),
            Self::ResolvedSetting(_) => None,
        }
    }
}

/// Who keeps an active deadline once the call is sent; until then, the
/// Connection bounds its wait in the queue by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeptBy {
    /// A timer of the Client's, until the reply.
    Client,
    /// The engine, which the call's params tell (ADR 0080).
    Engine,
}

/// A resolved deadline armed on the Connection's Tokio runtime.
#[derive(Clone, Debug)]
pub(super) struct ActiveDeadline {
    pub(super) limit: SettingLimit,
    after: Duration,
    /// Whether the caller gave an explicit timeout (`true`) or the deadline
    /// came from `hello.timeouts` (`false`).
    own: bool,
    pub(super) kept_by: KeptBy,
    pub(super) started_at: Instant,
    pub(super) expires_at: Instant,
}

/// Resolved `timeout.*` settings from `hello` and active call timers owned by
/// the Connection's Tokio runtime.
pub(super) struct Deadlines {
    /// Resolved `timeout.*` settings from the last `hello`, keyed by setting
    /// name.
    timeouts: BTreeMap<String, SettingLimit>,
    timers: DelayQueue<Ticket>,
}

impl Deadlines {
    pub(super) fn new() -> Self {
        Self {
            timeouts: BTreeMap::new(),
            timers: DelayQueue::new(),
        }
    }

    pub(super) fn set_timeouts(&mut self, timeouts: Vec<SettingLimit>) {
        self.timeouts = timeouts
            .into_iter()
            .map(|limit| (limit.key.clone(), limit))
            .collect();
    }

    fn resolve(&self, timeout: Deadline, started_at: Instant) -> Option<ActiveDeadline> {
        match timeout {
            Deadline::Client(after) => {
                let expires_at = started_at.checked_add(after)?;
                Some(ActiveDeadline {
                    limit: SettingLimit {
                        key: WIRE_TIMEOUT.to_owned(),
                        value: Value::from(wire_millis(after)),
                        layer: SettingsLayer::Run,
                        origin: Some(RunOrigin::Argument),
                    },
                    after,
                    own: true,
                    kept_by: KeptBy::Client,
                    started_at,
                    expires_at,
                })
            }
            Deadline::ExplicitEngine { setting, after } => {
                let expires_at = started_at.checked_add(after)?;
                Some(ActiveDeadline {
                    limit: SettingLimit {
                        key: setting.to_owned(),
                        value: Value::from(wire_millis(after)),
                        layer: SettingsLayer::Run,
                        origin: Some(RunOrigin::Argument),
                    },
                    after,
                    own: true,
                    kept_by: KeptBy::Engine,
                    started_at,
                    expires_at,
                })
            }
            Deadline::ResolvedSetting(key) => {
                let limit = self.timeouts.get(key)?;
                let millis = limit.value.as_u64().filter(|&value| value >= 1)?;
                let after = Duration::from_millis(millis);
                let expires_at = started_at.checked_add(after)?;
                Some(ActiveDeadline {
                    limit: limit.clone(),
                    after,
                    own: false,
                    kept_by: KeptBy::Engine,
                    started_at,
                    expires_at,
                })
            }
        }
    }

    /// Resolves `timeout` at `started_at` and arms a timer for `ticket`.
    pub(super) fn arm(
        &mut self,
        ticket: Ticket,
        timeout: Deadline,
        started_at: Instant,
    ) -> Option<(Key, ActiveDeadline)> {
        let deadline = self.resolve(timeout, started_at)?;
        let key = self.timers.insert_at(ticket, deadline.expires_at);
        Some((key, deadline))
    }

    /// Re-arms an engine-kept deadline while its call is held for a new link:
    /// resolved setting defaults start a fresh wait while preserving their
    /// `SettingLimit`'s layer and origin; explicit timeouts keep their
    /// original expiry.
    pub(super) fn rearm_for_hold(
        &mut self,
        ticket: Ticket,
        mut kept: ActiveDeadline,
        held_at: Instant,
    ) -> (Key, ActiveDeadline) {
        if !kept.own {
            kept.started_at = held_at;
            kept.expires_at = held_at.checked_add(kept.after).unwrap_or(kept.expires_at);
        }
        let key = self.timers.insert_at(ticket, kept.expires_at);
        (key, kept)
    }

    /// Stops the timer `key` of a call no longer waiting on it, if any.
    pub(super) fn stop(&mut self, key: Option<Key>) {
        if let Some(key) = key {
            self.timers.remove(&key);
        }
    }

    /// Waits for the next call whose deadline passed, or answers `None` when
    /// no call currently has a deadline.
    pub(super) async fn next_expired(&mut self) -> Option<Ticket> {
        poll_fn(|context| self.timers.poll_expired(context))
            .await
            .map(tokio_util::time::delay_queue::Expired::into_inner)
    }
}

/// The current instant on the Connection's Tokio runtime, honoring paused
/// clocks without calling `Instant::now` directly. Only call inside [`super::Calls`].
pub(super) fn now() -> Instant {
    tokio::time::sleep(Duration::ZERO).deadline()
}

/// Elapsed whole milliseconds between `started_at` and `ended_at`.
pub(super) fn elapsed_millis(started_at: Instant, ended_at: Instant) -> u64 {
    u64::try_from(ended_at.saturating_duration_since(started_at).as_millis()).unwrap_or(u64::MAX)
}

/// Rewrites `params["timeout"]` in an encoded JSON-RPC request line to
/// `left_ms`, preserving all other fields and the trailing newline.
fn rewrite_wire_timeout(encoded_line: &[u8], left_ms: u64) -> Option<Vec<u8>> {
    let mut message: Value = serde_json::from_slice(encoded_line).ok()?;
    let params = message.get_mut("params")?.as_object_mut()?;
    params.insert(WIRE_TIMEOUT.to_owned(), Value::from(left_ms));
    line::encode(&message).ok()
}

/// Subtracts queued wait from an explicit engine-kept wire `timeout` on first
/// dispatch (floored at 1 ms), rewriting `line` in place when reduced.
pub(super) fn apply_queued_wire_timeout(
    line: &mut Frame,
    deadline: Option<&ActiveDeadline>,
    dispatched_at: Instant,
) {
    let Some(deadline) = deadline.filter(|d| d.own && d.kept_by == KeptBy::Engine) else {
        return;
    };
    let orig_ms = wire_millis(deadline.after);
    let remaining = deadline.expires_at.saturating_duration_since(dispatched_at);
    let left_ms = wire_millis(remaining).max(1);
    if left_ms < orig_ms
        && let Some(rewritten) = rewrite_wire_timeout(line.line(), left_ms)
    {
        line.replace_line(rewritten);
    }
}
