//! Pure ADR 0128 transition table for Partition start admission (#5199, #5205).
//!
//! Isolated in its own submodule with `#![deny(clippy::wildcard_enum_match_arm)]`
//! so every `(GateState, GateEvent)` pair is matched exhaustively without
//! forcing wildcard bans onto `PartitionStartGate`'s actor methods.
//!
//! Transition table (`transition(state, event, mode)`). Every cell names the
//! next [`GateState`] and [`GateEffect`]; *busy* refuses with `run_busy`, *bug*
//! refuses with `Refusal::Internal`, and *late* keeps the state unchanged.
//!
//! | Event, in state: | `Prepared` | `OpeningCancellable` | `OpeningCancelled` | `OpeningUnheldLaunched` | `Waiting` | `Released` | `Cancelled` |
//! |---|---|---|---|---|---|---|---|
//! | `TakePrepared` | `OpeningCancellable`, begin opening | busy | busy | busy | busy | busy | busy |
//! | `AttachForwarder` | bug | ticketed: `OpeningCancellable`, hold start; unticketed: `OpeningUnheldLaunched`, launch unheld | busy | busy | busy | busy | busy |
//! | `Admitted` | bug | ticketed: `Waiting`, await release; unticketed: `Released`, complete unheld | `Cancelled`, rollback & remove | unticketed: `Released`, complete unheld; ticketed: bug | bug | bug | bug |
//! | `FinishEnded` | bug | `Cancelled`, remove ended | `Cancelled`, remove ended | `Cancelled`, remove ended | bug | bug | bug |
//! | `Unprepare` | `Cancelled`, cancel & remove | `OpeningCancelled`, signal cancel opening | late | late | ticketed: `Cancelled`, cancel & remove; unticketed: bug | late | late |
//! | `Release` | busy | busy | busy | busy | ticketed: `Released`, signal release; unticketed: bug | ticketed: `Released`, already released; unticketed: bug | busy |
//! | `DriverStopped` | bug | `OpeningCancelled`, signal cancel opening | late | bug | ticketed: `Cancelled`, cancel & remove; unticketed: bug | late | late |
//! | `Expire` | `Cancelled`, cancel & remove | ticketed: `OpeningCancelled`, signal cancel opening; unticketed: late | late | late | ticketed: `Cancelled`, cancel & remove; unticketed: bug | `Released`, evict receipt | `Cancelled`, cancel & remove |
//! | `DropOpening` | bug | `Cancelled`, rollback & remove | `Cancelled`, rollback & remove | `Released`, remove unheld | bug | bug | late |

#![deny(clippy::wildcard_enum_match_arm)]

use goodfetch_engine::transition::{InvalidTransition, Refusal};
use goodfetch_protocol::run::RUN_BUSY;

/// Fixed attribute deciding whether a start holds a release ticket or launches
/// unheld once its forwarder attaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::coordinator) enum TicketMode {
    /// Start holds a `StartTicket` and waits at `wait_for_start` until
    /// `release_start`, cancellation, or deadline expiry.
    Ticketed,
    /// Start has no `StartTicket` (`admission: None`) and launches unheld
    /// once its forwarder attaches.
    Unticketed,
}

/// Complete Partition start-admission lifecycle (ADR 0128).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::coordinator) enum GateState {
    /// Preparation stored; waiting for `take_prepared` (`crawl.start`).
    Prepared,
    /// `take_prepared` claimed the preparation; still cancellable with 0
    /// requests spent (pre-attach for all starts, and post-attach for ticketed
    /// starts).
    OpeningCancellable,
    /// `unprepare_member` (or driver stop/expiry) cancelled an in-flight
    /// `OpeningCancellable` start; held in the table until the opener settles.
    OpeningCancelled,
    /// Unticketed (`admission: None`) start attached its forwarder and launched
    /// unheld; `unprepare_member(None)` returns `removed: false`.
    OpeningUnheldLaunched,
    /// Ticketed start finished `start_partition` and is holding the driver at
    /// `wait_for_start` until `release_start`, `unprepare_member`, stop, or
    /// deadline expiry.
    Waiting,
    /// Ticketed start was released (or unticketed start completed); keeps a
    /// short-lived idempotent receipt until its deadline for lost-reply
    /// retries.
    Released,
    /// Terminal cancelled state: watch is `Cancelled`, held domains roll back,
    /// and the entry is removed from the preparation table.
    Cancelled,
}

