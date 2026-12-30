//! Runtime coordinator for an Attended Session's turn (ADR 0151).
//!
//! Built once when `session.attended.enabled` is enabled and absent (`None`) when off,
//! so unattended Sessions perform zero turn reads or allocations. All state
//! changes pass through [`table::transition`].

mod table;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::SystemTime;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::CallError;
use goodfetch_engine::events::Events;
use goodfetch_engine::tasks::TaskStarter;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::attended::{
    SESSION_ATTENDED, SESSION_CONTROL_EVENT, SESSION_CONTROL_HELD, SessionActing,
    SessionControlHeldDetails, SessionControlState,
};
use goodfetch_protocol::run::RunId;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

pub(crate) use self::table::{
    TurnEffect, TurnEvent, TurnRelease, TurnState, TurnWhenHeld, transition,
};
use crate::errors::{invalid_transition, session_closed};
use crate::gesture_order::{GestureStop, StopEpoch};

/// Snapshot of the Control lock's observable metadata pushed into
/// [`SessionTurn`] whenever the Control lock or watcher set changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ControlLockSnapshot {
    /// Current control holder's principal, if held.
    pub(crate) holder: Option<String>,
    /// When the current holder took control, if held.
    pub(crate) since: Option<SystemTime>,
    /// Principal of a pending control request, if contested.
    pub(crate) pending_request: Option<String>,
    /// Principals currently watching through Live view.
    pub(crate) watchers: Vec<String>,
}

#[derive(Clone, Debug)]
struct TurnSnapshot {
    state: TurnState,
    position: u64,
    lock: ControlLockSnapshot,
    pauses: u64,
    /// In-flight `PageEvent::Goto` navigations (ADR 0151 / P37: not recalled
    /// on control take and never counted in `stopping` / `wait_stopping_drained`).
    navigations: u64,
}

impl TurnSnapshot {
    fn effective_acting(&self) -> SessionActing {
        match self.state {
            TurnState::Waiting if self.navigations > 0 => SessionActing::Automation,
            TurnState::Waiting | TurnState::Ended => SessionActing::Waiting,
            TurnState::Automation(_) => SessionActing::Automation,
            TurnState::Held(_) => SessionActing::Person,
        }
    }

    fn to_protocol(&self, session_id: &SessionId, acts_for_model: bool) -> SessionControlState {
        let (acting, stopping, last) = match self.state {
            TurnState::Waiting => (self.effective_acting(), 0, false),
            TurnState::Automation(_) => (SessionActing::Automation, 0, false),
            TurnState::Held(stopping) => (SessionActing::Person, stopping, false),
            TurnState::Ended => (SessionActing::Waiting, 0, true),
        };
        let (holder, pending_request, watchers) = if acts_for_model {
            (None, None, Vec::new())
        } else {
            (
                self.lock.holder.clone(),
                self.lock.pending_request.clone(),
                self.lock.watchers.clone(),
            )
        };
        SessionControlState {
            session_id: session_id.clone(),
            position: self.position,
            acting,
            holder,
            since: self.lock.since,
            pending_request,
            stopping,
            pauses: self.pauses,
            watchers,
            last,
        }
    }
}

/// Runtime coordinator for one Attended Session's turn. Clones share state.
#[derive(Clone, Debug)]
pub(crate) struct SessionTurn {
    session_id: SessionId,
    state: Arc<watch::Sender<TurnSnapshot>>,
    stop: Arc<watch::Sender<StopEpoch>>,
    work: CountedWork,
}

/// RAII guard for one in-flight Automation call on an Attended Session.
/// Dropping it sends [`TurnEvent::CallEnded`] to the turn.
#[derive(Debug)]
pub(crate) struct AutomationTurnGuard {
    turn: SessionTurn,
}

impl Drop for AutomationTurnGuard {
    fn drop(&mut self) {
        self.turn.leave_automation();
    }
}

