//! Unit tests for the Challenge ladder state machine (all 99 state/event pairs
//! on `Clock::paused()`, ADR 0128; spec #599, ticket #1058).
//!
//! Covers: story:8-110

use std::time::Duration;

use goodfetch_engine::clock::Clock;
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::connection::INTERNAL;
use goodfetch_protocol::page::CHALLENGE_UNSOLVED;
use goodfetch_protocol::page::challenge::{
    ChallengeStep, ChallengeStepOutcome, ChallengeUnsolvedDetails,
};
use rstest::rstest;
use serde_json::Value;

use super::table::{LadderEvent, LadderState, PresentSteps, TransitionOutcome, apply};
use super::{
    BoundedWindow, ChallengeLadder, ChallengeTimeouts, HumanChannels, human_pause_present,
};

use LadderEvent::*;
use LadderState::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Expected {
    Change(LadderState),
    Late,
    Refuse,
}

use Expected::*;

const ALL_PRESENT: PresentSteps = PresentSteps {
    replacing: true,
    solving: true,
    asking_model: true,
    human_paused: true,
};

fn paused_clock() -> Clock {
    #[expect(
        clippy::disallowed_methods,
        reason = "deterministic state-table tests on Clock::paused() (ADRs 0059 and 0062)"
    )]
    Clock::paused(std::time::SystemTime::UNIX_EPOCH)
}

