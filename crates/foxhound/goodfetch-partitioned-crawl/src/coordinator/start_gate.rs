//! Unified Partition start-admission state machine and synchronization owner
//! (ADRs 0054, 0055, 0126, 0128, and 0148; #5199, #5205).
//!
//! Replaces the mirrored `StartPhase`/`OpeningState` (in `CrawlRegistry`) and
//! `StartAdmission`/`AdmissionDecision` (in `ForwarderHandle`) state machines
//! with one ADR 0128 transition table and one synchronization owner
//! ([`PartitionStartGate`]) that owns:
//!
//! - the 7-state start-admission lifecycle ([`GateState`]),
//! - the single decision watch channel ([`GateDecision`]),
//! - the monotonic deadline, and
//! - the held-domain rollback receipts (`(domain_key, map_epoch)`).
//!
//! `CrawlRegistry` holds `Arc<PartitionStartGate>` entries, `OpeningGate` holds
//! an opening lease on the same gate, and `ForwarderHandle` holds only a narrow
//! [`StartWaiter`] handle (which `StartResume` clones cleanly onto the resumed
//! forwarder without any `inherit_opening_start` lock dance).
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

use std::sync::Arc;

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::transition::{InvalidTransition, Refusal};
use goodfetch_protocol::connection::StoppedBy;
use goodfetch_protocol::run::{RUN_BUSY, RunId, StopReason};
use tokio::sync::watch;

use super::{PREPARED_TTL, PreparedPartition, StartTicket};
use crate::sync::Mutex;

/// Fixed attribute deciding whether a start holds a release ticket or launches
/// unheld once its forwarder attaches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TicketMode {
    /// Start holds a [`StartTicket`] and waits at `wait_for_start` until
    /// `release_start`, cancellation, or deadline expiry.
    Ticketed,
    /// Start has no [`StartTicket`] (`admission: None`) and launches unheld
    /// once its forwarder attaches.
    Unticketed,
}

/// Complete Partition start-admission lifecycle (ADR 0128).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GateState {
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
pub(super) enum GateEvent {
    /// `take_prepared` claims the stored [`PreparedPartition`].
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
    /// `OpeningGate` dropped unsettled (failed start, cancelled RPC, unwind).
    DropOpening,
}

/// Side effect produced by an allowed transition in [`transition`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GateEffect {
    /// `TakePrepared` claimed the [`PreparedPartition`].
    BeginOpening,
    /// Ticketed `AttachForwarder` armed the start deadline and grants a
    /// [`StartWaiter`].
    HoldStart,
    /// Unticketed `AttachForwarder` launched unheld without a [`StartWaiter`].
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

/// Single watch-channel decision observed by a ticketed Partition driver in
/// `PartitionRouter::wait_for_start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GateDecision {
    Waiting,
    Released,
    Cancelled,
}

/// A transition refused by [`transition`].
pub(super) type InvalidGateTransition = InvalidTransition<GateState, GateEvent>;