/// Events driving [`transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::coordinator) enum GateEvent {
    /// `take_prepared` claims the stored `PreparedPartition`.
    TakePrepared,
    /// `attach_forwarder` attaches the opening forwarder (`ForwarderFor::Start`).
    AttachForwarder,
    /// `start_partition` succeeded (`StartedAs::New` or `StartedAs::Resumed`).
    Admitted,
    /// `start_partition` returned `StartedAs::Ended`.
    FinishEnded,
    /// `partition.unprepare_member` arrived with a matching ticket.
    Unprepare,
    /// `partition.release_member` arrived with a matching ticket before expiry.
    Release,
    /// Waiting driver stopped/aborted or forwarder cancelled before release.
    DriverStopped,
    /// Monotonic clock reached the gate's current deadline.
    Expire,
    /// `OpeningPartition` dropped unsettled (failed start, cancelled RPC, unwind).
    DropOpening,
}

/// Side effect produced by an allowed transition in [`transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::coordinator) enum GateEffect {
    /// `TakePrepared` claimed the `PreparedPartition`.
    BeginOpening,
    /// Ticketed `AttachForwarder` armed the start deadline and grants a
    /// `StartWaiter`.
    HoldStart,
    /// Unticketed `AttachForwarder` launched unheld without a `StartWaiter`.
    LaunchUnheld,
    /// Ticketed `Admitted` entered `Waiting` with a fresh release deadline.
    AwaitRelease,
    /// Unticketed `Admitted` completed unheld and removes the table entry.
    CompleteUnheld,
    /// `Release` signalled `GateDecision::Released` and refreshed the receipt
    /// deadline.
    SignalRelease,
    /// Idempotent `Release` replay on an already-`Released` gate before expiry.
    AlreadyReleased,
    /// Signalled `GateDecision::Cancelled` while keeping the table entry in
    /// `OpeningCancelled` until the opener settles (`removed: true`).
    SignalCancelOpening,
    /// Signalled `GateDecision::Cancelled` and removes the table entry
    /// (`removed: true` for `Unprepare`).
    CancelAndRemove,
    /// Opener settled after cancellation or unsettled drop: signals
    /// `GateDecision::Cancelled`, removes the table entry, and returns
    /// held-domain rollback receipts.
    RollbackAndRemove,
    /// `FinishEnded` settled opening for an already-ended Run: signals
    /// `GateDecision::Cancelled` and removes the table entry.
    RemoveEnded,
    /// `Expire` on a `Released` receipt evicts the table entry without changing
    /// `GateDecision::Released`.
    EvictReleasedReceipt,
    /// Unsettled drop after `OpeningUnheldLaunched`: removes the table entry
    /// while leaving the already-launched forwarder and held domains intact.
    RemoveUnheld,
    /// Late or idempotent event: state unchanged, no decision signal or
    /// removal.
    Late,
}

/// A transition refused by [`transition`].
pub(in crate::coordinator) type InvalidGateTransition = InvalidTransition<GateState, GateEvent>;

