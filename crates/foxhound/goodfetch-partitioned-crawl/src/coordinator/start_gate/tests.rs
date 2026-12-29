//! Exhaustive ADR 0128 transition-table tests and `refused_matches` check for
//! `coordinator::start_gate` (#5199, #5205).

use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::transition::Refusal;
use goodfetch_protocol::group::LeadEpoch;
use goodfetch_protocol::run::{RUN_BUSY, RunId};
use rstest::rstest;

use super::{
    AdmittedOutcome, AttachOutcome, DropOpeningOutcome, GateDecision, GateEffect, GateEvent,
    GateState, PartitionStartGate, StartWaiter, TicketMode, UnprepareOutcome, transition,
};
use crate::coordinator::{PREPARED_TTL, PreparedPartition, StartTicket};
use crate::rendezvous::{PartitionMap, PartitionSlot};

impl PartitionStartGate {
    fn state(&self) -> GateState {
        self.inner.lock().state
    }
}

impl StartWaiter {
    pub(crate) fn has_ticket(&self, ticket: &StartTicket) -> bool {
        self.gate.matches_ticket(Some(ticket))
    }

    pub(crate) fn subscribe_decision(&self) -> tokio::sync::watch::Receiver<GateDecision> {
        self.gate.subscribe_decision()
    }
}

#[test]
fn start_gate_matches_state_then_event_with_no_wildcard() {
    assert_eq!(
        goodfetch_test_support::refused_matches(include_str!("table.rs")),
        Vec::<&str>::new()
    );
}

mod table {
    use super::*;

    type Outcome = Result<(GateState, GateEffect), Refusal>;

    const BUSY: Outcome = Err(Refusal::Program(RUN_BUSY.name));
    const INTERNAL: Outcome = Err(Refusal::Internal);
    const TICKETED: TicketMode = TicketMode::Ticketed;
    const UNTICKETED: TicketMode = TicketMode::Unticketed;

    fn outcome(state: GateState, event: GateEvent, mode: TicketMode) -> Outcome {
        transition(state, event, mode).map_err(|invalid| invalid.refusal)
    }

    #[rstest]
    #[case::take_prepared(GateEvent::TakePrepared, TICKETED, Ok((GateState::OpeningCancellable, GateEffect::BeginOpening)))]
    #[case::attach_forwarder(GateEvent::AttachForwarder, TICKETED, INTERNAL)]
    #[case::admitted(GateEvent::Admitted, TICKETED, INTERNAL)]
    #[case::finish_ended(GateEvent::FinishEnded, TICKETED, INTERNAL)]
    #[case::unprepare(GateEvent::Unprepare, TICKETED, Ok((GateState::Cancelled, GateEffect::CancelAndRemove)))]
    #[case::release(GateEvent::Release, TICKETED, BUSY)]
    #[case::driver_stopped(GateEvent::DriverStopped, TICKETED, INTERNAL)]
    #[case::expire(GateEvent::Expire, TICKETED, Ok((GateState::Cancelled, GateEffect::CancelAndRemove)))]
    #[case::drop_opening(GateEvent::DropOpening, TICKETED, INTERNAL)]
    fn prepared(#[case] event: GateEvent, #[case] mode: TicketMode, #[case] expected: Outcome) {
        assert_eq!(outcome(GateState::Prepared, event, mode), expected);
    }

    #[rstest]
    #[case::take_prepared(GateEvent::TakePrepared, TICKETED, BUSY)]
    #[case::attach_forwarder_ticketed(GateEvent::AttachForwarder, TICKETED, Ok((GateState::OpeningCancellable, GateEffect::HoldStart)))]
    #[case::attach_forwarder_unticketed(GateEvent::AttachForwarder, UNTICKETED, Ok((GateState::OpeningUnheldLaunched, GateEffect::LaunchUnheld)))]
    #[case::admitted_ticketed(GateEvent::Admitted, TICKETED, Ok((GateState::Waiting, GateEffect::AwaitRelease)))]
    #[case::admitted_unticketed(GateEvent::Admitted, UNTICKETED, Ok((GateState::Released, GateEffect::CompleteUnheld)))]
    #[case::finish_ended(GateEvent::FinishEnded, TICKETED, Ok((GateState::Cancelled, GateEffect::RemoveEnded)))]
    #[case::unprepare(GateEvent::Unprepare, TICKETED, Ok((GateState::OpeningCancelled, GateEffect::SignalCancelOpening)))]
    #[case::release(GateEvent::Release, TICKETED, BUSY)]
    #[case::driver_stopped(GateEvent::DriverStopped, TICKETED, Ok((GateState::OpeningCancelled, GateEffect::SignalCancelOpening)))]
    #[case::expire_ticketed(GateEvent::Expire, TICKETED, Ok((GateState::OpeningCancelled, GateEffect::SignalCancelOpening)))]
    #[case::expire_unticketed(GateEvent::Expire, UNTICKETED, Ok((GateState::OpeningCancellable, GateEffect::Late)))]
    #[case::drop_opening(GateEvent::DropOpening, TICKETED, Ok((GateState::Cancelled, GateEffect::RollbackAndRemove)))]
    fn opening_cancellable(
        #[case] event: GateEvent,
        #[case] mode: TicketMode,
        #[case] expected: Outcome,
    ) {
        assert_eq!(
            outcome(GateState::OpeningCancellable, event, mode),
            expected
        );
    }