/// Pure ADR 0128 transition table for Partition start admission: matches
/// `state`, then `event`, with no wildcard arm.
#[expect(
    clippy::too_many_lines,
    reason = "one table of seven states by nine events, which ADR 0128 keeps in one function"
)]
pub(super) fn transition(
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

/// Outcome of [`PartitionStartGate::admitted`].
pub(super) enum AdmittedOutcome {
    /// Ticketed start entered `Waiting`; keep the gate in `prepared`.
    KeepWaiting,
    /// Unticketed start completed unheld; remove the gate from `prepared`.
    RemoveUnheld,
    /// Opening had been cancelled; remove the gate and roll back `held_domains`.
    Cancelled { held_domains: Vec<(String, u64)> },
}

/// Outcome of [`PartitionStartGate::unprepare`].
pub(super) enum UnprepareOutcome {
    /// Transitioned to `Cancelled`; remove from `prepared` and report `removed: true`.
    RemoveEntry,
    /// Transitioned `OpeningCancellable -> OpeningCancelled`; keep in `prepared`
    /// until opener settles and report `removed: true`.
    KeepOpeningCancelled,
    /// Already cancelled, released, or unheld launched; report `removed: false`.
    NotRemoved { remove_entry: bool },
}

/// Outcome of [`PartitionStartGate::drop_opening_on_drop`].
pub(super) enum DropOpeningOutcome {
    /// Cancellable or cancelled opening dropped unsettled; detach forwarder,
    /// remove from `prepared`, and roll back `held_domains`.
    Rollback { held_domains: Vec<(String, u64)> },
    /// Unticketed start had already launched unheld; remove from `prepared`
    /// while leaving forwarder and held domains intact.
    RemoveUnheld,
    /// Gate was not in an opening state (or lock interrupted during unwind).
    Noop,
}

/// Outcome of [`PartitionStartGate::attach_forwarder`].
pub(super) enum AttachOutcome {
    /// Ticketed opening armed; install this [`StartWaiter`] on the forwarder.
    Hold(StartWaiter),
    /// Unticketed opening launched unheld; no [`StartWaiter`].
    LaunchUnheld,
}

struct GateInner {
    state: GateState,
    prepared: Option<PreparedPartition>,
    deadline: tokio::time::Instant,
    held_domains: Vec<(String, u64)>,
}

/// Single synchronization owner for one Partition start preparation from
/// `partition.prepare_member` through `release_member`, cancellation, expiry,
/// or drop (ADR 0128).
pub(super) struct PartitionStartGate {
    crawl_id: RunId,
    run_id: RunId,
    ticket: Option<StartTicket>,
    mode: TicketMode,
    decision: watch::Sender<GateDecision>,
    inner: Mutex<GateInner>,
}

/// Narrow handle given to a `ForwarderHandle` so `LivePartitionRouter::wait_for_start`
/// awaits the gate's single decision watch channel and signals driver-side stops
/// or cancellations without touching `CrawlRegistry`.
#[derive(Clone)]
pub(super) struct StartWaiter {
    gate: Arc<PartitionStartGate>,
}

impl std::fmt::Debug for StartWaiter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartWaiter")
            .field("run_id", &self.gate.run_id)
            .field("decision", &*self.gate.decision.borrow())
            .finish()
    }
}

impl StartWaiter {
    /// Waits for release, cancellation, Run stop, owner cancellation, or
    /// deadline expiry. Returns `None` when released, or `Some(StopReason)`
    /// when the Run must stop before fetching.
    pub(super) async fn wait(&self, run: &RunIdentity) -> Option<StopReason> {
        let mut decision = self.gate.subscribe_decision();
        let clock = run.clock();
        let abandoned = StopReason::Abort {
            by: StoppedBy::Program,
            person: None,
        };
        loop {
            let current = *decision.borrow_and_update();
            match current {
                GateDecision::Released => return None,
                GateDecision::Cancelled => return Some(run.stop_reason().unwrap_or(abandoned)),
                GateDecision::Waiting => {}
            }
            let deadline = self.gate.deadline();
            tokio::select! {
                biased;
                reason = run.stopping() => {
                    self.gate.driver_stopped();
                    return Some(reason);
                }
                () = run.owner().cancelled() => {
                    self.gate.driver_stopped();
                    return Some(run.stop_reason().unwrap_or(abandoned));
                }
                changed = decision.changed() => {
                    if changed.is_err() {
                        self.gate.driver_stopped();
                        return Some(run.stop_reason().unwrap_or(abandoned));
                    }
                }
                () = clock.sleep_until(deadline) => {
                    self.gate.expire_if_due(clock.now());
                }
            }
        }
    }

    /// Signals driver/forwarder cancellation onto the gate.
    pub(super) fn cancel(&self) {
        self.gate.driver_stopped();
    }

    /// Whether this waiter belongs to `ticket`.
    #[cfg(test)]
    pub(super) fn has_ticket(&self, ticket: &StartTicket) -> bool {
        self.gate.matches_ticket(Some(ticket))
    }