/// Every one of the 99 pairs (9 states x 11 events) of spec #599's Challenge
/// ladder state table: 25 change state, 55 late rows keep state unchanged, and
/// 19 impossible pairs are refused with `internal` naming `challenge_ladder`,
/// the state and the event.
///
/// Covers: story:8-110
#[rstest]
// --- Detected (4 change, 0 late, 7 refuse) ---
#[case::detected_filter_retry_cleared(Detected, FilterRetryCleared, Change(Passed))]
#[case::detected_filter_retry_ended(Detected, FilterRetryEnded, Change(Waiting))]
#[case::detected_wait_ended(Detected, WaitEnded, Refuse)]
#[case::detected_replacement_ended(Detected, ReplacementEnded, Refuse)]
#[case::detected_solvers_ended(Detected, SolversEnded, Refuse)]
#[case::detected_model_ended(Detected, ModelEnded, Refuse)]
#[case::detected_needs_human_confirmed(Detected, NeedsHumanConfirmed, Refuse)]
#[case::detected_page_check_passed(Detected, PageCheckPassed, Refuse)]
#[case::detected_human_pause_ended(Detected, HumanPauseEnded, Refuse)]
#[case::detected_ladder_deadline(Detected, LadderDeadline, Change(Unsolved))]
#[case::detected_call_cancelled(Detected, CallCancelled, Change(Cancelled))]
// --- Waiting (4 change, 2 late, 5 refuse) ---
#[case::waiting_filter_retry_cleared(Waiting, FilterRetryCleared, Late)]
#[case::waiting_filter_retry_ended(Waiting, FilterRetryEnded, Late)]
#[case::waiting_wait_ended(Waiting, WaitEnded, Change(Replacing))]
#[case::waiting_replacement_ended(Waiting, ReplacementEnded, Refuse)]
#[case::waiting_solvers_ended(Waiting, SolversEnded, Refuse)]
#[case::waiting_model_ended(Waiting, ModelEnded, Refuse)]
#[case::waiting_needs_human_confirmed(Waiting, NeedsHumanConfirmed, Refuse)]
#[case::waiting_page_check_passed(Waiting, PageCheckPassed, Change(Passed))]
#[case::waiting_human_pause_ended(Waiting, HumanPauseEnded, Refuse)]
#[case::waiting_ladder_deadline(Waiting, LadderDeadline, Change(Unsolved))]
#[case::waiting_call_cancelled(Waiting, CallCancelled, Change(Cancelled))]
// --- Replacing (4 change, 3 late, 4 refuse) ---
#[case::replacing_filter_retry_cleared(Replacing, FilterRetryCleared, Late)]
#[case::replacing_filter_retry_ended(Replacing, FilterRetryEnded, Late)]
#[case::replacing_wait_ended(Replacing, WaitEnded, Late)]
#[case::replacing_replacement_ended(Replacing, ReplacementEnded, Change(Solving))]
#[case::replacing_solvers_ended(Replacing, SolversEnded, Refuse)]
#[case::replacing_model_ended(Replacing, ModelEnded, Refuse)]
#[case::replacing_needs_human_confirmed(Replacing, NeedsHumanConfirmed, Refuse)]
#[case::replacing_page_check_passed(Replacing, PageCheckPassed, Change(Passed))]
#[case::replacing_human_pause_ended(Replacing, HumanPauseEnded, Refuse)]
#[case::replacing_ladder_deadline(Replacing, LadderDeadline, Change(Unsolved))]
#[case::replacing_call_cancelled(Replacing, CallCancelled, Change(Cancelled))]
// --- Solving (5 change, 4 late, 2 refuse) ---
#[case::solving_filter_retry_cleared(Solving, FilterRetryCleared, Late)]
#[case::solving_filter_retry_ended(Solving, FilterRetryEnded, Late)]
#[case::solving_wait_ended(Solving, WaitEnded, Late)]
#[case::solving_replacement_ended(Solving, ReplacementEnded, Late)]
#[case::solving_solvers_ended(Solving, SolversEnded, Change(AskingModel))]
#[case::solving_model_ended(Solving, ModelEnded, Refuse)]
#[case::solving_needs_human_confirmed(Solving, NeedsHumanConfirmed, Change(HumanPaused))]
#[case::solving_page_check_passed(Solving, PageCheckPassed, Change(Passed))]
#[case::solving_human_pause_ended(Solving, HumanPauseEnded, Refuse)]
#[case::solving_ladder_deadline(Solving, LadderDeadline, Change(Unsolved))]
#[case::solving_call_cancelled(Solving, CallCancelled, Change(Cancelled))]
// --- AskingModel (5 change, 5 late, 1 refuse) ---
#[case::asking_model_filter_retry_cleared(AskingModel, FilterRetryCleared, Late)]
#[case::asking_model_filter_retry_ended(AskingModel, FilterRetryEnded, Late)]
#[case::asking_model_wait_ended(AskingModel, WaitEnded, Late)]
#[case::asking_model_replacement_ended(AskingModel, ReplacementEnded, Late)]
#[case::asking_model_solvers_ended(AskingModel, SolversEnded, Late)]
#[case::asking_model_model_ended(AskingModel, ModelEnded, Change(HumanPaused))]
#[case::asking_model_needs_human_confirmed(AskingModel, NeedsHumanConfirmed, Change(HumanPaused))]
#[case::asking_model_page_check_passed(AskingModel, PageCheckPassed, Change(Passed))]
#[case::asking_model_human_pause_ended(AskingModel, HumanPauseEnded, Refuse)]
#[case::asking_model_ladder_deadline(AskingModel, LadderDeadline, Change(Unsolved))]
#[case::asking_model_call_cancelled(AskingModel, CallCancelled, Change(Cancelled))]
// --- HumanPaused (3 change, 8 late, 0 refuse) ---
#[case::human_paused_filter_retry_cleared(HumanPaused, FilterRetryCleared, Late)]
#[case::human_paused_filter_retry_ended(HumanPaused, FilterRetryEnded, Late)]
#[case::human_paused_wait_ended(HumanPaused, WaitEnded, Late)]
#[case::human_paused_replacement_ended(HumanPaused, ReplacementEnded, Late)]
#[case::human_paused_solvers_ended(HumanPaused, SolversEnded, Late)]
#[case::human_paused_model_ended(HumanPaused, ModelEnded, Late)]
#[case::human_paused_needs_human_confirmed(HumanPaused, NeedsHumanConfirmed, Late)]
#[case::human_paused_page_check_passed(HumanPaused, PageCheckPassed, Change(Passed))]
#[case::human_paused_human_pause_ended(HumanPaused, HumanPauseEnded, Change(Unsolved))]
#[case::human_paused_ladder_deadline(HumanPaused, LadderDeadline, Late)]
#[case::human_paused_call_cancelled(HumanPaused, CallCancelled, Change(Cancelled))]
// --- Passed (0 change, 11 late, 0 refuse) ---
#[case::passed_filter_retry_cleared(Passed, FilterRetryCleared, Late)]
#[case::passed_filter_retry_ended(Passed, FilterRetryEnded, Late)]
#[case::passed_wait_ended(Passed, WaitEnded, Late)]
#[case::passed_replacement_ended(Passed, ReplacementEnded, Late)]
#[case::passed_solvers_ended(Passed, SolversEnded, Late)]
#[case::passed_model_ended(Passed, ModelEnded, Late)]
#[case::passed_needs_human_confirmed(Passed, NeedsHumanConfirmed, Late)]
#[case::passed_page_check_passed(Passed, PageCheckPassed, Late)]
#[case::passed_human_pause_ended(Passed, HumanPauseEnded, Late)]
#[case::passed_ladder_deadline(Passed, LadderDeadline, Late)]
#[case::passed_call_cancelled(Passed, CallCancelled, Late)]
// --- Unsolved (0 change, 11 late, 0 refuse) ---
#[case::unsolved_filter_retry_cleared(Unsolved, FilterRetryCleared, Late)]
#[case::unsolved_filter_retry_ended(Unsolved, FilterRetryEnded, Late)]
#[case::unsolved_wait_ended(Unsolved, WaitEnded, Late)]
#[case::unsolved_replacement_ended(Unsolved, ReplacementEnded, Late)]
#[case::unsolved_solvers_ended(Unsolved, SolversEnded, Late)]
#[case::unsolved_model_ended(Unsolved, ModelEnded, Late)]
#[case::unsolved_needs_human_confirmed(Unsolved, NeedsHumanConfirmed, Late)]
#[case::unsolved_page_check_passed(Unsolved, PageCheckPassed, Late)]
#[case::unsolved_human_pause_ended(Unsolved, HumanPauseEnded, Late)]
#[case::unsolved_ladder_deadline(Unsolved, LadderDeadline, Late)]
#[case::unsolved_call_cancelled(Unsolved, CallCancelled, Late)]
// --- Cancelled (0 change, 11 late, 0 refuse) ---
#[case::cancelled_filter_retry_cleared(Cancelled, FilterRetryCleared, Late)]
#[case::cancelled_filter_retry_ended(Cancelled, FilterRetryEnded, Late)]
#[case::cancelled_wait_ended(Cancelled, WaitEnded, Late)]
#[case::cancelled_replacement_ended(Cancelled, ReplacementEnded, Late)]
#[case::cancelled_solvers_ended(Cancelled, SolversEnded, Late)]
#[case::cancelled_model_ended(Cancelled, ModelEnded, Late)]
#[case::cancelled_needs_human_confirmed(Cancelled, NeedsHumanConfirmed, Late)]
#[case::cancelled_page_check_passed(Cancelled, PageCheckPassed, Late)]
#[case::cancelled_human_pause_ended(Cancelled, HumanPauseEnded, Late)]
#[case::cancelled_ladder_deadline(Cancelled, LadderDeadline, Late)]
#[case::cancelled_call_cancelled(Cancelled, CallCancelled, Late)]
fn challenge_ladder_state_table(
    #[case] state: LadderState,
    #[case] event: LadderEvent,
    #[case] expected: Expected,
) {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let clock = paused_clock();
        let mut ladder = ChallengeLadder::new_starting_at(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            ALL_PRESENT,
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(180),
            },
            clock,
            None,
        );
        // Move the ladder to `state` via valid transitions so every pair is
        // exercised through `ChallengeLadder::apply` as well as `table::apply`.
        let path: &[LadderEvent] = match state {
            Detected => &[],
            Waiting => &[FilterRetryEnded],
            Replacing => &[FilterRetryEnded, WaitEnded],
            Solving => &[FilterRetryEnded, WaitEnded, ReplacementEnded],
            AskingModel => &[FilterRetryEnded, WaitEnded, ReplacementEnded, SolversEnded],
            HumanPaused => &[
                FilterRetryEnded,
                WaitEnded,
                ReplacementEnded,
                SolversEnded,
                ModelEnded,
            ],
            Passed => &[FilterRetryCleared],
            Unsolved => &[LadderDeadline],
            Cancelled => &[CallCancelled],
        };
        for &step in path {
            assert!(ladder.apply(step).is_ok());
        }
        assert_eq!(ladder.state(), state);

        let result = ladder.apply(event);
        match expected {
            Change(next) => {
                assert_eq!(
                    result.expect("transition allowed"),
                    TransitionOutcome::Changed { next }
                );
                assert_eq!(ladder.state(), next);
            }
            Late => {
                assert_eq!(result.expect("late event allowed"), TransitionOutcome::Late);
                assert_eq!(ladder.state(), state);
            }
            Refuse => {
                let error = result.expect_err("impossible pair refused");
                assert_eq!(error.code(), INTERNAL.name);
                let details = error.details().expect("internal carries details");
                assert_eq!(
                    details.get("object").and_then(Value::as_str),
                    Some("challenge_ladder")
                );
                assert_eq!(
                    details.get("state").and_then(Value::as_str),
                    Some(state.as_str())
                );
                assert_eq!(
                    details.get("event").and_then(Value::as_str),
                    Some(event.as_str())
                );
                assert_eq!(ladder.state(), state);
            }
        }
    });
}

