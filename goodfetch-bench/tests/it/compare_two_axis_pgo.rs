//! Verification tests for Layer 3 orthogonal 2-axis competitive engine,
//! strictly held-out PGO enforcement, `A1`-`A8` fixes, and validated first-party
//! Foxhound and Collie competitive adapters (spec #4144, ticket #4174).

use std::collections::BTreeMap;

use goodfetch_bench::compare::{compute_marginal_callgrind, selected_axis_pairs};
use goodfetch_bench::competitor::{
    CompileAxis, DeclaredGuarantee, GuaranteeAxis, PgoPolicy, ProfileMapping, RowClass,
    default_registry_dir, default_workspace_root, load_competitor_dir,
};
use goodfetch_bench::first_party::{
    EngineTransportMode, collie_settings_for_axis, foxhound_settings_for_scenario,
};
use goodfetch_bench::pgo::{
    PgoTrainingWorkload, disclose_profile_pgo, held_out_pgo_workloads, layer3_scenario_manifests,
    verify_pgo_held_out_disjoint,
};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};

#[test]
fn held_out_pgo_workloads_are_strictly_disjoint_from_all_layer3_scenarios() {
    let training = held_out_pgo_workloads();
    let scenarios = layer3_scenario_manifests();
    assert!(
        verify_pgo_held_out_disjoint(&training, &scenarios).is_ok(),
        "canonical held-out PGO workloads must never overlap Layer 3 scenarios"
    );

    // Injecting an in-sample Layer 3 scenario (legacy bug) MUST fail closed!
    let mut polluted = training;
    polluted.push(PgoTrainingWorkload {
        id: "in-sample-leak".to_owned(),
        product: "foxhound".to_owned(),
        host: "article.localhost".to_owned(),
        path_prefix: "/sites/".to_owned(),
        seed: 42,
        units: 1_000,
    });
    let errs = verify_pgo_held_out_disjoint(&polluted, &scenarios).unwrap_err();
    assert!(
        errs.iter().any(|e| e.contains("overlaps Layer 3 scenario")),
        "expected overlap rejection, got {errs:?}"
    );
}

#[test]
fn two_axis_defaults_and_base_vs_peak_pgo_disclosure() {
    assert_eq!(
        selected_axis_pairs(false),
        vec![
            (CompileAxis::Base, GuaranteeAxis::Matched),
            (CompileAxis::Peak, GuaranteeAxis::Default),
            (CompileAxis::Peak, GuaranteeAxis::Matched),
        ]
    );
    assert_eq!(selected_axis_pairs(true).len(), 4);

    let invalid_base = ProfileMapping {
        allocator: "system".to_owned(),
        row_class: RowClass::Main,
        pgo: PgoPolicy::HeldOut,
        symbol_ordering: true,
        build_args: Vec::new(),
        run_args: Vec::new(),
        env: BTreeMap::new(),
        notes: None,
    };
    assert!(disclose_profile_pgo(CompileAxis::Base, &invalid_base).is_err());

    let valid_peak = ProfileMapping {
        pgo: PgoPolicy::HeldOut,
        symbol_ordering: true,
        ..invalid_base
    };
    let (pgo, sym) = disclose_profile_pgo(CompileAxis::Peak, &valid_peak).expect("peak pgo");
    assert_eq!(pgo.label(), "enabled");
    assert!(pgo.training_workloads_label().contains("held-out"));
    assert_eq!(sym.label(), "enabled");
}

