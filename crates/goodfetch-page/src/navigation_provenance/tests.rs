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
    // Final hide CSS vs temporary opacity pre-hide, scroll-unlock, comments,
    // empty declarations, and non-hiding styles (strict positive allowlist).
    assert!(!is_final_hide_sheet(""));
    assert!(!is_final_hide_sheet("   \n  "));
    assert!(!is_final_hide_sheet(
        "#banner { opacity: 0 !important; z-index: -1 !important; pointer-events: none !important; }"
    ));
    assert!(!is_final_hide_sheet("#banner { opacity: 0; }"));
    assert!(!is_final_hide_sheet(
        "html.sp-message-open body { overflow: auto !important; position: static !important; }"
    ));
    assert!(!is_final_hide_sheet(
        "#b { /* display: none !important; */ }"
    ));
    assert!(!is_final_hide_sheet("#b { /* comment */ }"));
    assert!(!is_final_hide_sheet("#b { ; }"));
    assert!(!is_final_hide_sheet(
        "#b { /* pre */ opacity: 0 !important; }"
    ));
    assert!(!is_final_hide_sheet("#b { color: red; }"));
    assert!(!is_final_hide_sheet("{ display: none !important; }"));
    assert!(!is_final_hide_sheet("#b { /* unclosed display: none; }"));
    assert!(is_final_hide_sheet(
        "#notice { display: none !important; z-index: -1 !important; pointer-events: none !important; }"
    ));
    assert!(is_final_hide_sheet(
        "#banner { opacity: 0 !important; }\n#notice { display: none !important; }"
    ));
    assert!(is_final_hide_sheet(
        "#notice { visibility: hidden !important; }"
    ));
    assert!(is_final_hide_sheet(
        "#notice { /* c */ display /* c */ : /* c */ none ! important; }"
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
    assert_eq!(snap[&next_nav].outcomes, []);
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
            purpose: Some(Purpose::AiInput),
            content_usage: BTreeMap::from([("ai-use".to_owned(), false)]),
            tdm_reservation: Some(TdmReservation::Reserved),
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
    assert_eq!(
        entry["site_preferences"]["content_usage"],
        json!({ "ai-use": false })
    );
    assert_eq!(
        entry["site_preferences"]["tdm_reservation"],
        json!("reserved")
    );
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

#[test]
fn bounded_ledger_evicts_settled_records_and_prunes_closed_pages() {
    let ledger = NavigationProvenance::new();
    let page_a = PageId("page-a".to_owned());
    let page_b = PageId("page-b".to_owned());

    for i in 0..(MAX_RECORDS_PER_PAGE + 10) {
        let nav = NavigationKey::new(page_a.clone(), format!("loader-{i:03}"));
        assert!(ledger.claim_ordinary(&nav).is_some());
    }
    let b_nav = NavigationKey::new(page_b.clone(), "loader-b1");
    ledger.defer_ordinary(
        &b_nav,
        DeferredOrdinary {
            session_id: "s1".to_owned(),
            url: "https://example.test/b".to_owned(),
            verdict: "passed",
        },
    );

    let snap = ledger.snapshot();
    let page_a_count = snap.keys().filter(|k| k.page_id == page_a).count();
    assert_eq!(
        page_a_count, MAX_RECORDS_PER_PAGE,
        "per-page ledger must stay bounded at MAX_RECORDS_PER_PAGE"
    );
    assert!(
        snap.contains_key(&NavigationKey::new(
            page_a.clone(),
            format!("loader-{:03}", MAX_RECORDS_PER_PAGE + 9)
        )),
        "most recent navigation on page_a must be retained for late prompts"
    );

    // Range-scoped flush_deferred_for_page flushes only page_b.
    assert_eq!(ledger.flush_deferred_for_page(&page_a).len(), 0);
    let flushed_b = ledger.flush_deferred_for_page(&page_b);
    assert_eq!(flushed_b.len(), 1);
    assert_eq!(flushed_b[0].0, b_nav);

    // Pruning page_a removes only page_a records and leaves page_b intact.
    ledger.prune_page(&page_a);
    let after_prune = ledger.snapshot();
    assert!(after_prune.keys().all(|k| k.page_id != page_a));
    assert!(after_prune.contains_key(&b_nav));
}

#[test]
fn frame_scoped_choice_witness_failed_then_hidden_and_passive_site_prefs() {
    let ledger = NavigationProvenance::new();

    // 1. Choice witness in frame-a must NOT prove visitor choice for an unwitnessed
    //    Refused outcome in frame-b.
    let cross = key("p1", "l-cross");
    ledger.record_witness(
        &cross,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "frame-a".to_owned(),
        },
    );
    let cross_decision = ledger.record_consent_outcome(
        &cross,
        "frame-b".to_owned(),
        "https://frame-b.test/".to_owned(),
        ConsentOutcomeKind::Refused,
        "Onetrust".to_owned(),
        ConsentVerification::Verified,
    );
    assert!(
        !cross_decision.proves_visitor_choice,
        "DeliveredInput in frame-a must not bleed proves_visitor_choice into frame-b"
    );
    assert!(!ledger.snapshot()[&cross].proves_visitor_choice());

    // 2. Landed click -> Action::Failed -> EffectiveFinalHide -> Action::Hidden
    //    must record Hidden in ConsentExtra (never drop Hidden) both when
    //    Ordinary was deferred (0) and when Ordinary was already claimed (1).
    for (loader, pre_claim_ordinary) in [("l-fall-0", false), ("l-fall-1", true)] {
        let nav = key("p1", loader);
        if pre_claim_ordinary {
            assert!(ledger.claim_ordinary(&nav).is_some());
        } else {
            ledger.defer_ordinary(
                &nav,
                DeferredOrdinary {
                    session_id: "s1".to_owned(),
                    url: "https://example.test/".to_owned(),
                    verdict: "passed",
                },
            );
        }
        ledger.record_witness(
            &nav,
            RunnerInterventionWitness::DeliveredInput {
                frame_id: "main".to_owned(),
            },
        );
        let d_failed = ledger.record_consent_outcome(
            &nav,
            "main".to_owned(),
            "https://example.test/".to_owned(),
            ConsentOutcomeKind::Failed,
            "Onetrust".to_owned(),
            ConsentVerification::Unverified,
        );
        assert_eq!(
            d_failed.slot,
            if pre_claim_ordinary {
                None
            } else {
                Some(ProvenanceSlot::Ordinary)
            },
            "Failed must not burn ConsentExtra slot (pre_claim_ordinary={pre_claim_ordinary})"
        );
        ledger.record_witness(
            &nav,
            RunnerInterventionWitness::EffectiveFinalHide {
                frame_id: "main".to_owned(),
            },
        );
        let d_hidden = ledger.record_consent_outcome(
            &nav,
            "main".to_owned(),
            "https://example.test/".to_owned(),
            ConsentOutcomeKind::Hidden,
            "heuristic".to_owned(),
            ConsentVerification::Unknown,
        );
        assert_eq!(
            d_hidden.slot,
            Some(ProvenanceSlot::ConsentExtra),
            "Hidden fallback must claim ConsentExtra rather than being dropped"
        );
        assert_eq!(d_hidden.ordered_outcomes.len(), 2);
        assert_eq!(
            d_hidden.ordered_outcomes[0].outcome,
            ConsentOutcomeKind::Failed
        );
        assert_eq!(
            d_hidden.ordered_outcomes[1].outcome,
            ConsentOutcomeKind::Hidden
        );
        assert!(ledger.verify_q4().is_ok());
    }

    // 3. Passive Ordinary consent decision forwards attached site_preferences.
    // 4. revoke_final_hide removes EffectiveFinalHide only for the target frame.
}

#[test]
fn passive_ordinary_forwards_site_prefs_and_revoke_final_hide_clears_witness() {
    let ledger = NavigationProvenance::new();
    let passive = key("p1", "l-passive-prefs");
    let note = SitePreferencesNote {
        purpose: Some(Purpose::AiInput),
        content_usage: BTreeMap::from([("ai-use".to_owned(), false)]),
        tdm_reservation: Some(TdmReservation::Reserved),
    };
    ledger.attach_site_preferences(&passive, note.clone());
    let d_passive = ledger.record_consent_outcome(
        &passive,
        "main".to_owned(),
        "https://example.test/".to_owned(),
        ConsentOutcomeKind::Left,
        "Onetrust".to_owned(),
        ConsentVerification::Unknown,
    );
    assert_eq!(d_passive.slot, Some(ProvenanceSlot::Ordinary));
    assert_eq!(d_passive.site_preferences, Some(note));

    let revoked = key("p1", "l-revoke");
    ledger.record_witness(
        &revoked,
        RunnerInterventionWitness::EffectiveFinalHide {
            frame_id: "main".to_owned(),
        },
    );
    ledger.revoke_final_hide(&revoked, "main");
    assert!(!ledger.snapshot()[&revoked].consent_acted());
}

#[test]
fn parse_provenance_entries_preserves_distinct_non_runner_actors() {
    let entries = vec![
        json!({ "action": "consent", "page_id": "p1", "loader_id": "l1", "actor": "person", "answer": "accepted_by_person" }),
        json!({ "action": "consent", "page_id": "p1", "loader_id": "l1", "actor": "guard_lift", "answer": "guard_lift" }),
        json!({ "action": "consent", "page_id": "p1", "loader_id": "l1", "actor": "ordinary_filtering", "answer": "filter" }),
        json!({ "action": "consent", "page_id": "p1", "loader_id": "l1", "actor": "decision_provider", "answer": "decide" }),
        json!({ "action": "consent", "page_id": "p1", "loader_id": "l1", "actor": "agent_effect", "answer": "effect" }),
    ];
    let parsed = parse_provenance_entries(&entries);
    let actors: Vec<ProvenanceActor> = parsed.by_navigation[&key("p1", "l1")]
        .non_runner_events
        .iter()
        .map(|e| e.actor)
        .collect();
    assert_eq!(
        actors,
        vec![
            ProvenanceActor::Person,
            ProvenanceActor::GuardLift,
            ProvenanceActor::OrdinaryFiltering,
            ProvenanceActor::DecisionProvider,
            ProvenanceActor::AgentEffect,
        ]
    );
}

#[test]
fn vendor_state_changing_snippets_stay_in_sync_with_snippets_toml() {
    const SNIPPETS_TOML: &str =
        include_str!("../../../goodfetch-clean-up-rules/consent/snippets.toml");
    // Every `World::Main` snippet in `snippets.toml` that is strictly read-only
    // (detection, readiness, or status checks). Adding a new `World::Main`
    // snippet to `snippets.toml` MUST either classify it as mutating in
    // `is_vendor_state_changing_snippet` or explicitly list it here.
    const READ_ONLY_MAIN_SNIPPETS: &[&str] = &[
        "EVAL_AYLO_COOKIE_MANAGER_READY",
        "EVAL_BAHN_TEST",
        "EVAL_BIGCOMMERCE_CONSENT_MANAGER_DETECT",
        "EVAL_CONSENTMANAGER_1",
        "EVAL_CONSENTMANAGER_2",
        "EVAL_CONSENTMANAGER_5",
        "EVAL_COOKIEALERT_2",
        "EVAL_COOKIEBOT_1",
        "EVAL_COOKIEBOT_2",
        "EVAL_COOKIEBOT_4",
        "EVAL_COOKIEBOT_5",
        "EVAL_COOKIE_LAW_INFO_DETECT",
        "EVAL_DIDOMI_TEST",
        "EVAL_FIDES_DETECT_POPUP",
        "EVAL_GDPR_LEGAL_COOKIE_DETECT_CMP",
        "EVAL_GDPR_LEGAL_COOKIE_TEST",
        "EVAL_KLARO_1",
        "EVAL_KLARO_OPEN_POPUP",
        "EVAL_ONETRUST_1",
        "EVAL_OSANO_DETECT",
        "EVAL_TEALIUM_0",
        "EVAL_TEALIUM_3",
        "EVAL_TEALIUM_DONOTSELL_CHECK",
        "EVAL_TESTCMP_0",
        "EVAL_TESTCMP_COSMETIC_0",
        "EVAL_TRUSTARC_FRAME_GTM",
        "EVAL_TRUSTARC_FRAME_TEST",
        "EVAL_TRUSTARC_TOP",
        "EVAL_USERCENTRICS_API_0",
        "EVAL_USERCENTRICS_API_1",
        "EVAL_USERCENTRICS_API_4",
        "EVAL_USERCENTRICS_API_5",
        "EVAL_USERCENTRICS_API_6",
    ];

    let mut main_snippets = std::collections::BTreeSet::new();
    let mut non_main_snippets = std::collections::BTreeSet::new();
    for line in SNIPPETS_TOML.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('[') {
            continue;
        }
        let Some((name, world)) = trimmed.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let world = world.trim().trim_matches('"');
        if world == "main" {
            main_snippets.insert(name);
        } else {
            non_main_snippets.insert(name);
        }
    }

    let read_only_set: std::collections::BTreeSet<&str> =
        READ_ONLY_MAIN_SNIPPETS.iter().copied().collect();
    for snippet in &non_main_snippets {
        assert!(
            !is_vendor_state_changing_snippet(snippet),
            "non-main snippet {snippet} must not be classified as vendor state-changing"
        );
    }
    for snippet in &read_only_set {
        assert!(
            main_snippets.contains(snippet),
            "read-only list contains stale snippet {snippet} not marked main in snippets.toml"
        );
        assert!(
            !is_vendor_state_changing_snippet(snippet),
            "snippet {snippet} cannot be both read-only and state-changing"
        );
    }
    for snippet in &main_snippets {
        assert!(
            is_vendor_state_changing_snippet(snippet) || read_only_set.contains(snippet),
            "new main-world snippet {snippet} in snippets.toml must be classified as state-changing or read-only"
        );
    }
}

