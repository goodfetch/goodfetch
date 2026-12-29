use goodfetch_protocol::page::PageId;
use rstest::rstest;
use tokio::sync::watch;

use crate::cdp::TargetSession;
use crate::cdp::carried::Carried;
use crate::navigation_provenance::NavigationKey;

use super::{
    BaselineStep, ControlState, MAX_CONTROL_CAPTURE_ATTEMPTS, MAX_CONTROL_HISTORY, PendingBaseline,
};

fn nav(loader: &str) -> NavigationKey {
    NavigationKey::new(PageId("page-control".to_owned()), loader)
}

fn carried_with(key: &str, value: &str) -> Carried {
    Carried::from_captured_storage(
        Carried::default(),
        vec![(
            "https://consent.test".to_owned(),
            vec![(key.to_owned(), value.to_owned())],
        )],
    )
}

/// Bounded FIFO eviction: committing `MAX_CONTROL_HISTORY + 1` baselines on
/// the same navigation evicts `seq = 1` so positive `control_seq = 1` fails
/// closed (`person: None, before: None`) with zero cross-person attribution,
/// while surviving entries resolve their exact immutable holder and state.
#[test]
fn bounded_history_evicts_oldest_session_and_fails_closed_on_evicted_seq() {
    let (_tx, rx) = watch::channel(Some("person-0".to_owned()));
    let mut state = ControlState::new(rx);
    let current_nav = nav("loader-evict");

    let mut seqs = Vec::new();
    for idx in 0..=MAX_CONTROL_HISTORY {
        let holder = format!("person-{idx}");
        let baseline = carried_with("k", &format!("v-{idx}"));
        let seq = state.commit_active(current_nav.clone(), holder, Some(baseline));
        seqs.push(seq);
    }
    assert_eq!(seqs.first(), Some(&1));
    assert_eq!(seqs.last(), Some(&((MAX_CONTROL_HISTORY as u64) + 1)));

    // Evicted `seq = 1` fails closed even if `current_holder` is `Some(...)`.
    let evicted = state.resolve_person_answer(
        &current_nav,
        Some(1),
        Some("current-holder".to_owned()),
        true,
    );
    assert_eq!(evicted.person, None);
    assert_eq!(evicted.before, None);

    // Oldest surviving entry (`seq = 2`) and newest entry keep exact immutable
    // `(holder, state)`.
    let surviving = state.resolve_person_answer(&current_nav, Some(2), None, true);
    assert_eq!(surviving.person.as_deref(), Some("person-1"));
    assert_eq!(surviving.before, Some(carried_with("k", "v-1")));

    let newest_seq = (MAX_CONTROL_HISTORY as u64) + 1;
    let newest = state.resolve_person_answer(&current_nav, Some(newest_seq), None, true);
    assert_eq!(
        newest.person.as_deref(),
        Some(format!("person-{MAX_CONTROL_HISTORY}").as_str())
    );
    assert_eq!(
        newest.before,
        Some(carried_with("k", &format!("v-{MAX_CONTROL_HISTORY}")))
    );

    // `include_state: false` preserves `person` while omitting `before`.
    let refused = state.resolve_person_answer(&current_nav, Some(2), None, false);
    assert_eq!(refused.person.as_deref(), Some("person-1"));
    assert_eq!(refused.before, None);
}

