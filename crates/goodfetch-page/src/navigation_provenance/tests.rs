//! Unit tests for the canonical C4 Provenance owner (`navigation_provenance`),
//! proving ADR 0140 Q4 per-navigation bounds, the misplaced-entry
//! counterexample, qualifying vs non-qualifying witnesses, ordered multi-frame
//! outcomes across Page reuse, non-runner actor separation, separate
//! Filter-list retry accounting, and `#4063` site-preference coordination.

use std::collections::BTreeMap;

use goodfetch_protocol::page::PageId;
use serde_json::json;

use super::*;

fn key(page: &str, loader: &str) -> NavigationKey {
    NavigationKey::new(PageId(page.to_owned()), loader)
}

#[test]
fn counterexample_moving_extra_entry_to_no_consent_nav_fails_at_same_aggregate_total() {
    // Three navigations:
    // - N1: no consent prompt (independent witness: false)
    // - N2: actual runner consent action (independent witness: true)
    // - N3: Filter-list retry, no consent prompt (independent witness: false)
    let n1 = key("page-1", "loader-1");
    let n2 = key("page-1", "loader-2");
    let n3 = key("page-1", "loader-3");
    let independent =
        BTreeMap::from([(n1.clone(), false), (n2.clone(), true), (n3.clone(), false)]);

    // Valid run: N1=1, N2=2 (1 ordinary + 1 consent_extra), N3=1 (+1 retry separate).
    // Aggregate C4 total = 4 across 3 navigations.
    let mut valid = BTreeMap::new();
    valid.insert(
        n1.clone(),
        NavigationRecord {
            ordinary_entries: 1,
            consent_extra_entries: 0,
            ..Default::default()
        },
    );
    valid.insert(
        n2.clone(),
        NavigationRecord {
            ordinary_entries: 1,
            consent_extra_entries: 1,
            witnesses: vec![RunnerInterventionWitness::DeliveredInput {
                frame_id: "main".to_owned(),
            }],
            ..Default::default()
        },
    );
    valid.insert(
        n3.clone(),
        NavigationRecord {
            ordinary_entries: 1,
            consent_extra_entries: 0,
            filter_list_retry_entries: 1,
            ..Default::default()
        },
    );
    let valid_aggregate: u64 = valid.values().map(NavigationRecord::total_c4_entries).sum();
    assert_eq!(valid_aggregate, 4);
    assert!(verify_records_q4(&valid, |k, _| independent[k]).is_ok());

    // Counterexample A: move N2's extra consent entry onto N1 (no consent prompt),
    // preserving the EXACT same aggregate C4 total (4 across 3 navigations)!
    let mut misplaced_consent = valid.clone();
    misplaced_consent
        .get_mut(&n2)
        .unwrap()
        .consent_extra_entries = 0;
    misplaced_consent
        .get_mut(&n1)
        .unwrap()
        .consent_extra_entries = 1;
    let misplaced_aggregate: u64 = misplaced_consent
        .values()
        .map(NavigationRecord::total_c4_entries)
        .sum();
    assert_eq!(
        misplaced_aggregate, valid_aggregate,
        "counterexample must preserve aggregate total"
    );
    let violations = verify_records_q4(&misplaced_consent, |k, _| independent[k])
        .expect_err("moving extra entry to no-consent navigation MUST fail Q4");
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].key, n1);
    assert!(!violations[0].consent_acted);

    // Counterexample B: plant an extra ordinary entry on N1 while keeping N2 at 1
    // (same aggregate total 4 across 3 navigations).
    let mut misplaced_ordinary = valid;
    misplaced_ordinary
        .get_mut(&n2)
        .unwrap()
        .consent_extra_entries = 0;
    misplaced_ordinary.get_mut(&n1).unwrap().ordinary_entries = 2;
    assert_eq!(
        misplaced_ordinary
            .values()
            .map(NavigationRecord::total_c4_entries)
            .sum::<u64>(),
        valid_aggregate
    );
    let violations = verify_records_q4(&misplaced_ordinary, |k, _| independent[k])
        .expect_err("extra ordinary entry on no-consent navigation MUST fail Q4");
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].key, n1);
}

