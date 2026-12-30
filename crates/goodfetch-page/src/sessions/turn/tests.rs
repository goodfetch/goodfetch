//! Exhaustive ADR 0128 tests for the Attended Session turn table and runtime
//! coordinator (`sessions::turn`).

use std::num::NonZeroU64;
use std::time::{Duration, UNIX_EPOCH};

use futures_util::FutureExt as _;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::transition::Refusal;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::attended::{ControlReleasedReason, SessionActing};
use goodfetch_test_support::runtime;
use rstest::rstest;

use super::{
    ControlLockSnapshot, SessionTurn, TurnEffect, TurnEvent, TurnRelease, TurnState, TurnWhenHeld,
    transition,
};

/// Covers: story:12-60
#[test]
fn the_turn_table_matches_its_state_and_event_with_no_wildcard() {
    assert_eq!(
        goodfetch_test_support::refused_matches(include_str!("table.rs")),
        Vec::<&str>::new()
    );
}

type Outcome = Result<(TurnState, TurnEffect), Refusal>;

const INTERNAL: Outcome = Err(Refusal::Internal);
const HELD: Outcome = Err(Refusal::Program("session_control_held"));
const CLOSED: Outcome = Err(Refusal::Program("closed"));

fn nz(n: u64) -> NonZeroU64 {
    NonZeroU64::new(n).expect("test count must be non-zero")
}

fn outcome(state: TurnState, event: TurnEvent) -> Outcome {
    transition(state, event).map_err(|invalid| invalid.refusal)
}

#[rstest]
#[case::automation_call_fail(
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Fail },
    Ok((TurnState::Automation(nz(1)), TurnEffect::Serve))
)]
#[case::automation_call_wait(
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Wait },
    Ok((TurnState::Automation(nz(1)), TurnEffect::Serve))
)]
#[case::call_ended(TurnEvent::CallEnded, INTERNAL)]
#[case::pause_ended(TurnEvent::PauseEnded, Ok((TurnState::Automation(nz(1)), TurnEffect::Serve)))]
#[case::lock_taken(TurnEvent::LockTaken, Ok((TurnState::Held(0), TurnEffect::Nothing)))]
#[case::lock_holder_changed(TurnEvent::LockHolderChanged, Ok((TurnState::Waiting, TurnEffect::Nothing)))]
#[case::lock_released_explicit(
    TurnEvent::LockReleased(TurnRelease::Explicit),
    Ok((TurnState::Waiting, TurnEffect::Nothing))
)]
#[case::lock_released_idle(
    TurnEvent::LockReleased(TurnRelease::Idle),
    Ok((TurnState::Waiting, TurnEffect::Nothing))
)]
#[case::lock_released_lost(
    TurnEvent::LockReleased(TurnRelease::Lost),
    Ok((TurnState::Waiting, TurnEffect::Nothing))
)]
#[case::session_ended(TurnEvent::SessionEnded, Ok((TurnState::Ended, TurnEffect::EndSession)))]
fn waiting(#[case] event: TurnEvent, #[case] expected: Outcome) {
    assert_eq!(outcome(TurnState::Waiting, event), expected);
}

#[rstest]
#[case::automation_call_fail(
    1,
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Fail },
    Ok((TurnState::Automation(nz(2)), TurnEffect::Serve))
)]
#[case::automation_call_wait(
    2,
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Wait },
    Ok((TurnState::Automation(nz(3)), TurnEffect::Serve))
)]
#[case::call_ended_to_waiting(1, TurnEvent::CallEnded, Ok((TurnState::Waiting, TurnEffect::Nothing)))]
#[case::call_ended_stays_automation(
    2,
    TurnEvent::CallEnded,
    Ok((TurnState::Automation(nz(1)), TurnEffect::Nothing))
)]
#[case::pause_ended(
    1,
    TurnEvent::PauseEnded,
    Ok((TurnState::Automation(nz(2)), TurnEffect::Serve))
)]
#[case::lock_taken(
    2,
    TurnEvent::LockTaken,
    Ok((TurnState::Held(2), TurnEffect::StopAutomation))
)]
#[case::lock_holder_changed(
    1,
    TurnEvent::LockHolderChanged,
    Ok((TurnState::Automation(nz(1)), TurnEffect::Nothing))
)]
#[case::lock_released_explicit(
    1,
    TurnEvent::LockReleased(TurnRelease::Explicit),
    Ok((TurnState::Automation(nz(1)), TurnEffect::Nothing))
)]
#[case::lock_released_idle(
    1,
    TurnEvent::LockReleased(TurnRelease::Idle),
    Ok((TurnState::Automation(nz(1)), TurnEffect::Nothing))
)]
#[case::lock_released_lost(
    1,
    TurnEvent::LockReleased(TurnRelease::Lost),
    Ok((TurnState::Automation(nz(1)), TurnEffect::Nothing))
)]
#[case::session_ended(
    2,
    TurnEvent::SessionEnded,
    Ok((TurnState::Ended, TurnEffect::EndSession))
)]
fn automation(#[case] count: u64, #[case] event: TurnEvent, #[case] expected: Outcome) {
    assert_eq!(outcome(TurnState::Automation(nz(count)), event), expected);
}