/// Watch-coalesced `Some("alice") -> None -> Some("alice")` and direct
/// double-take / force-takeover (`Some("alice") -> Some("alice")` or
/// `Some("bob")`) clear `active` and bump `release_epoch` without mutating
/// committed `history` entries.
#[test]
fn observe_holder_detects_watch_coalesced_aba_and_force_takeover_without_mutating_history() {
    let (tx, rx) = watch::channel(Some("grant:g-alice".to_owned()));
    let mut state = ControlState::new(rx);
    let current_nav = nav("loader-aba");

    let initial_epoch = state.release_epoch();
    let alice_state = carried_with("stage", "alice-before");
    let seq_alice = state.commit_active(
        current_nav.clone(),
        "grant:g-alice".to_owned(),
        Some(alice_state.clone()),
    );
    assert_eq!(state.active_seq_for(&current_nav), Some(seq_alice));

    // Coalesced `Some -> None -> Some` with the same holder name.
    tx.send_replace(None);
    tx.send_replace(Some("grant:g-alice".to_owned()));
    assert_eq!(state.observe_holder().as_deref(), Some("grant:g-alice"));
    assert!(!state.epoch_matches(initial_epoch));
    assert_eq!(state.active_seq_for(&current_nav), None);

    // Direct double-take (`Some("alice") -> Some("alice")`).
    let epoch_after_aba = state.release_epoch();
    let seq_alice_2 = state.commit_active(
        current_nav.clone(),
        "grant:g-alice".to_owned(),
        Some(carried_with("stage", "alice-2")),
    );
    assert!(seq_alice_2 > seq_alice);
    tx.send_replace(Some("grant:g-alice".to_owned()));
    assert_eq!(state.observe_holder().as_deref(), Some("grant:g-alice"));
    assert!(!state.epoch_matches(epoch_after_aba));
    assert_eq!(state.active_seq_for(&current_nav), None);

    // Force-takeover (`Some("alice") -> Some("bob")`).
    let epoch_before_bob = state.release_epoch();
    tx.send_replace(Some("grant:g-bob".to_owned()));
    assert_eq!(state.observe_holder().as_deref(), Some("grant:g-bob"));
    assert!(!state.epoch_matches(epoch_before_bob));
    let bob_state = carried_with("stage", "bob-before");
    let seq_bob = state.commit_active(
        current_nav.clone(),
        "grant:g-bob".to_owned(),
        Some(bob_state.clone()),
    );
    assert!(seq_bob > seq_alice_2);

    // Immutable history still attributes Alice's `seq_alice` to Alice + `alice_state`
    // and Bob's `seq_bob` to Bob + `bob_state`.
    let resolved_alice = state.resolve_person_answer(&current_nav, Some(seq_alice), None, true);
    assert_eq!(resolved_alice.person.as_deref(), Some("grant:g-alice"));
    assert_eq!(resolved_alice.before, Some(alice_state));

    let resolved_bob = state.resolve_person_answer(&current_nav, Some(seq_bob), None, true);
    assert_eq!(resolved_bob.person.as_deref(), Some("grant:g-bob"));
    assert_eq!(resolved_bob.before, Some(bob_state));

    // Dropping the sender does not spin or spuriously bump `release_epoch`.
    let stable_epoch = state.release_epoch();
    drop(tx);
    assert_eq!(state.observe_holder().as_deref(), Some("grant:g-bob"));
    assert!(state.epoch_matches(stable_epoch));
    assert_eq!(state.active_seq_for(&current_nav), Some(seq_bob));
}

/// Legacy unsequenced `control_seq` (`None` and `Some(0)`) prefers active,
/// falls back to the most recent released entry on the same navigation (even
/// when a different `current_holder` is mid-capture), and falls back to
/// `current_holder` with `before: None` when no entry exists for `navigation`.
#[rstest]
#[case::omitted(None)]
#[case::zero(Some(0))]
fn resolve_person_answer_handles_legacy_unsequenced_payloads_and_navigation_reset(
    #[case] legacy_seq: Option<u64>,
) {
    let (_tx, rx) = watch::channel(Some("grant:g-42".to_owned()));
    let mut state = ControlState::new(rx);
    let nav_1 = nav("loader-1");
    let nav_2 = nav("loader-2");

    let s1 = carried_with("k", "nav1");
    let seq_1 = state.commit_active(nav_1.clone(), "grant:g-42".to_owned(), Some(s1.clone()));
    state.mark_released();
    let epoch_after_release = state.release_epoch();

    // After release while Bob is mid-retake capture, omitted `None` and
    // `Some(0)` both resolve to Alice's released entry on `nav_1`.
    let resolved =
        state.resolve_person_answer(&nav_1, legacy_seq, Some("grant:g-bob".to_owned()), true);
    assert_eq!(resolved.person.as_deref(), Some("grant:g-42"));
    assert_eq!(resolved.before, Some(s1));

    // Navigation reset clears `active` and `history` while keeping strictly
    // monotonic `seq` and `release_epoch`.
    state.reset_for_navigation(nav_2.clone());
    assert_eq!(state.active_seq_for(&nav_1), None);
    assert_eq!(state.active_seq_for(&nav_2), None);
    assert_eq!(state.release_epoch(), epoch_after_release);
    assert!(state.next_seq() > seq_1);

    // Positive `seq_1` from replaced `nav_1` fails closed on both `nav_1` and `nav_2`.
    let stale_old_nav =
        state.resolve_person_answer(&nav_1, Some(seq_1), Some("alice".to_owned()), true);
    assert_eq!(stale_old_nav.person, None);
    assert_eq!(stale_old_nav.before, None);

    let stale_new_nav =
        state.resolve_person_answer(&nav_2, Some(seq_1), Some("alice".to_owned()), true);
    assert_eq!(stale_new_nav.person, None);
    assert_eq!(stale_new_nav.before, None);

    // Unsequenced payload on `nav_2` with no committed entry falls back to
    // `current_holder` with `before: None`.
    let fallback = state.resolve_person_answer(&nav_2, legacy_seq, Some("alice".to_owned()), true);
    assert_eq!(fallback.person.as_deref(), Some("alice"));
    assert_eq!(fallback.before, None);
}