    /// Subscribes to the gate's single decision watch channel.
    #[cfg(test)]
    pub(super) fn subscribe_decision(&self) -> watch::Receiver<GateDecision> {
        self.gate.subscribe_decision()
    }
}

impl PartitionStartGate {
    /// Creates a new gate in [`GateState::Prepared`].
    pub(super) fn new(
        prepared: PreparedPartition,
        ticket: Option<StartTicket>,
        expires_at: tokio::time::Instant,
    ) -> Arc<Self> {
        let crawl_id = prepared.crawl_id.clone();
        let run_id = prepared.run_id.clone();
        let mode = match ticket {
            Some(_) => TicketMode::Ticketed,
            None => TicketMode::Unticketed,
        };
        let (decision, _) = watch::channel(GateDecision::Waiting);
        Arc::new(Self {
            crawl_id,
            run_id,
            ticket,
            mode,
            decision,
            inner: Mutex::new(GateInner {
                state: GateState::Prepared,
                prepared: Some(prepared),
                deadline: expires_at,
                held_domains: Vec::new(),
            }),
        })
    }

    /// Creates a narrow [`StartWaiter`] handle sharing this gate's watch.
    pub(super) fn waiter(self: &Arc<Self>) -> StartWaiter {
        StartWaiter {
            gate: Arc::clone(self),
        }
    }

    pub(super) fn crawl_id(&self) -> &RunId {
        &self.crawl_id
    }

    pub(super) fn run_id(&self) -> &RunId {
        &self.run_id
    }

    pub(super) fn ticket(&self) -> Option<&StartTicket> {
        self.ticket.as_ref()
    }

    pub(super) fn token(&self) -> Option<&str> {
        self.ticket.as_ref().map(|ticket| ticket.token.as_str())
    }

    pub(super) fn matches_ticket(&self, ticket: Option<&StartTicket>) -> bool {
        self.ticket.as_ref() == ticket
    }

    pub(super) fn matches_token(&self, token: Option<&str>) -> bool {
        self.token() == token
    }

    pub(super) fn state(&self) -> GateState {
        self.inner.lock().state
    }

    pub(super) fn deadline(&self) -> tokio::time::Instant {
        self.inner.lock().deadline
    }

    pub(super) fn subscribe_decision(&self) -> watch::Receiver<GateDecision> {
        self.decision.subscribe()
    }

    fn signal_decision(&self, target: GateDecision) {
        self.decision.send_if_modified(|current| match *current {
            GateDecision::Waiting => {
                *current = target;
                true
            }
            GateDecision::Released | GateDecision::Cancelled => false,
        });
    }

    /// Whether this gate is in any opening state (`OpeningCancellable`,
    /// `OpeningCancelled`, or `OpeningUnheldLaunched`).
    pub(super) fn is_opening(&self) -> bool {
        match self.inner.lock().state {
            GateState::OpeningCancellable
            | GateState::OpeningCancelled
            | GateState::OpeningUnheldLaunched => true,
            GateState::Prepared
            | GateState::Waiting
            | GateState::Released
            | GateState::Cancelled => false,
        }
    }

    /// Whether this gate is in [`GateState::Released`].
    pub(super) fn is_released(&self) -> bool {
        match self.inner.lock().state {
            GateState::Released => true,
            GateState::Prepared
            | GateState::OpeningCancellable
            | GateState::OpeningCancelled
            | GateState::OpeningUnheldLaunched
            | GateState::Waiting
            | GateState::Cancelled => false,
        }
    }

    /// Ticket returned by `State::admitted_ticket` (`Waiting` or `Released`).
    pub(super) fn admitted_ticket(&self) -> Option<StartTicket> {
        match self.inner.lock().state {
            GateState::Waiting | GateState::Released => self.ticket.clone(),
            GateState::Prepared
            | GateState::OpeningCancellable
            | GateState::OpeningCancelled
            | GateState::OpeningUnheldLaunched
            | GateState::Cancelled => None,
        }
    }

