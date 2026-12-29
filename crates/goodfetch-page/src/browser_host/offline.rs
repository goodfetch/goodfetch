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
use crate::sync::{AsyncMutex as Mutex, AtomicBool, Ordering};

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
    offline: AtomicBool,
    closed: AtomicBool,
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
            offline: AtomicBool::new(matches!(initial, SessionState::Offline(_))),
            closed: AtomicBool::new(matches!(initial, SessionState::Closed)),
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

    /// Lock-free check for whether the tracked Session is currently `Offline`.
    pub(crate) fn is_offline(&self) -> bool {
        self.offline.load(Ordering::Acquire)
    }

    /// Lock-free check for whether the tracked Session is terminally `Closed`.
    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Subscribes to the next lifecycle state change on this tracker.
    pub(crate) fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.changed.notified()
    }

    fn set_state(&self, guard: &mut TrackerState, lifecycle: SessionState) {
        guard.lifecycle = lifecycle;
        self.offline.store(
            matches!(lifecycle, SessionState::Offline(_)),
            Ordering::Release,
        );
        self.closed
            .store(matches!(lifecycle, SessionState::Closed), Ordering::Release);
    }

    /// Current lifecycle state.
    pub(crate) async fn state(&self) -> SessionState {
        self.state.lock().await.lifecycle
    }

    /// Transitions `SessionState::Opening` to `SessionState::Open` via
    /// `SessionEvent::SourceReady`, leaving `Open`, `Lent`, `Offline`, or
    /// `Closed` untouched.
    pub(crate) async fn mark_opened(&self) {
        let mut guard = self.state.lock().await;
        if let Ok((next, SessionEffect::Opened)) =
            step_session(guard.lifecycle, SessionEvent::SourceReady, self.attributes)
        {
            self.set_state(&mut guard, next);
            guard.last_effect = Some(SessionEffect::Opened);
            self.changed.notify_waiters();
        }
    }

    /// Transitions `SessionState::Open` to `SessionState::Lent` via
    /// `SessionEvent::Lend` only when `predicate` still holds under the tracker
    /// lock, never overwriting `Opening`, `Offline`, `Lent`, or `Closed`.
    pub(crate) async fn begin_lent_if(&self, predicate: impl FnOnce() -> bool) {
        let mut guard = self.state.lock().await;
        if guard.lifecycle == SessionState::Open
            && predicate()
            && let Ok((next, SessionEffect::Lend)) =
                step_session(guard.lifecycle, SessionEvent::Lend, self.attributes)
        {
            self.set_state(&mut guard, next);
            guard.last_effect = Some(SessionEffect::Lend);
            self.changed.notify_waiters();
        }
    }

    /// Transitions `SessionState::Lent` back to `SessionState::Open` if
    /// `predicate` holds under the tracker lock (used when a lend closes, is
    /// cut by `$/attach_cut`, or is retired by a fast Personal Browser host
    /// reconnect), never overwriting `Offline` or `Closed`.
    pub(crate) async fn end_lent_if(&self, predicate: impl FnOnce() -> bool) {
        let mut guard = self.state.lock().await;
        if guard.lifecycle == SessionState::Lent
            && predicate()
            && let Ok((next, SessionEffect::EndAttach)) =
                step_session(guard.lifecycle, SessionEvent::AttachEnded, self.attributes)
        {
            self.set_state(&mut guard, next);
            guard.last_effect = Some(SessionEffect::EndAttach);
            self.changed.notify_waiters();
        }
    }

    /// Transitions the tracker to terminal `SessionState::Closed`, clearing
    /// any active offline Human pause and waking waiters.
    pub(crate) async fn close(&self) {
        let dropped_pause = {
            let mut guard = self.state.lock().await;
            self.set_state(&mut guard, SessionState::Closed);
            guard.pause_reason = None;
            let pause = guard.pause_held.take();
            self.changed.notify_waiters();
            pause
        };
        drop(dropped_pause);
    }

    /// Lazily installs a `PauseHeld` only if the Session is still `Offline`,
    /// no pause is already held, and `predicate` holds under the tracker lock.
    pub(crate) async fn hold_pause_if(
        &self,
        predicate: impl FnOnce() -> bool,
        make_pause: impl FnOnce() -> PauseHeld,
    ) {
        let mut guard = self.state.lock().await;
        if matches!(guard.lifecycle, SessionState::Offline(_))
            && guard.pause_held.is_none()
            && predicate()
        {
            guard.pause_held = Some(make_pause());
        }
    }

    /// Ensures a Personal Browser host tracker is `Offline` with an active
    /// `PauseHeld` when a reconnect setup fails, transitioning
    /// `Opening`/`Open`/`Lent` via `SessionEvent::HostOffline` and preserving
    /// an already-`Offline` or terminal state when `predicate` holds.
    pub(crate) async fn ensure_offline_with_pause_if(
        &self,
        predicate: impl FnOnce() -> bool,
        make_pause: impl FnOnce() -> Option<PauseHeld>,
    ) {
        let mut guard = self.state.lock().await;
        if !predicate() {
            return;
        }
        if matches!(guard.lifecycle, SessionState::Offline(_)) {
            guard.pause_reason = Some(OFFLINE_PAUSE_REASON);
            if guard.pause_held.is_none() {
                guard.pause_held = make_pause();
            }
            return;
        }
        if let Ok((next, effect)) =
            step_session(guard.lifecycle, SessionEvent::HostOffline, self.attributes)
            && matches!(
                effect,
                SessionEffect::Suspend | SessionEffect::EndAttachAndSuspend
            )
        {
            self.set_state(&mut guard, next);
            guard.last_effect = Some(effect);
            guard.pause_reason = Some(OFFLINE_PAUSE_REASON);
            if guard.pause_held.is_none() {
                guard.pause_held = make_pause();
            }
            self.changed.notify_waiters();
        }
    }

    /// Active Human pause reason when the person's Browser host is offline.
    #[cfg(test)]
    pub(crate) async fn pause_reason(&self) -> Option<&'static str> {
        self.state.lock().await.pause_reason
    }

    /// Handles a lost link to the Browser host (`SessionEvent::HostOffline`)
    /// only if `predicate` still holds under the tracker lock, atomically
    /// installing `make_pause()` under the same lock when transitioning a
    /// Personal Browser host to `Offline` (zero window; zero progress flash).
    ///
    /// - Hosted (`Open`): Session stays `Open`, returns `Err(browser_host_unreachable)` (retryable).
    /// - Hosted (`Opening`): Session becomes `Closed` (`FailOpen`), returns `Err(browser_host_unreachable)`.
    /// - Personal (`Open` / `Lent` / `Opening`): Session goes `Offline`, sets the
    ///   Human pause `"your browser is offline"`, installs `make_pause()`, and
    ///   returns the `SessionEffect` (`Suspend` or `EndAttachAndSuspend`).
    pub(crate) async fn on_link_lost_with_pause_if(
        &self,
        predicate: impl FnOnce() -> bool,
        make_pause: impl FnOnce() -> Option<PauseHeld>,
    ) -> Result<Option<SessionEffect>, CallError> {
        let mut guard = self.state.lock().await;
        if !predicate() {
            return Ok(None);
        }
        let (next, effect) =
            step_session(guard.lifecycle, SessionEvent::HostOffline, self.attributes)
                .map_err(|_| browser_host_unreachable("Browser host link lost"))?;
        self.set_state(&mut guard, next);
        guard.last_effect = Some(effect);
        match effect {
            SessionEffect::Suspend | SessionEffect::EndAttachAndSuspend => {
                guard.pause_reason = Some(OFFLINE_PAUSE_REASON);
                if guard.pause_held.is_none() {
                    guard.pause_held = make_pause();
                }
                self.changed.notify_waiters();
                Ok(Some(effect))
            }
            SessionEffect::Unreachable => {
                self.changed.notify_waiters();
                Err(browser_host_unreachable(
                    "the link to the hosted Browser host was lost; the Session stays open and the call can be retried",
                ))
            }
            SessionEffect::FailOpen => {
                self.changed.notify_waiters();
                Err(browser_host_unreachable(
                    "the link to the hosted Browser host was lost while opening the Session",
                ))
            }
            other => {
                self.changed.notify_waiters();
                Ok(Some(other))
            }
        }
    }

    /// Handles the person's Browser host reconnecting (`SessionEvent::HostBack`)
    /// only if `predicate` still holds under the tracker lock, returning
    /// `Ok(None)` without mutating state when superseded or disconnected.
    pub(crate) async fn on_host_back_if(
        &self,
        browser_alive: bool,
        predicate: impl FnOnce() -> bool,
    ) -> Result<Option<HostBackOutcome>, CallError> {
        let (outcome, dropped_pause) = {
            let mut guard = self.state.lock().await;
            if !predicate() {
                return Ok(None);
            }
            let (next, effect) = step_session(
                guard.lifecycle,
                SessionEvent::HostBack {
                    browser_quit: !browser_alive,
                },
                self.attributes,
            )
            .map_err(|_| browser_host_unreachable("unexpected HostBack transition"))?;
            self.set_state(&mut guard, next);
            guard.pause_reason = None;
            let dropped_pause = guard.pause_held.take();
            if effect != SessionEffect::Nothing {
                guard.last_effect = Some(effect);
            }
            self.changed.notify_waiters();
            let outcome = match effect {
                SessionEffect::Reopen => HostBackOutcome::Reopen,
                SessionEffect::Quit => HostBackOutcome::BrowserQuit,
                _ => HostBackOutcome::Resumed,
            };
            (outcome, dropped_pause)
        };
        drop(dropped_pause);
        Ok(Some(outcome))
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
                tokio::pin!(notified);
                notified.as_mut().enable();
                {
                    let guard = self.state.lock().await;
                    match (guard.lifecycle, guard.last_effect) {
                        (SessionState::Open | SessionState::Lent, _) => {
                            return Ok(HostBackOutcome::Resumed);
                        }
                        (SessionState::Opening, Some(SessionEffect::Reopen)) => {
                            return Ok(HostBackOutcome::Reopen);
                        }
                        (
                            SessionState::Closing | SessionState::Closed | SessionState::Crashed,
                            _,
                        ) => return Err(browser_quit()),
                        (SessionState::Opening | SessionState::Offline(_), _) => {}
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
                .on_link_lost_with_pause_if(|| true, || None)
                .await
                .expect_err("expected unreachable");
            assert_eq!(err.code(), "browser_host_unreachable");
            assert!(err.retryable());
            assert_eq!(hosted_open.state().await, SessionState::Open);
            assert!(!hosted_open.is_offline());

            // S18 (hosted, Opening): fails the open with browser_host_unreachable, Session becomes Closed.
            let hosted_opening =
                OfflineSessionTracker::new(HostKind::Hosted, SessionState::Opening);
            let err = hosted_opening
                .on_link_lost_with_pause_if(|| true, || None)
                .await
                .expect_err("expected open failure");
            assert_eq!(err.code(), "browser_host_unreachable");
            assert_eq!(hosted_opening.state().await, SessionState::Closed);
            assert!(!hosted_opening.is_offline());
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
                .on_link_lost_with_pause_if(|| true, || None)
                .await
                .expect("personal suspends")
                .expect("predicate held");
            assert_eq!(effect, SessionEffect::Suspend);
            assert_eq!(
                personal.state().await,
                SessionState::Offline(Suspended::Open)
            );
            assert!(personal.is_offline());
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
                    personal.on_host_back_if(true, || true).await
                });
            assert_eq!(back_res.expect("host back"), Some(HostBackOutcome::Resumed));
            assert_eq!(wait_res.expect("resumed"), HostBackOutcome::Resumed);
            assert_eq!(personal.state().await, SessionState::Open);
            assert!(!personal.is_offline());
            assert_eq!(personal.pause_reason().await, None);

            // S23 (personal, Lent): link loss ends Lent attach (EndAttachAndSuspend) and goes Offline.
            let lent = OfflineSessionTracker::new(HostKind::Personal, SessionState::Lent);
            assert_eq!(
                lent.on_link_lost_with_pause_if(|| true, || None)
                    .await
                    .expect("lent suspends")
                    .expect("predicate held"),
                SessionEffect::EndAttachAndSuspend
            );
            assert_eq!(lent.state().await, SessionState::Offline(Suspended::Open));
            assert!(lent.is_offline());

            // S25 (personal, HostBack { browser_alive: false }): quit browser gives Closed.
            let quit = lent
                .on_host_back_if(false, || true)
                .await
                .expect("host back quit");
            assert_eq!(quit, Some(HostBackOutcome::BrowserQuit));
            assert_eq!(lent.state().await, SessionState::Closed);
            assert!(!lent.is_offline());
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
                    .on_link_lost_with_pause_if(|| true, || None)
                    .await
                    .expect("opening suspends")
                    .expect("predicate held"),
                SessionEffect::Suspend
            );
            assert_eq!(
                opening.state().await,
                SessionState::Offline(Suspended::Opening)
            );
            assert!(opening.is_offline());
            assert_eq!(
                opening
                    .on_host_back_if(true, || true)
                    .await
                    .expect("reopen"),
                Some(HostBackOutcome::Reopen)
            );
            assert_eq!(opening.state().await, SessionState::Opening);
            assert!(!opening.is_offline());
        });
    }

    /// Regression for R7 B4: `wait_for_return` wakes and returns `Resumed`
    /// even when another caller transitions `Offline -> Open -> Lent` before
    /// the waking waiter re-acquires `tracker.state`.
    ///
    /// Covers: `story:3-44`, `story:5-111`
    #[test]
    fn wait_for_return_resumes_when_open_transitions_to_lent_before_waiter_rechecks() {
        goodfetch_test_support::runtime().block_on(async {
            let personal = Arc::new(OfflineSessionTracker::new(
                HostKind::Personal,
                SessionState::Open,
            ));
            let effect = personal
                .on_link_lost_with_pause_if(|| true, || None)
                .await
                .expect("personal suspends")
                .expect("predicate held");
            assert_eq!(effect, SessionEffect::Suspend);
            assert!(personal.is_offline());

            let (wait_res, ()) = tokio::join!(
                personal.wait_for_return(Duration::from_millis(250)),
                async {
                    // Ensure waiter is parked on `changed.notified()`.
                    for _ in 0..8 {
                        tokio::task::yield_now().await;
                    }
                    // Transition `Offline -> Open -> Lent` back-to-back without yielding
                    // to the waiter so when it re-acquires `tracker.state` it sees `Lent`.
                    assert_eq!(
                        personal
                            .on_host_back_if(true, || true)
                            .await
                            .expect("host back"),
                        Some(HostBackOutcome::Resumed)
                    );
                    personal.begin_lent_if(|| true).await;
                    assert_eq!(personal.state().await, SessionState::Lent);
                }
            );

            let resumed =
                wait_res.expect("wait_for_return must return Resumed on Offline -> Open -> Lent");
            assert_eq!(resumed, HostBackOutcome::Resumed);
        });
    }
}