/// `advance_baseline` retries on epoch mismatch and fails closed with
/// `state: None` once `MAX_CONTROL_CAPTURE_ATTEMPTS` is exhausted while
/// preserving `holder`.
#[test]
fn advance_baseline_retries_on_epoch_mismatch_and_fails_closed_at_attempt_cap() {
    let (tx, rx) = watch::channel(Some("alice".to_owned()));
    let mut state = ControlState::new(rx);
    let current_nav = nav("loader-cap");

    let step_0 = state.advance_baseline(current_nav.clone(), "alice".to_owned(), None, 0);
    let BaselineStep::Capture { capture_epoch } = step_0 else {
        panic!("expected initial Capture step, got {step_0:?}");
    };

    // Simulate watch-coalesced ABA before capture finishes.
    tx.send_replace(None);
    tx.send_replace(Some("alice".to_owned()));
    let _ = state.observe_holder();

    // Stale capture with mismatched epoch is discarded and requests a retry
    // while under `MAX_CONTROL_CAPTURE_ATTEMPTS`.
    let step_retry = state.advance_baseline(
        current_nav.clone(),
        "alice".to_owned(),
        Some(PendingBaseline {
            navigation: current_nav.clone(),
            capture_epoch,
            state: Some(carried_with("stale", "1")),
        }),
        1,
    );
    assert!(matches!(step_retry, BaselineStep::Capture { .. }));

    // Exhausting `MAX_CONTROL_CAPTURE_ATTEMPTS` commits fail-closed `state: None`
    // while preserving `holder`.
    let step_cap = state.advance_baseline(
        current_nav.clone(),
        "alice".to_owned(),
        Some(PendingBaseline {
            navigation: current_nav.clone(),
            capture_epoch,
            state: Some(carried_with("stale", "2")),
        }),
        MAX_CONTROL_CAPTURE_ATTEMPTS,
    );
    let BaselineStep::Ready(seq) = step_cap else {
        panic!("expected fail-closed Ready at attempt cap, got {step_cap:?}");
    };
    let resolved = state.resolve_person_answer(&current_nav, Some(seq), None, true);
    assert_eq!(resolved.person.as_deref(), Some("alice"));
    assert_eq!(resolved.before, None);

    // Release-then-retake before `plan_release_command` locks: `observe_holder()`
    // sees `Some("bob")`, clears `active`, and bumps `release_epoch` so
    // `plan_release_command` skips stale `SET_CONTROL(false)` without calling
    // `mark_released()`.
    let epoch_before = state.release_epoch();
    tx.send_replace(None);
    tx.send_replace(Some("bob".to_owned()));
    assert_eq!(state.observe_holder().as_deref(), Some("bob"));
    assert!(!state.epoch_matches(epoch_before));
    assert_eq!(state.active_seq_for(&current_nav), None);
}