/// RAII guard for one in-flight `PageEvent::Goto` navigation on an Attended
/// Session. Keeps `acting` at `automation` while nobody holds control without
/// holding `stopping > 0` or blocking `wait_stopping_drained()` when a person
/// takes control (ADR 0151 / P37: in-flight navigation is not recalled).
#[derive(Debug)]
pub(crate) struct NavigationTurnGuard {
    turn: SessionTurn,
}

impl Drop for NavigationTurnGuard {
    fn drop(&mut self) {
        self.turn.leave_navigation();
    }
}

impl SessionTurn {
    /// Creates a new Attended Session turn starting in `Waiting` at position 1.
    ///
    /// When `publisher` is provided, spawns a lightweight task that publishes
    /// coalesced `session.control` telemetry events whenever subscribers exist.
    pub(crate) fn new(
        session_id: SessionId,
        work: CountedWork,
        publisher: Option<(RunId, Events, TaskStarter, CancellationToken)>,
    ) -> Self {
        let initial = TurnSnapshot {
            state: TurnState::Waiting,
            position: 1,
            lock: ControlLockSnapshot::default(),
            pauses: 0,
            navigations: 0,
        };
        let (tx, rx) = watch::channel(initial);
        if let Some((run_id, events, tasks, stopping)) = publisher {
            let id = session_id.clone();
            tasks.spawn(publish_control_events(run_id, id, rx, events, stopping));
        }
        let (stop_tx, _) = watch::channel(StopEpoch::default());
        Self {
            session_id,
            state: Arc::new(tx),
            stop: Arc::new(stop_tx),
            work,
        }
    }

    /// Read-only pre-flight check for `navigate_with_before`: returns
    /// `session_control_held` when a person holds control (redacting `holder`
    /// for model callers) or `closed` when the Session has ended, without
    /// entering `Automation` yet so refused navigations perform zero pre-turn
    /// side effects.
    pub(crate) fn check_automation_allowed(&self, acts_for_model: bool) -> Result<(), CallError> {
        let snap = self.state.borrow();
        match transition(
            snap.state,
            TurnEvent::AutomationCall {
                when_held: TurnWhenHeld::Fail,
            },
        ) {
            Ok(_) => Ok(()),
            Err(invalid) => {
                let code = match invalid.refusal {
                    goodfetch_engine::transition::Refusal::Program(code) => code,
                    goodfetch_engine::transition::Refusal::Internal => "internal",
                };
                if code == SESSION_CONTROL_HELD.name {
                    Err(session_control_held_error(if acts_for_model {
                        None
                    } else {
                        snap.lock.holder.clone()
                    }))
                } else if code == goodfetch_protocol::connection::CLOSED.name {
                    Err(session_closed(&self.session_id))
                } else {
                    Err(invalid_transition(
                        "session_turn",
                        &format!("{:?}", snap.state),
                        "AutomationCall",
                    ))
                }
            }
        }
    }

    /// Pre-admit gate for an Automation call (`Gesture` or `Goto`): refuses
    /// immediately with `session_control_held` or `closed` if control is held
    /// or the Session has ended, and otherwise returns a [`GestureStop`]
    /// subscribed at the current epoch without entering `Automation(n)` yet so
    /// calls waiting in `PageLife::admit` (e.g. on `PageState::Paused`) abort
    /// on control take without blocking `wait_stopping_drained()` (ADR 0151).
    pub(crate) fn prepare_automation(
        &self,
        acts_for_model: bool,
    ) -> Result<GestureStop, CallError> {
        let snap = self.state.borrow();
        match transition(
            snap.state,
            TurnEvent::AutomationCall {
                when_held: TurnWhenHeld::Fail,
            },
        ) {
            Ok(_) => {
                let entered_epoch = self.stop.borrow().epoch;
                Ok(GestureStop::watch(
                    self.stop.subscribe(),
                    entered_epoch,
                    acts_for_model,
                ))
            }
            Err(invalid) => {
                let code = match invalid.refusal {
                    goodfetch_engine::transition::Refusal::Program(code) => code,
                    goodfetch_engine::transition::Refusal::Internal => "internal",
                };
                Err(self.refusal_error(snap.state, snap.lock.holder.clone(), code, acts_for_model))
            }
        }
    }

