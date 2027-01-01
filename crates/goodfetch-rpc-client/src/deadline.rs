//! Bounded local call deadlines, timer-wheel reset, late-expiry checks, and
//! queued wire-timeout subtraction (ADRs 0038 and 0080).
//!
//! `tokio_util::time::DelayQueue` panics if an entry's expiry lies more than
//! `(1 << 36) - 1` ms (~2.17 years) past the wheel's start instant. To keep
//! both Clients panic-free on huge timeouts and multi-year process uptimes:
//! - Finite timeouts above [`MAX_LOCAL_DEADLINE_MS`] (`1 << 35` ms, ~1.08
//!   years) or overflowing [`Instant`] stay untimed locally while still passing
//!   their wire `timeout` intact to the Engine and remaining cancellable.
//! - Whenever the timer queue empties, `DelayQueue::new()` and its recorded
//!   wheel start instant are reset before inserting the next timer (including
//!   across reconnect `rearm_for_hold`).
//! - Even when the queue is non-empty, an insertion whose offset from the
//!   current wheel start would exceed `(1 << 36) - 2` ms is left untimed
//!   locally rather than panicking.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::wire_millis;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::settings::{RunOrigin, SettingLimit, SettingsLayer};
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::time::DelayQueue;
use tokio_util::time::delay_queue::Key;

use crate::error::QueueDeadlineError;
use crate::wire::WIRE_TIMEOUT;
use crate::write_queue::Frame;

/// Upper bound on local `DelayQueue` call deadlines in milliseconds
/// (`1 << 35` ms, ~1.08 years), safely below `tokio_util::time::DelayQueue`'s
/// `(1 << 36) - 1` ms wheel horizon.
pub const MAX_LOCAL_DEADLINE_MS: u64 = 1 << 35;

/// Safety ceiling for `expires_at - wheel_start` inside a live `DelayQueue`
/// (`(1 << 36) - 2` ms), leaving a 1 ms margin below `DelayQueue`'s panic bound.
const MAX_DELAY_QUEUE_WHEEL_MS: u64 = (1 << 36) - 2;

/// How long a call may wait, from when the Connection takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deadline {
    /// Kept by the Client's own timer, queued and in flight, for an operation
    /// that takes no wire `timeout` of its own.
    Client(Duration),
    /// The caller's explicit `timeout` on an operation that takes a wire
    /// `timeout` (named by `setting`, such as `timeout.navigation` or
    /// `timeout` on a raw call): bounds queued wait, subtracts wait on first
    /// dispatch (floored at 1 ms), and keeps its expiry across reconnects.
    ExplicitEngine {
        /// Canonical `timeout.*` setting key attributed on expiry.
        setting: &'static str,
        /// Explicit caller-supplied duration.
        after: Duration,
    },
    /// No explicit timeout on an operation backed by `setting` (such as
    /// `timeout.navigation`): resolved against `hello.timeouts` when the
    /// Connection takes the call.
    ResolvedSetting(&'static str),
}

impl Deadline {
    /// The caller's explicit wait duration, if any, used alongside
    /// `timeout.connect` to bound a redirect handshake.
    #[must_use]
    pub const fn explicit_after(self) -> Option<Duration> {
        match self {
            Self::Client(after) | Self::ExplicitEngine { after, .. } => Some(after),
            Self::ResolvedSetting(_) => None,
        }
    }

    /// Parses a JSON-RPC `params["timeout"]` value for an operation governed by
    /// `setting`:
    /// - omitted (`None`) -> [`Deadline::ResolvedSetting`]
    /// - positive integer `>= 1` -> [`Deadline::ExplicitEngine`]
    /// - `null`, `0`, or invalid -> `None` (passed untouched to the Engine)
    #[must_use]
    pub fn from_wire_params(setting: &'static str, timeout_value: Option<&Value>) -> Option<Self> {
        match timeout_value {
            None => Some(Self::ResolvedSetting(setting)),
            Some(value) => value
                .as_u64()
                .filter(|&ms| ms >= 1)
                .map(|ms| Self::ExplicitEngine {
                    setting,
                    after: Duration::from_millis(ms),
                }),
        }
    }
}