#[test]
fn absent_steps_are_skipped_in_order() {
    let none = PresentSteps::default();
    assert_eq!(
        apply(Waiting, WaitEnded, none, None).unwrap(),
        TransitionOutcome::Changed { next: Unsolved }
    );

    let solving_only = PresentSteps {
        solving: true,
        ..PresentSteps::default()
    };
    assert_eq!(
        apply(Waiting, WaitEnded, solving_only, None).unwrap(),
        TransitionOutcome::Changed { next: Solving }
    );
    assert_eq!(
        apply(Solving, SolversEnded, solving_only, None).unwrap(),
        TransitionOutcome::Changed { next: Unsolved }
    );

    let human_only = PresentSteps {
        human_paused: true,
        ..PresentSteps::default()
    };
    assert_eq!(
        apply(Waiting, WaitEnded, human_only, None).unwrap(),
        TransitionOutcome::Changed { next: HumanPaused }
    );
}

#[test]
fn human_pause_counts_against_no_ladder_timeout_on_paused_clock() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let clock = paused_clock();
        let mut ladder = ChallengeLadder::new_starting_at(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            ALL_PRESENT,
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(30),
            },
            clock,
            None,
        );
        ladder.apply(FilterRetryEnded).unwrap();
        // Spend 10 s in Waiting.
        clock.sleep(Duration::from_secs(10)).await;
        assert_eq!(ladder.remaining_budget(), Duration::from_secs(20));

        // Advance to HumanPaused and spend 10 hours there.
        ladder.apply(WaitEnded).unwrap();
        ladder.apply(ReplacementEnded).unwrap();
        ladder.apply(SolversEnded).unwrap();
        ladder.apply(ModelEnded).unwrap();
        assert_eq!(ladder.state(), HumanPaused);
        clock.sleep(Duration::from_secs(36_000)).await;
        // Budget is untouched during HumanPaused.
        assert_eq!(ladder.remaining_budget(), Duration::from_secs(20));
        // LadderDeadline in HumanPaused is a late no-op.
        assert_eq!(
            ladder.apply(LadderDeadline).unwrap(),
            TransitionOutcome::Late
        );
        assert_eq!(ladder.state(), HumanPaused);
    });
}