    /// Admits one in-flight `PageEvent::Goto` navigation after `PageLife::admit`
    /// succeeds, tracking it for `acting: automation` without incrementing
    /// `TurnState::Automation(n)` or `stopping` (ADR 0151 / P37).
    pub(crate) fn enter_navigation(
        &self,
        acts_for_model: bool,
    ) -> Result<NavigationTurnGuard, CallError> {
        let mut outcome: Result<(), (TurnState, Option<String>, &'static str)> = Ok(());
        self.state.send_if_modified(|snap| {
            match transition(
                snap.state,
                TurnEvent::AutomationCall {
                    when_held: TurnWhenHeld::Fail,
                },
            ) {
                Ok(_) => {
                    let before = snap.effective_acting();
                    snap.navigations += 1;
                    outcome = Ok(());
                    if snap.effective_acting() == before {
                        false
                    } else {
                        snap.position += 1;
                        true
                    }
                }
                Err(invalid) => {
                    let code = match invalid.refusal {
                        goodfetch_engine::transition::Refusal::Program(code) => code,
                        goodfetch_engine::transition::Refusal::Internal => "internal",
                    };
                    outcome = Err((snap.state, snap.lock.holder.clone(), code));
                    false
                }
            }
        });
        match outcome {
            Ok(()) => Ok(NavigationTurnGuard { turn: self.clone() }),
            Err((state, holder, code)) => {
                Err(self.refusal_error(state, holder, code, acts_for_model))
            }
        }
    }

    fn leave_navigation(&self) {
        self.state.send_if_modified(|snap| {
            let before = snap.effective_acting();
            snap.navigations = snap.navigations.saturating_sub(1);
            if snap.effective_acting() == before {
                false
            } else {
                snap.position += 1;
                true
            }
        });
    }

    fn refusal_error(
        &self,
        state: TurnState,
        holder: Option<String>,
        code: &'static str,
        acts_for_model: bool,
    ) -> CallError {
        if code == SESSION_CONTROL_HELD.name {
            session_control_held_error(if acts_for_model { None } else { holder })
        } else if code == goodfetch_protocol::connection::CLOSED.name {
            session_closed(&self.session_id)
        } else {
            invalid_transition("session_turn", &format!("{state:?}"), "AutomationCall")
        }
    }

    /// Attempts to admit one stoppable Automation call (`Gesture`), returning
    /// its RAII turn guard alongside a [`GestureStop`] handle linearised with
    /// [`Self::on_lock_taken`] (ADR 0151, #1960).
    ///
    /// # Errors
    ///
    /// Returns `session_control_held` when a person holds control (redacting
    /// `holder` for callers acting for a model), or `closed` once the Session
    /// has ended.
    pub(crate) fn enter_automation(
        &self,
        acts_for_model: bool,
    ) -> Result<(AutomationTurnGuard, GestureStop), CallError> {
        self.work.count(Row::ActionTurnReadsOff);
        let event = TurnEvent::AutomationCall {
            when_held: TurnWhenHeld::Fail,
        };
        let mut outcome: Result<
            (TurnEffect, GestureStop),
            (TurnState, Option<String>, &'static str),
        > = Ok((TurnEffect::Nothing, GestureStop::none()));
        self.state
            .send_if_modified(|snap| match transition(snap.state, event) {
                Ok((next, effect)) => {
                    let before_acting = snap.effective_acting();
                    snap.state = next;
                    let entered_epoch = self.stop.borrow().epoch;
                    let stop =
                        GestureStop::watch(self.stop.subscribe(), entered_epoch, acts_for_model);
                    outcome = Ok((effect, stop));
                    if before_acting == snap.effective_acting() {
                        false
                    } else {
                        snap.position += 1;
                        true
                    }
                }
                Err(invalid) => {
                    let code = match invalid.refusal {
                        goodfetch_engine::transition::Refusal::Program(code) => code,
                        goodfetch_engine::transition::Refusal::Internal => "internal",
                    };
                    outcome = Err((snap.state, snap.lock.holder.clone(), code));
                    false
                }
            });
        match outcome {
            Ok((TurnEffect::Serve, stop)) => Ok((AutomationTurnGuard { turn: self.clone() }, stop)),
            Ok((other, _)) => Err(invalid_transition(
                "session_turn",
                "enter_automation",
                &format!("unexpected effect {other:?}"),
            )),
            Err((state, holder, code)) => {
                Err(self.refusal_error(state, holder, code, acts_for_model))
            }
        }
    }

    fn leave_automation(&self) {
        self.state.send_if_modified(|snap| {
            match transition(snap.state, TurnEvent::CallEnded) {
                Ok((next, _)) => {
                    let before_acting = snap.effective_acting();
                    let before_stopping = stopping_count(snap.state);
                    snap.state = next;
                    let changed = before_acting != snap.effective_acting()
                        || before_stopping != stopping_count(next);
                    if changed {
                        snap.position += 1;
                        true
                    } else {
                        false
                    }
                }
                Err(invalid) => {
                    tracing::error!(?invalid, session_id = %self.session_id.0, "SessionTurn CallEnded refused");
                    false
                }
            }
        });
    }

    /// Notifies the turn that the Control lock was taken (or changed holder).
    pub(crate) fn on_lock_taken(&self, lock: ControlLockSnapshot) {
        self.state.send_if_modified(|snap| {
            let event = match snap.state {
                TurnState::Held(_) => TurnEvent::LockHolderChanged,
                TurnState::Waiting | TurnState::Automation(_) | TurnState::Ended => {
                    TurnEvent::LockTaken
                }
            };
            match transition(snap.state, event) {
                Ok((next, effect)) => {
                    // Increment stop epoch whenever a take enters `Held` (both
                    // `Automation(n) -> Held(n)` and `Waiting -> Held(0)`) so
                    // calls waiting pre-admit in `PageLife::admit` (e.g. behind
                    // `PageState::Paused`) also abort immediately on take.
                    if effect == TurnEffect::StopAutomation
                        || (event == TurnEvent::LockTaken && matches!(next, TurnState::Held(_)))
                    {
                        self.stop.send_modify(|stop| {
                            stop.epoch += 1;
                            stop.person.clone_from(&lock.holder);
                        });
                    }
                    let changed = snap.state != next || snap.lock != lock;
                    snap.state = next;
                    snap.lock = lock;
                    if changed {
                        snap.position += 1;
                        true
                    } else {
                        false
                    }
                }
                Err(invalid) => {
                    tracing::error!(?invalid, session_id = %self.session_id.0, "SessionTurn LockTaken refused");
                    false
                }
            }
        });
    }

    /// Waits until no stopping Automation call remains in flight (`stopping == 0`)
    /// so holder input never interleaves with a Gesture stopping at its next
    /// Safe point (ADR 0151, #1960).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting with no side effects.
    pub(crate) async fn wait_stopping_drained(&self) {
        if stopping_count(self.state.borrow().state) == 0 {
            return;
        }
        let mut rx = self.state.subscribe();
        let _ = rx.wait_for(|snap| stopping_count(snap.state) == 0).await;
    }

    /// Notifies the turn that the Control lock left `Held`.
    pub(crate) fn on_lock_released(&self, release: TurnRelease, lock: ControlLockSnapshot) {
        self.state.send_if_modified(|snap| {
            match transition(snap.state, TurnEvent::LockReleased(release)) {
                Ok((next, _)) => {
                    let changed = snap.state != next || snap.lock != lock;
                    snap.state = next;
                    snap.lock = lock;
                    if changed {
                        snap.position += 1;
                        true
                    } else {
                        false
                    }
                }
                Err(invalid) => {
                    tracing::error!(?invalid, session_id = %self.session_id.0, "SessionTurn LockReleased refused");
                    false
                }
            }
        });
    }

    /// Updates Control lock metadata (such as pending requests or Live view
    /// watcher list) without changing lock ownership.
    pub(crate) fn on_lock_metadata_changed(&self, lock: ControlLockSnapshot) {
        self.state.send_if_modified(|snap| {
            if snap.state == TurnState::Ended || snap.lock == lock {
                return false;
            }
            snap.lock = lock;
            snap.position += 1;
            true
        });
    }

    /// Updates the count of active Human pauses on pages of this Session.
    pub(crate) fn set_pauses(&self, pauses: u64) {
        self.state.send_if_modified(|snap| {
            if snap.state == TurnState::Ended || snap.pauses == pauses {
                return false;
            }
            snap.pauses = pauses;
            snap.position += 1;
            true
        });
    }

    /// Marks the Session ended (`last: true`), waking any `session.control`
    /// followers.
    pub(crate) fn on_session_ended(&self) {
        self.state.send_if_modified(
            |snap| match transition(snap.state, TurnEvent::SessionEnded) {
                Ok((next, _)) => {
                    let changed = snap.state != next;
                    snap.state = next;
                    snap.lock = ControlLockSnapshot::default();
                    if changed {
                        snap.position += 1;
                        true
                    } else {
                        false
                    }
                }
                Err(_) => false,
            },
        );
    }

    /// Whether the Session has ended (`last: true`).
    pub(crate) fn is_ended(&self) -> bool {
        self.state.borrow().state == TurnState::Ended
    }

    /// Reads the current control state immediately (`after == None`), or waits
    /// until `position > after` (or `Ended`) and returns the latest state.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops waiting with no side effects.
    pub(crate) async fn read(
        &self,
        after: Option<u64>,
        acts_for_model: bool,
    ) -> SessionControlState {
        let Some(after) = after else {
            return self
                .state
                .borrow()
                .to_protocol(&self.session_id, acts_for_model);
        };
        let mut rx = self.state.subscribe();
        let _ = rx
            .wait_for(|snap| snap.position > after || snap.state == TurnState::Ended)
            .await;
        rx.borrow().to_protocol(&self.session_id, acts_for_model)
    }
}

fn stopping_count(state: TurnState) -> u64 {
    match state {
        TurnState::Held(stopping) => stopping,
        TurnState::Waiting | TurnState::Automation(_) | TurnState::Ended => 0,
    }
}

fn session_control_held_error(holder: Option<String>) -> CallError {
    let message = match &holder {
        Some(person) => format!(
            "control of this Attended Session is currently held by `{person}`; wait for hand-back and retry"
        ),
        None => {
            "control of this Attended Session is currently held by a person; wait for hand-back and retry"
                .to_owned()
        }
    };
    CallError::new(
        &SESSION_CONTROL_HELD,
        message,
        &SessionControlHeldDetails {
            holder,
            setting: SESSION_ATTENDED.name.to_owned(),
            released: None,
        },
    )
}

async fn publish_control_events(
    run_id: RunId,
    session_id: SessionId,
    mut changes: watch::Receiver<TurnSnapshot>,
    events: Events,
    stopping: CancellationToken,
) {
    loop {
        tokio::select! {
            biased;
            () = stopping.cancelled() => return,
            update = changes.changed() => {
                if update.is_err() {
                    return;
                }
            }
        }
        let (payloads, last) = {
            let snap = changes.borrow_and_update();
            let last = snap.state == TurnState::Ended;
            let payloads = events.subscribed().then(|| {
                (
                    snap.to_protocol(&session_id, false),
                    snap.to_protocol(&session_id, true),
                )
            });
            (payloads, last)
        };
        if let Some((person_state, model_state)) = payloads {
            events
                .publish_with_model_redaction(
                    &SESSION_CONTROL_EVENT,
                    Some(run_id.as_str()),
                    Some(session_id.0.as_str()),
                    &person_state,
                    &model_state,
                )
                .await;
        }
        if last {
            return;
        }
    }
}
