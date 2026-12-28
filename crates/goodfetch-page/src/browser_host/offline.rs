//! Person's own Browser host offline/reconnect coordination and operator
//! hosted Browser host link-loss handling (ADRs 0022, 0056; spec #594 rows
//! S10, S18, S23, S25, S26; ticket #756).

use std::time::Duration;

use goodfetch_engine::CallError;
use goodfetch_engine::runs::PauseHeld;
use goodfetch_protocol::page::BROWSER_HOST_UNREACHABLE;
use serde_json::json;
use tokio::sync::Notify;

use crate::errors::{Closed, closed};
use crate::sync::AsyncMutex as Mutex;

use crate::sessions::lifecycle::{
    Attributes, Owner, SessionEffect, SessionEvent, SessionState, Source, session as step_session,
};

/// Whether a Browser host is operated for a person's own machine (connects out,
/// sleeps, goes `Offline` with a Human pause) or hosted by an operator (stays
/// `Open` and fails calls with retryable `browser_host_unreachable`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostKind {
    Hosted,
    Personal,
}

impl HostKind {
    fn source(self) -> Source {
        match self {
            Self::Hosted => Source::HostedBrowserHost,
            Self::Personal => Source::PersonsBrowserHost,
        }
    }
}

/// Outcome returned to a waiting call or coordinator when a person's Browser
/// host returns (`HostBack`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HostBackOutcome {
    /// Session returned to `Open` with its browser alive; resume the call.
    Resumed,
    /// Link was lost while `Opening`; re-run the Session open on the new link.
    Reopen,
    /// The browser quit while the host was away; Session is now `Closed`.
    BrowserQuit,
}

/// Human pause reason emitted while a person's own Browser host is offline.
pub(crate) const OFFLINE_PAUSE_REASON: &str = "your browser is offline";

/// Tracks one Browser host Session's online/offline lifecycle across link drops
/// and reconnects (rows S10, S18, S23, S25, S26 of #594).
pub(crate) struct OfflineSessionTracker {
    kind: HostKind,
    attributes: Attributes,
    state: Mutex<TrackerState>,
    changed: Notify,
}

struct TrackerState {
    lifecycle: SessionState,
    pause_reason: Option<&'static str>,
    pause_held: Option<PauseHeld>,
    last_effect: Option<SessionEffect>,
}

impl OfflineSessionTracker {
    /// Creates a tracker starting in `initial` (`Opening`, `Open`, or `Lent`).
    pub(crate) fn new(kind: HostKind, initial: SessionState) -> Self {
        Self {
            kind,
            attributes: Attributes {
                source: kind.source(),
                owner: Owner::Program,
            },
            state: Mutex::new(TrackerState {
                lifecycle: initial,
                pause_reason: None,
                pause_held: None,
                last_effect: None,
            }),
            changed: Notify::new(),
        }
    }

    pub(crate) fn kind(&self) -> HostKind {
        self.kind
    }

    /// Current lifecycle state.
    pub(crate) async fn state(&self) -> SessionState {
        self.state.lock().await.lifecycle
    }

    /// Updates the tracked lifecycle state when a Session opens, lends, ends a
    /// lend, or closes cleanly.
    pub(crate) async fn set_lifecycle(&self, lifecycle: SessionState) {
        self.set_lifecycle_if(lifecycle, || true).await;
    }

    /// Updates the tracked lifecycle state only if `predicate` still holds
    /// while holding the tracker state lock, preventing a stale call from
    /// overwriting a concurrent `on_link_lost()` transition.
    pub(crate) async fn set_lifecycle_if(
        &self,
        lifecycle: SessionState,
        predicate: impl FnOnce() -> bool,
    ) {
        let mut guard = self.state.lock().await;
        if !predicate() {
            return;
        }
        guard.lifecycle = lifecycle;
        if lifecycle == SessionState::Closed {
            guard.pause_reason = None;
            guard.pause_held = None;
        }
        self.changed.notify_waiters();
    }

    /// Transitions `SessionState::Lent` back to `SessionState::Open` if
    /// `predicate` holds under the tracker lock (used when a fast Personal
    /// Browser host reconnect retires generation-`N` lends before
    /// `on_transport_lost` runs `on_link_lost`), never overwriting `Offline`
    /// or `Closed`.
    pub(crate) async fn end_lent_if(&self, predicate: impl FnOnce() -> bool) {
        let mut guard = self.state.lock().await;
        if guard.lifecycle == SessionState::Lent
            && predicate()
            && let Ok((next, _)) =
                step_session(guard.lifecycle, SessionEvent::AttachEnded, self.attributes)
        {
            guard.lifecycle = next;
            self.changed.notify_waiters();
        }
    }

    /// Attaches `held` only if the Session is still `Offline` AND `predicate`
    /// holds under the tracker lock, preventing a superseded transport
    /// generation from attaching a stuck offline Human pause.
    pub(crate) async fn hold_pause_if(&self, held: PauseHeld, predicate: impl FnOnce() -> bool) {
        let mut guard = self.state.lock().await;
        if matches!(guard.lifecycle, SessionState::Offline(_)) && predicate() {
            guard.pause_held = Some(held);
        }
    }