#[test]
fn qualifying_vs_non_qualifying_witnesses_and_sheet_and_snippet_classifiers() {
    // Final hide CSS vs temporary opacity pre-hide / empty sheet.
    assert!(!is_final_hide_sheet(""));
    assert!(!is_final_hide_sheet("   \n  "));
    assert!(!is_final_hide_sheet(
        "#banner { opacity: 0 !important; z-index: -1 !important; pointer-events: none !important; }"
    ));
    assert!(!is_final_hide_sheet("#banner { opacity: 0; }"));
    assert!(is_final_hide_sheet(
        "#notice { display: none !important; z-index: -1 !important; pointer-events: none !important; }"
    ));
    assert!(is_final_hide_sheet(
        "#banner { opacity: 0 !important; }\n#notice { display: none !important; }"
    ));
    assert!(is_final_hide_sheet(
        "#notice { visibility: hidden !important; }"
    ));

    // Vendor state-changing main-world snippets vs read-only detection snippets.
    assert!(is_vendor_state_changing_snippet("EVAL_COOKIEBOT_3"));
    assert!(is_vendor_state_changing_snippet("EVAL_DIDOMI_OPT_OUT"));
    assert!(is_vendor_state_changing_snippet("EVAL_USERCENTRICS_API_2"));
    assert!(is_vendor_state_changing_snippet(
        "EVAL_CONSENTMANAGER_NCMP_REJECT"
    ));
    assert!(!is_vendor_state_changing_snippet("EVAL_COOKIEBOT_1"));
    assert!(!is_vendor_state_changing_snippet("EVAL_COOKIEBOT_2"));
    assert!(!is_vendor_state_changing_snippet("EVAL_COOKIEBOT_5"));
    assert!(!is_vendor_state_changing_snippet("EVAL_DIDOMI_TEST"));
    assert!(!is_vendor_state_changing_snippet("EVAL_OSANO_DETECT"));
    assert!(!is_vendor_state_changing_snippet("EVAL_KLARO_OPEN_POPUP"));

    // EffectiveFinalHide qualifies for +1 allowance but NEVER proves visitor choice.
    let ledger = NavigationProvenance::new();
    let hide_nav = key("p1", "l-hide");
    ledger.record_witness(
        &hide_nav,
        RunnerInterventionWitness::EffectiveFinalHide {
            frame_id: "main".to_owned(),
        },
    );
    let decision = ledger.record_consent_outcome(
        &hide_nav,
        "main".to_owned(),
        "https://example.test/notice".to_owned(),
        ConsentOutcomeKind::Hidden,
        "heuristic".to_owned(),
        ConsentVerification::Unknown,
    );
    assert_eq!(decision.slot, Some(ProvenanceSlot::ConsentExtra));
    assert!(decision.witnessed_intervention);
    assert!(
        !decision.proves_visitor_choice,
        "effective final hide must NEVER prove visitor choice"
    );
    let snap = ledger.snapshot();
    assert!(!snap[&hide_nav].proves_visitor_choice());

    // DeliveredInput qualifies and proves visitor choice when paired with Refused.
    let click_nav = key("p1", "l-click");
    ledger.record_witness(
        &click_nav,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );
    let click_decision = ledger.record_consent_outcome(
        &click_nav,
        "main".to_owned(),
        "https://example.test/onetrust".to_owned(),
        ConsentOutcomeKind::Refused,
        "Onetrust".to_owned(),
        ConsentVerification::Verified,
    );
    assert_eq!(click_decision.slot, Some(ProvenanceSlot::ConsentExtra));
    assert!(click_decision.proves_visitor_choice);

    // VendorStateChange qualifies without click input.
    let vendor_nav = key("p1", "l-vendor");
    ledger.record_witness(
        &vendor_nav,
        RunnerInterventionWitness::VendorStateChange {
            frame_id: "main".to_owned(),
            detail: "EVAL_COOKIEBOT_3".to_owned(),
        },
    );
    let vendor_decision = ledger.record_consent_outcome(
        &vendor_nav,
        "main".to_owned(),
        "https://example.test/cookiebot".to_owned(),
        ConsentOutcomeKind::Refused,
        "Cybotcookiebot".to_owned(),
        ConsentVerification::Verified,
    );
    assert_eq!(vendor_decision.slot, Some(ProvenanceSlot::ConsentExtra));
    assert!(vendor_decision.proves_visitor_choice);
}