    /// Whether `insert_prepared` may replace this gate with a new preparation.
    pub(super) fn can_be_replaced(
        &self,
        incoming_ticketed: bool,
        previous: Option<&StartTicket>,
    ) -> bool {
        let state = self.inner.lock().state;
        match state {
            GateState::OpeningCancellable
            | GateState::OpeningCancelled
            | GateState::OpeningUnheldLaunched => false,
            GateState::Prepared => !incoming_ticketed && self.ticket.is_none(),
            GateState::Waiting | GateState::Released => {
                previous.is_some() && self.ticket.as_ref() == previous
            }
            GateState::Cancelled => true,
        }
    }

    /// Sweeps an expired or cancelled entry in `CrawlRegistry::prepared`.
    /// Returns `true` when the entry must remain in `prepared`, `false` when it
    /// should be removed. Opening states are never swept while the opener owns
    /// the entry.
    pub(super) fn retain_in_prepared(&self, now: tokio::time::Instant) -> bool {
        let mut inner = self.inner.lock();
        match inner.state {
            GateState::OpeningCancellable
            | GateState::OpeningCancelled
            | GateState::OpeningUnheldLaunched => true,
            GateState::Cancelled => false,
            GateState::Prepared | GateState::Waiting | GateState::Released => {
                if inner.deadline > now {
                    return true;
                }
                match transition(inner.state, GateEvent::Expire, self.mode) {
                    Ok((next, effect)) => {
                        inner.state = next;
                        match effect {
                            GateEffect::CancelAndRemove
                            | GateEffect::SignalCancelOpening
                            | GateEffect::RollbackAndRemove
                            | GateEffect::RemoveEnded => {
                                self.signal_decision(GateDecision::Cancelled);
                            }
                            GateEffect::EvictReleasedReceipt
                            | GateEffect::BeginOpening
                            | GateEffect::HoldStart
                            | GateEffect::LaunchUnheld
                            | GateEffect::AwaitRelease
                            | GateEffect::CompleteUnheld
                            | GateEffect::SignalRelease
                            | GateEffect::AlreadyReleased
                            | GateEffect::RemoveUnheld
                            | GateEffect::Late => {}
                        }
                        false
                    }
                    Err(_) => false,
                }
            }
        }
    }

    /// Claims the stored [`PreparedPartition`] via `GateEvent::TakePrepared`.
    pub(super) fn take_prepared(&self) -> Option<PreparedPartition> {
        let mut inner = self.inner.lock();
        match transition(inner.state, GateEvent::TakePrepared, self.mode) {
            Ok((next, GateEffect::BeginOpening)) => {
                inner.state = next;
                inner.prepared.take()
            }
            Ok((
                _,
                GateEffect::HoldStart
                | GateEffect::LaunchUnheld
                | GateEffect::AwaitRelease
                | GateEffect::CompleteUnheld
                | GateEffect::SignalRelease
                | GateEffect::AlreadyReleased
                | GateEffect::SignalCancelOpening
                | GateEffect::CancelAndRemove
                | GateEffect::RollbackAndRemove
                | GateEffect::RemoveEnded
                | GateEffect::EvictReleasedReceipt
                | GateEffect::RemoveUnheld
                | GateEffect::Late,
            ))
            | Err(_) => None,
        }
    }