/// A caller [`Deadline`] paired with the Connection runtime [`Instant`] at
/// which the call was admitted, so time spent waiting in an actor inbox counts
/// toward expiry and wire-timeout subtraction (ADR 0080).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubmittedDeadline {
    deadline: Deadline,
    admitted_at: Instant,
}

impl SubmittedDeadline {
    /// Stamps `deadline` with the current clock instant of `runtime` (safe to
    /// call from non-Tokio threads, ADR 0081).
    #[must_use]
    pub fn stamp(deadline: Deadline, runtime: &tokio::runtime::Handle) -> Self {
        Self {
            deadline,
            admitted_at: now_on(runtime),
        }
    }

    /// Pairs `deadline` with an already-captured admission instant.
    #[must_use]
    pub const fn at(deadline: Deadline, admitted_at: Instant) -> Self {
        Self {
            deadline,
            admitted_at,
        }
    }

    /// Returns the underlying caller deadline.
    #[must_use]
    pub const fn deadline(self) -> Deadline {
        self.deadline
    }

    /// Returns the instant at which the call was admitted.
    #[must_use]
    pub const fn admitted_at(self) -> Instant {
        self.admitted_at
    }
}

/// Who keeps an active deadline once the call is sent; until then, the
/// Connection bounds its wait in the queue by it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeptBy {
    /// A timer of the Client's, until the reply.
    Client,
    /// The engine, which the call's params tell (ADR 0080).
    Engine,
}

/// A resolved local deadline bounded by [`MAX_LOCAL_DEADLINE_MS`].
#[derive(Clone, Debug)]
pub struct ActiveDeadline {
    /// Setting limit attributed in `DeadlineExceededDetails`.
    pub limit: SettingLimit,
    after: Duration,
    /// `true` when explicitly supplied by the caller; `false` when inherited
    /// from `hello.timeouts`.
    own: bool,
    /// Who enforces the timeout once dispatched.
    pub kept_by: KeptBy,
    /// Instant at which the call entered the queue.
    pub started_at: Instant,
    /// Instant at or after which the call expires.
    pub expires_at: Instant,
}

impl ActiveDeadline {
    /// Returns the original timeout duration.
    #[must_use]
    pub const fn after(&self) -> Duration {
        self.after
    }

    /// Returns `true` when this deadline came from an explicit caller timeout.
    #[must_use]
    pub const fn is_explicit(&self) -> bool {
        self.own
    }

    /// Returns `true` if `at` is at or past `self.expires_at`.
    #[must_use]
    pub fn is_expired(&self, at: Instant) -> bool {
        at >= self.expires_at
    }

    /// Whole milliseconds waited from `started_at` to `at`.
    #[must_use]
    pub fn elapsed_ms(&self, at: Instant) -> u64 {
        elapsed_millis(self.started_at, at)
    }

    /// Remaining wall budget (`expires_at - at`, floored at 1 ms) for a
    /// [`KeptBy::Client`] deadline, or `None` once already expired
    /// (`at >= expires_at`).
    #[must_use]
    pub fn remaining_client_budget(&self, at: Instant) -> Option<Duration> {
        remaining_client_budget(self.expires_at, at)
    }

    /// Builds a typed [`QueueDeadlineError`] for an unsent call expiring at `at`.
    #[must_use]
    pub fn expired_error(&self, at: Instant, waited_for: WaitedFor) -> QueueDeadlineError {
        QueueDeadlineError {
            limit: self.limit.clone(),
            elapsed_ms: self.elapsed_ms(at),
            waited_for,
        }
    }