    #[rstest]
    #[case::take_prepared(GateEvent::TakePrepared, TICKETED, BUSY)]
    #[case::attach_forwarder(GateEvent::AttachForwarder, TICKETED, BUSY)]
    #[case::admitted(GateEvent::Admitted, TICKETED, Ok((GateState::Cancelled, GateEffect::RollbackAndRemove)))]
    #[case::finish_ended(GateEvent::FinishEnded, TICKETED, Ok((GateState::Cancelled, GateEffect::RemoveEnded)))]
    #[case::unprepare(GateEvent::Unprepare, TICKETED, Ok((GateState::OpeningCancelled, GateEffect::Late)))]
    #[case::release(GateEvent::Release, TICKETED, BUSY)]
    #[case::driver_stopped(GateEvent::DriverStopped, TICKETED, Ok((GateState::OpeningCancelled, GateEffect::Late)))]
    #[case::expire(GateEvent::Expire, TICKETED, Ok((GateState::OpeningCancelled, GateEffect::Late)))]
    #[case::drop_opening(GateEvent::DropOpening, TICKETED, Ok((GateState::Cancelled, GateEffect::RollbackAndRemove)))]
    fn opening_cancelled(
        #[case] event: GateEvent,
        #[case] mode: TicketMode,
        #[case] expected: Outcome,
    ) {
        assert_eq!(outcome(GateState::OpeningCancelled, event, mode), expected);
    }

    #[rstest]
    #[case::take_prepared(GateEvent::TakePrepared, UNTICKETED, BUSY)]
    #[case::attach_forwarder(GateEvent::AttachForwarder, UNTICKETED, BUSY)]
    #[case::admitted_unticketed(GateEvent::Admitted, UNTICKETED, Ok((GateState::Released, GateEffect::CompleteUnheld)))]
    #[case::admitted_ticketed(GateEvent::Admitted, TICKETED, INTERNAL)]
    #[case::finish_ended(GateEvent::FinishEnded, UNTICKETED, Ok((GateState::Cancelled, GateEffect::RemoveEnded)))]
    #[case::unprepare(GateEvent::Unprepare, UNTICKETED, Ok((GateState::OpeningUnheldLaunched, GateEffect::Late)))]
    #[case::release(GateEvent::Release, UNTICKETED, BUSY)]
    #[case::driver_stopped(GateEvent::DriverStopped, UNTICKETED, INTERNAL)]
    #[case::expire(GateEvent::Expire, UNTICKETED, Ok((GateState::OpeningUnheldLaunched, GateEffect::Late)))]
    #[case::drop_opening(GateEvent::DropOpening, UNTICKETED, Ok((GateState::Released, GateEffect::RemoveUnheld)))]
    fn opening_unheld_launched(
        #[case] event: GateEvent,
        #[case] mode: TicketMode,
        #[case] expected: Outcome,
    ) {
        assert_eq!(
            outcome(GateState::OpeningUnheldLaunched, event, mode),
            expected
        );
    }