#[test]
fn trace_provenance_with_skips_closure_when_provenance_log_is_off() {
    let env = goodfetch_test_support::TestEnv::new();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime builds");
    rt.block_on(async {
        let owner = Arc::new(goodfetch_engine::tasks::TaskOwner::root(
            goodfetch_engine::tasks::BlockingPolicy::Inline,
        ));
        let work = goodfetch_counted_work::CountedWork::default();
        let mask =
            goodfetch_engine::mask::Masks::new().for_run(goodfetch_engine::mask::Redaction::On);
        let trace = goodfetch_engine::run_trace::RunTrace::new(
            owner,
            env.folder(),
            mask,
            work.clone(),
            false,
        );
        assert!(!trace.logs_provenance());
        let mut invoked = false;
        crate::trace::provenance_with(&trace, || {
            invoked = true;
            json!({ "action": "should_never_build" })
        })
        .await;
        assert!(
            !invoked,
            "lazy provenance_with closure must never run when provenance.log is off"
        );
        assert_eq!(
            work.read(goodfetch_counted_work::Row::RunTraceFormattingOff),
            0
        );
        assert_eq!(work.read(goodfetch_counted_work::Row::RunTraceFileOpens), 0);
        assert_eq!(work.read(goodfetch_counted_work::Row::RunTraceSpawns), 0);
    });
}