#[test]
fn wait_window_caps_challenge_wait_by_remaining_ladder_budget() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let clock = paused_clock();
        let mut ladder = ChallengeLadder::new_starting_at(
            BlockCause::Captcha,
            "https://example.test/captcha".to_owned(),
            200,
            PresentSteps::default(),
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(10),
            },
            clock,
            None,
        );
        assert_eq!(
            ladder.wait_window(),
            BoundedWindow::Ladder(Duration::from_secs(10))
        );

        let record = ladder.record_step(
            ChallengeStep::TimedWait,
            ChallengeStepOutcome::TimedOut,
            "timeout.challenge",
        );
        assert_eq!(record.step, ChallengeStep::TimedWait);
        let error = ladder.unsolved_error();
        assert_eq!(error.code(), CHALLENGE_UNSOLVED.name);
        let details: ChallengeUnsolvedDetails =
            serde_json::from_value(Value::Object(error.details().unwrap().clone())).unwrap();
        assert_eq!(details.block_cause, BlockCause::Captcha);
        assert_eq!(details.url, "https://example.test/captcha");
        assert_eq!(details.status, 200);
        assert_eq!(details.steps.len(), 1);
        assert_eq!(details.steps[0].outcome, ChallengeStepOutcome::TimedOut);
        assert_eq!(details.steps[0].reason, "timeout.challenge");
    });
}