#[test]
fn fixes_a1_through_a8_are_mechanically_enforced() {
    let hosts = vec!["realistic.localhost".to_owned()];

    // A1: raw matched uses durability=off and distinguishes Linked vs Attached.
    let raw_linked = foxhound_settings_for_scenario(
        "raw",
        GuaranteeAxis::Matched,
        "127.0.0.1",
        &hosts,
        8,
        EngineTransportMode::Linked,
    );
    let raw_attached = foxhound_settings_for_scenario(
        "raw",
        GuaranteeAxis::Matched,
        "127.0.0.1",
        &hosts,
        8,
        EngineTransportMode::Attached,
    );
    assert_eq!(raw_linked.durability, "off");
    assert_eq!(raw_linked.transport, EngineTransportMode::Linked);
    assert_eq!(raw_attached.transport, EngineTransportMode::Attached);

    // A2: polite matched respects robots.txt with run-private politeness.
    let polite = foxhound_settings_for_scenario(
        "polite",
        GuaranteeAxis::Matched,
        "127.0.0.1",
        &hosts,
        8,
        EngineTransportMode::Linked,
    );
    assert!(polite.respect_robots_txt);
    assert_eq!(polite.politeness_sharing, "run");

    // A3: handled matched uses fetch.tier="http" (never launches Chrome on static HTML).
    let handled = foxhound_settings_for_scenario(
        "handled",
        GuaranteeAxis::Matched,
        "127.0.0.1",
        &hosts,
        8,
        EngineTransportMode::Linked,
    );
    assert_eq!(handled.fetch_tier, "http");
    assert_eq!(handled.settings_json["fetch"]["tier"], "http");

    // A4: auto uses durability="batch" in Default (never "full") and "off" + aligned TLS in Matched.
    let auto_default = foxhound_settings_for_scenario(
        "auto",
        GuaranteeAxis::Default,
        "127.0.0.1",
        &hosts,
        8,
        EngineTransportMode::Linked,
    );
    let auto_matched = foxhound_settings_for_scenario(
        "auto",
        GuaranteeAxis::Matched,
        "127.0.0.1",
        &hosts,
        8,
        EngineTransportMode::Linked,
    );
    assert_eq!(auto_default.durability, "batch");
    assert_eq!(auto_matched.durability, "off");
    assert!(auto_matched.tls_aligned);

    // A5: extraction matched aligns storage (`durability=off`) and enables extraction.
    let extraction = foxhound_settings_for_scenario(
        "extraction",
        GuaranteeAxis::Matched,
        "127.0.0.1",
        &["article.localhost".to_owned()],
        8,
        EngineTransportMode::Linked,
    );
    assert_eq!(extraction.durability, "off");
    assert!(extraction.extraction_enabled);

    // A6 & A7: Collie matched disables all 4 active controls and tracks Guard off Pending(#2440).
    let collie_matched = collie_settings_for_axis(GuaranteeAxis::Matched);
    assert_eq!(collie_matched.guard_status, "#2440");
    assert_eq!(collie_matched.resolved_settings["consent.handling"], "off");
    assert_eq!(collie_matched.resolved_settings["live_view.hiding"], "off");
    assert_eq!(
        collie_matched.resolved_settings["security.raw_cdp_egress_proxy"],
        false
    );

    // A8: 2-point marginal Callgrind slope I(N2) - I(N1).
    let slope = compute_marginal_callgrind(100, 1_500_000, 1_100, 6_500_000).expect("slope");
    assert!((slope.marginal_ir_per_unit - 5_000.0).abs() < 1e-9);
    assert!((slope.fixed_overhead_ir - 1_000_000.0).abs() < 1e-9);
    assert!(compute_marginal_callgrind(100, 1_000, 100, 2_000).is_err());
}