/// Regression for R7 B5 + B6:
/// - `stale_armed_contexts` + `commit_pending_handoff` identifies only frames
///   armed under an older epoch, assigns a fail-closed `state: None` pending
///   sequence attributed to the new holder without overwriting `active`, and
///   preserves the prior holder's immutable history entry.
/// - Checking `observe_holder().is_some()` BEFORE `mark_released()` leaves an
///   already-observed, already-committed new holder's `active` baseline
///   (including `state: None`) and `release_epoch` completely intact.
#[test]
fn pending_handoff_tracks_stale_armed_contexts_and_stale_release_preserves_committed_holder() {
    let (tx, rx) = watch::channel(Some("grant:g-alice".to_owned()));
    let mut state = ControlState::new(rx);
    let current_nav = nav("loader-b5-b6");
    let main_ctx = (TargetSession("sess-main".to_owned()), 91);
    let sub_ctx = (TargetSession("sess-main".to_owned()), 92);
    let live = vec![main_ctx.clone(), sub_ctx.clone()];

    // Alice commits baseline and arms main_ctx + sub_ctx at epoch 0.
    let alice_epoch = state.release_epoch();
    let alice_state = carried_with("stage", "alice");
    let s_alice = state.commit_active(
        current_nav.clone(),
        "grant:g-alice".to_owned(),
        Some(alice_state.clone()),
    );
    state.mark_armed(main_ctx.0.clone(), main_ctx.1, alice_epoch);
    state.mark_armed(sub_ctx.0.clone(), sub_ctx.1, alice_epoch);
    assert_eq!(
        state.stale_armed_contexts(&live, alice_epoch),
        Vec::<(TargetSession, i64)>::new()
    );

    // Partial release disarms main_ctx at release_epoch = 1, leaving sub_ctx armed at 0.
    state.mark_disarmed(&main_ctx.0, main_ctx.1, alice_epoch + 1);

    // Bob force-takes control: observe_holder clears Alice's active and bumps epoch.
    tx.send_replace(Some("grant:g-bob".to_owned()));
    assert_eq!(state.observe_holder().as_deref(), Some("grant:g-bob"));
    let bob_epoch = state.release_epoch();
    assert!(bob_epoch > alice_epoch);

    let stale_contexts = state.stale_armed_contexts(&live, bob_epoch);
    assert_eq!(stale_contexts, vec![sub_ctx.clone()]);

    let s_pending = state.commit_pending_handoff(current_nav.clone(), "grant:g-bob".to_owned());
    assert!(s_pending > s_alice);
    // `active` stays `None` so Bob's real baseline capture still proceeds.
    assert_eq!(state.active_seq_for(&current_nav), None);
    // N1: `commit_pending_handoff` does NOT pre-mark unsent frames before
    // `dispatch_control_command` actually completes `SET_CONTROL(true, s_pending)`.
    assert_eq!(
        state.stale_armed_contexts(&live, bob_epoch),
        vec![sub_ctx.clone()]
    );
    state.mark_armed(sub_ctx.0.clone(), sub_ctx.1, bob_epoch);
    assert_eq!(
        state.stale_armed_contexts(&live, bob_epoch),
        Vec::<(TargetSession, i64)>::new()
    );

    // Bob clicking during capture resolves `s_pending` -> Bob + fail-closed `before: None`;
    // Alice's queued `s_alice` still resolves -> Alice + `alice_state`.
    let bob_during_capture = state.resolve_person_answer(&current_nav, Some(s_pending), None, true);
    assert_eq!(bob_during_capture.person.as_deref(), Some("grant:g-bob"));
    assert_eq!(bob_during_capture.before, None);

    let alice_queued = state.resolve_person_answer(&current_nav, Some(s_alice), None, true);
    assert_eq!(alice_queued.person.as_deref(), Some("grant:g-alice"));
    assert_eq!(alice_queued.before, Some(alice_state));

    // B6: Bob commits a fail-closed `state: None` active baseline (e.g. from `begin()`).
    // A subsequent stale release check sees `observe_holder() == Some("grant:g-bob")`
    // (`changed == false`) and returns early WITHOUT calling `mark_released()`, leaving
    // Bob's `active_seq_for` and `release_epoch` untouched.
    let s_bob = state.commit_active(current_nav.clone(), "grant:g-bob".to_owned(), None);
    let stable_bob_epoch = state.release_epoch();
    let observed = state.observe_holder();
    assert_eq!(observed.as_deref(), Some("grant:g-bob"));
    assert_eq!(state.active_seq_for(&current_nav), Some(s_bob));
    assert_eq!(state.release_epoch(), stable_bob_epoch);
}