#[test]
fn multi_frame_ordered_outcomes_failed_then_hidden_and_multiple_interventions_cap_at_one_extra() {
    let ledger = NavigationProvenance::new();
    let nav = key("page-reused", "loader-doc-1");

    // Built-in detector defers when prompt detected.
    ledger.defer_ordinary(
        &nav,
        DeferredOrdinary {
            session_id: "s1".to_owned(),
            url: "https://example.test/".to_owned(),
            verdict: "passed",
        },
    );

    // Frame 1: refusal attempt failed with no qualifying witness -> claims Ordinary slot.
    let d1 = ledger.record_consent_outcome(
        &nav,
        "frame-1".to_owned(),
        "https://iframe.test/cmp".to_owned(),
        ConsentOutcomeKind::Failed,
        "heuristic".to_owned(),
        ConsentVerification::Unverified,
    );
    assert_eq!(d1.slot, Some(ProvenanceSlot::Ordinary));
    assert!(!d1.witnessed_intervention);

    // Frame 2: runner falls back to effective final hide -> claims ConsentExtra slot.
    ledger.record_witness(
        &nav,
        RunnerInterventionWitness::EffectiveFinalHide {
            frame_id: "frame-2".to_owned(),
        },
    );
    let d2 = ledger.record_consent_outcome(
        &nav,
        "frame-2".to_owned(),
        "https://example.test/".to_owned(),
        ConsentOutcomeKind::Hidden,
        "heuristic".to_owned(),
        ConsentVerification::Unknown,
    );
    assert_eq!(d2.slot, Some(ProvenanceSlot::ConsentExtra));
    assert!(!d2.proves_visitor_choice);
    assert_eq!(d2.ordered_outcomes.len(), 2);
    assert_eq!(d2.ordered_outcomes[0].outcome, ConsentOutcomeKind::Failed);
    assert_eq!(d2.ordered_outcomes[1].outcome, ConsentOutcomeKind::Hidden);

    // Frame 3: another runner intervention on the SAME navigation -> retained in
    // ordered outcomes, but MUST NOT emit a second extra C4 entry.
    ledger.record_witness(
        &nav,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "frame-3".to_owned(),
        },
    );
    let d3 = ledger.record_consent_outcome(
        &nav,
        "frame-3".to_owned(),
        "https://frame3.test/cmp".to_owned(),
        ConsentOutcomeKind::Refused,
        "Onetrust".to_owned(),
        ConsentVerification::Verified,
    );
    assert_eq!(
        d3.slot, None,
        "multiple interventions on one navigation still admit at most one extra entry"
    );
    assert_eq!(d3.ordered_outcomes.len(), 3);

    // Flushing deferred built-in emits nothing because Ordinary slot was already claimed.
    assert!(ledger.flush_deferred_ordinary(&nav).is_none());

    // Reusing the same Page for a new document (`loader-doc-2`) has isolated state.
    let next_nav = key("page-reused", "loader-doc-2");
    assert!(ledger.claim_ordinary(&next_nav).is_some());
    let snap = ledger.snapshot();
    assert_eq!(snap[&nav].ordinary_entries, 1);
    assert_eq!(snap[&nav].consent_extra_entries, 1);
    assert_eq!(snap[&next_nav].ordinary_entries, 1);
    assert_eq!(snap[&next_nav].consent_extra_entries, 0);
    assert!(snap[&next_nav].outcomes.is_empty());
    assert!(ledger.verify_q4().is_ok());
}