    /// Attaches the opening forwarder (`ForwarderFor::Start`) via
    /// `GateEvent::AttachForwarder`.
    pub(super) fn attach_forwarder(
        self: &Arc<Self>,
        now: tokio::time::Instant,
    ) -> Option<AttachOutcome> {
        let mut inner = self.inner.lock();
        match transition(inner.state, GateEvent::AttachForwarder, self.mode) {
            Ok((next, GateEffect::HoldStart)) => {
                inner.state = next;
                inner.deadline = now + PREPARED_TTL;
                Some(AttachOutcome::Hold(self.waiter()))
            }
            Ok((next, GateEffect::LaunchUnheld)) => {
                inner.state = next;
                Some(AttachOutcome::LaunchUnheld)
            }
            Ok((
                _,
                GateEffect::BeginOpening
                | GateEffect::AwaitRelease
                | GateEffect::CompleteUnheld
                | GateEffect::SignalRelease
                | GateEffect::AlreadyReleased
                | GateEffect::SignalCancelOpening
                | GateEffect::CancelAndRemove
                | GateEffect::RollbackAndRemove
                | GateEffect::RemoveEnded
                | GateEffect::EvictReleasedReceipt
                | GateEffect::RemoveUnheld
                | GateEffect::Late,
            ))
            | Err(_) => None,
        }
    }

    /// Returns a cloned [`StartWaiter`] for `ForwarderFor::StartResume` when
    /// this gate belongs to `ticket` and is still opening (`OpeningCancellable`
    /// or `OpeningCancelled`). If the deadline already elapsed, expires first
    /// so the resumed driver observes `GateDecision::Cancelled`.
    pub(super) fn waiter_for_start_resume(
        self: &Arc<Self>,
        ticket: &StartTicket,
        now: tokio::time::Instant,
    ) -> Option<StartWaiter> {
        if !self.matches_ticket(Some(ticket)) {
            return None;
        }
        let mut inner = self.inner.lock();
        match inner.state {
            GateState::OpeningCancellable => {
                if now >= inner.deadline {
                    match transition(inner.state, GateEvent::Expire, self.mode) {
                        Ok((next, _)) => {
                            inner.state = next;
                            self.signal_decision(GateDecision::Cancelled);
                        }
                        Err(_) => {}
                    }
                }
                Some(self.waiter())
            }
            GateState::OpeningCancelled => {
                self.signal_decision(GateDecision::Cancelled);
                Some(self.waiter())
            }
            GateState::Prepared
            | GateState::OpeningUnheldLaunched
            | GateState::Waiting
            | GateState::Released
            | GateState::Cancelled => None,
        }
    }

    /// Records the held-domain rollback receipts inserted during opening.
    pub(super) fn record_held_domains(&self, inserted: Vec<(String, u64)>) {
        self.inner.lock().held_domains = inserted;
    }

    /// Takes the held-domain rollback receipts (for explicit failed-start
    /// cleanup before `OpeningGate` drops).
    pub(super) fn take_held_domains(&self) -> Vec<(String, u64)> {
        std::mem::take(&mut self.inner.lock().held_domains)
    }

    /// Transitions opening out via `GateEvent::Admitted`.
    pub(super) fn admitted(&self, now: tokio::time::Instant) -> AdmittedOutcome {
        let mut inner = self.inner.lock();
        match transition(inner.state, GateEvent::Admitted, self.mode) {
            Ok((next, GateEffect::AwaitRelease)) => {
                inner.state = next;
                inner.deadline = now + PREPARED_TTL;
                AdmittedOutcome::KeepWaiting
            }
            Ok((next, GateEffect::CompleteUnheld)) => {
                inner.state = next;
                inner.held_domains.clear();
                AdmittedOutcome::RemoveUnheld
            }
            Ok((next, GateEffect::RollbackAndRemove)) => {
                inner.state = next;
                self.signal_decision(GateDecision::Cancelled);
                let held_domains = std::mem::take(&mut inner.held_domains);
                AdmittedOutcome::Cancelled { held_domains }
            }
            Ok((
                _,
                GateEffect::BeginOpening
                | GateEffect::HoldStart
                | GateEffect::LaunchUnheld
                | GateEffect::SignalRelease
                | GateEffect::AlreadyReleased
                | GateEffect::SignalCancelOpening
                | GateEffect::CancelAndRemove
                | GateEffect::RemoveEnded
                | GateEffect::EvictReleasedReceipt
                | GateEffect::RemoveUnheld
                | GateEffect::Late,
            ))
            | Err(_) => {
                self.signal_decision(GateDecision::Cancelled);
                let held_domains = std::mem::take(&mut inner.held_domains);
                AdmittedOutcome::Cancelled { held_domains }
            }
        }
    }