    /// Checks late dispatch expiry (`at >= expires_at`) and, for explicit
    /// engine-kept timeouts (`own && KeptBy::Engine`), subtracts queued wait
    /// down to a 1 ms floor by rewriting `frame` in place.
    ///
    /// Returns `Ok(Some(left_ms))` when `frame` was rewritten, `Ok(None)` when
    /// `frame` stays untouched (zero re-parse), or `Err(QueueDeadlineError)`
    /// when `at >= expires_at`.
    ///
    /// # Errors
    ///
    /// Returns [`QueueDeadlineError`] when the call's deadline already elapsed
    /// before dispatch.
    pub fn prepare_first_dispatch(
        &self,
        frame: &mut Frame,
        at: Instant,
        waited_for: WaitedFor,
    ) -> Result<Option<u64>, QueueDeadlineError> {
        if self.is_expired(at) {
            return Err(self.expired_error(at, waited_for));
        }
        Ok(apply_queued_wire_timeout(frame, Some(self), at))
    }
}

/// Computes a bounded local expiry instant for `after`, returning `None` when
/// `after` exceeds [`MAX_LOCAL_DEADLINE_MS`] or overflows [`Instant`].
#[must_use]
pub fn resolve_expires_at(started_at: Instant, after: Duration) -> Option<Instant> {
    if after > Duration::from_millis(MAX_LOCAL_DEADLINE_MS) {
        return None;
    }
    started_at.checked_add(after)
}

/// Resolved `timeout.*` settings from `hello` and bounded local call timers
/// owned by a Connection's Tokio runtime.
pub struct Deadlines<T> {
    timeouts: Arc<BTreeMap<String, SettingLimit>>,
    timers: DelayQueue<T>,
    wheel_start: Option<Instant>,
}