    /// Active Human pause reason when the person's Browser host is offline.
    #[cfg(test)]
    pub(crate) async fn pause_reason(&self) -> Option<&'static str> {
        self.state.lock().await.pause_reason
    }

    fn apply_link_lost(
        guard: &mut TrackerState,
        attributes: Attributes,
        changed: &Notify,
    ) -> Result<SessionEffect, CallError> {
        let (next, effect) = step_session(guard.lifecycle, SessionEvent::HostOffline, attributes)
            .map_err(|_| browser_host_unreachable("Browser host link lost"))?;
        guard.lifecycle = next;
        guard.last_effect = Some(effect);
        match effect {
            SessionEffect::Suspend | SessionEffect::EndAttachAndSuspend => {
                guard.pause_reason = Some(OFFLINE_PAUSE_REASON);
                changed.notify_waiters();
                Ok(effect)
            }
            SessionEffect::Unreachable => {
                changed.notify_waiters();
                Err(browser_host_unreachable(
                    "the link to the hosted Browser host was lost; the Session stays open and the call can be retried",
                ))
            }
            SessionEffect::FailOpen => {
                changed.notify_waiters();
                Err(browser_host_unreachable(
                    "the link to the hosted Browser host was lost while opening the Session",
                ))
            }
            other => {
                changed.notify_waiters();
                Ok(other)
            }
        }
    }

    /// Handles a lost link to the Browser host (`SessionEvent::HostOffline`)
    /// only if `predicate` still holds under the tracker lock, returning
    /// `Ok(None)` without mutating state when a newer transport generation or
    /// link shutdown superseded the lost transport.
    ///
    /// - Hosted (`Open`): Session stays `Open`, returns `Err(browser_host_unreachable)` (retryable).
    /// - Hosted (`Opening`): Session becomes `Closed` (`FailOpen`), returns `Err(browser_host_unreachable)`.
    /// - Personal (`Open` / `Lent` / `Opening`): Session goes `Offline`, sets the
    ///   Human pause `"your browser is offline"`, and returns the `SessionEffect`
    ///   (`Suspend` or `EndAttachAndSuspend`).
    pub(crate) async fn on_link_lost_if(
        &self,
        predicate: impl FnOnce() -> bool,
    ) -> Result<Option<SessionEffect>, CallError> {
        let mut guard = self.state.lock().await;
        if !predicate() {
            return Ok(None);
        }
        Self::apply_link_lost(&mut guard, self.attributes, &self.changed).map(Some)
    }

    /// Handles the person's Browser host reconnecting (`SessionEvent::HostBack`).
    pub(crate) async fn on_host_back(
        &self,
        browser_alive: bool,
    ) -> Result<HostBackOutcome, CallError> {
        let mut guard = self.state.lock().await;
        let (next, effect) = step_session(
            guard.lifecycle,
            SessionEvent::HostBack {
                browser_quit: !browser_alive,
            },
            self.attributes,
        )
        .map_err(|_| browser_host_unreachable("unexpected HostBack transition"))?;
        guard.lifecycle = next;
        guard.pause_reason = None;
        guard.pause_held = None;
        guard.last_effect = Some(effect);
        self.changed.notify_waiters();
        Ok(match effect {
            SessionEffect::Reopen => HostBackOutcome::Reopen,
            SessionEffect::Quit => HostBackOutcome::BrowserQuit,
            _ => HostBackOutcome::Resumed,
        })
    }

    /// Waits for `HostBack` while `Offline`, bounded by the work item's lease
    /// `bound`.
    pub(crate) async fn wait_for_return(
        &self,
        bound: Duration,
    ) -> Result<HostBackOutcome, CallError> {
        let wait = async {
            loop {
                let notified = self.changed.notified();
                {
                    let guard = self.state.lock().await;
                    match (guard.lifecycle, guard.last_effect) {
                        (SessionState::Open, _) => return Ok(HostBackOutcome::Resumed),
                        (SessionState::Opening, Some(SessionEffect::Reopen)) => {
                            return Ok(HostBackOutcome::Reopen);
                        }
                        (SessionState::Closed, _) => return Err(browser_quit()),
                        _ => {}
                    }
                }
                notified.await;
            }
        };
        tokio::time::timeout(bound, wait).await.map_err(|_| {
            browser_host_unreachable(
                "the person's Browser host remained offline past the call's lease bound",
            )
        })?
    }
}

pub(super) fn browser_quit() -> CallError {
    closed(
        Closed::Browser,
        "the browser on the person's Browser host quit while it was offline",
    )
}