#[rstest]
#[case::automation_call_fail(
    0,
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Fail },
    HELD
)]
#[case::automation_call_fail_while_draining(
    2,
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Fail },
    HELD
)]
#[case::automation_call_wait(
    0,
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Wait },
    Ok((TurnState::Held(0), TurnEffect::Queue))
)]
#[case::call_ended_at_zero_is_bug(0, TurnEvent::CallEnded, INTERNAL)]
#[case::call_ended_drains_last(
    1,
    TurnEvent::CallEnded,
    Ok((TurnState::Held(0), TurnEffect::HolderInputFlows))
)]
#[case::call_ended_decrements_stopping(
    2,
    TurnEvent::CallEnded,
    Ok((TurnState::Held(1), TurnEffect::Nothing))
)]
#[case::pause_ended(0, TurnEvent::PauseEnded, Ok((TurnState::Held(0), TurnEffect::Nothing)))]
#[case::lock_taken_late(1, TurnEvent::LockTaken, Ok((TurnState::Held(1), TurnEffect::Nothing)))]
#[case::lock_holder_changed(
    0,
    TurnEvent::LockHolderChanged,
    Ok((TurnState::Held(0), TurnEffect::Nothing))
)]
#[case::lock_released_explicit_to_waiting(
    0,
    TurnEvent::LockReleased(TurnRelease::Explicit),
    Ok((TurnState::Waiting, TurnEffect::RunQueued))
)]
#[case::lock_released_explicit_with_draining(
    2,
    TurnEvent::LockReleased(TurnRelease::Explicit),
    Ok((TurnState::Automation(nz(2)), TurnEffect::RunQueued))
)]
#[case::lock_released_idle_to_waiting(
    0,
    TurnEvent::LockReleased(TurnRelease::Idle),
    Ok((TurnState::Waiting, TurnEffect::FailQueued(ControlReleasedReason::Idle)))
)]
#[case::lock_released_idle_with_draining(
    1,
    TurnEvent::LockReleased(TurnRelease::Idle),
    Ok((TurnState::Automation(nz(1)), TurnEffect::FailQueued(ControlReleasedReason::Idle)))
)]
#[case::lock_released_lost_to_waiting(
    0,
    TurnEvent::LockReleased(TurnRelease::Lost),
    Ok((TurnState::Waiting, TurnEffect::FailQueued(ControlReleasedReason::Lost)))
)]
#[case::lock_released_lost_with_draining(
    1,
    TurnEvent::LockReleased(TurnRelease::Lost),
    Ok((TurnState::Automation(nz(1)), TurnEffect::FailQueued(ControlReleasedReason::Lost)))
)]
#[case::session_ended(0, TurnEvent::SessionEnded, Ok((TurnState::Ended, TurnEffect::EndSession)))]
fn held(#[case] stopping: u64, #[case] event: TurnEvent, #[case] expected: Outcome) {
    assert_eq!(outcome(TurnState::Held(stopping), event), expected);
}

#[rstest]
#[case::automation_call_fail(
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Fail },
    CLOSED
)]
#[case::automation_call_wait(
    TurnEvent::AutomationCall { when_held: TurnWhenHeld::Wait },
    CLOSED
)]
#[case::call_ended(TurnEvent::CallEnded, Ok((TurnState::Ended, TurnEffect::Nothing)))]
#[case::pause_ended(TurnEvent::PauseEnded, Ok((TurnState::Ended, TurnEffect::Nothing)))]
#[case::lock_taken(TurnEvent::LockTaken, Ok((TurnState::Ended, TurnEffect::Nothing)))]
#[case::lock_holder_changed(TurnEvent::LockHolderChanged, Ok((TurnState::Ended, TurnEffect::Nothing)))]
#[case::lock_released_explicit(
    TurnEvent::LockReleased(TurnRelease::Explicit),
    Ok((TurnState::Ended, TurnEffect::Nothing))
)]
#[case::lock_released_idle(
    TurnEvent::LockReleased(TurnRelease::Idle),
    Ok((TurnState::Ended, TurnEffect::Nothing))
)]
#[case::lock_released_lost(
    TurnEvent::LockReleased(TurnRelease::Lost),
    Ok((TurnState::Ended, TurnEffect::Nothing))
)]
#[case::session_ended(TurnEvent::SessionEnded, Ok((TurnState::Ended, TurnEffect::Nothing)))]
fn ended(#[case] event: TurnEvent, #[case] expected: Outcome) {
    assert_eq!(outcome(TurnState::Ended, event), expected);
}