    /// Transitions opening out via `GateEvent::FinishEnded`.
    pub(super) fn finish_ended(&self) {
        let mut inner = self.inner.lock();
        match transition(inner.state, GateEvent::FinishEnded, self.mode) {
            Ok((next, GateEffect::RemoveEnded)) => {
                inner.state = next;
                inner.held_domains.clear();
                self.signal_decision(GateDecision::Cancelled);
            }
            Ok((
                _,
                GateEffect::BeginOpening
                | GateEffect::HoldStart
                | GateEffect::LaunchUnheld
                | GateEffect::AwaitRelease
                | GateEffect::CompleteUnheld
                | GateEffect::SignalRelease
                | GateEffect::AlreadyReleased
                | GateEffect::SignalCancelOpening
                | GateEffect::CancelAndRemove
                | GateEffect::RollbackAndRemove
                | GateEffect::EvictReleasedReceipt
                | GateEffect::RemoveUnheld
                | GateEffect::Late,
            ))
            | Err(_) => {}
        }
    }

    /// Transitions on `partition.unprepare_member` via `GateEvent::Unprepare`.
    pub(super) fn unprepare(&self) -> UnprepareOutcome {
        let mut inner = self.inner.lock();
        match transition(inner.state, GateEvent::Unprepare, self.mode) {
            Ok((next, GateEffect::CancelAndRemove)) => {
                inner.state = next;
                self.signal_decision(GateDecision::Cancelled);
                UnprepareOutcome::RemoveEntry
            }
            Ok((next, GateEffect::SignalCancelOpening)) => {
                inner.state = next;
                self.signal_decision(GateDecision::Cancelled);
                UnprepareOutcome::KeepOpeningCancelled
            }
            Ok((next, GateEffect::Late)) => {
                inner.state = next;
                let remove_entry = match next {
                    GateState::Cancelled => true,
                    GateState::Prepared
                    | GateState::OpeningCancellable
                    | GateState::OpeningCancelled
                    | GateState::OpeningUnheldLaunched
                    | GateState::Waiting
                    | GateState::Released => false,
                };
                UnprepareOutcome::NotRemoved { remove_entry }
            }
            Ok((
                _,
                GateEffect::BeginOpening
                | GateEffect::HoldStart
                | GateEffect::LaunchUnheld
                | GateEffect::AwaitRelease
                | GateEffect::CompleteUnheld
                | GateEffect::SignalRelease
                | GateEffect::AlreadyReleased
                | GateEffect::RollbackAndRemove
                | GateEffect::RemoveEnded
                | GateEffect::EvictReleasedReceipt
                | GateEffect::RemoveUnheld,
            ))
            | Err(_) => UnprepareOutcome::NotRemoved {
                remove_entry: false,
            },
        }
    }