#[rstest]
#[case::unattended_turns_off_human_pause_even_with_live_view(false, true, true, true, false)]
#[case::no_human_channel_skips_human_pause(true, false, false, false, false)]
#[case::headful_window_is_a_human_channel(true, true, false, false, true)]
#[case::live_view_is_a_human_channel(true, false, true, false, true)]
#[case::notifications_channel_is_a_human_channel(true, false, false, true, true)]
fn human_pause_presence_requires_setting_and_human_channel(
    #[case] human_pause_enabled: bool,
    #[case] headful: bool,
    #[case] live_view_active: bool,
    #[case] notifications_configured: bool,
    #[case] expected: bool,
) {
    assert_eq!(
        human_pause_present(
            human_pause_enabled,
            HumanChannels {
                headful,
                live_view_active,
                notifications_configured,
            },
        ),
        expected
    );
}

#[test]
fn late_solver_answer_after_human_pause_ended_changes_nothing() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut ladder = ChallengeLadder::new_starting_at(
            BlockCause::Captcha,
            "https://example.test/captcha".to_owned(),
            200,
            ALL_PRESENT,
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(180),
            },
            paused_clock(),
            None,
        );
        ladder.apply(FilterRetryEnded).unwrap();
        ladder.apply(WaitEnded).unwrap();
        ladder.apply(ReplacementEnded).unwrap();
        ladder.apply(SolversEnded).unwrap();
        ladder.apply(ModelEnded).unwrap();
        assert_eq!(ladder.state(), HumanPaused);

        assert_eq!(
            ladder.apply(HumanPauseEnded).unwrap(),
            TransitionOutcome::Changed { next: Unsolved }
        );
        // Late solver/model/page-check answers after the pause ended are no-ops.
        for late in [
            SolversEnded,
            ModelEnded,
            NeedsHumanConfirmed,
            PageCheckPassed,
        ] {
            assert_eq!(ladder.apply(late).unwrap(), TransitionOutcome::Late);
            assert_eq!(ladder.state(), Unsolved);
        }
    });
}

/// ADR 0128 static guard: the Challenge ladder state table matches `(state, event)`
/// with no wildcard arms.
///
/// Covers: story:8-110
#[test]
fn the_challenge_ladder_table_matches_state_and_event_with_no_wildcard() {
    assert_eq!(
        goodfetch_test_support::refused_matches(include_str!("table.rs")),
        Vec::<&str>::new()
    );
}

/// On headless Linux (`is_linux && !host_has_display`), a `Window::Headful`
/// session (such as `stealth` on Xvfb) is not a visible human channel, while
/// a Borrowed browser, a Linux host with a display, or a non-Linux headful
/// session is.
#[test]
fn headful_human_channel_excludes_linux_headless_xvfb() {
    use crate::cdp::launch::Window;
    use crate::sessions::session_pages::is_visible_headful;

    assert!(!is_visible_headful(false, Window::Headless, false, true));
    assert!(!is_visible_headful(false, Window::Headful, true, false));
    assert!(is_visible_headful(false, Window::Headful, true, true));
    assert!(is_visible_headful(false, Window::Headful, false, false));
    assert!(is_visible_headful(true, Window::Headless, true, false));
    assert!(is_visible_headful(true, Window::Headful, true, false));
}

