//! Unified Partition start-admission state machine and synchronization owner
//! (ADRs 0054, 0055, 0126, 0128, and 0148; #5199, #5205).
//!
//! Replaces the mirrored `StartPhase`/`OpeningState` (in `CrawlRegistry`) and
//! `StartAdmission`/`AdmissionDecision` (in `ForwarderHandle`) state machines
//! with one ADR 0128 transition table ([`table`]) and one synchronization owner
//! ([`PartitionStartGate`]) that owns:
//!
//! - the 7-state start-admission lifecycle ([`GateState`]),
//! - the single decision watch channel ([`GateDecision`]),
//! - the monotonic deadline, and
//! - the held-domain rollback receipts (`(domain_key, map_epoch)`).
//!
//! `CrawlRegistry` holds `Arc<PartitionStartGate>` entries, `OpeningPartition`
//! holds an opening lease on the same gate, and `ForwarderHandle` holds only a
//! narrow [`StartWaiter`] handle (which `StartResume` clones cleanly onto the
//! resumed forwarder without any `inherit_opening_start` lock dance).

mod table;

use std::sync::Arc;

use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::connection::StoppedBy;
use goodfetch_protocol::run::{RunId, StopReason};
use tokio::sync::watch;

pub(super) use self::table::{GateEffect, GateEvent, GateState, TicketMode, transition};
use super::{PREPARED_TTL, PreparedPartition, StartTicket};
use crate::sync::Mutex;