    /// Transitions on `partition.release_member` via `GateEvent::Release`
    /// (checking deadline expiry first).
    pub(super) fn release(&self, ticket: &StartTicket, now: tokio::time::Instant) -> bool {
        if !self.matches_ticket(Some(ticket)) {
            return false;
        }
        let mut inner = self.inner.lock();
        if now >= inner.deadline {
            match transition(inner.state, GateEvent::Expire, self.mode) {
                Ok((next, effect)) => {
                    inner.state = next;
                    match effect {
                        GateEffect::CancelAndRemove
                        | GateEffect::SignalCancelOpening
                        | GateEffect::RollbackAndRemove
                        | GateEffect::RemoveEnded => {
                            self.signal_decision(GateDecision::Cancelled);
                        }
                        GateEffect::EvictReleasedReceipt
                        | GateEffect::BeginOpening
                        | GateEffect::HoldStart
                        | GateEffect::LaunchUnheld
                        | GateEffect::AwaitRelease
                        | GateEffect::CompleteUnheld
                        | GateEffect::SignalRelease
                        | GateEffect::AlreadyReleased
                        | GateEffect::RemoveUnheld
                        | GateEffect::Late => {}
                    }
                }
                Err(_) => {}
            }
            return false;
        }
        match transition(inner.state, GateEvent::Release, self.mode) {
            Ok((next, GateEffect::SignalRelease)) => {
                inner.state = next;
                inner.deadline = now + PREPARED_TTL;
                self.signal_decision(GateDecision::Released);
                true
            }
            Ok((next, GateEffect::AlreadyReleased)) => {
                inner.state = next;
                true
            }
            Ok((
                _,
                GateEffect::BeginOpening
                | GateEffect::HoldStart
                | GateEffect::LaunchUnheld
                | GateEffect::AwaitRelease
                | GateEffect::CompleteUnheld
                | GateEffect::SignalCancelOpening
                | GateEffect::CancelAndRemove
                | GateEffect::RollbackAndRemove
                | GateEffect::RemoveEnded
                | GateEffect::EvictReleasedReceipt
                | GateEffect::RemoveUnheld
                | GateEffect::Late,
            ))
            | Err(_) => false,
        }
    }

    /// Signals driver stop / forwarder cancellation via
    /// `GateEvent::DriverStopped`.
    pub(super) fn driver_stopped(&self) {
        let mut inner = self.inner.lock();
        match transition(inner.state, GateEvent::DriverStopped, self.mode) {
            Ok((next, GateEffect::CancelAndRemove | GateEffect::SignalCancelOpening)) => {
                inner.state = next;
                self.signal_decision(GateDecision::Cancelled);
            }
            Ok((
                _,
                GateEffect::BeginOpening
                | GateEffect::HoldStart
                | GateEffect::LaunchUnheld
                | GateEffect::AwaitRelease
                | GateEffect::CompleteUnheld
                | GateEffect::SignalRelease
                | GateEffect::AlreadyReleased
                | GateEffect::RollbackAndRemove
                | GateEffect::RemoveEnded
                | GateEffect::EvictReleasedReceipt
                | GateEffect::RemoveUnheld
                | GateEffect::Late,
            ))
            | Err(_) => {}
        }
    }

    /// Applies `GateEvent::Expire` if `now >= inner.deadline`.
    pub(super) fn expire_if_due(&self, now: tokio::time::Instant) {
        let mut inner = self.inner.lock();
        if now < inner.deadline {
            return;
        }
        match transition(inner.state, GateEvent::Expire, self.mode) {
            Ok((next, effect)) => {
                inner.state = next;
                match effect {
                    GateEffect::CancelAndRemove
                    | GateEffect::SignalCancelOpening
                    | GateEffect::RollbackAndRemove
                    | GateEffect::RemoveEnded => {
                        self.signal_decision(GateDecision::Cancelled);
                    }
                    GateEffect::EvictReleasedReceipt
                    | GateEffect::BeginOpening
                    | GateEffect::HoldStart
                    | GateEffect::LaunchUnheld
                    | GateEffect::AwaitRelease
                    | GateEffect::CompleteUnheld
                    | GateEffect::SignalRelease
                    | GateEffect::AlreadyReleased
                    | GateEffect::RemoveUnheld
                    | GateEffect::Late => {}
                }
            }
            Err(_) => {}
        }
    }