impl<T> Default for Deadlines<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Deadlines<T> {
    /// Creates an empty deadline tracker safe to construct outside a Tokio
    /// runtime; the timer wheel epoch initializes lazily on first armed timer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            timeouts: Arc::default(),
            timers: DelayQueue::new(),
            wheel_start: None,
        }
    }

    /// Replaces the resolved `hello.timeouts` map.
    pub fn set_timeouts(&mut self, timeouts: Vec<SettingLimit>) {
        self.timeouts = Arc::new(
            timeouts
                .into_iter()
                .map(|limit| (limit.key.clone(), limit))
                .collect(),
        );
    }

    /// Shares this link's resolved settings with callers outside the timer task.
    #[must_use]
    pub fn timeouts(&self) -> Arc<BTreeMap<String, SettingLimit>> {
        Arc::clone(&self.timeouts)
    }

    /// Resolves `timeout` at `started_at` against `hello.timeouts`, returning
    /// `None` when the timeout is unbounded, missing from `hello.timeouts`,
    /// exceeds [`MAX_LOCAL_DEADLINE_MS`], or overflows [`Instant`].
    #[must_use]
    pub fn resolve(&self, timeout: Deadline, started_at: Instant) -> Option<ActiveDeadline> {
        match timeout {
            Deadline::Client(after) => {
                let expires_at = resolve_expires_at(started_at, after)?;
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
                let expires_at = resolve_expires_at(started_at, after)?;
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
                let expires_at = resolve_expires_at(started_at, after)?;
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

    /// Inserts `item` at `expires_at`, resetting `DelayQueue::new()` and its
    /// wheel epoch when empty and refusing insertions past the wheel panic
    /// ceiling.
    fn insert_bounded(&mut self, item: T, expires_at: Instant) -> Option<Key> {
        let current = now();
        if self.timers.is_empty() || self.wheel_start.is_none() {
            self.timers = DelayQueue::new();
            self.wheel_start = Some(current);
        }
        let wheel_start = self.wheel_start.unwrap_or(current);
        if expires_at.saturating_duration_since(wheel_start)
            > Duration::from_millis(MAX_DELAY_QUEUE_WHEEL_MS)
        {
            return None;
        }
        Some(self.timers.insert_at(item, expires_at))
    }

    /// Resolves `timeout` at `started_at` and arms a local timer for `item`.
    /// Returns `None` when untimed locally (above [`MAX_LOCAL_DEADLINE_MS`],
    /// `Instant` overflow, or beyond the live wheel horizon).
    pub fn arm(
        &mut self,
        item: T,
        timeout: Deadline,
        started_at: Instant,
    ) -> Option<(Key, ActiveDeadline)> {
        let deadline = self.resolve(timeout, started_at)?;
        let key = self.insert_bounded(item, deadline.expires_at)?;
        Some((key, deadline))
    }

    /// Resolves a submission-stamped `submitted` deadline against
    /// `hello.timeouts` using `submitted.admitted_at()`.
    #[must_use]
    pub fn resolve_submitted(&self, submitted: SubmittedDeadline) -> Option<ActiveDeadline> {
        self.resolve(submitted.deadline(), submitted.admitted_at())
    }

    /// Resolves a submission-stamped `submitted` deadline and arms a local
    /// timer for `item`.
    pub fn arm_submitted(
        &mut self,
        item: T,
        submitted: SubmittedDeadline,
    ) -> Option<(Key, ActiveDeadline)> {
        self.arm(item, submitted.deadline(), submitted.admitted_at())
    }

    /// Arms a timer for an already-resolved [`ActiveDeadline`], returning
    /// `None` if inserting into the live wheel would exceed the panic horizon.
    pub fn arm_resolved(&mut self, item: T, deadline: &ActiveDeadline) -> Option<Key> {
        self.insert_bounded(item, deadline.expires_at)
    }

    /// Re-arms an engine-kept deadline while its call is held for a new link:
    /// resolved setting defaults start a fresh wait while preserving their
    /// `SettingLimit`'s layer and origin; explicit timeouts keep their
    /// original expiry.
    ///
    /// Resets `DelayQueue::new()` when empty and returns `None` rather than
    /// panicking if the re-armed expiry exceeds [`MAX_LOCAL_DEADLINE_MS`],
    /// overflows [`Instant`], or exceeds the live wheel horizon.
    pub fn rearm_for_hold(
        &mut self,
        item: T,
        mut kept: ActiveDeadline,
        held_at: Instant,
    ) -> Option<(Key, ActiveDeadline)> {
        if !kept.own {
            kept.started_at = held_at;
            kept.expires_at = resolve_expires_at(held_at, kept.after)?;
        } else if kept.after > Duration::from_millis(MAX_LOCAL_DEADLINE_MS) {
            return None;
        }
        let key = self.insert_bounded(item, kept.expires_at)?;
        Some((key, kept))
    }

    /// Removes timer `key` if still present in the queue.
    pub fn stop(&mut self, key: Option<Key>) {
        if let Some(key) = key {
            let _ = self.timers.try_remove(&key);
        }
    }

    /// Clears all armed timers and resets the recorded wheel epoch.
    pub fn clear(&mut self) {
        self.timers.clear();
        self.wheel_start = None;
    }

    /// Returns `true` when no local timers are currently armed.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.timers.is_empty()
    }

    /// Waits for the next expired item, or resolves to `None` immediately when
    /// no timers are armed.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: dropping the future before it resolves leaves all armed
    /// timers intact in the queue so no expired item is lost.
    pub async fn next_expired(&mut self) -> Option<T> {
        poll_fn(|context| self.timers.poll_expired(context))
            .await
            .map(tokio_util::time::delay_queue::Expired::into_inner)
    }
}

/// Returns the current Tokio clock instant (honoring paused Tokio clocks).
#[must_use]
#[expect(
    clippy::disallowed_methods,
    reason = "central client-side monotonic clock read honoring paused Tokio clocks (ADRs 0059, 0081)"
)]
pub fn now() -> Instant {
    Instant::now()
}

/// Returns the current Tokio clock instant on `runtime`. Safe to call from
/// outside any Tokio runtime (ADR 0081) while honoring paused clocks on
/// `runtime`.
#[must_use]
pub fn now_on(runtime: &tokio::runtime::Handle) -> Instant {
    let _entered = runtime.enter();
    now()
}