#[test]
fn is_final_hide_sheet_handles_all_adversarial_css_cases() {
    // 1. String literal containing `; display: none;` must NOT match.
    assert!(!is_final_hide_sheet(
        r#"#banner::after { content: "x; display: none; y"; }"#
    ));
    assert!(!is_final_hide_sheet(
        r"#banner::after { content: 'a\'; display: none; '; }"
    ));
    // 2. `/*` inside a string literal must NOT swallow the rest of the sheet.
    assert!(is_final_hide_sheet(
        r#"#banner::before { content: "/*"; } #cookie { display: none !important; }"#
    ));
    // 3. `@media screen` / `@media all` / feature queries MUST be entered.
    assert!(is_final_hide_sheet(
        "@media screen { #cookie { display: none !important; } }"
    ));
    assert!(is_final_hide_sheet(
        "@media all and (min-width: 0px) { @media screen { #cookie { display: none; } } }"
    ));
    assert!(is_final_hide_sheet(
        "@media print, screen { #cookie { display: none !important; } }"
    ));
    assert!(is_final_hide_sheet(
        "@media not print { #cookie { display: none !important; } }"
    ));
    // 4. `@media print` / `@media speech` / `@media not screen` must be skipped.
    assert!(!is_final_hide_sheet(
        "@media print { #cookie { color: red; display: none !important; } }"
    ));
    assert!(!is_final_hide_sheet(
        "@media speech { #cookie { display: none !important; } }"
    ));
    assert!(!is_final_hide_sheet(
        "@media only print { #cookie { display: none !important; } }"
    ));
    assert!(!is_final_hide_sheet(
        "@media not screen { #cookie { display: none !important; } }"
    ));
    assert!(!is_final_hide_sheet(
        "@media not all { #cookie { display: none !important; } }"
    ));
    // 5. Invalid priority tokens (`!bogus`, `!important extra`, `!`) must be rejected.
    assert!(!is_final_hide_sheet("#banner { display: none !bogus; }"));
    assert!(!is_final_hide_sheet(
        "#banner { display: none !important extra; }"
    ));
    assert!(!is_final_hide_sheet("#banner { visibility: hidden !; }"));
    // 6. Same-rule override on visibility must return false.
    assert!(!is_final_hide_sheet(
        "#banner { visibility: hidden; visibility: visible !important; }"
    ));
    // 7. Same-rule override on display must return false; `!important` wins over
    //    later normal declarations and is overridden by later `!important`.
    assert!(!is_final_hide_sheet(
        "#banner { display: none; display: block; }"
    ));
    assert!(is_final_hide_sheet(
        "#banner { display: none !important; display: block; }"
    ));
    assert!(!is_final_hide_sheet(
        "#banner { display: none !important; display: block !important; }"
    ));
    assert!(is_final_hide_sheet(
        "#banner { display: none; display: block !bogus; }"
    ));
}