#[test]
fn passive_multi_frame_and_non_runner_actors_grant_zero_extra_allowance() {
    let ledger = NavigationProvenance::new();
    let nav = key("p1", "l-passive");

    // Non-runner actors recorded on the navigation must NOT grant runner consent allowance.
    for (actor, kind) in [
        (ProvenanceActor::Person, "accepted_by_person"),
        (ProvenanceActor::GuardLift, "guard_lift"),
        (ProvenanceActor::OrdinaryFiltering, "page_blocking"),
        (ProvenanceActor::DecisionProvider, "decision_provider"),
        (ProvenanceActor::AgentEffect, "agent_effect"),
    ] {
        ledger.record_non_runner(
            &nav,
            NonRunnerEvent {
                actor,
                kind: kind.to_owned(),
                detail: None,
            },
        );
    }

    // Main frame + subframe both report passive Left under detect mode.
    let first = ledger.record_consent_outcome(
        &nav,
        "main".to_owned(),
        "https://example.test/".to_owned(),
        ConsentOutcomeKind::Left,
        "Onetrust".to_owned(),
        ConsentVerification::Unknown,
    );
    let second = ledger.record_consent_outcome(
        &nav,
        "subframe".to_owned(),
        "https://frame.test/".to_owned(),
        ConsentOutcomeKind::Wall,
        "heuristic".to_owned(),
        ConsentVerification::Unknown,
    );
    assert_eq!(first.slot, Some(ProvenanceSlot::Ordinary));
    assert_eq!(second.slot, None);

    let snap = ledger.snapshot();
    let record = &snap[&nav];
    assert!(!record.consent_acted());
    assert_eq!(record.ordinary_entries, 1);
    assert_eq!(record.consent_extra_entries, 0);
    assert_eq!(record.outcomes.len(), 2);
    assert_eq!(record.non_runner_events.len(), 5);
    assert!(ledger.verify_q4().is_ok());
}

#[test]
fn site_preferences_attach_to_ordinary_entry_without_duplicating_event() {
    let ledger = NavigationProvenance::new();
    let nav = key("p1", "l-prefs");
    ledger.attach_site_preferences(
        &nav,
        SitePreferencesNote {
            purpose: Some("ai-input".to_owned()),
            content_usage: Some("ai=n".to_owned()),
            tdm_reservation: Some("1".to_owned()),
        },
    );
    let prefs = ledger
        .claim_ordinary(&nav)
        .expect("ordinary slot granted once");
    assert!(ledger.claim_ordinary(&nav).is_none());
    let entry = build_weakly_checked_entry(
        &nav,
        &DeferredOrdinary {
            session_id: "s1".to_owned(),
            url: "https://example.test/".to_owned(),
            verdict: "passed",
        },
        prefs.as_ref(),
    );
    assert_eq!(entry["site_preferences"]["purpose"], json!("ai-input"));
    assert_eq!(entry["site_preferences"]["content_usage"], json!("ai=n"));
    assert_eq!(entry["site_preferences"]["tdm_reservation"], json!("1"));
    assert_eq!(ledger.snapshot()[&nav].total_c4_entries(), 1);
}

#[test]
fn parse_provenance_entries_separates_retries_and_catches_misplaced_entry() {
    let entries = vec![
        json!({
            "action": "page_weakly_checked",
            "page_id": "p1",
            "loader_id": "l1",
            "verdict": "passed",
            "slot": "ordinary",
        }),
        json!({
            "action": "page_weakly_checked",
            "page_id": "p1",
            "loader_id": "l2",
            "verdict": "passed",
            "slot": "ordinary",
        }),
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l2",
            "actor": "runner",
            "answer": "hidden",
            "slot": "consent_extra",
        }),
        json!({
            "action": "blocking_off",
            "page_id": "p1",
            "loader_id": "l3",
            "reason": "challenge",
            "learned": false,
        }),
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l1",
            "actor": "person",
            "answer": "accepted_by_person",
        }),
    ];
    let parsed = parse_provenance_entries(&entries);
    assert_eq!(parsed.total_c4_entries, 3);
    assert_eq!(parsed.total_filter_list_retries, 1);
    assert_eq!(parsed.total_non_runner_entries, 1);
    assert!(
        verify_records_q4(&parsed.by_navigation, |k, _| k.loader_id == "l2").is_ok(),
        "valid run with independent witness on l2 must pass"
    );
    // If independent witness says l2 did NOT act (only l1 acted), check must fail on l2!
    let err = verify_records_q4(&parsed.by_navigation, |k, _| k.loader_id == "l1")
        .expect_err("extra entry on l2 without independent witness must fail");
    assert_eq!(err[0].key.loader_id, "l2");
}