#[test]
fn foxhound_rendered_settings_match_m1_2183_contract_on_both_axes() {
    let hosts = vec!["rendered.localhost".to_owned()];

    let matched = foxhound_settings_for_scenario(
        "rendered",
        GuaranteeAxis::Matched,
        "127.0.0.1",
        &hosts,
        6,
        EngineTransportMode::Linked,
    );
    assert_eq!(matched.fetch_tier, "browser");
    assert_eq!(matched.durability, "off");
    assert!(!matched.respect_robots_txt);
    assert_eq!(matched.politeness_sharing, "run");
    assert!(!matched.tls_aligned);
    assert!(!matched.extraction_enabled);
    assert_eq!(matched.settings_json["fetch"]["tier"], "browser");
    assert_eq!(
        matched.settings_json["fetch"]["block_classification"],
        false
    );
    assert_eq!(
        matched.settings_json["browser"]["block_classification"],
        false
    );
    assert_eq!(matched.settings_json["run_state"]["durability"], "off");
    assert_eq!(matched.settings_json["politeness"]["sharing"], "run");
    assert_eq!(matched.settings_json["politeness"]["domain"]["delay"], 0);
    assert_eq!(
        matched.settings_json["politeness"]["domain"]["concurrency"],
        6
    );
    assert_eq!(matched.settings_json["dataset"]["records"], false);
    assert_eq!(
        matched.settings_json["filter_lists"],
        serde_json::json!({ "ads": true, "trackers": true, "annoyances": true })
    );
    assert!(
        matched.settings_json.get("consent").is_none(),
        "consent.handling stays omitted so catalog default stays ON"
    );
    assert!(
        matched.settings_json.get("session").is_none(),
        "session.page_check stays omitted so catalog default stays ON"
    );

    let default_axis = foxhound_settings_for_scenario(
        "rendered",
        GuaranteeAxis::Default,
        "127.0.0.1",
        &hosts,
        0,
        EngineTransportMode::Attached,
    );
    assert_eq!(default_axis.fetch_tier, "browser");
    assert_eq!(default_axis.durability, "batch");
    assert!(default_axis.respect_robots_txt);
    assert_eq!(default_axis.politeness_sharing, "shared");
    assert!(!default_axis.tls_aligned);
    assert!(!default_axis.extraction_enabled);
    assert_eq!(default_axis.settings_json["fetch"]["tier"], "browser");
    assert_eq!(
        default_axis.settings_json["fetch"]["block_classification"],
        true
    );
    assert!(
        default_axis.settings_json.get("browser").is_none(),
        "browser.block_classification stays omitted on Default so catalog default stays ON"
    );
    assert_eq!(
        default_axis.settings_json["run_state"]["durability"],
        "batch"
    );
    assert_eq!(
        default_axis.settings_json["politeness"]["sharing"],
        "shared"
    );
    assert_eq!(
        default_axis.settings_json["politeness"]["domain"]["delay"],
        0
    );
    assert_eq!(
        default_axis.settings_json["politeness"]["domain"]["concurrency"], 1,
        "concurrency=0 must clamp to 1"
    );
    assert_eq!(default_axis.settings_json["dataset"]["records"], true);
    assert_eq!(
        default_axis.settings_json["filter_lists"],
        serde_json::json!({ "ads": true, "trackers": true, "annoyances": true })
    );
    assert!(default_axis.settings_json.get("consent").is_none());
    assert!(default_axis.settings_json.get("session").is_none());
}

#[test]
fn first_party_foxhound_and_collie_adapters_pass_validate_against_proving_ground() {
    let ws = default_workspace_root();
    let registry = default_registry_dir(&ws);

    // Ensure manifests load cleanly and pass static validation.
    let foxhound = load_competitor_dir(&registry.join("foxhound"), &ws).expect("foxhound manifest");
    let collie = load_competitor_dir(&registry.join("collie"), &ws).expect("collie manifest");
    assert_eq!(foxhound.manifest.name, "foxhound");
    assert_eq!(collie.manifest.name, "collie");

    let rendered = foxhound
        .manifest
        .scenarios
        .get("rendered")
        .expect("foxhound rendered scenario");
    assert!(rendered.supported, "foxhound must support rendered");
    assert_eq!(
        rendered.guarantees,
        vec![DeclaredGuarantee::ExecutesJavaScript]
    );
    assert!(
        rendered.not_supported_reason.is_none(),
        "supported rendered scenario must omit not_supported_reason"
    );

    // Keep this hermetic test strictly on Foxhound's static HTTP scenarios;
    // live Chromium `rendered` validation runs in `browser_cdp.rs` (`[profile.browser]`).
    for scenario in [
        "raw",
        "polite",
        "realistic",
        "handled",
        "auto",
        "extraction",
    ] {
        let mut fx_req = ValidateRequest::for_target("foxhound");
        fx_req.workspace_root = Some(ws.clone());
        fx_req.registry_dir = Some(registry.clone());
        fx_req.smoke_pages = 5;
        fx_req.scenario_filter = Some(scenario.to_owned());
        let fx_report = validate_competitor(&fx_req).expect("foxhound validate run");
        assert!(
            fx_report.passed,
            "foxhound validate ({scenario}) failed:\nviolations={:?}\nscenarios={:#?}",
            fx_report.violations, fx_report.scenarios
        );
    }

    // Validate Collie live across `extraction` (and `browser` when pinned Chrome is present).
    let mut co_req = ValidateRequest::for_target("collie");
    co_req.workspace_root = Some(ws);
    co_req.registry_dir = Some(registry);
    co_req.smoke_pages = 5;
    co_req.scenario_filter = Some("extraction".to_owned());
    let co_report = validate_competitor(&co_req).expect("collie validate run");
    assert!(
        co_report.passed,
        "collie validate failed:\nviolations={:?}\nscenarios={:#?}",
        co_report.violations, co_report.scenarios
    );
}