/// Time spent in `Detected` running ADR 0047's Filter-list retry counts
/// against `timeout.challenge`, never against step 2's `timeout.challenge_wait`:
/// advancing `Clock::paused()` past `timeout.challenge_wait` in `Detected` and
/// applying `FilterRetryEnded` still yields the full `timeout.challenge_wait`
/// window when sufficient overall ladder budget remains, and caps by the
/// remaining `timeout.challenge` budget when less remains (Spec #599,
/// ADR 0047, ADR 0059; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn filter_retry_preserves_full_challenge_wait_on_paused_clock() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let clock = paused_clock();
        let timeouts = ChallengeTimeouts {
            wait: Duration::from_secs(15),
            ladder: Duration::from_secs(180),
        };
        let mut ladder = ChallengeLadder::new_starting_at(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            PresentSteps::default(),
            timeouts,
            clock,
            None,
        );
        assert_eq!(ladder.state(), Detected);

        // Spend more time in `Detected` (filter_retry) than `timeout.challenge_wait`.
        clock.sleep(Duration::from_secs(20)).await;
        assert_eq!(
            ladder.apply(FilterRetryEnded).unwrap(),
            TransitionOutcome::Changed { next: Waiting }
        );
        assert_eq!(
            ladder.wait_window(),
            BoundedWindow::Step(timeouts.wait),
            "filter_retry in Detected must not reduce timeout.challenge_wait"
        );
        assert_eq!(
            ladder.remaining_budget(),
            Duration::from_secs(160),
            "filter_retry time still counts against overall timeout.challenge"
        );

        // When the retry consumes enough overall ladder budget that less than
        // `timeout.challenge_wait` remains, `wait_window()` caps by remaining.
        let tight_timeouts = ChallengeTimeouts {
            wait: Duration::from_secs(15),
            ladder: Duration::from_secs(30),
        };
        let mut tight = ChallengeLadder::new_starting_at(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            PresentSteps::default(),
            tight_timeouts,
            clock,
            None,
        );
        clock.sleep(Duration::from_secs(20)).await;
        assert_eq!(
            tight.apply(FilterRetryEnded).unwrap(),
            TransitionOutcome::Changed { next: Waiting }
        );
        assert_eq!(
            tight.wait_window(),
            BoundedWindow::Ladder(Duration::from_secs(10)),
            "wait_window caps by remaining timeout.challenge when less than challenge_wait"
        );
    });
}

/// Starting the Challenge ladder at a learned clearing step begins directly at
/// that step (including `challenge_solver` -> `Solving` and `human_pause` ->
/// `HumanPaused`), skips absent learned steps forward to the first present
/// step or `Unsolved`, and suspends the `timeout.challenge` clock immediately
/// when starting in `HumanPaused` or `Unsolved` (ADR 0035; spec #599, #1071).
#[rstest]
#[case::none_starts_at_detected(None, ALL_PRESENT, Detected)]
#[case::filter_retry_starts_at_detected(Some(ChallengeStep::FilterRetry), ALL_PRESENT, Detected)]
#[case::timed_wait_starts_at_waiting(Some(ChallengeStep::TimedWait), ALL_PRESENT, Waiting)]
#[case::replace_session_starts_at_replacing(
    Some(ChallengeStep::ReplaceSession),
    ALL_PRESENT,
    Replacing
)]
#[case::solver_starts_at_solving(Some(ChallengeStep::ChallengeSolver), ALL_PRESENT, Solving)]
#[case::ask_model_starts_at_asking_model(Some(ChallengeStep::AskModel), ALL_PRESENT, AskingModel)]
#[case::human_pause_starts_at_human_paused(
    Some(ChallengeStep::HumanPause),
    ALL_PRESENT,
    HumanPaused
)]
#[case::absent_replace_skips_to_solver(
    Some(ChallengeStep::ReplaceSession),
    PresentSteps {
        solving: true,
        human_paused: true,
        ..PresentSteps::default()
    },
    Solving
)]
#[case::absent_solver_skips_to_human_pause(
    Some(ChallengeStep::ChallengeSolver),
    PresentSteps {
        human_paused: true,
        ..PresentSteps::default()
    },
    HumanPaused
)]
#[case::absent_human_pause_ends_unsolved(
    Some(ChallengeStep::HumanPause),
    PresentSteps::default(),
    Unsolved
)]
fn ladder_starts_at_learned_step_and_skips_absent_steps(
    #[case] learned: Option<ChallengeStep>,
    #[case] present: PresentSteps,
    #[case] expected: LadderState,
) {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let clock = paused_clock();
        let mut ladder = ChallengeLadder::new_starting_at(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            present,
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(30),
            },
            clock,
            learned,
        );
        assert_eq!(ladder.state(), expected);

        clock.sleep(Duration::from_secs(10)).await;
        if expected == HumanPaused || expected.is_final() {
            assert_eq!(
                ladder.remaining_budget(),
                Duration::from_secs(30),
                "starting in {expected:?} must not consume timeout.challenge"
            );
        } else {
            assert_eq!(ladder.remaining_budget(), Duration::from_secs(20));
        }
    });
}