    /// Unwind-safe transition on unsettled `OpeningGate::drop` via
    /// `GateEvent::DropOpening` (ADR 0148).
    pub(super) fn drop_opening_on_drop(&self) -> DropOpeningOutcome {
        let mut inner = match self.inner.lock_on_drop() {
            Some(guard) => guard,
            None => return DropOpeningOutcome::Noop,
        };
        match transition(inner.state, GateEvent::DropOpening, self.mode) {
            Ok((next, GateEffect::RollbackAndRemove)) => {
                inner.state = next;
                self.signal_decision(GateDecision::Cancelled);
                let held_domains = std::mem::take(&mut inner.held_domains);
                DropOpeningOutcome::Rollback { held_domains }
            }
            Ok((next, GateEffect::RemoveUnheld)) => {
                inner.state = next;
                DropOpeningOutcome::RemoveUnheld
            }
            Ok((
                _,
                GateEffect::BeginOpening
                | GateEffect::HoldStart
                | GateEffect::LaunchUnheld
                | GateEffect::AwaitRelease
                | GateEffect::CompleteUnheld
                | GateEffect::SignalRelease
                | GateEffect::AlreadyReleased
                | GateEffect::SignalCancelOpening
                | GateEffect::CancelAndRemove
                | GateEffect::RemoveEnded
                | GateEffect::EvictReleasedReceipt
                | GateEffect::Late,
            ))
            | Err(_) => DropOpeningOutcome::Noop,
        }
    }

    /// Whether a previous forwarder attached to this gate blocks a new
    /// `ForwarderFor::Start` carrying `incoming_ticket` at `now`.
    pub(super) fn blocks_start(
        &self,
        incoming_ticket: Option<&StartTicket>,
        now: tokio::time::Instant,
    ) -> bool {
        if self.ticket.is_some() && self.ticket.as_ref() == incoming_ticket {
            return true;
        }
        let mut inner = self.inner.lock();
        if now >= inner.deadline {
            match transition(inner.state, GateEvent::Expire, self.mode) {
                Ok((next, effect)) => {
                    inner.state = next;
                    match effect {
                        GateEffect::CancelAndRemove
                        | GateEffect::SignalCancelOpening
                        | GateEffect::RollbackAndRemove
                        | GateEffect::RemoveEnded => {
                            self.signal_decision(GateDecision::Cancelled);
                        }
                        GateEffect::EvictReleasedReceipt
                        | GateEffect::BeginOpening
                        | GateEffect::HoldStart
                        | GateEffect::LaunchUnheld
                        | GateEffect::AwaitRelease
                        | GateEffect::CompleteUnheld
                        | GateEffect::SignalRelease
                        | GateEffect::AlreadyReleased
                        | GateEffect::RemoveUnheld
                        | GateEffect::Late => {}
                    }
                }
                Err(_) => {}
            }
            return false;
        }
        match *self.decision.borrow() {
            GateDecision::Waiting => match inner.state {
                GateState::Prepared | GateState::OpeningCancellable | GateState::Waiting => true,
                GateState::OpeningCancelled
                | GateState::OpeningUnheldLaunched
                | GateState::Released
                | GateState::Cancelled => false,
            },
            GateDecision::Released | GateDecision::Cancelled => false,
        }
    }

    /// Whether this entry in `CrawlRegistry::prepared` blocks failed-start
    /// removal for `failed_token` at `now`.
    pub(super) fn blocks_failed_start_in_prepared(
        &self,
        failed_token: Option<&str>,
        now: tokio::time::Instant,
    ) -> bool {
        let inner = self.inner.lock();
        match inner.state {
            GateState::OpeningCancellable
            | GateState::OpeningCancelled
            | GateState::OpeningUnheldLaunched => true,
            GateState::Released => inner.deadline > now,
            GateState::Prepared | GateState::Waiting => {
                inner.deadline > now && self.token() != failed_token
            }
            GateState::Cancelled => false,
        }
    }

    /// Whether a live running forwarder associated with this gate blocks
    /// failed-start removal for `failed_token` at `now`.
    pub(super) fn blocks_failed_start_as_forwarder(
        &self,
        failed_token: Option<&str>,
        now: tokio::time::Instant,
    ) -> bool {
        let inner = self.inner.lock();
        match inner.state {
            GateState::Released | GateState::OpeningUnheldLaunched => true,
            GateState::Cancelled | GateState::OpeningCancelled => false,
            GateState::Prepared | GateState::OpeningCancellable | GateState::Waiting => {
                inner.deadline > now && self.token() != failed_token
            }
        }
    }
}

#[cfg(test)]
mod tests;