/// Single watch-channel decision observed by a ticketed Partition driver in
/// `PartitionRouter::wait_for_start`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum GateDecision {
    Waiting,
    Released,
    Cancelled,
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

    /// Applies one transition through the ADR 0128 table, logging any
    /// `Refusal::Internal` at `tracing::error!` via [`InvalidTransition::logged`]
    /// while leaving expected `Refusal::Program` (`run_busy`) quiet.
    fn step(&self, inner: &mut GateInner, event: GateEvent) -> Option<GateEffect> {
        match transition(inner.state, event, self.mode) {
            Ok((next, effect)) => {
                inner.state = next;
                Some(effect)
            }
            Err(invalid) => {
                let _ = invalid.logged();
                None
            }
        }
    }

    /// Applies `GateEvent::Expire` under the held gate lock, signalling
    /// `GateDecision::Cancelled` when expiry cancels the start while keeping
    /// `GateDecision::Released` intact for evicted release receipts.
    fn apply_expire_locked(&self, inner: &mut GateInner) {
        if let Some(
            GateEffect::CancelAndRemove
            | GateEffect::SignalCancelOpening
            | GateEffect::RollbackAndRemove
            | GateEffect::RemoveEnded,
        ) = self.step(inner, GateEvent::Expire)
        {
            self.signal_decision(GateDecision::Cancelled);
        }
    }

    /// Whether this gate is in any opening state (`OpeningCancellable`,
    /// `OpeningCancelled`, or `OpeningUnheldLaunched`).
    pub(super) fn is_opening(&self) -> bool {
        matches!(
            self.inner.lock().state,
            GateState::OpeningCancellable
                | GateState::OpeningCancelled
                | GateState::OpeningUnheldLaunched
        )
    }

    /// Whether this gate is in [`GateState::Released`].
    pub(super) fn is_released(&self) -> bool {
        self.inner.lock().state == GateState::Released
    }

    /// Ticket returned by `State::admitted_ticket` (`Waiting` or `Released`).
    pub(super) fn admitted_ticket(&self) -> Option<StartTicket> {
        match self.inner.lock().state {
            GateState::Waiting | GateState::Released => self.ticket.clone(),
            _ => None,
        }
    }

    /// Whether `insert_prepared` may replace this gate with a new preparation.
    pub(super) fn can_be_replaced(
        &self,
        incoming_ticketed: bool,
        previous: Option<&StartTicket>,
    ) -> bool {
        match self.inner.lock().state {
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
                self.apply_expire_locked(&mut inner);
                false
            }
        }
    }

    /// Claims the stored [`PreparedPartition`] via `GateEvent::TakePrepared`.
    pub(super) fn take_prepared(&self) -> Option<PreparedPartition> {
        let mut inner = self.inner.lock();
        match self.step(&mut inner, GateEvent::TakePrepared) {
            Some(GateEffect::BeginOpening) => inner.prepared.take(),
            _ => None,
        }
    }

    /// Attaches the opening forwarder (`ForwarderFor::Start`) via
    /// `GateEvent::AttachForwarder`.
    pub(super) fn attach_forwarder(
        self: &Arc<Self>,
        now: tokio::time::Instant,
    ) -> Option<AttachOutcome> {
        let mut inner = self.inner.lock();
        match self.step(&mut inner, GateEvent::AttachForwarder) {
            Some(GateEffect::HoldStart) => {
                inner.deadline = now + PREPARED_TTL;
                Some(AttachOutcome::Hold(self.waiter()))
            }
            Some(GateEffect::LaunchUnheld) => Some(AttachOutcome::LaunchUnheld),
            _ => None,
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
                    self.apply_expire_locked(&mut inner);
                }
                Some(self.waiter())
            }
            GateState::OpeningCancelled => {
                self.signal_decision(GateDecision::Cancelled);
                Some(self.waiter())
            }
            _ => None,
        }
    }

    /// Records the held-domain rollback receipts inserted during opening.
    pub(super) fn record_held_domains(&self, inserted: Vec<(String, u64)>) {
        self.inner.lock().held_domains = inserted;
    }

    /// Takes the held-domain rollback receipts (for explicit failed-start
    /// cleanup before `OpeningPartition` drops).
    pub(super) fn take_held_domains(&self) -> Vec<(String, u64)> {
        std::mem::take(&mut self.inner.lock().held_domains)
    }

    /// Transitions opening out via `GateEvent::Admitted`.
    pub(super) fn admitted(&self, now: tokio::time::Instant) -> AdmittedOutcome {
        let mut inner = self.inner.lock();
        match self.step(&mut inner, GateEvent::Admitted) {
            Some(GateEffect::AwaitRelease) => {
                inner.deadline = now + PREPARED_TTL;
                AdmittedOutcome::KeepWaiting
            }
            Some(GateEffect::CompleteUnheld) => {
                inner.held_domains.clear();
                AdmittedOutcome::RemoveUnheld
            }
            _ => {
                self.signal_decision(GateDecision::Cancelled);
                let held_domains = std::mem::take(&mut inner.held_domains);
                AdmittedOutcome::Cancelled { held_domains }
            }
        }
    }

    /// Transitions opening out via `GateEvent::FinishEnded`.
    pub(super) fn finish_ended(&self) {
        let mut inner = self.inner.lock();
        if let Some(GateEffect::RemoveEnded) = self.step(&mut inner, GateEvent::FinishEnded) {
            inner.held_domains.clear();
            self.signal_decision(GateDecision::Cancelled);
        }
    }

    /// Transitions on `partition.unprepare_member` via `GateEvent::Unprepare`.
    pub(super) fn unprepare(&self) -> UnprepareOutcome {
        let mut inner = self.inner.lock();
        match self.step(&mut inner, GateEvent::Unprepare) {
            Some(GateEffect::CancelAndRemove) => {
                self.signal_decision(GateDecision::Cancelled);
                UnprepareOutcome::RemoveEntry
            }
            Some(GateEffect::SignalCancelOpening) => {
                self.signal_decision(GateDecision::Cancelled);
                UnprepareOutcome::KeepOpeningCancelled
            }
            Some(GateEffect::Late) => UnprepareOutcome::NotRemoved {
                remove_entry: inner.state == GateState::Cancelled,
            },
            _ => UnprepareOutcome::NotRemoved {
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
            self.apply_expire_locked(&mut inner);
            return false;
        }
        match self.step(&mut inner, GateEvent::Release) {
            Some(GateEffect::SignalRelease) => {
                inner.deadline = now + PREPARED_TTL;
                self.signal_decision(GateDecision::Released);
                true
            }
            Some(GateEffect::AlreadyReleased) => true,
            _ => false,
        }
    }

    /// Signals driver stop / forwarder cancellation via
    /// `GateEvent::DriverStopped`.
    pub(super) fn driver_stopped(&self) {
        let mut inner = self.inner.lock();
        if let Some(GateEffect::CancelAndRemove | GateEffect::SignalCancelOpening) =
            self.step(&mut inner, GateEvent::DriverStopped)
        {
            self.signal_decision(GateDecision::Cancelled);
        }
    }

    /// Applies `GateEvent::Expire` if `now >= inner.deadline`.
    pub(super) fn expire_if_due(&self, now: tokio::time::Instant) {
        let mut inner = self.inner.lock();
        if now < inner.deadline {
            return;
        }
        self.apply_expire_locked(&mut inner);
    }

    /// Unwind-safe transition on unsettled `OpeningPartition::drop` via
    /// `GateEvent::DropOpening` (ADR 0148).
    pub(super) fn drop_opening_on_drop(&self) -> DropOpeningOutcome {
        let Some(mut inner) = self.inner.lock_on_drop() else {
            return DropOpeningOutcome::Noop;
        };
        match self.step(&mut inner, GateEvent::DropOpening) {
            Some(GateEffect::RollbackAndRemove) => {
                self.signal_decision(GateDecision::Cancelled);
                let held_domains = std::mem::take(&mut inner.held_domains);
                DropOpeningOutcome::Rollback { held_domains }
            }
            Some(GateEffect::RemoveUnheld) => DropOpeningOutcome::RemoveUnheld,
            _ => DropOpeningOutcome::Noop,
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
            self.apply_expire_locked(&mut inner);
            return false;
        }
        match *self.decision.borrow() {
            GateDecision::Waiting => matches!(
                inner.state,
                GateState::Prepared | GateState::OpeningCancellable | GateState::Waiting
            ),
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