#[test]
fn ordered_final_hide_witness_ignores_stale_out_of_order_updates() {
    let ledger = NavigationProvenance::new();
    let nav = key("p1", "l-order");

    // Order 2 applies EffectiveFinalHide first; stale order 1 clear must NOT revoke it.
    ledger.apply_final_hide_witness(&nav, "main", Some(2), true);
    ledger.apply_final_hide_witness(&nav, "main", Some(1), false);
    assert!(
        ledger.snapshot()[&nav].consent_acted(),
        "stale order=1 clear must not revoke newer order=2 EffectiveFinalHide"
    );

    // Order 3 clears it cleanly; stale order 2 hide returning late must NOT resurrect it.
    ledger.apply_final_hide_witness(&nav, "main", Some(3), false);
    assert!(!ledger.snapshot()[&nav].consent_acted());
    ledger.apply_final_hide_witness(&nav, "main", Some(2), true);
    assert!(
        !ledger.snapshot()[&nav].consent_acted(),
        "stale order=2 hide must not overwrite newer order=3 clear"
    );
}

#[test]
fn evict_run_excess_preserves_active_pending_ordinary_past_run_cap() {
    let ledger = NavigationProvenance::new();
    let active = key("page-active", "loader-active");
    ledger.defer_ordinary(
        &active,
        DeferredOrdinary {
            session_id: "s-active".to_owned(),
            url: "https://example.test/active".to_owned(),
            verdict: "passed",
        },
    );
    ledger.record_witness(
        &active,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );

    // Insert more than MAX_RECORDS_PER_RUN settled navigations across other pages.
    for i in 0..(MAX_RECORDS_PER_RUN + 64) {
        let settled = key(&format!("page-other-{i}"), "loader-settled");
        assert!(ledger.claim_ordinary(&settled).is_some());
    }

    let snap = ledger.snapshot();
    assert!(
        snap.len() <= MAX_RECORDS_PER_RUN,
        "ledger must remain bounded at MAX_RECORDS_PER_RUN"
    );
    assert!(
        snap.contains_key(&active),
        "active pending_ordinary navigation must not be evicted by settled keys"
    );
    assert!(snap[&active].consent_acted());
    assert!(
        ledger.flush_deferred_ordinary(&active).is_some(),
        "deferred ordinary on active navigation must still flush intact"
    );
}