/// Builds a retryable `browser_host_unreachable` error (`UnavailableError`).
pub(crate) fn browser_host_unreachable(message: impl Into<String>) -> CallError {
    CallError::new(&BROWSER_HOST_UNREACHABLE, message.into(), &json!({}))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_protocol::catalog::ErrorGroup;

    use super::*;
    use crate::sessions::lifecycle::Suspended;

    /// Covers: `story:5-111`, `error:browser_host_unreachable`
    #[test]
    fn browser_host_unreachable_is_unavailable_and_retryable() {
        assert_eq!(BROWSER_HOST_UNREACHABLE.name, "browser_host_unreachable");
        assert_eq!(BROWSER_HOST_UNREACHABLE.group, ErrorGroup::Unavailable);
        const { assert!(BROWSER_HOST_UNREACHABLE.retryable) };
    }

    /// Covers: `story:5-111`, `error:browser_host_unreachable`
    #[test]
    fn hosted_browser_host_link_loss_open_and_opening_cases() {
        goodfetch_test_support::runtime().block_on(async {
            // S10 (hosted, Open): fails call with retryable browser_host_unreachable, Session stays Open.
            let hosted_open = OfflineSessionTracker::new(HostKind::Hosted, SessionState::Open);
            let err = hosted_open
                .on_link_lost_if(|| true)
                .await
                .expect_err("expected unreachable");
            assert_eq!(err.code(), "browser_host_unreachable");
            assert!(err.retryable());
            assert_eq!(hosted_open.state().await, SessionState::Open);

            // S18 (hosted, Opening): fails the open with browser_host_unreachable, Session becomes Closed.
            let hosted_opening =
                OfflineSessionTracker::new(HostKind::Hosted, SessionState::Opening);
            let err = hosted_opening
                .on_link_lost_if(|| true)
                .await
                .expect_err("expected open failure");
            assert_eq!(err.code(), "browser_host_unreachable");
            assert_eq!(hosted_opening.state().await, SessionState::Closed);
        });
    }

    /// Covers: `story:5-111`, `error:browser_host_unreachable`
    #[test]
    fn personal_browser_host_offline_pause_lease_bound_lent_end_quit_and_reopen_cases() {
        goodfetch_test_support::runtime().block_on(async {
            // S10/S25 (personal, Open): goes Offline, raises Human pause naming offline browser,
            // waiting program call resumes when HostBack { browser_alive: true } arrives.
            let personal = Arc::new(OfflineSessionTracker::new(
                HostKind::Personal,
                SessionState::Open,
            ));
            let effect = personal
                .on_link_lost_if(|| true)
                .await
                .expect("personal suspends")
                .expect("predicate held");
            assert_eq!(effect, SessionEffect::Suspend);
            assert_eq!(
                personal.state().await,
                SessionState::Offline(Suspended::Open)
            );
            assert_eq!(personal.pause_reason().await, Some(OFFLINE_PAUSE_REASON));

            // Bounded wait expires when host stays away past lease.
            let expired = personal
                .wait_for_return(Duration::from_millis(20))
                .await
                .expect_err("wait must be bounded by lease");
            assert_eq!(expired.code(), "browser_host_unreachable");

            // Host returns with browser alive -> waiting call resumes cleanly and pause clears.
            let (wait_res, back_res) =
                tokio::join!(personal.wait_for_return(Duration::from_secs(2)), async {
                    tokio::task::yield_now().await;
                    personal.on_host_back(true).await
                });
            assert_eq!(back_res.expect("host back"), HostBackOutcome::Resumed);
            assert_eq!(wait_res.expect("resumed"), HostBackOutcome::Resumed);
            assert_eq!(personal.state().await, SessionState::Open);
            assert_eq!(personal.pause_reason().await, None);

            // S23 (personal, Lent): link loss ends Lent attach (EndAttachAndSuspend) and goes Offline.
            let lent = OfflineSessionTracker::new(HostKind::Personal, SessionState::Lent);
            assert_eq!(
                lent.on_link_lost_if(|| true)
                    .await
                    .expect("lent suspends")
                    .expect("predicate held"),
                SessionEffect::EndAttachAndSuspend
            );
            assert_eq!(lent.state().await, SessionState::Offline(Suspended::Open));

            // S25 (personal, HostBack { browser_alive: false }): quit browser gives Closed.
            let quit = lent.on_host_back(false).await.expect("host back quit");
            assert_eq!(quit, HostBackOutcome::BrowserQuit);
            assert_eq!(lent.state().await, SessionState::Closed);
            let error = lent
                .wait_for_return(Duration::from_secs(2))
                .await
                .unwrap_err();
            assert_eq!(error.code(), "closed");
            assert!(!error.retryable());
            assert_eq!(
                error.details().unwrap(),
                json!({"by": "browser", "closed": "browser"})
                    .as_object()
                    .unwrap(),
            );

            // S26 (personal, Opening): link loss goes Offline(Opening), HostBack re-runs open (Reopen).
            let opening = OfflineSessionTracker::new(HostKind::Personal, SessionState::Opening);
            assert_eq!(
                opening
                    .on_link_lost_if(|| true)
                    .await
                    .expect("opening suspends")
                    .expect("predicate held"),
                SessionEffect::Suspend
            );
            assert_eq!(
                opening.state().await,
                SessionState::Offline(Suspended::Opening)
            );
            assert_eq!(
                opening.on_host_back(true).await.expect("reopen"),
                HostBackOutcome::Reopen
            );
            assert_eq!(opening.state().await, SessionState::Opening);
        });
    }
}