/// Learned Challenge steps persist per domain key in the Run's SQLite run
/// state (`challenge_learned_steps`), update when a later step clears, survive
/// reopening from a copy (as a Checkpoint carries the run file), and stay
/// isolated from a second Run's run state (ADRs 0004 and 0035; #1071).
#[test]
fn learned_step_persists_per_domain_in_run_state_and_never_crosses_runs() {
    use goodfetch_engine::run_state::{RunState, RunStateOptions};
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_test_support::TestEnv;

    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let env = TestEnv::new();
        let run1_path = env.folder().join("run1.sqlite");
        let run2_path = env.folder().join("run2.sqlite");
        let options = RunStateOptions::default();

        // Run 1 records learned steps per domain key and updates when a later step clears.
        let owner1 = TaskOwner::root(BlockingPolicy::Inline);
        let state1 = RunState::open(run1_path.clone(), &options, vec![super::TABLES], 1, &owner1)
            .await
            .expect("run1 state opens");

        assert_eq!(super::learned_step(&state1, "example.test").await, None);
        super::record_learned_step(&state1, "example.test", ChallengeStep::TimedWait).await;
        assert_eq!(
            super::learned_step(&state1, "example.test").await,
            Some(ChallengeStep::TimedWait)
        );
        // Updating the same domain replaces the learned step; other domains stay independent.
        super::record_learned_step(&state1, "example.test", ChallengeStep::ChallengeSolver).await;
        super::record_learned_step(&state1, "alice.github.io", ChallengeStep::HumanPause).await;
        assert_eq!(
            super::learned_step(&state1, "example.test").await,
            Some(ChallengeStep::ChallengeSolver)
        );
        assert_eq!(
            super::learned_step(&state1, "alice.github.io").await,
            Some(ChallengeStep::HumanPause)
        );
        assert_eq!(super::learned_step(&state1, "bob.github.io").await, None);

        // A second Run's run state sees none of Run 1's learned steps.
        let owner2 = TaskOwner::root(BlockingPolicy::Inline);
        let state2 = RunState::open(run2_path, &options, vec![super::TABLES], 1, &owner2)
            .await
            .expect("run2 state opens");
        assert_eq!(super::learned_step(&state2, "example.test").await, None);
        assert_eq!(super::learned_step(&state2, "alice.github.io").await, None);
        drop(state2);
        owner2.stop().await;

        // Closing Run 1 and reopening its run file (the state carried by a
        // Checkpoint) preserves every domain's learned step.
        drop(state1);
        owner1.stop().await;

        let owner_resumed = TaskOwner::root(BlockingPolicy::Inline);
        let resumed = RunState::open(run1_path, &options, vec![super::TABLES], 2, &owner_resumed)
            .await
            .expect("resumed state opens");
        assert_eq!(
            super::learned_step(&resumed, "example.test").await,
            Some(ChallengeStep::ChallengeSolver)
        );
        assert_eq!(
            super::learned_step(&resumed, "alice.github.io").await,
            Some(ChallengeStep::HumanPause)
        );
        drop(resumed);
        owner_resumed.stop().await;
    });
}

/// Every [`ChallengeStep`] variant round-trips through derived serde parsing
/// and the `challenge_learned_steps` SQLite CHECK constraint, while unknown
/// names parse to `None` (#1071).
#[test]
fn learned_step_parsing_round_trips_every_variant_and_rejects_unknown() {
    let all = [
        ChallengeStep::FilterRetry,
        ChallengeStep::TimedWait,
        ChallengeStep::ReplaceSession,
        ChallengeStep::ChallengeSolver,
        ChallengeStep::AskModel,
        ChallengeStep::HumanPause,
    ];
    for step in all {
        assert_eq!(super::learned::parse_step(step.as_str()), Some(step));
    }
    assert_eq!(super::learned::parse_step("unknown_step"), None);
    assert_eq!(super::learned::parse_step(""), None);
}