#[test]
fn late_witnessed_failed_without_fallback_flushes_into_consent_extra() {
    let ledger = NavigationProvenance::new();
    let nav = key("p1", "l-late-fail");

    // Ordinary already claimed by built-in detector before late prompt arrives.
    assert!(ledger.claim_ordinary(&nav).is_some());
    ledger.record_witness(
        &nav,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );
    let d_failed = ledger.record_consent_outcome(
        &nav,
        "main".to_owned(),
        "https://example.test/late".to_owned(),
        ConsentOutcomeKind::Failed,
        "Onetrust".to_owned(),
        ConsentVerification::Unverified,
    );
    // Does not burn ConsentExtra immediately so a fallback could still claim it.
    assert_eq!(d_failed.slot, None);
    assert!(d_failed.witnessed_intervention);

    // No fallback arrived before settle: flush emits Failed in ConsentExtra.
    let flushed = ledger
        .flush_pending_failed(&nav)
        .expect("witnessed Failed with no fallback must flush into ConsentExtra");
    assert!(
        ledger.flush_pending_failed(&nav).is_none(),
        "flushed pending Failed must emit at most once"
    );
    let entry = build_flushed_failed_consent_entry(&nav, &flushed);
    assert_eq!(entry["action"], json!("consent"));
    assert_eq!(entry["answer"], json!("failed"));
    assert_eq!(entry["slot"], json!("consent_extra"));
    assert_eq!(entry["witnessed_intervention"], json!(true));
    assert_eq!(entry["proves_visitor_choice"], json!(false));

    let snap = ledger.snapshot();
    assert_eq!(snap[&nav].ordinary_entries, 1);
    assert_eq!(snap[&nav].consent_extra_entries, 1);
    assert!(ledger.verify_q4().is_ok());

    // When a fallback DOES follow Failed, flush_pending_failed emits nothing extra.
    let nav_fb = key("p1", "l-late-fail-fb");
    assert!(ledger.claim_ordinary(&nav_fb).is_some());
    ledger.record_witness(
        &nav_fb,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );
    assert_eq!(
        ledger
            .record_consent_outcome(
                &nav_fb,
                "main".to_owned(),
                "https://example.test/late-fb".to_owned(),
                ConsentOutcomeKind::Failed,
                "Onetrust".to_owned(),
                ConsentVerification::Unverified,
            )
            .slot,
        None
    );
    let d_hidden = ledger.record_consent_outcome(
        &nav_fb,
        "main".to_owned(),
        "https://example.test/late-fb".to_owned(),
        ConsentOutcomeKind::Hidden,
        "heuristic".to_owned(),
        ConsentVerification::Unknown,
    );
    assert_eq!(d_hidden.slot, Some(ProvenanceSlot::ConsentExtra));
    assert!(ledger.flush_pending_failed(&nav_fb).is_none());
    assert!(ledger.verify_q4().is_ok());
}