#[test]
fn concurrent_automation_calls_transition_waiting_automation_waiting_and_follow_coalesces() {
    runtime().block_on(async {
        let session_id = SessionId("s-turn-test".to_owned());
        let turn = SessionTurn::new(session_id.clone(), CountedWork::default(), None);

        let initial = turn.read(None, false).await;
        assert_eq!(initial.session_id, session_id);
        assert_eq!(initial.acting, SessionActing::Waiting);
        assert_eq!(initial.position, 1);
        assert!(!initial.last);

        let (g1, _) = turn.enter_automation(false).expect("first call runs");
        let (g2, _) = turn
            .enter_automation(false)
            .expect("second concurrent call runs");
        let running = turn.read(None, false).await;
        assert_eq!(running.acting, SessionActing::Automation);
        assert!(running.position > initial.position);

        drop(g1);
        assert_eq!(
            turn.read(None, false).await.acting,
            SessionActing::Automation
        );
        drop(g2);
        let back = turn.read(None, false).await;
        assert_eq!(back.acting, SessionActing::Waiting);

        // Coalescing read: reading after `initial.position` gets the latest (`back`).
        let coalesced = turn.read(Some(initial.position), false).await;
        assert_eq!(coalesced.position, back.position);
        assert_eq!(coalesced.acting, SessionActing::Waiting);
    });
}

#[test]
fn held_control_refuses_automation_and_redacts_for_model() {
    runtime().block_on(async {
        let session_id = SessionId("s-turn-held".to_owned());
        let turn = SessionTurn::new(session_id, CountedWork::default(), None);
        let taken_at = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        turn.on_lock_taken(ControlLockSnapshot {
            holder: Some("alice".to_owned()),
            since: Some(taken_at),
            pending_request: Some("bob".to_owned()),
            watchers: vec!["alice".to_owned(), "bob".to_owned()],
        });

        let human_view = turn.read(None, false).await;
        assert_eq!(human_view.acting, SessionActing::Person);
        assert_eq!(human_view.holder.as_deref(), Some("alice"));
        assert_eq!(human_view.since, Some(taken_at));
        assert_eq!(human_view.pending_request.as_deref(), Some("bob"));
        assert_eq!(human_view.watchers, vec!["alice", "bob"]);

        let model_view = turn.read(None, true).await;
        assert_eq!(model_view.acting, SessionActing::Person);
        assert_eq!(model_view.holder, None);
        assert_eq!(model_view.pending_request, None);
        assert_eq!(model_view.watchers, Vec::<String>::new());

        let err_human = turn
            .enter_automation(false)
            .expect_err("held refuses automation");
        assert_eq!(err_human.code(), "session_control_held");
        let details_human = serde_json::to_value(err_human.details()).unwrap();
        assert_eq!(details_human["holder"], "alice");
        assert_eq!(details_human["setting"], "session.attended.enabled");

        let err_model = turn
            .enter_automation(true)
            .expect_err("held refuses model automation");
        assert_eq!(err_model.code(), "session_control_held");
        let details_model = serde_json::to_value(err_model.details()).unwrap();
        assert!(details_model.get("holder").is_none());

        turn.on_lock_released(
            TurnRelease::Explicit,
            ControlLockSnapshot {
                holder: None,
                since: None,
                pending_request: None,
                watchers: vec!["alice".to_owned()],
            },
        );
        let (_guard, _) = turn
            .enter_automation(false)
            .expect("hand back allows automation again");
    });
}

#[test]
fn session_ended_wakes_followed_reader_with_last_true() {
    runtime().block_on(async {
        let session_id = SessionId("s-turn-end".to_owned());
        let turn = SessionTurn::new(session_id, CountedWork::default(), None);
        let pos = turn.read(None, false).await.position;

        let (final_state, ()) = tokio::join!(turn.read(Some(pos), false), async {
            tokio::task::yield_now().await;
            turn.on_session_ended();
        });
        assert!(final_state.last);
        assert!(final_state.position > pos);
        assert_eq!(
            turn.enter_automation(false)
                .expect_err("ended refuses automation")
                .code(),
            "closed"
        );
    });
}

