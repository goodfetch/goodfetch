//! Pure ADR 0128 transition table for an Attended Session's turn (ADR 0151).
//!
//! The turn holds no person identity: the Control lock (`live_view`) is the
//! sole owner of holder identity. Every `(TurnState, TurnEvent)` pair is
//! matched explicitly without wildcards; a refusal caused by a caller names
//! its protocol Error code (`session_control_held` or `closed`), and an
//! impossible pair returns `Refusal::Internal`.

#![deny(clippy::wildcard_enum_match_arm)]

use std::num::NonZeroU64;

use goodfetch_engine::transition::{InvalidTransition, Refusal};
use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::page::attended::{ControlReleasedReason, SESSION_CONTROL_HELD};

/// An Attended Session's turn state (ADR 0151).
///
/// Holds no person identity — only whether control is held and how many
/// Automation calls are running (or stopping while held).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnState {
    /// Nobody holds control and no Automation call is running.
    Waiting,
    /// Nobody holds control and `n >= 1` Automation calls are running.
    Automation(NonZeroU64),
    /// A person holds the Control lock; `n` Automation calls are stopping at
    /// their next safe point (`0` once steady).
    Held(u64),
    /// The Session ended; terminal.
    Ended,
}

/// What a new Automation call does when the Control lock is held (ADR 0151).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnWhenHeld {
    /// Refuse immediately with `session_control_held`.
    Fail,
    /// Queue in arrival order until control is handed back.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "ADR 0151 turn table variant tested exhaustively here and wired by #1959"
        )
    )]
    Wait,
}

/// Why the Control lock left `Held` (ADR 0151).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnRelease {
    /// Explicit `hand_back` (or `pause_resolved` under a take made during that pause).
    Explicit,
    /// `live_view.control.idle_release` elapsed without holder input.
    Idle,
    /// The holder's Live view channel or RPC Connection dropped.
    Lost,
}

/// Every event that can arrive at an Attended Session's turn (ADR 0151).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnEvent {
    /// A new Automation call (`Gesture` or `Goto`) asks to run.
    AutomationCall {
        /// Whether calls fail immediately or queue while control is held.
        when_held: TurnWhenHeld,
    },
    /// A running or stopping Automation call ended, stopped, or entered a Human pause.
    CallEnded,
    /// A paused Automation call's Human pause ended and resumes running.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "ADR 0151 turn table variant tested exhaustively here and wired by #1959"
        )
    )]
    PauseEnded,
    /// The Session's Control lock became held by a person.
    LockTaken,
    /// The Control lock changed holder without leaving `Held`.
    LockHolderChanged,
    /// The Session's Control lock left `Held`.
    LockReleased(TurnRelease),
    /// The Session closed.
    SessionEnded,
}

/// Side effect produced by [`transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TurnEffect {
    /// Admit and run the Automation call.
    Serve,
    /// Enqueue the Automation call in arrival order (`when_held: wait`).
    Queue,
    /// Signal every running Automation call to stop at its next safe point.
    StopAutomation,
    /// The last stopping Automation call drained while held; holder input flows.
    HolderInputFlows,
    /// Run queued Automation calls in arrival order.
    RunQueued,
    /// Fail every queued Automation call with `session_control_held` naming `released`.
    FailQueued(ControlReleasedReason),
    /// Fail every queued Automation call with `closed` and mark `last: true`.
    EndSession,
    /// No side effect (late or idempotent event).
    Nothing,
}

fn invalid(
    state: TurnState,
    event: TurnEvent,
    refusal: Refusal,
) -> InvalidTransition<TurnState, TurnEvent> {
    InvalidTransition {
        state,
        event,
        refusal,
    }
}

fn one() -> NonZeroU64 {
    NonZeroU64::MIN
}

fn increment(count: NonZeroU64) -> NonZeroU64 {
    count.saturating_add(1)
}

fn decrement(count: NonZeroU64) -> TurnState {
    match NonZeroU64::new(count.get() - 1) {
        Some(remaining) => TurnState::Automation(remaining),
        None => TurnState::Waiting,
    }
}

fn released_state(stopping: u64) -> TurnState {
    match NonZeroU64::new(stopping) {
        Some(running) => TurnState::Automation(running),
        None => TurnState::Waiting,
    }
}