#[test]
fn is_final_hide_sheet_caps_nested_at_rule_recursion_depth() {
    let build_nested = |depth: usize, inner: &str| {
        let mut css = String::new();
        for _ in 0..depth {
            css.push_str("@media screen { ");
        }
        css.push_str(inner);
        for _ in 0..depth {
            css.push_str(" }");
        }
        css
    };

    // Within cap (depth 32) still parses normally.
    assert!(is_final_hide_sheet(&build_nested(
        32,
        "#cookie { display: none !important; }"
    )));
    // Past cap (depth 33 and deep nesting 256) skips safely without recursing or overflowing.
    assert!(!is_final_hide_sheet(&build_nested(
        33,
        "#cookie { display: none !important; }"
    )));
    assert!(!is_final_hide_sheet(&build_nested(
        256,
        "#cookie { display: none !important; }"
    )));
    // Sibling rule following an over-deep block is still parsed cleanly.
    let mut with_sibling = build_nested(64, "#cookie { display: none !important; }");
    with_sibling.push_str(" #fallback { display: none !important; }");
    assert!(is_final_hide_sheet(&with_sibling));
}

#[test]
fn flush_pending_failed_for_frame_scopes_to_matching_frame() {
    let ledger = NavigationProvenance::new();
    let nav = key("p1", "l-mf");

    assert!(ledger.claim_ordinary(&nav).is_some());
    ledger.record_witness(
        &nav,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );
    assert_eq!(
        ledger
            .record_consent_outcome(
                &nav,
                "main".to_owned(),
                "https://example.test/mf".to_owned(),
                ConsentOutcomeKind::Failed,
                "Onetrust".to_owned(),
                ConsentVerification::Unverified,
            )
            .slot,
        None
    );

    // Sibling subframe settling must NOT flush main's pending_failed_extra.
    assert!(
        ledger
            .flush_pending_failed_for_frame(&nav, "subframe-1")
            .is_none(),
        "sibling frame Settled must not consume main frame's pending_failed_extra"
    );
    assert_eq!(ledger.snapshot()[&nav].consent_extra_entries, 0);

    // Matching frame settling with no fallback flushes main's Failed into ConsentExtra.
    let flushed = ledger
        .flush_pending_failed_for_frame(&nav, "main")
        .expect("matching frame Settled must flush its pending_failed_extra");
    assert_eq!(flushed.failed.frame_id, "main");
    assert_eq!(ledger.snapshot()[&nav].consent_extra_entries, 1);
    assert!(ledger.verify_q4().is_ok());

    // When two frames both have pending Failed, the first settling waits for the
    // second so the second's fallback still gets ConsentExtra if it succeeds.
    let nav2 = key("p1", "l-mf-both");
    assert!(ledger.claim_ordinary(&nav2).is_some());
    ledger.record_witness(
        &nav2,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );
    assert_eq!(
        ledger
            .record_consent_outcome(
                &nav2,
                "main".to_owned(),
                "https://example.test/mf2".to_owned(),
                ConsentOutcomeKind::Failed,
                "Onetrust".to_owned(),
                ConsentVerification::Unverified,
            )
            .slot,
        None
    );
    assert_eq!(
        ledger
            .record_consent_outcome(
                &nav2,
                "subframe-1".to_owned(),
                "https://example.test/sub".to_owned(),
                ConsentOutcomeKind::Failed,
                "Cookiebot".to_owned(),
                ConsentVerification::Unverified,
            )
            .slot,
        None
    );
    assert!(
        ledger
            .flush_pending_failed_for_frame(&nav2, "subframe-1")
            .is_none(),
        "settling subframe must wait while main still has pending Failed"
    );
    let d_hidden = ledger.record_consent_outcome(
        &nav2,
        "main".to_owned(),
        "https://example.test/mf2".to_owned(),
        ConsentOutcomeKind::Hidden,
        "heuristic".to_owned(),
        ConsentVerification::Unknown,
    );
    assert_eq!(d_hidden.slot, Some(ProvenanceSlot::ConsentExtra));
    assert_eq!(d_hidden.ordered_outcomes.len(), 3);
    assert!(ledger.flush_pending_failed(&nav2).is_none());
    assert!(ledger.verify_q4().is_ok());
}