/// Computes remaining wall budget (`expires_at - at`) for a Client-kept
/// deadline (`KeptBy::Client`), floored at 1 ms when positive, or `None` when
/// already expired (`at >= expires_at`) so callers fail closed without dialing
/// a `run_moved` redirect (ADR 0038, 2026-12-28).
#[must_use]
pub fn remaining_client_budget(expires_at: Instant, at: Instant) -> Option<Duration> {
    if at >= expires_at {
        return None;
    }
    Some(
        expires_at
            .saturating_duration_since(at)
            .max(Duration::from_millis(1)),
    )
}

/// Computes the redirect handshake timeout and wire/call [`Deadline`] for a
/// `run_moved` redirect given an optional reduced first-dispatched explicit
/// wire timeout (`first_dispatched_ms`) from [`apply_queued_wire_timeout`].
///
/// - Explicit engine-kept deadlines clamp the redirect handshake against
///   `first_dispatched_ms` (when reduced) or the original explicit `after`,
///   and carry that exact duration to the temporary link without subtracting
///   redirect RTT or handshake duration.
/// - Resolved setting defaults return `None` for the handshake call bound so
///   only `timeout.connect` applies and the target Group member applies its
///   defaults afresh.
#[must_use]
pub fn redirect_engine_deadline(
    deadline: Option<Deadline>,
    first_dispatched_ms: Option<u64>,
) -> (Option<Deadline>, Option<Duration>) {
    match (deadline, first_dispatched_ms) {
        (Some(Deadline::ExplicitEngine { setting, .. }), Some(ms)) => {
            let reduced = Duration::from_millis(ms);
            (
                Some(Deadline::ExplicitEngine {
                    setting,
                    after: reduced,
                }),
                Some(reduced),
            )
        }
        (Some(Deadline::ExplicitEngine { setting, after }), None) => (
            Some(Deadline::ExplicitEngine { setting, after }),
            Some(after),
        ),
        (other, _) => (other, other.and_then(Deadline::explicit_after)),
    }
}

/// Whole milliseconds elapsed between `started_at` and `ended_at`.
#[must_use]
pub fn elapsed_millis(started_at: Instant, ended_at: Instant) -> u64 {
    u64::try_from(ended_at.saturating_duration_since(started_at).as_millis()).unwrap_or(u64::MAX)
}