/// The single pure transition function for an Attended Session's turn
/// (ADRs 0128 and 0151).
///
/// # Errors
///
/// Returns [`InvalidTransition`] with `Refusal::Program("session_control_held")`
/// when an Automation call arrives under `Held` with `TurnWhenHeld::Fail`,
/// `Refusal::Program("closed")` when an Automation call arrives under `Ended`,
/// or `Refusal::Internal` when `CallEnded` arrives with zero running/stopping calls.
pub(crate) fn transition(
    state: TurnState,
    event: TurnEvent,
) -> Result<(TurnState, TurnEffect), InvalidTransition<TurnState, TurnEvent>> {
    match state {
        TurnState::Waiting => match event {
            TurnEvent::AutomationCall {
                when_held: TurnWhenHeld::Fail | TurnWhenHeld::Wait,
            }
            | TurnEvent::PauseEnded => Ok((TurnState::Automation(one()), TurnEffect::Serve)),
            TurnEvent::CallEnded => Err(invalid(state, event, Refusal::Internal)),
            TurnEvent::LockTaken => Ok((TurnState::Held(0), TurnEffect::Nothing)),
            TurnEvent::LockHolderChanged
            | TurnEvent::LockReleased(
                TurnRelease::Explicit | TurnRelease::Idle | TurnRelease::Lost,
            ) => Ok((TurnState::Waiting, TurnEffect::Nothing)),
            TurnEvent::SessionEnded => Ok((TurnState::Ended, TurnEffect::EndSession)),
        },

        TurnState::Automation(running) => match event {
            TurnEvent::AutomationCall {
                when_held: TurnWhenHeld::Fail | TurnWhenHeld::Wait,
            }
            | TurnEvent::PauseEnded => {
                Ok((TurnState::Automation(increment(running)), TurnEffect::Serve))
            }
            TurnEvent::CallEnded => Ok((decrement(running), TurnEffect::Nothing)),
            TurnEvent::LockTaken => {
                Ok((TurnState::Held(running.get()), TurnEffect::StopAutomation))
            }
            TurnEvent::LockHolderChanged
            | TurnEvent::LockReleased(
                TurnRelease::Explicit | TurnRelease::Idle | TurnRelease::Lost,
            ) => Ok((TurnState::Automation(running), TurnEffect::Nothing)),
            TurnEvent::SessionEnded => Ok((TurnState::Ended, TurnEffect::EndSession)),
        },

        TurnState::Held(stopping) => match event {
            TurnEvent::AutomationCall {
                when_held: TurnWhenHeld::Fail,
            } => Err(invalid(
                state,
                event,
                Refusal::Program(SESSION_CONTROL_HELD.name),
            )),
            TurnEvent::AutomationCall {
                when_held: TurnWhenHeld::Wait,
            } => Ok((TurnState::Held(stopping), TurnEffect::Queue)),
            TurnEvent::CallEnded => match stopping.checked_sub(1) {
                Some(0) => Ok((TurnState::Held(0), TurnEffect::HolderInputFlows)),
                Some(remaining) => Ok((TurnState::Held(remaining), TurnEffect::Nothing)),
                None => Err(invalid(state, event, Refusal::Internal)),
            },
            TurnEvent::PauseEnded | TurnEvent::LockTaken | TurnEvent::LockHolderChanged => {
                Ok((TurnState::Held(stopping), TurnEffect::Nothing))
            }
            TurnEvent::LockReleased(TurnRelease::Explicit) => {
                Ok((released_state(stopping), TurnEffect::RunQueued))
            }
            TurnEvent::LockReleased(TurnRelease::Idle) => Ok((
                released_state(stopping),
                TurnEffect::FailQueued(ControlReleasedReason::Idle),
            )),
            TurnEvent::LockReleased(TurnRelease::Lost) => Ok((
                released_state(stopping),
                TurnEffect::FailQueued(ControlReleasedReason::Lost),
            )),
            TurnEvent::SessionEnded => Ok((TurnState::Ended, TurnEffect::EndSession)),
        },

        TurnState::Ended => match event {
            TurnEvent::AutomationCall {
                when_held: TurnWhenHeld::Fail | TurnWhenHeld::Wait,
            } => Err(invalid(state, event, Refusal::Program(CLOSED.name))),
            TurnEvent::CallEnded
            | TurnEvent::PauseEnded
            | TurnEvent::LockTaken
            | TurnEvent::LockHolderChanged
            | TurnEvent::LockReleased(
                TurnRelease::Explicit | TurnRelease::Idle | TurnRelease::Lost,
            )
            | TurnEvent::SessionEnded => Ok((TurnState::Ended, TurnEffect::Nothing)),
        },
    }
}