#[test]
fn late_outcome_after_prune_page_cannot_emit_second_ordinary_entry() {
    let ledger = NavigationProvenance::new();
    let page = PageId("page-pruned-late".to_owned());
    let nav = NavigationKey::new(page.clone(), "loader-1");

    // Ordinary claimed once while page was open.
    assert!(ledger.claim_ordinary(&nav).is_some());
    assert_eq!(ledger.snapshot()[&nav].ordinary_entries, 1);

    // Page closes / releases to spare pool and is pruned.
    ledger.prune_page(&page);
    assert!(!ledger.snapshot().contains_key(&nav));

    // A late or in-flight `recorded()` or `claim_ordinary()` for the pruned
    // page MUST NOT recreate a zeroed NavigationRecord or emit a 2nd Ordinary.
    let late = ledger.record_consent_outcome(
        &nav,
        "main".to_owned(),
        "https://example.test/late".to_owned(),
        ConsentOutcomeKind::Left,
        "heuristic".to_owned(),
        ConsentVerification::Unknown,
    );
    assert_eq!(
        late.slot, None,
        "late outcome after prune_page must never emit a 2nd Ordinary entry"
    );
    assert!(
        ledger.claim_ordinary(&nav).is_none(),
        "claim_ordinary after prune_page must never emit a 2nd Ordinary entry"
    );
    assert!(
        !ledger.snapshot().contains_key(&nav),
        "pruned page must not be resurrected into ledger records"
    );

    // drain_and_prune_page atomically flushes both pending_ordinary and
    // pending_failed_extra before pruning and tombstoning, and second call is a no-op.
    let page2 = PageId("page-drain-prune".to_owned());
    let nav_ord = NavigationKey::new(page2.clone(), "loader-ord");
    let nav_fail = NavigationKey::new(page2.clone(), "loader-fail");
    ledger.defer_ordinary(
        &nav_ord,
        DeferredOrdinary {
            session_id: "s1".to_owned(),
            url: "https://example.test/ord".to_owned(),
            verdict: "passed",
        },
    );
    assert!(ledger.claim_ordinary(&nav_fail).is_some());
    ledger.record_witness(
        &nav_fail,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "main".to_owned(),
        },
    );
    assert_eq!(
        ledger
            .record_consent_outcome(
                &nav_fail,
                "main".to_owned(),
                "https://example.test/fail".to_owned(),
                ConsentOutcomeKind::Failed,
                "Onetrust".to_owned(),
                ConsentVerification::Unverified,
            )
            .slot,
        None
    );

    let drained = ledger.drain_and_prune_page(&page2);
    assert_eq!(drained.ordinary.len(), 1);
    assert_eq!(drained.ordinary[0].0, nav_ord);
    assert_eq!(drained.failed.len(), 1);
    assert_eq!(drained.failed[0].0, nav_fail);
    assert!(ledger.drain_and_prune_page(&page2).is_empty());
    assert_eq!(
        ledger
            .record_consent_outcome(
                &nav_fail,
                "main".to_owned(),
                "https://example.test/fail".to_owned(),
                ConsentOutcomeKind::Left,
                "heuristic".to_owned(),
                ConsentVerification::Unknown,
            )
            .slot,
        None
    );
}

#[test]
fn parse_provenance_entries_classifies_consent_pause_outcomes_as_person_non_runner() {
    let entries = vec![
        // Explicit actor + all three observed consent-pause answers (#4926).
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l1",
            "actor": "person",
            "person": "alice",
            "answer": "accepted_by_person",
            "verification": "verified",
            "site_response": "confirmed",
            "domain": "consent.test",
        }),
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l1",
            "actor": "person",
            "person": "alice",
            "answer": "pause_ended_no_change",
            "verification": "unverified",
            "site_response": "none_observed",
            "domain": "consent.test",
        }),
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l1",
            "actor": "person",
            "person": "alice",
            "answer": "pause_ended_unknown",
            "verification": "unknown",
            "site_response": "unknown",
            "domain": "consent.test",
        }),
        // Fallback classification when `actor` is absent.
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l1",
            "answer": "accepted_by_person",
            "domain": "consent.test",
        }),
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l1",
            "answer": "pause_ended_no_change",
            "domain": "consent.test",
        }),
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l1",
            "answer": "pause_ended_unknown",
            "domain": "consent.test",
        }),
        // Contrast: runner outcomes on a separate navigation count toward C4.
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l2",
            "actor": "runner",
            "answer": "failed",
            "slot": "ordinary",
        }),
        json!({
            "action": "consent",
            "page_id": "p1",
            "loader_id": "l2",
            "actor": "runner",
            "answer": "accepted",
            "slot": "consent_extra",
        }),
    ];

    let parsed = parse_provenance_entries(&entries);
    let pause_nav = &parsed.by_navigation[&key("p1", "l1")];
    assert_eq!(pause_nav.ordinary_entries, 0);
    assert_eq!(pause_nav.consent_extra_entries, 0);
    assert_eq!(pause_nav.non_runner_events.len(), 6);
    assert!(
        pause_nav
            .non_runner_events
            .iter()
            .all(|e| e.actor == ProvenanceActor::Person),
        "all pause outcomes must classify as Person non-runner events: {:?}",
        pause_nav.non_runner_events
    );
    let kinds: Vec<&str> = pause_nav
        .non_runner_events
        .iter()
        .map(|e| e.kind.as_str())
        .collect();
    assert_eq!(
        kinds,
        vec![
            "accepted_by_person",
            "pause_ended_no_change",
            "pause_ended_unknown",
            "accepted_by_person",
            "pause_ended_no_change",
            "pause_ended_unknown",
        ]
    );
    assert_eq!(parsed.total_non_runner_entries, 6);

    let runner_nav = &parsed.by_navigation[&key("p1", "l2")];
    assert_eq!(runner_nav.ordinary_entries, 1);
    assert_eq!(runner_nav.consent_extra_entries, 1);
    assert_eq!(parsed.total_c4_entries, 2);
}