/// When Filter lists actively blocked a request on a newly challenged page
/// while lists are `On`, ADR 0047's Filter-list retry runs before jumping to
/// any previously learned later step; otherwise the learned step applies
/// directly (ADRs 0035 and 0047; #1071).
#[rstest]
#[case::touched_preserves_filter_retry_over_timed_wait(Some(ChallengeStep::TimedWait), true, None)]
#[case::touched_preserves_filter_retry_over_human_pause(
    Some(ChallengeStep::HumanPause),
    true,
    None
)]
#[case::untouched_uses_learned_timed_wait(
    Some(ChallengeStep::TimedWait),
    false,
    Some(ChallengeStep::TimedWait)
)]
#[case::untouched_uses_learned_human_pause(
    Some(ChallengeStep::HumanPause),
    false,
    Some(ChallengeStep::HumanPause)
)]
#[case::no_learned_step_stays_none(None, false, None)]
fn effective_learned_step_preserves_filter_retry_when_lists_blocked_new_page(
    #[case] learned: Option<ChallengeStep>,
    #[case] filter_retry_needed: bool,
    #[case] expected: Option<ChallengeStep>,
) {
    assert_eq!(
        super::effective_learned_step(learned, filter_retry_needed),
        expected
    );
}

/// When ADR 0047's Filter-list retry in `Detected` does not clear, a deferred
/// learned step (`HumanPause`, `ChallengeSolver`, etc.) is resumed directly
/// after `FilterRetryEnded` (skipping `Waiting` and auto-suspending
/// `timeout.challenge` on `Detected -> HumanPaused`), an absent deferred step
/// lands in `Unsolved` with `learned_after_detected()` intact for `Skipped`
/// recording, and `Some(FilterRetry)` advances to `Waiting` without
/// self-looping back to `Detected` (ADRs 0035, 0047 and 0128; #1071).
#[rstest]
#[case::learned_human_pause_present_jumps_to_human_paused(
    Some(ChallengeStep::HumanPause),
    PresentSteps {
        human_paused: true,
        ..PresentSteps::default()
    },
    Some(ChallengeStep::HumanPause),
    HumanPaused
)]
#[case::learned_human_pause_absent_headless_lands_unsolved(
    Some(ChallengeStep::HumanPause),
    PresentSteps::default(),
    Some(ChallengeStep::HumanPause),
    Unsolved
)]
#[case::learned_solver_absent_skips_to_human_paused(
    Some(ChallengeStep::ChallengeSolver),
    PresentSteps {
        human_paused: true,
        ..PresentSteps::default()
    },
    Some(ChallengeStep::ChallengeSolver),
    HumanPaused
)]
#[case::learned_filter_retry_never_self_loops_to_detected(
    Some(ChallengeStep::FilterRetry),
    ALL_PRESENT,
    None,
    Waiting
)]
#[case::no_learned_step_advances_to_waiting(None, ALL_PRESENT, None, Waiting)]
fn filter_retry_ended_jumps_to_deferred_learned_step_without_self_loop(
    #[case] learned: Option<ChallengeStep>,
    #[case] present: PresentSteps,
    #[case] expected_deferred: Option<ChallengeStep>,
    #[case] expected_next: LadderState,
) {
    assert_eq!(
        super::deferred_learned_step(learned, true),
        expected_deferred
    );
    assert_eq!(super::deferred_learned_step(learned, false), None);

    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let clock = paused_clock();
        let mut ladder = ChallengeLadder::new_starting_at(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            present,
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(30),
            },
            clock,
            super::effective_learned_step(learned, true),
        )
        .with_learned_after_detected(super::deferred_learned_step(learned, true));

        assert_eq!(ladder.state(), Detected);
        assert_eq!(ladder.learned_after_detected(), expected_deferred);

        // Burn 5 s in Detected (FilterRetry), then end without clearing.
        clock.sleep(Duration::from_secs(5)).await;
        assert_eq!(
            ladder.apply(FilterRetryEnded).unwrap(),
            TransitionOutcome::Changed {
                next: expected_next
            }
        );
        assert_eq!(ladder.state(), expected_next);
        assert_ne!(
            ladder.state(),
            Detected,
            "FilterRetryEnded must never self-loop to Detected"
        );

        // Verify `timeout.challenge` suspension on Detected -> HumanPaused / Unsolved.
        clock.sleep(Duration::from_secs(10)).await;
        if expected_next == HumanPaused || expected_next.is_final() {
            assert_eq!(
                ladder.remaining_budget(),
                Duration::from_secs(25),
                "transitioning Detected -> {expected_next:?} must suspend timeout.challenge"
            );
        } else {
            assert_eq!(ladder.remaining_budget(), Duration::from_secs(15));
        }
    });
}