    #[rstest]
    #[case::take_prepared(GateEvent::TakePrepared, TICKETED, BUSY)]
    #[case::attach_forwarder(GateEvent::AttachForwarder, TICKETED, BUSY)]
    #[case::admitted(GateEvent::Admitted, TICKETED, INTERNAL)]
    #[case::finish_ended(GateEvent::FinishEnded, TICKETED, INTERNAL)]
    #[case::unprepare_ticketed(GateEvent::Unprepare, TICKETED, Ok((GateState::Cancelled, GateEffect::CancelAndRemove)))]
    #[case::unprepare_unticketed(GateEvent::Unprepare, UNTICKETED, INTERNAL)]
    #[case::release_ticketed(GateEvent::Release, TICKETED, Ok((GateState::Released, GateEffect::SignalRelease)))]
    #[case::release_unticketed(GateEvent::Release, UNTICKETED, INTERNAL)]
    #[case::driver_stopped_ticketed(GateEvent::DriverStopped, TICKETED, Ok((GateState::Cancelled, GateEffect::CancelAndRemove)))]
    #[case::driver_stopped_unticketed(GateEvent::DriverStopped, UNTICKETED, INTERNAL)]
    #[case::expire_ticketed(GateEvent::Expire, TICKETED, Ok((GateState::Cancelled, GateEffect::CancelAndRemove)))]
    #[case::expire_unticketed(GateEvent::Expire, UNTICKETED, INTERNAL)]
    #[case::drop_opening(GateEvent::DropOpening, TICKETED, INTERNAL)]
    fn waiting(#[case] event: GateEvent, #[case] mode: TicketMode, #[case] expected: Outcome) {
        assert_eq!(outcome(GateState::Waiting, event, mode), expected);
    }

    #[rstest]
    #[case::take_prepared(GateEvent::TakePrepared, TICKETED, BUSY)]
    #[case::attach_forwarder(GateEvent::AttachForwarder, TICKETED, BUSY)]
    #[case::admitted(GateEvent::Admitted, TICKETED, INTERNAL)]
    #[case::finish_ended(GateEvent::FinishEnded, TICKETED, INTERNAL)]
    #[case::unprepare(GateEvent::Unprepare, TICKETED, Ok((GateState::Released, GateEffect::Late)))]
    #[case::release_ticketed(GateEvent::Release, TICKETED, Ok((GateState::Released, GateEffect::AlreadyReleased)))]
    #[case::release_unticketed(GateEvent::Release, UNTICKETED, INTERNAL)]
    #[case::driver_stopped(GateEvent::DriverStopped, TICKETED, Ok((GateState::Released, GateEffect::Late)))]
    #[case::expire(GateEvent::Expire, TICKETED, Ok((GateState::Released, GateEffect::EvictReleasedReceipt)))]
    #[case::drop_opening(GateEvent::DropOpening, TICKETED, INTERNAL)]
    fn released(#[case] event: GateEvent, #[case] mode: TicketMode, #[case] expected: Outcome) {
        assert_eq!(outcome(GateState::Released, event, mode), expected);
    }

    #[rstest]
    #[case::take_prepared(GateEvent::TakePrepared, TICKETED, BUSY)]
    #[case::attach_forwarder(GateEvent::AttachForwarder, TICKETED, BUSY)]
    #[case::admitted(GateEvent::Admitted, TICKETED, INTERNAL)]
    #[case::finish_ended(GateEvent::FinishEnded, TICKETED, INTERNAL)]
    #[case::unprepare(GateEvent::Unprepare, TICKETED, Ok((GateState::Cancelled, GateEffect::Late)))]
    #[case::release(GateEvent::Release, TICKETED, BUSY)]
    #[case::driver_stopped(GateEvent::DriverStopped, TICKETED, Ok((GateState::Cancelled, GateEffect::Late)))]
    #[case::expire(GateEvent::Expire, TICKETED, Ok((GateState::Cancelled, GateEffect::CancelAndRemove)))]
    #[case::drop_opening(GateEvent::DropOpening, TICKETED, Ok((GateState::Cancelled, GateEffect::Late)))]
    fn cancelled(#[case] event: GateEvent, #[case] mode: TicketMode, #[case] expected: Outcome) {
        assert_eq!(outcome(GateState::Cancelled, event, mode), expected);
    }
}

fn sample_prepared() -> PreparedPartition {
    let crawl_id = RunId::parse("gate-crawl").unwrap();
    let run_id = RunId::parse("gate-crawl-p0").unwrap();
    let map = PartitionMap::new(
        1,
        vec![PartitionSlot {
            partition: 0,
            member: "worker-a".to_owned(),
            peer_address: "worker-a:9671".to_owned(),
            run_id: run_id.clone(),
        }],
    );
    PreparedPartition {
        crawl_id,
        partition: 0,
        run_id,
        map,
        initial_seeds: Vec::new(),
        initial_held_domains: Vec::new(),
    }
}

fn sample_ticket(token: &str) -> StartTicket {
    StartTicket {
        sender: "lead".to_owned(),
        epoch: LeadEpoch::new(1),
        token: token.to_owned(),
    }
}