/// Subtracts queued wait from an explicit engine-kept wire `timeout` on first
/// dispatch (floored at 1 ms), rewriting `line` in place when reduced.
///
/// Returns `Some(left_ms)` when `line` was rewritten, or `None` when left
/// untouched (zero JSON re-parses when elapsed wait is below 1 ms or
/// unchanged).
pub fn apply_queued_wire_timeout(
    line: &mut Frame,
    deadline: Option<&ActiveDeadline>,
    dispatched_at: Instant,
) -> Option<u64> {
    let deadline = deadline.filter(|d| d.own && d.kept_by == KeptBy::Engine)?;
    if dispatched_at.saturating_duration_since(deadline.started_at) < Duration::from_millis(1) {
        return None;
    }
    let orig_ms = wire_millis(deadline.after);
    let remaining = deadline.expires_at.saturating_duration_since(dispatched_at);
    let left_ms = wire_millis(remaining).max(1);
    if left_ms < orig_ms && line.rewrite_wire_timeout(left_ms) {
        Some(left_ms)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use goodfetch_protocol::connection::WaitedFor;
    use goodfetch_protocol::settings::{SettingLimit, SettingsLayer};
    use serde_json::{Value, json};

    use super::{
        Deadline, Deadlines, KeptBy, MAX_LOCAL_DEADLINE_MS, SubmittedDeadline,
        apply_queued_wire_timeout, elapsed_millis, now, now_on,
    };
    use crate::wire::encode_request_line;
    use crate::write_queue::Unwritten;

    #[test]
    fn timeouts_above_max_local_deadline_stay_untimed_without_panicking() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let mut deadlines: Deadlines<i64> = Deadlines::new();
            deadlines.set_timeouts(vec![
                SettingLimit {
                    key: "timeout.huge".to_owned(),
                    value: Value::from(100_000_000_000_u64),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                SettingLimit {
                    key: "timeout.max".to_owned(),
                    value: Value::from(u64::MAX),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
                SettingLimit {
                    key: "timeout.boundary".to_owned(),
                    value: Value::from(MAX_LOCAL_DEADLINE_MS),
                    layer: SettingsLayer::Run,
                    origin: None,
                },
            ]);
            let started = now();

            // Above MAX_LOCAL_DEADLINE_MS (Client, ExplicitEngine, ResolvedSetting) -> untimed locally.
            assert!(
                deadlines
                    .arm(
                        1,
                        Deadline::Client(Duration::from_millis(MAX_LOCAL_DEADLINE_MS + 1)),
                        started
                    )
                    .is_none()
            );
            assert!(
                deadlines
                    .arm(2, Deadline::Client(Duration::MAX), started)
                    .is_none()
            );
            assert!(
                deadlines
                    .arm(
                        3,
                        Deadline::ExplicitEngine {
                            setting: "timeout.navigation",
                            after: Duration::from_secs(100_000_000),
                        },
                        started
                    )
                    .is_none()
            );
            assert!(
                deadlines
                    .arm(
                        4,
                        Deadline::ExplicitEngine {
                            setting: "timeout.navigation",
                            after: Duration::from_millis(u64::MAX),
                        },
                        started
                    )
                    .is_none()
            );
            assert!(
                deadlines
                    .arm(5, Deadline::ResolvedSetting("timeout.huge"), started)
                    .is_none()
            );
            assert!(
                deadlines
                    .arm(6, Deadline::ResolvedSetting("timeout.max"), started)
                    .is_none()
            );
            assert!(deadlines.is_empty());

            // Exact MAX_LOCAL_DEADLINE_MS boundary IS armed safely without panicking.
            let (key, active) = deadlines
                .arm(7, Deadline::ResolvedSetting("timeout.boundary"), started)
                .expect("exact MAX_LOCAL_DEADLINE_MS must arm");
            assert_eq!(active.kept_by, KeptBy::Engine);
            deadlines.stop(Some(key));
            assert!(deadlines.is_empty());
        });
    }

    #[test]
    fn empty_queue_resets_wheel_past_horizon_including_rearm_for_hold() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let mut deadlines: Deadlines<i64> = Deadlines::new();
            deadlines.set_timeouts(vec![SettingLimit {
                key: "timeout.navigation".to_owned(),
                value: Value::from(5_000_u64),
                layer: SettingsLayer::Default,
                origin: None,
            }]);

            // Arm and expire one initial call to establish an early wheel epoch.
            let (k1, kept) = deadlines
                .arm(1, Deadline::ResolvedSetting("timeout.navigation"), now())
                .unwrap();
            deadlines.stop(Some(k1));
            assert!(deadlines.is_empty());

            // Simulate > 2.2 years of process uptime (past DelayQueue's (1<<36)-1 ms wheel limit).
            let past_horizon = Duration::from_millis((1_u64 << 36) + 60_000);
            tokio::time::advance(past_horizon).await;

            // Fresh arm after empty queue must reset DelayQueue::new() and fire cleanly.
            let (_k2, _d2) = deadlines
                .arm(2, Deadline::Client(Duration::from_millis(50)), now())
                .expect("wheel reset allows arming after multi-year uptime");
            tokio::time::advance(Duration::from_millis(50)).await;
            assert_eq!(deadlines.next_expired().await, Some(2));
            assert!(deadlines.is_empty());

            // Advance past another wheel horizon, then rearm_for_hold must also reset cleanly.
            tokio::time::advance(past_horizon).await;
            let (_k3, rearmed) = deadlines
                .rearm_for_hold(3, kept, now())
                .expect("rearm_for_hold resets empty wheel");
            assert_eq!(rearmed.limit.key, "timeout.navigation");
            tokio::time::advance(Duration::from_millis(5_000)).await;
            assert_eq!(deadlines.next_expired().await, Some(3));
        });
    }

    #[test]
    fn prepare_first_dispatch_subtracts_wait_with_one_ms_floor_and_late_expiry() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let unwritten = Unwritten::new();
            let deadlines: Deadlines<i64> = Deadlines::new();
            let started = now();
            let active = deadlines
                .resolve(
                    Deadline::ExplicitEngine {
                        setting: "timeout.navigation",
                        after: Duration::from_millis(1_000),
                    },
                    started,
                )
                .unwrap();

            // Unqueued dispatch (0 ms elapsed): zero rewrite and zero re-parse.
            let mut sentinel = unwritten.charge(b"not-json-proves-no-reparse\n".to_vec());
            assert_eq!(
                apply_queued_wire_timeout(&mut sentinel, Some(&active), started),
                None,
                "zero elapsed wait must not re-parse or rewrite the frame"
            );
            drop(sentinel);

            // Queued 400 ms -> rewrites 1000 -> 600 with exact unwritten byte delta.
            let line =
                encode_request_line(2, "page.goto", &json!({ "page": "p1", "timeout": 1_000 }))
                    .unwrap();
            let orig_len = line.len();
            let mut frame = unwritten.charge(line);
            tokio::time::advance(Duration::from_millis(400)).await;
            let rewritten = active
                .prepare_first_dispatch(&mut frame, now(), WaitedFor::CALLS_IN_FLIGHT)
                .unwrap();
            assert_eq!(rewritten, Some(600));
            assert_eq!(unwritten.bytes(), orig_len - 1);
            let parsed: Value = serde_json::from_slice(frame.line()).unwrap();
            assert_eq!(parsed["params"]["timeout"], 600);
            drop(frame);

            // Queued 999.5 ms -> 1 ms floor.
            let mut floor_frame = unwritten
                .charge(encode_request_line(3, "page.goto", &json!({ "timeout": 1_000 })).unwrap());
            tokio::time::advance(Duration::from_micros(599_500)).await;
            let floor_ms = active
                .prepare_first_dispatch(&mut floor_frame, now(), WaitedFor::CALLS_IN_FLIGHT)
                .unwrap();
            assert_eq!(floor_ms, Some(1));
            drop(floor_frame);

            // At or past 1000 ms -> late-timer dispatch expiry (`deadline_exceeded`).
            let mut late_frame = unwritten
                .charge(encode_request_line(4, "page.goto", &json!({ "timeout": 1_000 })).unwrap());
            tokio::time::advance(Duration::from_millis(1)).await;
            let err = active
                .prepare_first_dispatch(&mut late_frame, now(), WaitedFor::CALLS_IN_FLIGHT)
                .unwrap_err();
            assert_eq!(err.waited_for, WaitedFor::CALLS_IN_FLIGHT);
            assert!(err.elapsed_ms >= 1_000);
            let obj = err.to_error_object();
            assert_eq!(obj.data.code, "deadline_exceeded");
            assert_eq!(obj.data.details["waited_for"], "calls_in_flight");
            drop(late_frame);
            assert_eq!(unwritten.bytes(), 0);
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test verifies calling now_on and SubmittedDeadline::stamp from a non-Tokio OS thread"
    )]
    fn now_on_and_submitted_deadline_work_from_non_tokio_thread_on_paused_clock() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let handle = rt.handle().clone();

        // Stamp on a non-Tokio OS thread without panicking (ADR 0081).
        let (t0, submitted_explicit, submitted_client) = std::thread::spawn(move || {
            let t0 = now_on(&handle);
            let explicit = SubmittedDeadline::stamp(
                Deadline::ExplicitEngine {
                    setting: "timeout.navigation",
                    after: Duration::from_micros(1_500),
                },
                &handle,
            );
            let client =
                SubmittedDeadline::stamp(Deadline::Client(Duration::from_millis(250)), &handle);
            (t0, explicit, client)
        })
        .join()
        .expect("non-Tokio thread must not panic");

        assert_eq!(submitted_explicit.admitted_at(), t0);
        assert_eq!(submitted_client.admitted_at(), t0);

        rt.block_on(async {
            let mut deadlines: Deadlines<i64> = Deadlines::new();
            let active_explicit = deadlines
                .resolve_submitted(submitted_explicit)
                .expect("explicit deadline resolved from admission instant");
            assert_eq!(active_explicit.started_at, t0);

            // Sub-millisecond wait (< 1 ms) leaves wire timeout untouched with zero JSON re-parse
            // even when `wire_millis(1.5ms) == 2` and `wire_millis(0.9ms) == 1`.
            let unwritten = Unwritten::new();
            let mut sentinel = unwritten.charge(b"not-json-proves-zero-reparse\n".to_vec());
            tokio::time::advance(Duration::from_micros(600)).await;
            assert_eq!(
                apply_queued_wire_timeout(&mut sentinel, Some(&active_explicit), now()),
                None,
                "elapsed < 1ms must never re-parse or rewrite wire timeout"
            );
            drop(sentinel);

            // Advance to 150 ms total and confirm a second non-Tokio thread observes the
            // paused clock delta via `now_on`.
            tokio::time::advance(Duration::from_micros(149_400)).await;
            let handle2 = tokio::runtime::Handle::current();
            let t1 = std::thread::spawn(move || now_on(&handle2))
                .join()
                .expect("second non-Tokio read succeeds");
            assert_eq!(elapsed_millis(t0, t1), 150);

            // Arm the 250 ms client deadline stamped at t0: only 100 ms remain.
            let (_key, active_client) = deadlines
                .arm_submitted(42, submitted_client)
                .expect("arm_submitted arms from admitted_at");
            assert_eq!(active_client.started_at, t0);
            tokio::time::advance(Duration::from_millis(100)).await;
            assert_eq!(deadlines.next_expired().await, Some(42));
        });
    }

    #[test]
    fn redirect_engine_deadline_and_remaining_client_budget_preserve_bounds_and_floor() {
        let rt = goodfetch_runtime::current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        rt.block_on(async {
            let started = now();
            let expires_at = started + Duration::from_millis(200);
            assert_eq!(
                super::remaining_client_budget(expires_at, started + Duration::from_millis(50)),
                Some(Duration::from_millis(150))
            );
            // Positive sub-millisecond remaining budget floors at 1 ms.
            assert_eq!(
                super::remaining_client_budget(
                    expires_at,
                    started + Duration::from_micros(199_600)
                ),
                Some(Duration::from_millis(1))
            );
            // At or past expiry -> None (fail closed without dialing).
            assert_eq!(super::remaining_client_budget(expires_at, expires_at), None);
            assert_eq!(
                super::remaining_client_budget(expires_at, expires_at + Duration::from_millis(5)),
                None
            );

            // Reduced first-dispatched wire timeout overrides ExplicitEngine duration.
            let explicit = Deadline::ExplicitEngine {
                setting: "timeout.navigation",
                after: Duration::from_millis(1_000),
            };
            let (redir_deadline, handshake) =
                super::redirect_engine_deadline(Some(explicit), Some(600));
            assert_eq!(
                redir_deadline,
                Some(Deadline::ExplicitEngine {
                    setting: "timeout.navigation",
                    after: Duration::from_millis(600),
                })
            );
            assert_eq!(handshake, Some(Duration::from_millis(600)));

            // ResolvedSetting leaves handshake call timeout None (uses timeout.connect alone).
            let resolved = Deadline::ResolvedSetting("timeout.navigation");
            assert_eq!(
                super::redirect_engine_deadline(Some(resolved), None),
                (Some(resolved), None)
            );
        });
    }
}
