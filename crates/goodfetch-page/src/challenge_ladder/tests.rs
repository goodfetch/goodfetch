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
    BoundedWindow, ChallengeLadder, ChallengeTimeouts, HumanChannels, RecheckMode,
    human_pause_present,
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
        let mut ladder = ChallengeLadder::new(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            ALL_PRESENT,
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(180),
            },
            clock,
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
        apply(Waiting, WaitEnded, none).unwrap(),
        TransitionOutcome::Changed { next: Unsolved }
    );

    let solving_only = PresentSteps {
        solving: true,
        ..PresentSteps::default()
    };
    assert_eq!(
        apply(Waiting, WaitEnded, solving_only).unwrap(),
        TransitionOutcome::Changed { next: Solving }
    );
    assert_eq!(
        apply(Solving, SolversEnded, solving_only).unwrap(),
        TransitionOutcome::Changed { next: Unsolved }
    );

    let human_only = PresentSteps {
        human_paused: true,
        ..PresentSteps::default()
    };
    assert_eq!(
        apply(Waiting, WaitEnded, human_only).unwrap(),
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
        let mut ladder = ChallengeLadder::new(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            ALL_PRESENT,
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(30),
            },
            clock,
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
        let mut ladder = ChallengeLadder::new(
            BlockCause::Captcha,
            "https://example.test/captcha".to_owned(),
            200,
            PresentSteps::default(),
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(10),
            },
            clock,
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
        let mut ladder = ChallengeLadder::new(
            BlockCause::Captcha,
            "https://example.test/captcha".to_owned(),
            200,
            ALL_PRESENT,
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(180),
            },
            paused_clock(),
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

/// Pure `challenge.solver` resolution across Run and Session scopes: unset
/// yields `None`, Run-level sets a solver, Session overrides Run, and Session
/// `null` clears Run's solver (ADRs 0033, 0104, 0150).
///
/// Covers: `setting:challenge.solver`
#[test]
fn resolve_challenge_solver_handles_unset_run_session_override_and_clear() {
    use goodfetch_engine::settings::{Layers, Values, resolve};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::settings::SettingsLayer;
    use serde_json::json;

    use super::resolve_challenge_solver_resolved;

    let read_values = |v: Value| {
        Values::read(SettingsLayer::Run, v.as_object().unwrap(), Product::Collie).unwrap()
    };

    let empty_run = resolve(&Layers::default(), Product::Collie, Product::Collie).unwrap();
    let empty_session = Values::default();
    assert_eq!(
        resolve_challenge_solver_resolved(Some(&empty_run), &empty_session),
        None
    );

    let run_with_solver = resolve(
        &Layers {
            run: read_values(json!({ "challenge": { "solver": "run_solver" } })),
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    assert_eq!(
        resolve_challenge_solver_resolved(Some(&run_with_solver), &empty_session).as_deref(),
        Some("run_solver")
    );

    let session_override = read_values(json!({ "challenge": { "solver": "session_solver" } }));
    assert_eq!(
        resolve_challenge_solver_resolved(Some(&run_with_solver), &session_override).as_deref(),
        Some("session_solver")
    );

    let session_clear = read_values(json!({ "challenge": { "solver": null } }));
    assert_eq!(
        resolve_challenge_solver_resolved(Some(&run_with_solver), &session_clear),
        None
    );
}

/// Pure page-identity re-check for `needs_human` handover (ADR 0033; story:8-86):
/// confirms only when URL, events URL, document generation, loader ID, mutator
/// epochs, full child frame tree, pierced DOM, guard DOM/CSSOM, and challenge
/// `BlockCause` all match, and refuses with a specific reason on any drift.
///
/// Covers: `story:8-86`
#[test]
fn challenged_page_identity_confirms_unchanged_and_refuses_every_drift() {
    use std::collections::BTreeMap;

    use super::{
        ChallengeGuardDom, ChallengedPageIdentity, ChildFrameIdentity, FrameGuardDom,
        NeedsHumanCheck, PageMutatorEpochs, PiercedDomIdentity, PiercedReloadIdentity,
        ReCheckedPage, RecheckMode,
    };

    let base_guard = ChallengeGuardDom {
        title: "Just a moment...".to_owned(),
        password_inputs: 0,
        body_text: "Checking if the site connection is secure".to_owned(),
        root_preserved: true,
        stylesheet_signature: "s0=inline:body { color: black; }".to_owned(),
        animation_signature: "n=0".to_owned(),
        visual_signature: "body=body|pos=static|tr=none".to_owned(),
    };
    let base_frame_guard = FrameGuardDom {
        frame_id: "F1".to_owned(),
        base_url: "https://example.test/dd-frame".to_owned(),
        guard_dom: ChallengeGuardDom {
            title: String::new(),
            password_inputs: 0,
            body_text: "DataDome frame".to_owned(),
            root_preserved: true,
            stylesheet_signature: String::new(),
            animation_signature: "n=0".to_owned(),
            visual_signature: "body=body|pos=static|tr=none".to_owned(),
        },
    };
    let base_reload = PiercedReloadIdentity {
        closed_shadow_roots: 0,
        open_shadow_roots: 0,
        password_inputs: 0,
        forms: Vec::new(),
        editable_inputs: Vec::new(),
        embed_owners: vec!["iframe|/dd-frame|".to_owned()],
        headings: vec!["Checking if the site connection is secure".to_owned()],
        links: Vec::new(),
        body_landmarks: vec!["main#challenge-body".to_owned()],
        normalized_text_digest: [7_u8; 32],
    };
    let base_pierced = PiercedDomIdentity {
        exact_digest: [1_u8; 32],
        reload_structure: base_reload.clone(),
    };
    let mut base_frames = BTreeMap::new();
    base_frames.insert(
        "F1".to_owned(),
        ChildFrameIdentity {
            frame_id: "F1".to_owned(),
            parent_id: Some("MAIN".to_owned()),
            url: "https://example.test/dd-frame?t=1".to_owned(),
            loader: Some("child-loader-1".to_owned()),
        },
    );
    let baseline = ChallengedPageIdentity {
        url: "https://example.test/challenge".to_owned(),
        loader: Some("loader-1".to_owned()),
        generation: 3,
        block_cause: BlockCause::Challenge,
        dom_token: 1,
        mutator_epochs: PageMutatorEpochs {
            init_scripts: 2,
            routes: 1,
            external_drivers: 0,
            js_evaluations: 0,
            session_pages: 1,
        },
        child_frames: base_frames.clone(),
        pierced_dom: base_pierced.clone(),
        guard_dom: base_guard.clone(),
        frame_guard_doms: vec![base_frame_guard.clone()],
    };
    let unchanged = ReCheckedPage {
        live_url: "https://example.test/challenge".to_owned(),
        live_loader: Some("loader-1".to_owned()),
        generation: 3,
        events_url: Some("https://example.test/challenge".to_owned()),
        mutator_epochs: baseline.mutator_epochs,
        child_frames: base_frames.clone(),
        detected_cause: Some(BlockCause::Challenge),
        pierced_dom: base_pierced,
        guard_dom: base_guard.clone(),
        frame_guard_doms: vec![base_frame_guard.clone()],
    };
    let strict = |page: &ReCheckedPage| baseline.verify(page, RecheckMode::StrictSameDocument);
    assert_eq!(strict(&unchanged), NeedsHumanCheck::Confirmed);

    // Live URL moved to a look-alike page.
    assert_eq!(
        strict(&ReCheckedPage {
            live_url: "https://evil.test/login".to_owned(),
            ..unchanged.clone()
        }),
        NeedsHumanCheck::Refused("page_url_changed")
    );

    // Same-document URL change (pushState / hash) seen in PageEvents.
    assert_eq!(
        strict(&ReCheckedPage {
            events_url: Some("https://example.test/challenge#login".to_owned()),
            ..unchanged.clone()
        }),
        NeedsHumanCheck::Refused("page_url_changed")
    );

    // Document generation incremented (reloaded / replaced).
    assert_eq!(
        strict(&ReCheckedPage {
            generation: 4,
            ..unchanged.clone()
        }),
        NeedsHumanCheck::Refused("page_document_changed")
    );

    // Same URL reloaded under a different loader ID.
    assert_eq!(
        strict(&ReCheckedPage {
            live_loader: Some("loader-2".to_owned()),
            ..unchanged.clone()
        }),
        NeedsHumanCheck::Refused("page_document_changed")
    );

    // DOM replaced in place so challenge markers disappeared.
    assert_eq!(
        strict(&ReCheckedPage {
            detected_cause: None,
            ..unchanged.clone()
        }),
        NeedsHumanCheck::Refused("page_no_longer_challenged")
    );

    // Challenge context changed from Challenge to Captcha.
    assert_eq!(
        strict(&ReCheckedPage {
            detected_cause: Some(BlockCause::Captcha),
            ..unchanged.clone()
        }),
        NeedsHumanCheck::Refused("challenge_context_changed")
    );

    // Engine-initiated reload of the fixed pre-Step-4 URL tolerates a new
    // generation, loaderId, frameId, child query params, DOM node identity,
    // and server-rotated Ray IDs (identical normalized_text_digest), while
    // refusing URL drift, mutators, child-frame redirect, closed shadow roots,
    // CSSOM tampering, or rewritten body text.
    let mut reloaded_frames = BTreeMap::new();
    reloaded_frames.insert(
        "F_NEW".to_owned(),
        ChildFrameIdentity {
            frame_id: "F_NEW".to_owned(),
            parent_id: Some("MAIN".to_owned()),
            url: "https://example.test/dd-frame?t=2".to_owned(),
            loader: Some("child-loader-2".to_owned()),
        },
    );
    let reloaded = ReCheckedPage {
        live_url: "https://example.test/challenge".to_owned(),
        live_loader: Some("loader-2".to_owned()),
        generation: 4,
        events_url: Some("https://example.test/challenge".to_owned()),
        mutator_epochs: baseline.mutator_epochs,
        child_frames: reloaded_frames,
        detected_cause: Some(BlockCause::Challenge),
        pierced_dom: PiercedDomIdentity {
            exact_digest: [9_u8; 32],
            reload_structure: base_reload,
        },
        guard_dom: ChallengeGuardDom {
            root_preserved: false,
            body_text: "Checking if the site connection is secure Ray ID 999999".to_owned(),
            ..base_guard
        },
        frame_guard_doms: vec![FrameGuardDom {
            frame_id: "F_NEW".to_owned(),
            guard_dom: ChallengeGuardDom {
                root_preserved: false,
                body_text: "DataDome frame Token 999999".to_owned(),
                ..base_frame_guard.guard_dom
            },
            ..base_frame_guard
        }],
    };
    assert_eq!(
        baseline.verify(&reloaded, RecheckMode::AfterEngineReload),
        NeedsHumanCheck::Confirmed
    );
    assert_eq!(
        baseline.verify(
            &ReCheckedPage {
                live_url: "https://evil.test/login".to_owned(),
                ..reloaded.clone()
            },
            RecheckMode::AfterEngineReload,
        ),
        NeedsHumanCheck::Refused("page_url_changed")
    );
    // Rewritten prose changes normalized_text_digest -> refused after engine reload.
    assert_eq!(
        baseline.verify(
            &ReCheckedPage {
                pierced_dom: PiercedDomIdentity {
                    reload_structure: PiercedReloadIdentity {
                        normalized_text_digest: [8_u8; 32],
                        ..reloaded.pierced_dom.reload_structure.clone()
                    },
                    ..reloaded.pierced_dom.clone()
                },
                ..reloaded.clone()
            },
            RecheckMode::AfterEngineReload,
        ),
        NeedsHumanCheck::Refused("page_dom_tampered")
    );
    // Child frame navigated to a look-alike URL -> refused after engine reload.
    let mut hijacked_frames = BTreeMap::new();
    hijacked_frames.insert(
        "F_NEW".to_owned(),
        ChildFrameIdentity {
            frame_id: "F_NEW".to_owned(),
            parent_id: Some("MAIN".to_owned()),
            url: "https://example.test/lookalike".to_owned(),
            loader: Some("child-loader-2".to_owned()),
        },
    );
    assert_eq!(
        baseline.verify(
            &ReCheckedPage {
                child_frames: hijacked_frames,
                ..reloaded
            },
            RecheckMode::AfterEngineReload,
        ),
        NeedsHumanCheck::Refused("page_dom_tampered")
    );
}

/// Every tampering vector across all four Invariant 1 planes — pierced DOM
/// (`exact_digest`, closed shadow roots, `<object>`, `content_document`),
/// child frames, CSSOM stylesheets, guard DOM, and persistent mutator epochs
/// (`init_scripts`, `routes`, `external_drivers`) — independently refuses with
/// `page_dom_tampered` under `StrictSameDocument` and `AfterEngineReload`
/// (ADR 0033; story:8-86).
///
/// Covers: `story:8-86`
#[rstest]
#[case::root_replaced(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.root_preserved = false)]
#[case::guard_password_injected(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.password_inputs = 1)]
#[case::title_spoofed(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.title = "Sign in".to_owned())]
#[case::body_text_replaced(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.body_text = "Sign in with your password".to_owned())]
#[case::cssom_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.stylesheet_signature.push_str("|a0=inline:.overlay{position:fixed}"))]
#[case::pierced_exact_digest(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.exact_digest[0] ^= 0xff)]
#[case::child_frame_navigated(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| { p.child_frames.get_mut("F1").unwrap().url = "https://example.test/lookalike".to_owned(); })]
#[case::child_frame_added(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| { p.child_frames.insert("F2".to_owned(), crate::challenge_ladder::ChildFrameIdentity { frame_id: "F2".to_owned(), parent_id: Some("MAIN".to_owned()), url: "https://example.test/lookalike".to_owned(), loader: Some("L2".to_owned()) }); })]
#[case::init_script_epoch_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.init_scripts += 1)]
#[case::route_epoch_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.routes += 1)]
#[case::external_driver_epoch_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.external_drivers += 1)]
#[case::js_evaluation_epoch_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.js_evaluations += 1)]
#[case::session_pages_epoch_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.session_pages += 1)]
#[case::init_script_epoch_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.init_scripts += 1)]
#[case::route_epoch_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.routes += 1)]
#[case::external_driver_epoch_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.external_drivers += 1)]
#[case::js_evaluation_epoch_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.js_evaluations += 1)]
#[case::session_pages_epoch_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.mutator_epochs.session_pages += 1)]
#[case::closed_shadow_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.closed_shadow_roots = 1)]
#[case::open_shadow_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.open_shadow_roots = 1)]
#[case::password_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.password_inputs = 1)]
#[case::form_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.forms.push("post|/steal".to_owned()))]
#[case::editable_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.editable_inputs.push("input|email|email|".to_owned()))]
#[case::object_embed_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.embed_owners.push("object|/lookalike|".to_owned()))]
#[case::heading_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.headings = vec!["Sign in".to_owned()])]
#[case::link_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.links.push("https://evil.test/login".to_owned()))]
#[case::landmark_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.body_landmarks.push("div#overlay".to_owned()))]
#[case::text_digest_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.pierced_dom.reload_structure.normalized_text_digest[0] ^= 0xff)]
#[case::cssom_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.stylesheet_signature.push_str("|s1=inline:body::before{content:'Sign in'}"))]
#[case::waapi_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.animation_signature = "n=1\x1fa0=body#|finished|replace|forwards|position=fixed".to_owned())]
#[case::waapi_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.animation_signature = "n=1\x1fa0=body#|finished|replace|forwards|position=fixed".to_owned())]
#[case::visual_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.visual_signature = "body=body|pos=fixed|tr=matrix(1, 0, 0, 1, -99999, 0)".to_owned())]
#[case::visual_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.guard_dom.visual_signature = "body=body|pos=fixed|tr=matrix(1, 0, 0, 1, -99999, 0)".to_owned())]
#[case::oopif_cssom_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.frame_guard_doms[0].guard_dom.stylesheet_signature = "a0=inline:body::after{content:'Sign in'}".to_owned())]
#[case::oopif_cssom_reload(RecheckMode::AfterEngineReload, |p: &mut crate::challenge_ladder::ReCheckedPage| p.frame_guard_doms[0].guard_dom.stylesheet_signature = "a0=inline:body::after{content:'Sign in'}".to_owned())]
#[case::oopif_waapi_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.frame_guard_doms[0].guard_dom.animation_signature = "n=1\x1fa0=body#|finished|replace|forwards|position=fixed".to_owned())]
#[case::oopif_visual_strict(RecheckMode::StrictSameDocument, |p: &mut crate::challenge_ladder::ReCheckedPage| p.frame_guard_doms[0].guard_dom.visual_signature = "body=body|pos=fixed|tr=none".to_owned())]
fn challenged_page_identity_refuses_each_in_place_dom_tamper_mutation(
    #[case] mode: super::RecheckMode,
    #[case] mutate: fn(&mut crate::challenge_ladder::ReCheckedPage),
) {
    use std::collections::BTreeMap;

    use super::{
        ChallengeGuardDom, ChallengedPageIdentity, ChildFrameIdentity, FrameGuardDom,
        NeedsHumanCheck, PageMutatorEpochs, PiercedDomIdentity, PiercedReloadIdentity,
        ReCheckedPage,
    };

    let base_guard = ChallengeGuardDom {
        title: "Just a moment...".to_owned(),
        password_inputs: 0,
        body_text: "Checking if the site connection is secure".to_owned(),
        root_preserved: true,
        stylesheet_signature: "s0=inline:body { color: black; }".to_owned(),
        animation_signature: "n=0".to_owned(),
        visual_signature: "body=body|pos=static|tr=none".to_owned(),
    };
    let base_frame_guard = FrameGuardDom {
        frame_id: "F1".to_owned(),
        base_url: "https://example.test/dd-frame".to_owned(),
        guard_dom: ChallengeGuardDom {
            title: String::new(),
            password_inputs: 0,
            body_text: "DataDome frame".to_owned(),
            root_preserved: true,
            stylesheet_signature: String::new(),
            animation_signature: "n=0".to_owned(),
            visual_signature: "body=body|pos=static|tr=none".to_owned(),
        },
    };
    let base_pierced = PiercedDomIdentity {
        exact_digest: [1_u8; 32],
        reload_structure: PiercedReloadIdentity {
            headings: vec!["Checking if the site connection is secure".to_owned()],
            body_landmarks: vec!["main#challenge-body".to_owned()],
            normalized_text_digest: [2_u8; 32],
            ..PiercedReloadIdentity::default()
        },
    };
    let mut base_frames = BTreeMap::new();
    base_frames.insert(
        "F1".to_owned(),
        ChildFrameIdentity {
            frame_id: "F1".to_owned(),
            parent_id: Some("MAIN".to_owned()),
            url: "https://example.test/dd-frame".to_owned(),
            loader: Some("L1".to_owned()),
        },
    );
    let baseline = ChallengedPageIdentity {
        url: "https://example.test/challenge".to_owned(),
        loader: Some("loader-1".to_owned()),
        generation: 3,
        block_cause: BlockCause::Challenge,
        dom_token: 1,
        mutator_epochs: PageMutatorEpochs::default(),
        child_frames: base_frames.clone(),
        pierced_dom: base_pierced.clone(),
        guard_dom: base_guard.clone(),
        frame_guard_doms: vec![base_frame_guard.clone()],
    };
    let mut observed = ReCheckedPage {
        live_url: "https://example.test/challenge".to_owned(),
        live_loader: Some("loader-1".to_owned()),
        generation: 3,
        events_url: Some("https://example.test/challenge".to_owned()),
        mutator_epochs: PageMutatorEpochs::default(),
        child_frames: base_frames,
        detected_cause: Some(BlockCause::Challenge),
        pierced_dom: base_pierced,
        guard_dom: base_guard,
        frame_guard_doms: vec![base_frame_guard],
    };
    mutate(&mut observed);
    assert_eq!(
        baseline.verify(&observed, mode),
        NeedsHumanCheck::Refused("page_dom_tampered")
    );
}

/// Refusing a solver's `needs_human` handover suppresses the Human pause step
/// even when `human_paused` was enabled, so `SolversEnded` lands in `Unsolved`
/// rather than steering a person to a look-alike page (ADR 0033; story:8-86).
///
/// Covers: `story:8-86`
#[test]
fn refuse_human_pause_prevents_human_pause_transition_after_needs_human_refused() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut ladder = ChallengeLadder::new(
            BlockCause::Challenge,
            "https://example.test/challenge".to_owned(),
            403,
            PresentSteps {
                solving: true,
                human_paused: true,
                ..PresentSteps::default()
            },
            ChallengeTimeouts {
                wait: Duration::from_secs(15),
                ladder: Duration::from_secs(180),
            },
            paused_clock(),
        );
        ladder.apply(FilterRetryEnded).unwrap();
        ladder.apply(WaitEnded).unwrap();
        assert_eq!(ladder.state(), Solving);
        assert!(ladder.human_pause_present());

        ladder.record_step(
            ChallengeStep::ChallengeSolver,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_url_changed",
        );
        ladder.refuse_human_pause();
        assert_eq!(
            ladder.apply(SolversEnded).unwrap(),
            TransitionOutcome::Changed { next: Unsolved }
        );
        assert_eq!(ladder.state(), Unsolved);

        let err = ladder.unsolved_error();
        let details: ChallengeUnsolvedDetails =
            serde_json::from_value(Value::Object(err.details().unwrap().clone())).unwrap();
        assert_eq!(details.steps.len(), 1);
        assert_eq!(details.steps[0].step, ChallengeStep::ChallengeSolver);
        assert_eq!(
            details.steps[0].outcome,
            ChallengeStepOutcome::NeedsHumanRefused
        );
        assert_eq!(details.steps[0].reason, "page_url_changed");
    });
}