#[tokio::test(start_paused = true)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test runs PartitionStartGate on a paused Tokio runtime with Clock::paused (ADR 0059)"
)]
async fn ticketed_gate_shares_decision_watch_and_rolls_back_held_domains() {
    let clock = Clock::paused(std::time::UNIX_EPOCH);
    let ticket = sample_ticket("t1");
    let gate = PartitionStartGate::new(
        sample_prepared(),
        Some(ticket.clone()),
        clock.now() + PREPARED_TTL,
    );
    assert!(gate.take_prepared().is_some());
    let AttachOutcome::Hold(waiter) = gate.attach_forwarder(clock.now()).unwrap() else {
        panic!("ticketed attach must yield a StartWaiter");
    };
    gate.record_held_domains(vec![("example.test".to_owned(), 2)]);
    let decision_rx = waiter.subscribe_decision();
    assert_eq!(*decision_rx.borrow(), GateDecision::Waiting);

    // Unprepare during opening cancels the single decision watch immediately.
    assert!(matches!(
        gate.unprepare(),
        UnprepareOutcome::KeepOpeningCancelled
    ));
    assert_eq!(*decision_rx.borrow(), GateDecision::Cancelled);
    assert!(matches!(
        gate.unprepare(),
        UnprepareOutcome::NotRemoved {
            remove_entry: false
        }
    ));

    // A StartResume waiter cloned from the same gate observes Cancelled immediately.
    let resumed_waiter = gate
        .waiter_for_start_resume(&ticket, clock.now())
        .expect("opening cancelled gate still provides cancelled waiter for StartResume");
    assert_eq!(
        *resumed_waiter.subscribe_decision().borrow(),
        GateDecision::Cancelled
    );

    // Admitted after cancel transitions to Cancelled and yields rollback receipts.
    match gate.admitted(clock.now()) {
        AdmittedOutcome::Cancelled { held_domains } => {
            assert_eq!(held_domains, vec![("example.test".to_owned(), 2)]);
        }
        AdmittedOutcome::KeepWaiting | AdmittedOutcome::RemoveUnheld => {
            panic!("cancelled opening must roll back held domains");
        }
    }
    assert_eq!(gate.state(), GateState::Cancelled);
}

#[tokio::test(start_paused = true)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test runs PartitionStartGate on a paused Tokio runtime with Clock::paused (ADR 0059)"
)]
async fn expired_released_receipt_never_flips_decision_to_cancelled() {
    let clock = Clock::paused(std::time::UNIX_EPOCH);
    let ticket = sample_ticket("t-release");
    let gate = PartitionStartGate::new(
        sample_prepared(),
        Some(ticket.clone()),
        clock.now() + PREPARED_TTL,
    );
    assert!(gate.take_prepared().is_some());
    let _ = gate.attach_forwarder(clock.now()).unwrap();
    assert!(matches!(
        gate.admitted(clock.now()),
        AdmittedOutcome::KeepWaiting
    ));
    let decision_rx = gate.subscribe_decision();
    assert!(gate.release(&ticket, clock.now()));
    assert_eq!(*decision_rx.borrow(), GateDecision::Released);
    // Idempotent replay before expiry succeeds.
    assert!(gate.release(&ticket, clock.now() + Duration::from_secs(1)));

    // After PREPARED_TTL, retain_in_prepared evicts the receipt while keeping
    // GateDecision::Released intact and release() refuses the expired receipt.
    tokio::time::advance(PREPARED_TTL).await;
    assert!(!gate.retain_in_prepared(clock.now()));
    assert_eq!(*decision_rx.borrow(), GateDecision::Released);
    assert!(!gate.release(&ticket, clock.now()));
    assert!(gate.blocks_failed_start_as_forwarder(Some("t-release"), clock.now()));
}

#[tokio::test(start_paused = true)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test runs PartitionStartGate on a paused Tokio runtime with Clock::paused (ADR 0059)"
)]
async fn unticketed_unheld_launched_drop_keeps_forwarder_and_held_domains() {
    let clock = Clock::paused(std::time::UNIX_EPOCH);
    let gate = PartitionStartGate::new(sample_prepared(), None, clock.now() + PREPARED_TTL);
    assert!(gate.take_prepared().is_some());
    gate.record_held_domains(vec![("keep.test".to_owned(), 3)]);
    assert!(matches!(
        gate.attach_forwarder(clock.now()).unwrap(),
        AttachOutcome::LaunchUnheld
    ));
    assert!(matches!(
        gate.unprepare(),
        UnprepareOutcome::NotRemoved {
            remove_entry: false
        }
    ));
    assert!(matches!(
        gate.drop_opening_on_drop(),
        DropOpeningOutcome::RemoveUnheld
    ));
}