/// Pure ADR 0128 transition table for Partition start admission: matches
/// `state`, then `event`, with no wildcard arm.
#[expect(
    clippy::too_many_lines,
    reason = "one table of seven states by nine events, which ADR 0128 keeps in one function"
)]
pub(in crate::coordinator) fn transition(
    state: GateState,
    event: GateEvent,
    mode: TicketMode,
) -> Result<(GateState, GateEffect), InvalidGateTransition> {
    let refused = |refusal| {
        Err(InvalidTransition {
            state,
            event,
            refusal,
        })
    };
    let busy = || refused(Refusal::Program(RUN_BUSY.name));
    let internal = || refused(Refusal::Internal);
    let late = Ok((state, GateEffect::Late));

    match state {
        GateState::Prepared => match event {
            GateEvent::TakePrepared => {
                Ok((GateState::OpeningCancellable, GateEffect::BeginOpening))
            }
            GateEvent::Unprepare | GateEvent::Expire => {
                Ok((GateState::Cancelled, GateEffect::CancelAndRemove))
            }
            GateEvent::Release => busy(),
            GateEvent::AttachForwarder
            | GateEvent::Admitted
            | GateEvent::FinishEnded
            | GateEvent::DriverStopped
            | GateEvent::DropOpening => internal(),
        },
        GateState::OpeningCancellable => match event {
            GateEvent::TakePrepared | GateEvent::Release => busy(),
            GateEvent::AttachForwarder => match mode {
                TicketMode::Ticketed => Ok((GateState::OpeningCancellable, GateEffect::HoldStart)),
                TicketMode::Unticketed => {
                    Ok((GateState::OpeningUnheldLaunched, GateEffect::LaunchUnheld))
                }
            },
            GateEvent::Admitted => match mode {
                TicketMode::Ticketed => Ok((GateState::Waiting, GateEffect::AwaitRelease)),
                TicketMode::Unticketed => Ok((GateState::Released, GateEffect::CompleteUnheld)),
            },
            GateEvent::FinishEnded => Ok((GateState::Cancelled, GateEffect::RemoveEnded)),
            GateEvent::Unprepare | GateEvent::DriverStopped => {
                Ok((GateState::OpeningCancelled, GateEffect::SignalCancelOpening))
            }
            GateEvent::Expire => match mode {
                TicketMode::Ticketed => {
                    Ok((GateState::OpeningCancelled, GateEffect::SignalCancelOpening))
                }
                TicketMode::Unticketed => late,
            },
            GateEvent::DropOpening => Ok((GateState::Cancelled, GateEffect::RollbackAndRemove)),
        },
        GateState::OpeningCancelled => match event {
            GateEvent::TakePrepared | GateEvent::AttachForwarder | GateEvent::Release => busy(),
            GateEvent::Admitted | GateEvent::DropOpening => {
                Ok((GateState::Cancelled, GateEffect::RollbackAndRemove))
            }
            GateEvent::FinishEnded => Ok((GateState::Cancelled, GateEffect::RemoveEnded)),
            GateEvent::Unprepare | GateEvent::DriverStopped | GateEvent::Expire => late,
        },
        GateState::OpeningUnheldLaunched => match event {
            GateEvent::TakePrepared | GateEvent::AttachForwarder | GateEvent::Release => busy(),
            GateEvent::Admitted => match mode {
                TicketMode::Unticketed => Ok((GateState::Released, GateEffect::CompleteUnheld)),
                TicketMode::Ticketed => internal(),
            },
            GateEvent::FinishEnded => Ok((GateState::Cancelled, GateEffect::RemoveEnded)),
            GateEvent::Unprepare | GateEvent::Expire => late,
            GateEvent::DriverStopped => internal(),
            GateEvent::DropOpening => Ok((GateState::Released, GateEffect::RemoveUnheld)),
        },
        GateState::Waiting => match event {
            GateEvent::TakePrepared | GateEvent::AttachForwarder => busy(),
            GateEvent::Admitted | GateEvent::FinishEnded | GateEvent::DropOpening => internal(),
            GateEvent::Unprepare | GateEvent::DriverStopped | GateEvent::Expire => match mode {
                TicketMode::Ticketed => Ok((GateState::Cancelled, GateEffect::CancelAndRemove)),
                TicketMode::Unticketed => internal(),
            },
            GateEvent::Release => match mode {
                TicketMode::Ticketed => Ok((GateState::Released, GateEffect::SignalRelease)),
                TicketMode::Unticketed => internal(),
            },
        },
        GateState::Released => match event {
            GateEvent::TakePrepared | GateEvent::AttachForwarder => busy(),
            GateEvent::Admitted | GateEvent::FinishEnded | GateEvent::DropOpening => internal(),
            GateEvent::Unprepare | GateEvent::DriverStopped => late,
            GateEvent::Release => match mode {
                TicketMode::Ticketed => Ok((GateState::Released, GateEffect::AlreadyReleased)),
                TicketMode::Unticketed => internal(),
            },
            GateEvent::Expire => Ok((GateState::Released, GateEffect::EvictReleasedReceipt)),
        },
        GateState::Cancelled => match event {
            GateEvent::TakePrepared | GateEvent::AttachForwarder | GateEvent::Release => busy(),
            GateEvent::Admitted | GateEvent::FinishEnded => internal(),
            GateEvent::Expire => Ok((GateState::Cancelled, GateEffect::CancelAndRemove)),
            GateEvent::Unprepare | GateEvent::DriverStopped | GateEvent::DropOpening => late,
        },
    }
}