#[test]
fn check_automation_allowed_refuses_when_held_without_entering_automation() {
    runtime().block_on(async {
        let turn = SessionTurn::new(
            SessionId("s-preflight".to_owned()),
            CountedWork::default(),
            None,
        );
        turn.check_automation_allowed(false)
            .expect("waiting allows automation");
        assert_eq!(
            turn.read(None, false).await.acting,
            SessionActing::Waiting,
            "preflight check must not transition Waiting -> Automation"
        );

        turn.on_lock_taken(ControlLockSnapshot {
            holder: Some("alice".to_owned()),
            since: None,
            pending_request: None,
            watchers: Vec::new(),
        });
        let err_human = turn
            .check_automation_allowed(false)
            .expect_err("held refuses preflight");
        assert_eq!(err_human.code(), "session_control_held");
        assert_eq!(
            serde_json::to_value(err_human.details()).unwrap()["holder"],
            "alice"
        );

        let err_model = turn
            .check_automation_allowed(true)
            .expect_err("held refuses model preflight");
        assert_eq!(err_model.code(), "session_control_held");
        assert!(
            serde_json::to_value(err_model.details())
                .unwrap()
                .get("holder")
                .is_none()
        );
    });
}

#[test]
fn lock_taken_signals_running_gestures_tracks_stopping_and_blocks_drain_until_zero() {
    runtime().block_on(async {
        let turn = SessionTurn::new(
            SessionId("s-turn-stop".to_owned()),
            CountedWork::default(),
            None,
        );

        let (g1, stop1) = turn.enter_automation(false).expect("first gesture enters");
        let (g2, stop2) = turn
            .enter_automation(true)
            .expect("second model gesture enters");
        assert_eq!(stop1.stopped_person(), None);
        assert_eq!(stop2.stopped_person(), None);

        // Person takes control while 2 calls run -> Held(2), both signalled.
        turn.on_lock_taken(ControlLockSnapshot {
            holder: Some("alice".to_owned()),
            since: None,
            pending_request: None,
            watchers: vec!["alice".to_owned()],
        });

        let during_stop = turn.read(None, false).await;
        assert_eq!(during_stop.acting, SessionActing::Person);
        assert_eq!(during_stop.stopping, 2);
        assert_eq!(
            stop1.stopped_person(),
            Some(crate::gesture_order::StoppedByPerson(Some(
                "alice".to_owned()
            )))
        );
        assert_eq!(
            stop2.stopped_person(),
            Some(crate::gesture_order::StoppedByPerson(None))
        );
        assert_eq!(stop1.stopped().await, Some("alice".to_owned()));
        assert_eq!(stop2.stopped().await, None);

        // wait_stopping_drained must stay pending while stopping > 0.
        let mut drained = std::pin::pin!(turn.wait_stopping_drained());
        assert!(
            drained.as_mut().now_or_never().is_none(),
            "drain must wait while stopping == 2"
        );

        drop(g1);
        let one_left = turn.read(None, false).await;
        assert_eq!(one_left.acting, SessionActing::Person);
        assert_eq!(one_left.stopping, 1);
        assert!(
            drained.as_mut().now_or_never().is_none(),
            "drain must wait while stopping == 1"
        );

        drop(g2);
        assert!(
            drained.as_mut().now_or_never().is_some(),
            "drain must complete immediately once stopping == 0"
        );
        let zero = turn.read(None, false).await;
        assert_eq!(zero.acting, SessionActing::Person);
        assert_eq!(zero.stopping, 0);
    });
}

#[test]
fn stop_signal_survives_immediate_hand_back_and_does_not_affect_later_calls_or_close() {
    runtime().block_on(async {
        let turn = SessionTurn::new(
            SessionId("s-turn-epoch".to_owned()),
            CountedWork::default(),
            None,
        );

        let (g1, stop1) = turn.enter_automation(false).expect("gesture 1 enters");
        turn.on_lock_taken(ControlLockSnapshot {
            holder: Some("alice".to_owned()),
            since: None,
            pending_request: None,
            watchers: Vec::new(),
        });
        // Immediate hand-back before g1 finishes draining: g1 must stay stopped.
        turn.on_lock_released(TurnRelease::Explicit, ControlLockSnapshot::default());
        assert_eq!(
            stop1.stopped_person(),
            Some(crate::gesture_order::StoppedByPerson(Some(
                "alice".to_owned()
            )))
        );

        // A fresh call after hand-back starts at the new epoch and is NOT stopped.
        let (g2, stop2) = turn.enter_automation(false).expect("gesture 2 enters");
        assert_eq!(stop2.stopped_person(), None);

        // Session end must not fabricate a person stop on stop2.
        turn.on_session_ended();
        assert_eq!(stop2.stopped_person(), None);
        drop((g1, g2));
    });
}