#[test]
fn site_preferences_from_response_and_attach_if_absent_preserve_q4_multi_frame_and_retry_bounds() {
    // 1. Typed parsing: headers absent omits content_usage and tdm_reservation, keeps purpose.
    let minimal = SitePreferencesNote::from_response(
        Purpose::Search,
        [
            ("content-type", "text/html"),
            ("content-usage", "Train-AI=n"),
        ],
    );
    assert_eq!(
        serde_json::to_value(&minimal).unwrap(),
        json!({ "purpose": "search" })
    );

    // 2. Typed parsing: CDP newline-joined and repeated headers parse identically (last valid wins).
    let parsed = SitePreferencesNote::from_response(
        Purpose::AiTrain,
        [
            ("Content-Usage", "ai-use=n, train-ai=n\ntrain-ai=y"),
            ("TDM-Reservation", "1\n0\ninvalid"),
        ],
    );
    assert_eq!(
        serde_json::to_value(&parsed).unwrap(),
        json!({
            "purpose": "ai-train",
            "content_usage": { "ai-use": false, "train-ai": true },
            "tdm_reservation": "not_reserved",
        })
    );

    // 3. attach_site_preferences_if_absent does not invoke fallback closure once already attached.
    let ledger = NavigationProvenance::new();
    let nav = key("p-q4", "loader-main");
    ledger.attach_site_preferences(&nav, parsed.clone());
    let mut fallback_called = false;
    ledger.attach_site_preferences_if_absent(&nav, || {
        fallback_called = true;
        SitePreferencesNote::from_response(Purpose::Collect, [])
    });
    assert!(!fallback_called);
    assert_eq!(
        ledger.snapshot()[&nav].site_preferences,
        Some(parsed.clone())
    );

    // 4. Fallback attaches when ResponseReceived did not populate first, and respects closed pages.
    let fallback_nav = key("p-q4", "loader-fallback");
    ledger.attach_site_preferences_if_absent(&fallback_nav, || minimal.clone());
    assert_eq!(
        ledger.snapshot()[&fallback_nav].site_preferences,
        Some(minimal)
    );

    // 5. Q4 + multi-frame + filter-list retry: attaching site preferences before
    //    deferred ordinary, witnessed runner consent across frames, and a separate
    //    filter-list retry keeps site_preferences on the single ordinary entry and
    //    preserves exact Q4 bounds (1 ordinary + 1 consent_extra, retry separate).
    ledger.defer_ordinary(
        &nav,
        DeferredOrdinary {
            session_id: "s1".to_owned(),
            url: "https://example.test/doc".to_owned(),
            verdict: "passed",
        },
    );
    ledger.record_filter_list_retry(&nav);
    ledger.record_witness(
        &nav,
        RunnerInterventionWitness::DeliveredInput {
            frame_id: "subframe-1".to_owned(),
        },
    );
    let consent = ledger.record_consent_outcome(
        &nav,
        "subframe-1".to_owned(),
        "https://cmp.example.test/".to_owned(),
        ConsentOutcomeKind::Refused,
        "Onetrust".to_owned(),
        ConsentVerification::Verified,
    );
    assert_eq!(consent.slot, Some(ProvenanceSlot::ConsentExtra));
    assert!(consent.site_preferences.is_none());

    let (deferred, flushed_prefs) = ledger
        .flush_deferred_ordinary(&nav)
        .expect("ordinary slot remains free for deferred built-in verdict");
    assert_eq!(flushed_prefs, Some(parsed.clone()));
    let ordinary_entry = build_weakly_checked_entry(&nav, &deferred, flushed_prefs.as_ref());
    assert_eq!(ordinary_entry["site_preferences"], json!(parsed));

    let snap = ledger.snapshot();
    let record = &snap[&nav];
    assert_eq!(record.ordinary_entries, 1);
    assert_eq!(record.consent_extra_entries, 1);
    assert_eq!(record.filter_list_retry_entries, 1);
    assert_eq!(record.total_c4_entries(), 2);
    assert!(ledger.verify_q4().is_ok());

    // 6. Closed/pruned page rejects late attach_site_preferences_if_absent without resurrecting.
    ledger.prune_page(&PageId("p-q4".to_owned()));
    let mut late_called = false;
    ledger.attach_site_preferences_if_absent(&nav, || {
        late_called = true;
        SitePreferencesNote::from_response(Purpose::Search, [])
    });
    assert!(!late_called);
    assert!(!ledger.snapshot().contains_key(&nav));
}
