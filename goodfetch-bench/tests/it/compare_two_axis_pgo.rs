//! Verification tests for Layer 3 orthogonal 2-axis competitive engine,
//! strictly held-out PGO enforcement, `A1`-`A8` fixes, and validated first-party
//! Foxhound and Collie competitive adapters (spec #4144, ticket #4174).

mod foxhound_http;
mod targets;
pub(crate) mod teardown;
#[cfg(unix)]
mod warm_interruption;

use std::collections::BTreeMap;

use goodfetch_bench::ablation::{
    ABLATION_REPORT_SCHEMA_VERSION, AblationDryRunRow, AblationProduct, AblationReport,
    AblationRowKind, AblationRowResult, AblationRowStatus, CostModel, MarginalDelta,
};
use goodfetch_bench::compare::collie::{
    ActionabilityPageResult, COLLIE_GUARD_OFF_ARM, COLLIE_GUARD_ON_ARM, COLLIE_SCENARIO_NAME,
    CollieActionSummary, CollieGuardMode, CollieRowPlacement, PLAYWRIGHT_GUARD_OFF_ARM,
    PLAYWRIGHT_GUARD_ON_ARM, PageLoadControlReadings, audit_provenance_unguarded,
    build_collie_scenario_report, collie_actionability_tasks, collie_scenario_rows,
    load_collie_ablation_readings, verify_collie_same_work,
};
use goodfetch_bench::compare::{
    ShippedBinaryBuildInfo, compute_marginal_callgrind, selected_axis_pairs, verify_shipped_binary,
};
use goodfetch_bench::competitor::{
    CompileAxis, DeclaredGuarantee, GuaranteeAxis, LifecycleKind, PgoPolicy, ProfileMapping,
    RowClass, default_registry_dir, default_workspace_root, load_competitor_dir,
};
use goodfetch_bench::first_party::{
    EngineTransportMode, collie_settings_for_axis, foxhound_settings_for_scenario,
};
use goodfetch_bench::pgo::{
    PgoTrainingWorkload, disclose_profile_pgo, held_out_pgo_workloads, layer3_scenario_manifests,
    verify_pgo_held_out_disjoint,
};
use goodfetch_bench::schema::MeasurementMode;
use goodfetch_bench::trial_schema::{
    InvalidationState, LAYER3_TRIAL_SCHEMA_VERSION, Layer3TrialRecord, PairingKey,
};
use goodfetch_bench::types::{CpuUsage, ExecutionClass, MemorySample, Metric, ProcessTreeUsage};
use goodfetch_bench::validate::{ValidateRequest, validate_competitor};
use serde_json::json;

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

    // A6, A7 & #2440: Collie matched disables all controls including Guard off via action.force = true.
    let collie_matched = collie_settings_for_axis(GuaranteeAxis::Matched);
    assert!(collie_matched.action_force);
    assert_eq!(collie_matched.guard_status, "off (action.force=true)");
    assert_eq!(collie_matched.resolved_settings["action.force"], true);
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
    assert_eq!(matched.settings_json["dataset"]["records"], true);
    assert_eq!(
        matched.settings_json["filter_lists"],
        serde_json::json!({ "ads": false, "trackers": false, "annoyances": false })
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

#[rstest::rstest]
#[case::collie("collie")]
#[case::foxhound("foxhound")]
fn first_party_profiles_disclose_the_shipped_allocator(#[case] product: &str) {
    let workspace = default_workspace_root();
    let dir = default_registry_dir(&workspace).join(product);
    let competitor = load_competitor_dir(&dir, &workspace).expect("Product manifest");
    let profiles = competitor.manifest.profiles;
    let allocators = [
        profiles.base_default.as_ref().expect("Base x Default"),
        &profiles.base_matched,
        profiles.peak_default.as_ref().expect("Peak x Default"),
        &profiles.peak_matched,
    ]
    .map(|profile| {
        (
            profile.allocator.as_str(),
            profile.env["GOODFETCH_BENCH_ALLOCATOR"].as_str(),
        )
    });
    assert_eq!(allocators, [("mimalloc", "mimalloc"); 4]);
}

/// Covers: story:2-20
#[test]
fn the_handled_driver_uses_the_reviewed_script_from_the_selected_registry() {
    let workspace = default_workspace_root();
    let dir = default_registry_dir(&workspace).join("foxhound");
    let comp = load_competitor_dir(&dir, &workspace).unwrap();
    let environment = comp.manifest.run_cmd.resolve_env(
        goodfetch_bench::competitor::TargetOs::current(),
        &dir,
        &workspace,
    );
    let script = environment
        .get("GOODFETCH_BENCH_HANDLED_SCRIPT")
        .expect("an inherited override must not select another program");
    assert_eq!(
        std::fs::canonicalize(script).unwrap(),
        dir.join("handled.ts").canonicalize().unwrap()
    );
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

    let test_env = goodfetch_test_support::TestEnv::new();
    let cache = crate::common::private_chrome_cache(&test_env).expect("stage real browser");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let exe = goodfetch_test_support::chrome_for_testing(&cache);
        if exe.starts_with(goodfetch_test_support::chrome_for_testing_files(&cache)) {
            assert_eq!(
                exe.metadata().unwrap().nlink(),
                1,
                "private Chrome executable"
            );
        }
    }
    let isolated_browsers_path = Some(cache);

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
        fx_req.browsers_path = isolated_browsers_path.clone();
        let fx_report = validate_competitor(&fx_req).expect("foxhound validate run");
        assert!(
            fx_report.passed,
            "foxhound validate ({scenario}) failed:\nviolations={:?}\nscenarios={:#?}",
            fx_report.violations, fx_report.scenarios
        );
    }

    // Validate Collie live across `extraction` using the isolated pinned Chrome cache.
    let mut co_req = ValidateRequest::for_target("collie");
    co_req.workspace_root = Some(ws);
    co_req.registry_dir = Some(registry);
    co_req.smoke_pages = 5;
    co_req.scenario_filter = Some("extraction".to_owned());
    co_req.browsers_path = isolated_browsers_path;
    let co_report = validate_competitor(&co_req).expect("collie validate run");
    assert!(
        co_report.passed,
        "collie validate failed:\nviolations={:?}\nscenarios={:#?}",
        co_report.violations, co_report.scenarios
    );
}

#[test]
fn collie_scenario_lists_guard_off_rows_for_collie_and_playwright() {
    let rows = collie_scenario_rows();

    let collie_on = rows
        .iter()
        .find(|r| r.competitor == "collie" && r.guard_mode == CollieGuardMode::GuardOn)
        .expect("Collie Guard-on row must be listed");
    assert_eq!(collie_on.arm, COLLIE_GUARD_ON_ARM);
    assert!(!collie_on.force_every_action);
    assert_eq!(collie_on.transport, "raw-json-rpc");

    let collie_off = rows
        .iter()
        .find(|r| r.competitor == "collie" && r.guard_mode == CollieGuardMode::GuardOff)
        .expect("Collie Guard-off row must be listed");
    assert_eq!(collie_off.arm, COLLIE_GUARD_OFF_ARM);
    assert!(collie_off.force_every_action);
    assert_eq!(collie_off.transport, "raw-json-rpc");

    let pw_on = rows
        .iter()
        .find(|r| r.competitor == "playwright" && r.guard_mode == CollieGuardMode::GuardOn)
        .expect("Playwright default row must be listed");
    assert_eq!(pw_on.arm, PLAYWRIGHT_GUARD_ON_ARM);
    assert!(!pw_on.force_every_action);

    let pw_off = rows
        .iter()
        .find(|r| r.competitor == "playwright" && r.guard_mode == CollieGuardMode::GuardOff)
        .expect("Playwright Guard-off (`force: true`) row must be listed");
    assert_eq!(pw_off.arm, PLAYWRIGHT_GUARD_OFF_ARM);
    // Playwright exposes force on click and fill, never on a key press.
    assert!(!pw_off.force_every_action);

    let tasks = collie_actionability_tasks();
    assert_eq!(tasks.len(), 19);
    assert!(tasks.iter().all(|t| t.task.starts_with("actionability/")));
}

fn make_collie_action_summary(
    guard_mode: CollieGuardMode,
    provenance_unguarded_actions: Option<u64>,
    provenance_forced_missing_unguarded: u64,
) -> CollieActionSummary {
    CollieActionSummary {
        guard_mode,
        force: guard_mode.force(),
        actions_attempted: 3,
        actions_succeeded: 2,
        actionability_pages_ran: 2,
        actionability_pages_right: if guard_mode == CollieGuardMode::GuardOn {
            2
        } else {
            1
        },
        actionability_results: Vec::new(),
        provenance_unguarded_actions,
        provenance_forced_missing_unguarded,
        cdp_commands: Some(12),
    }
}

#[test]
fn provenance_unguarded_audit_and_same_work_check_enforce_guard_off_marks() {
    let entries = vec![
        json!({ "action": "navigation", "url": "http://1.actionability.test/" }),
        json!({ "action": "forced_action", "operation": "locator.click", "unguarded": true }),
        json!({ "action": "forced_action", "operation": "locator.fill", "unguarded": true }),
    ];
    let audit = audit_provenance_unguarded(&entries);
    assert_eq!(audit.forced_unguarded_actions, 2);
    assert_eq!(audit.forced_missing_unguarded_mark, 0);
    assert_eq!(audit.total_entries, 3);

    let ok = verify_collie_same_work(
        COLLIE_GUARD_OFF_ARM,
        CollieGuardMode::GuardOff,
        2,
        &make_collie_action_summary(CollieGuardMode::GuardOff, Some(2), 0),
    );
    assert!(ok.ok, "expected Guard-off same-work pass: {:?}", ok.reason);
    assert!(ok.provenance_unguarded_checked);

    let fail_short = verify_collie_same_work(
        COLLIE_GUARD_OFF_ARM,
        CollieGuardMode::GuardOff,
        2,
        &make_collie_action_summary(CollieGuardMode::GuardOff, Some(1), 0),
    );
    assert!(!fail_short.ok);
    assert!(
        fail_short
            .reason
            .as_deref()
            .is_some_and(|r| r.contains("unguarded"))
    );

    assert!(
        !verify_collie_same_work(
            COLLIE_GUARD_OFF_ARM,
            CollieGuardMode::GuardOff,
            2,
            &make_collie_action_summary(CollieGuardMode::GuardOff, None, 0),
        )
        .ok
    );

    let bad_audit = audit_provenance_unguarded(&[
        json!({ "action": "forced_action", "operation": "locator.click" }),
    ]);
    assert_eq!(bad_audit.forced_missing_unguarded_mark, 1);
    assert!(
        !verify_collie_same_work(
            COLLIE_GUARD_OFF_ARM,
            CollieGuardMode::GuardOff,
            2,
            &make_collie_action_summary(
                CollieGuardMode::GuardOff,
                Some(2),
                bad_audit.forced_missing_unguarded_mark,
            ),
        )
        .ok
    );

    assert!(
        verify_collie_same_work(
            COLLIE_GUARD_ON_ARM,
            CollieGuardMode::GuardOn,
            2,
            &make_collie_action_summary(CollieGuardMode::GuardOn, Some(0), 0),
        )
        .ok
    );
    assert!(
        !verify_collie_same_work(
            COLLIE_GUARD_ON_ARM,
            CollieGuardMode::GuardOn,
            2,
            &make_collie_action_summary(CollieGuardMode::GuardOn, Some(1), 0),
        )
        .ok
    );
}

#[expect(
    clippy::too_many_arguments,
    reason = "synthetic trial helper constructs explicit per-arm measurements for report assertions"
)]
fn synthetic_collie_trial_with_axes(
    compile_axis: CompileAxis,
    guarantee_axis: GuaranteeAxis,
    arm: &str,
    product: &str,
    guard_mode: CollieGuardMode,
    block: u32,
    wall_ms: f64,
    cpu_seconds: f64,
    verified_tasks: &[&str],
    missed_tasks: &[&str],
    provenance_unguarded: Option<u64>,
    cdp_commands: Option<u64>,
) -> Layer3TrialRecord {
    let plan = goodfetch_bench::collie_actions::collie_smoke_actionability_tasks();
    let attempts = |task: &str| {
        plan.iter()
            .find(|p| p.task == task)
            .expect("canonical smoke task")
            .steps
            .len() as u64
    };
    let mut results = Vec::new();
    for &task in verified_tasks {
        let is_refusal = matches!(
            goodfetch_bench::collie_actions::canonical_actionability_expectation(task),
            Some(
                goodfetch_bench::collie_actions::ActionTaskExpectation::ExpectedRefusal
                    | goodfetch_bench::collie_actions::ActionTaskExpectation::ExpectedPersistentDuplicateRefusal
            )
        );
        results.push(ActionabilityPageResult {
            task: task.to_owned(),
            tool_succeeded: !is_refusal,
            oracle_outcome: "verified".to_owned(),
            verified: true,
            actions_attempted: attempts(task),
            actions_succeeded: if is_refusal { 0 } else { attempts(task) },
            tool_error_code: is_refusal.then(|| "target_not_unique".to_owned()),
            oracle_observation_valid: true,
            oracle_observation_error: None,
            oracle_missing_effects: 0,
            oracle_extra_effects: 0,
            oracle_findings: 0,
            initiated_navigation: None,
            navigation_committed: None,
            unique_target_enforced: Some(true),
        });
    }
    for &task in missed_tasks {
        results.push(ActionabilityPageResult {
            task: task.to_owned(),
            tool_succeeded: true,
            oracle_outcome: "false_success".to_owned(),
            verified: false,
            actions_attempted: attempts(task),
            actions_succeeded: attempts(task),
            tool_error_code: None,
            oracle_observation_valid: true,
            oracle_observation_error: None,
            oracle_missing_effects: 1,
            oracle_extra_effects: 0,
            oracle_findings: 0,
            initiated_navigation: None,
            navigation_committed: None,
            unique_target_enforced: Some(true),
        });
    }
    let pages_ran = (verified_tasks.len() + missed_tasks.len()) as u64;
    let pages_right = verified_tasks.len() as u64;
    let actions = results.iter().map(|p| p.actions_attempted).sum();

    let summary = CollieActionSummary {
        guard_mode,
        force: guard_mode.force(),
        actions_attempted: actions,
        actions_succeeded: results.iter().map(|p| p.actions_succeeded).sum(),
        actionability_pages_ran: pages_ran,
        actionability_pages_right: pages_right,
        actionability_results: results,
        provenance_unguarded_actions: provenance_unguarded,
        provenance_forced_missing_unguarded: 0,
        cdp_commands,
    };
    let planned_tasks =
        goodfetch_bench::witness::action::ActionTrialInput::planned_tasks_from_plan(&plan);
    let action_witness = goodfetch_bench::witness::action::evaluate_action_trial(
        &goodfetch_bench::witness::action::ActionTrialInput {
            arm: arm.to_owned(),
            expected_mode: guard_mode,
            planned_tasks,
            adapter_ok: true,
            summary: Some(summary.clone()),
            enforce_collie_provenance: matches!(arm, COLLIE_GUARD_ON_ARM | COLLIE_GUARD_OFF_ARM),
        },
    );

    let inputs = goodfetch_bench::types::JobInputs {
        requested_pages: 5,
        requested_concurrency: 1,
        seed: 1,
        warmup_iterations: 0,
        target: "localhost".to_owned(),
        timeout_ms: 10_000,
        respect_robots: false,
        render_js: true,
        extract_main_content: false,
        controls: BTreeMap::from([
            ("guard_mode".to_owned(), json!(guard_mode.label())),
            ("force".to_owned(), json!(guard_mode.force())),
            ("action_timeout_ms".to_owned(), json!(1_000)),
            ("plan".to_owned(), json!(plan)),
        ]),
    };
    let size = plan.len() as u64;
    Layer3TrialRecord {
        schema_version: LAYER3_TRIAL_SCHEMA_VERSION.to_owned(),
        key: PairingKey {
            campaign: "collie-2440".to_owned(),
            product_version: "0.0.0".to_owned(),
            commit: "deadbeef".to_owned(),
            run_id: "run-2440".to_owned(),
            host_id: "ccx53-quiet".to_owned(),
            workload_digest: inputs.comparison_digest(
                COLLIE_SCENARIO_NAME,
                size,
                1,
                goodfetch_bench::types::NetworkLatencyProfile::None,
                LifecycleKind::Warm,
                guarantee_axis,
            ),
            workload_size: Some(size),
            allocator: None,
            settings_profile: Some(format!("descriptive/{}", guarantee_axis.label())),
            compile_axis,
            guarantee_axis,
            concurrency: 1,
            block,
            task: "primary".to_owned(),
            arm: arm.to_owned(),
            attempt_id: format!(
                "{arm}-{}-{}-b{block}",
                compile_axis.label(),
                guarantee_axis.label()
            ),
        },
        family: COLLIE_SCENARIO_NAME.to_owned(),
        product: product.to_owned(),
        lifecycle: LifecycleKind::Warm,
        network_profile: goodfetch_bench::types::NetworkLatencyProfile::None,
        window_ms: wall_ms,
        wall_ms,
        verified_results: pages_right,
        false_success_count: missed_tasks.len() as u64,
        same_work_ok: true,
        oracle_ok: true,
        timed_out: false,
        failed_reason: None,
        usage: ProcessTreeUsage {
            cpu: Metric::Measured(CpuUsage {
                user_seconds: cpu_seconds,
                system_seconds: 0.0,
            }),
            peak_memory_bytes: Metric::Measured(64 * 1024 * 1024),
            ram_gb_seconds: Metric::Measured(0.05),
            memory_samples: 4,
            memory_sample: MemorySample::not_applicable(),
            processes_observed: 1,
            wall_seconds: wall_ms / 1_000.0,
        },
        client_usage: None,
        external_service_charge_usd: None,
        surviving_children: 0,
        open_loop: None,
        latency_histogram: None,
        invalidation: InvalidationState::Valid,
        archived: false,
        archived_at_utc: None,
        redo_generation: 0,
        redo_seed: None,
        redo_reason: None,
        extraction_f1: None,
        extraction_rouge_lsum: None,
        collie_actions: Some(summary),
        delivery_timing: None,
        witness_eligibility: goodfetch_bench::types::WitnessEligibility::Eligible,
        rendered_lifetime: None,
        action_witness: Some(action_witness),
        provenance: Some(goodfetch_bench::types::TrialProvenance {
            descriptive_reason: Some("Gesture controls differ".into()),
            workload: Some(goodfetch_bench::types::TrialWorkload {
                http_client: None,
                launch_unix_micros: None,
                verified_warmups: 0,
                adapter_reported_success: Some(true),
                adapter_reported_browser_launch: Some(true),
                inputs,
                service_options: BTreeMap::new(),
                traffic: None,
            }),
            ..Default::default()
        }),
        antibot_w8: None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "synthetic trial helper constructs explicit per-arm measurements for report assertions"
)]
fn synthetic_collie_trial(
    arm: &str,
    product: &str,
    guard_mode: CollieGuardMode,
    block: u32,
    wall_ms: f64,
    cpu_seconds: f64,
    verified_tasks: &[&str],
    missed_tasks: &[&str],
    provenance_unguarded: Option<u64>,
    cdp_commands: Option<u64>,
) -> Layer3TrialRecord {
    synthetic_collie_trial_with_axes(
        CompileAxis::Base,
        GuaranteeAxis::Matched,
        arm,
        product,
        guard_mode,
        block,
        wall_ms,
        cpu_seconds,
        verified_tasks,
        missed_tasks,
        provenance_unguarded,
        cdp_commands,
    )
}

fn synthetic_five_arm_records() -> Vec<Layer3TrialRecord> {
    let all_five = [
        "actionability/1",
        "actionability/2",
        "actionability/8",
        "actionability/9",
        "actionability/20",
    ];
    let guard_off_verified = ["actionability/1", "actionability/9", "actionability/20"];
    let guard_off_missed = ["actionability/2", "actionability/8"];

    vec![
        synthetic_collie_trial(
            COLLIE_GUARD_ON_ARM,
            "collie",
            CollieGuardMode::GuardOn,
            0,
            500.0,
            0.15,
            &all_five,
            &[],
            Some(0),
            Some(250),
        ),
        synthetic_collie_trial(
            COLLIE_GUARD_OFF_ARM,
            "collie",
            CollieGuardMode::GuardOff,
            0,
            200.0,
            0.05,
            &guard_off_verified,
            &guard_off_missed,
            Some(7),
            Some(100),
        ),
        synthetic_collie_trial(
            PLAYWRIGHT_GUARD_ON_ARM,
            "playwright",
            CollieGuardMode::GuardOn,
            0,
            600.0,
            0.20,
            &all_five,
            &[],
            None,
            None,
        ),
        synthetic_collie_trial(
            PLAYWRIGHT_GUARD_OFF_ARM,
            "playwright",
            CollieGuardMode::GuardOff,
            0,
            250.0,
            0.08,
            &guard_off_verified,
            &guard_off_missed,
            None,
            None,
        ),
        synthetic_collie_trial(
            "puppeteer-stagehand",
            "puppeteer-stagehand",
            CollieGuardMode::GuardOff,
            0,
            175.0,
            0.06,
            &guard_off_verified,
            &guard_off_missed,
            None,
            None,
        ),
    ]
}

#[test]
fn incomplete_actions_and_incompatible_gestures_cannot_set_timing_targets() {
    let records = synthetic_five_arm_records();
    let report = build_collie_scenario_report(&records, None).expect("action report");
    let cell = report.primary_cell().expect("one matched cell");
    assert!(cell.guard_gap.is_none());
    assert!(cell.guard_on_target.gap_ms_per_action.is_none());
    assert!(cell.guard_off_target.target_tool.is_none());
    assert!(cell.rows.iter().all(|row| !row.can_win));
}

#[test]
fn collie_report_prints_both_rows_guard_gap_probe_counts_price_table_and_non_blocking_targets() {
    let records = synthetic_five_arm_records();
    let page_load = PageLoadControlReadings {
        interception_delta_wall_ms: Some(14.5),
        interception_delta_cpu_ms: Some(4.2),
        interception_note: Some("from #2319 /plain".to_owned()),
        egress_relay_delta_wall_ms: Some(22.0),
        egress_relay_delta_cpu_ms: Some(6.1),
        egress_relay_note: Some("from #2319 /plain".to_owned()),
    };

    let report = build_collie_scenario_report(&records, Some(&page_load))
        .expect("collie scenario report must be built");
    assert_eq!(report.cells.len(), 1);
    assert_eq!(report.primary_compile_axis, CompileAxis::Base);
    assert_eq!(report.primary_guarantee_axis, GuaranteeAxis::Matched);
    let cell = report.primary_cell().expect("primary cell present");
    assert_eq!(cell.rows.len(), 5);
    assert!(report.neither_target_blocks);

    assert!(cell.guard_gap.is_none());

    let pw_off = cell
        .rows
        .iter()
        .find(|r| r.arm == PLAYWRIGHT_GUARD_OFF_ARM)
        .expect("playwright-guard-off row");
    assert_eq!(pw_off.actionability_pages_right, 3);
    assert_eq!(pw_off.actionability_pages_ran, 5);
    assert!(!pw_off.force_every_action);
    assert!(matches!(
        &pw_off.placement,
        CollieRowPlacement::NotPlaced { .. }
    ));
    assert_eq!(pw_off.missed_pages, ["actionability/2", "actionability/8"]);
    assert_eq!(cell.guard_on_target.collie_row, COLLIE_GUARD_ON_ARM);
    assert_eq!(cell.guard_off_target.collie_row, COLLIE_GUARD_OFF_ARM);
    for target in [&cell.guard_on_target, &cell.guard_off_target] {
        assert!(!target.blocks);
        assert!(target.target_tool.is_none());
        assert!(target.gap_ms_per_action.is_none());
    }

    let controls: Vec<&str> = report
        .price_table
        .iter()
        .map(|r| r.control.as_str())
        .collect();
    assert_eq!(controls, vec!["Guard", "Interception", "Egress relay"]);
    assert!(report.price_table[0].delta_wall_ms.is_none());
    assert_eq!(report.price_table[1].delta_wall_ms, Some(14.5));
    assert_eq!(report.price_table[2].delta_wall_ms, Some(22.0));

    let md = report.format_markdown();
    for needle in [
        "### Cell: base x matched",
        "`collie`",
        "`collie-guard-off`",
        "`playwright`",
        "`playwright-guard-off`",
        "Guard gap unavailable",
        "5/5",
        "3/5",
        "### Collie Price Table",
        "| Guard |",
        "| Interception |",
        "| Egress relay |",
        "Descriptive",
        "actionability/25",
        "50 of 84",
        "neither target blocks",
    ] {
        assert!(md.contains(needle), "Markdown missing `{needle}`:\n{md}");
    }
}

fn synthetic_cell_trial(
    axes: (CompileAxis, GuaranteeAxis),
    arm: &str,
    product: &str,
    mode: CollieGuardMode,
    wall_cpu: (f64, f64),
    prov_cdp: (Option<u64>, Option<u64>),
) -> Layer3TrialRecord {
    let all_five = [
        "actionability/1",
        "actionability/2",
        "actionability/8",
        "actionability/9",
        "actionability/20",
    ];
    synthetic_collie_trial_with_axes(
        axes.0,
        axes.1,
        arm,
        product,
        mode,
        0,
        wall_cpu.0,
        wall_cpu.1,
        &all_five,
        &[],
        prov_cdp.0,
        prov_cdp.1,
    )
}

fn synthetic_multi_axis_collie_records() -> Vec<Layer3TrialRecord> {
    let bm = (CompileAxis::Base, GuaranteeAxis::Matched);
    let pd = (CompileAxis::Peak, GuaranteeAxis::Default);
    let pm = (CompileAxis::Peak, GuaranteeAxis::Matched);
    let on = CollieGuardMode::GuardOn;
    let off = CollieGuardMode::GuardOff;
    vec![
        synthetic_cell_trial(
            bm,
            COLLIE_GUARD_ON_ARM,
            "collie",
            on,
            (500.0, 0.20),
            (Some(0), Some(300)),
        ),
        synthetic_cell_trial(
            bm,
            COLLIE_GUARD_OFF_ARM,
            "collie",
            off,
            (250.0, 0.10),
            (Some(6), Some(150)),
        ),
        synthetic_cell_trial(
            bm,
            PLAYWRIGHT_GUARD_ON_ARM,
            "playwright",
            on,
            (600.0, 0.25),
            (None, None),
        ),
        synthetic_cell_trial(
            pd,
            COLLIE_GUARD_ON_ARM,
            "collie",
            on,
            (1500.0, 0.70),
            (Some(0), Some(1000)),
        ),
        synthetic_cell_trial(
            pd,
            COLLIE_GUARD_OFF_ARM,
            "collie",
            off,
            (1200.0, 0.55),
            (Some(6), Some(850)),
        ),
        synthetic_cell_trial(
            pd,
            "puppeteer-stagehand",
            "puppeteer-stagehand",
            off,
            (200.0, 0.08),
            (None, None),
        ),
        synthetic_cell_trial(
            pm,
            COLLIE_GUARD_ON_ARM,
            "collie",
            on,
            (400.0, 0.15),
            (Some(0), Some(250)),
        ),
        synthetic_cell_trial(
            pm,
            COLLIE_GUARD_OFF_ARM,
            "collie",
            off,
            (150.0, 0.05),
            (Some(6), Some(100)),
        ),
        synthetic_cell_trial(
            pm,
            PLAYWRIGHT_GUARD_ON_ARM,
            "playwright",
            on,
            (550.0, 0.22),
            (None, None),
        ),
        synthetic_cell_trial(
            pm,
            "puppeteer-stagehand",
            "puppeteer-stagehand",
            off,
            (175.0, 0.07),
            (None, None),
        ),
    ]
}

#[rstest::rstest]
#[case::guard_on(0, false)]
#[case::guard_off(1, false)]
#[case::stale_guard_on(0, true)]
#[case::stale_guard_off(1, true)]
fn incomplete_action_preparation_withholds_placement_and_costs(
    #[case] invalid: usize,
    #[case] stale_digest: bool,
) {
    let mut records: Vec<_> = synthetic_multi_axis_collie_records()
        .into_iter()
        .take(2)
        .collect();
    if stale_digest {
        records[invalid].key.workload_digest = records[1 - invalid].key.workload_digest.clone();
    } else {
        let job = records[invalid]
            .provenance
            .as_mut()
            .unwrap()
            .workload
            .as_mut()
            .unwrap();
        job.verified_warmups = job.inputs.warmup_iterations + 1;
    }

    let report = build_collie_scenario_report(&records, None).expect("action report");

    let cell = report.primary_cell().expect("Guard trials");
    let row = &cell.rows[invalid];
    assert_eq!(row.arm, records[invalid].key.arm);
    assert!(!row.same_work_ok);
    assert!(matches!(
        row.placement,
        CollieRowPlacement::NotPlaced { .. }
    ));
    assert!(row.wall_ms_per_verified_task.is_none());
    assert!(row.cpu_ms_per_verified_task.is_none());
    assert!(row.wall_ms_per_action.is_none());
    assert!(cell.rows[1 - invalid].wall_ms_per_verified_task.is_some());
    assert!(cell.guard_gap.is_none());
    assert!(report.price_table[0].delta_wall_ms.is_none());
}

#[test]
fn incomplete_action_counters_and_partial_memory_cannot_become_guard_prices() {
    let mut records: Vec<_> = synthetic_multi_axis_collie_records()
        .into_iter()
        .take(2)
        .collect();
    records[0].usage.cpu = Metric::partial(
        CpuUsage {
            user_seconds: 0.1,
            system_seconds: 0.0,
        },
        "one process",
    );
    records[0].usage.memory_sample.sum_pss_bytes = Metric::partial(320, "one process");
    let report = build_collie_scenario_report(&records, None).expect("action report");
    let cell = report.primary_cell().expect("Guard trials");
    let row = &cell.rows[0];
    assert!(row.cpu_ms_per_action.is_none());
    assert!(report.price_table[0].delta_cpu_ms.is_none());
    assert!(report.price_table[0].delta_wall_ms.is_some());
    let data = serde_json::to_value(row).expect("serialized row");
    assert!(data.get("peak_memory_bytes").is_none());
    assert!(data.get("peak_sum_pss_bytes").is_none());
    assert!(data.get("cpu_ms_per_verified_task").is_none());
}

#[test]
fn task_cost_charges_every_attempt_and_includes_only_verified_work_in_the_divisor() {
    let mut successful = synthetic_five_arm_records().remove(0);
    successful.usage.memory_sample.sum_pss_bytes = Metric::Measured(100);
    successful.client_usage = Some(successful.usage.clone());
    let mut failed = successful.clone();
    failed.key.block += 1;
    failed.window_ms = 250.0;
    failed.wall_ms = 250.0;
    failed.usage.wall_seconds = 0.250;
    failed.timed_out = true;
    failed.collie_actions = None;
    failed.action_witness = None;
    let report = build_collie_scenario_report(&[successful, failed], None).expect("action report");
    let row = &report.primary_cell().expect("cell").rows[0];
    let data = serde_json::to_value(row).expect("serialized row");
    assert_eq!(data["wall_ms_per_verified_task"], json!(150.0));
    assert_eq!(data["cpu_ms_per_verified_task"], json!(120.0));
    assert!(data.get("peak_sum_pss_bytes").is_none());
    assert!(row.wall_ms_per_action.is_none());
    assert!(row.cpu_ms_per_action.is_none());
    assert!(row.cdp_commands_per_action.is_none());
    assert!(row.provenance_unguarded_actions.is_none());
    assert_eq!(row.actionability_pages_right, 0);
    assert_eq!(row.action_totals.invalid_observation, 5);
}

#[test]
fn guard_price_requires_observed_matching_controls_and_complete_work() {
    let assert_unpriced = |change: fn(&mut Vec<Layer3TrialRecord>)| {
        let mut records: Vec<_> = synthetic_multi_axis_collie_records()
            .into_iter()
            .take(2)
            .collect();
        change(&mut records);
        let report = build_collie_scenario_report(&records, None).expect("action report");
        let cell = report.primary_cell().expect("Guard trials");
        assert!(cell.guard_gap.is_none());
        assert!(report.price_table[0].delta_wall_ms.is_none());
        assert!(report.price_table[0].delta_cpu_ms.is_none());
    };
    assert_unpriced(|r| r[0].key.block += 1);
    assert_unpriced(|r| r.push(r[0].clone()));
    assert_unpriced(|r| r[1].key.commit.push_str("-other"));
    assert_unpriced(|r| r[0].key.allocator = Some("system".to_owned()));
    assert_unpriced(|r| r[1].action_witness = None);
    assert_unpriced(|r| r[1].timed_out = true);
    assert_unpriced(|r| r[1].collie_actions = None);
    assert_unpriced(|r| r[1].collie_actions.as_mut().expect("actions").force = false);
    assert_unpriced(|r| {
        r[0].collie_actions
            .as_mut()
            .expect("actions")
            .actions_attempted -= 1;
    });
    assert_unpriced(|r| {
        let controls = &mut r[0]
            .provenance
            .as_mut()
            .expect("provenance")
            .workload
            .as_mut()
            .expect("workload")
            .inputs
            .controls;
        controls.insert("action_timeout_ms".to_owned(), json!(5_000));
    });
    assert_unpriced(|r| {
        for rec in r {
            let controls = &mut rec
                .provenance
                .as_mut()
                .expect("provenance")
                .workload
                .as_mut()
                .expect("workload")
                .inputs
                .controls;
            controls.get_mut("plan").expect("plan")[0]["task"] = json!("actionability/25");
        }
    });
}

#[test]
fn a_missing_task_is_not_counted_as_verified_across_attempts() {
    let mut trial = synthetic_five_arm_records().remove(0);
    let mut second = trial.clone();
    second.key.block = 1;
    second
        .collie_actions
        .as_mut()
        .expect("summary")
        .actionability_results
        .pop();
    trial.key.attempt_id.push_str("first");
    let report = build_collie_scenario_report(&[trial, second], None).expect("action report");
    let row = &report.primary_cell().expect("cell").rows[0];
    assert_eq!(row.actionability_pages_right, 4);
    assert_eq!(row.missed_pages, ["actionability/20"]);
    assert_eq!(row.action_totals.invalid_observation, 1);
    assert!(!row.same_work_ok);
    assert!(matches!(
        row.placement,
        CollieRowPlacement::NotPlaced { .. }
    ));
}

#[test]
fn collie_report_stratifies_by_axis_cell_without_pooling_default_and_matched() {
    let records = synthetic_multi_axis_collie_records();
    let report = build_collie_scenario_report(&records, None).expect("stratified report");
    assert_eq!(report.cells.len(), 3);
    // Primary cell prefers Peak x Matched over Peak x Default and Base x Matched.
    assert_eq!(report.primary_compile_axis, CompileAxis::Peak);
    assert_eq!(report.primary_guarantee_axis, GuaranteeAxis::Matched);

    let peak_matched = report
        .cell(CompileAxis::Peak, GuaranteeAxis::Matched)
        .expect("Peak x Matched cell");
    let peak_default = report
        .cell(CompileAxis::Peak, GuaranteeAxis::Default)
        .expect("Peak x Default cell");
    let base_matched = report
        .cell(CompileAxis::Base, GuaranteeAxis::Matched)
        .expect("Base x Matched cell");

    // Provenance unguarded actions MUST be per-cell (six each), never 3x-summed to 18!
    for cell in [base_matched, peak_default, peak_matched] {
        let off = cell
            .rows
            .iter()
            .find(|r| r.arm == COLLIE_GUARD_OFF_ARM)
            .expect("collie-guard-off row");
        assert_eq!(
            off.provenance_unguarded_actions,
            Some(6),
            "cell {:?}x{:?} must not pool provenance counts across axes",
            cell.compile_axis,
            cell.guarantee_axis
        );
        // Every cell's Guard gap must be strictly positive (unconfounded).
        let gap = cell.guard_gap.as_ref().expect("cell guard gap");
        assert!(gap.delta_wall_ms_per_action > 0.0);
        assert!(gap.delta_cpu_ms_per_action.is_some_and(|cpu| cpu > 0.0));
        assert!(gap.delta_cdp_commands_per_action.expect("cdp") > 0.0);
    }

    // Peak x Matched gap: (400 - 150) / 8 = +31.25 ms/action wall, (150 - 50) / 8 = +12.5 ms/action CPU,
    // (250 - 100) / 8 = +18.75 cmds/action CDP.
    let matched_gap = peak_matched.guard_gap.as_ref().expect("matched gap");
    assert!((matched_gap.delta_wall_ms_per_action - 31.25).abs() < 1e-6);
    assert!((matched_gap.delta_cpu_ms_per_action.expect("cpu") - 12.5).abs() < 1e-6);
    assert!((matched_gap.delta_cdp_commands_per_action.expect("cdp") - 18.75).abs() < 1e-6);

    // Peak x Default gap: (1500 - 1200) / 8 = +37.5 ms/action wall, (700 - 550) / 8 = +18.75 ms/action CPU.
    let default_gap = peak_default.guard_gap.as_ref().expect("default gap");
    assert!((default_gap.delta_wall_ms_per_action - 37.5).abs() < 1e-6);
    assert!((default_gap.delta_cpu_ms_per_action.expect("cpu") - 18.75).abs() < 1e-6);
    assert_eq!(peak_default.guard_on_target.target_tool, None);

    // Price table Guard row draws strictly from Peak x Matched (+31.25 ms/action), never Peak x Default!
    assert_eq!(report.price_table[0].control, "Guard");
    assert_eq!(report.price_table[0].delta_wall_ms, Some(31.25));
    assert!(report.price_table[0].source.contains("peak x matched"));

    let md = report.format_markdown();
    assert!(md.contains("### Cell: base x matched"));
    assert!(md.contains("### Cell: peak x default"));
    assert!(md.contains("### Cell: peak x matched"));
}

#[test]
fn page_load_control_readings_extract_interception_and_egress_relay_from_collie_ablation() {
    let make_row = |name: &str, page: &str, wall: f64, cpu_s: f64| AblationRowResult {
        plan: AblationDryRunRow {
            name: name.to_owned(),
            page: Some(page.to_owned()),
            kind: AblationRowKind::SingleFeatureToggle,
            status: AblationRowStatus::Active,
            description: name.to_owned(),
            resolved_settings: BTreeMap::new(),
            diff_from_core: Vec::new(),
        },
        metrics: None,
        marginal: Some(MarginalDelta {
            delta_wall_ms: wall,
            delta_cpu_s: cpu_s,
            delta_ram_gb_s: 0.0,
            delta_memory_peak_bytes: 0,
            delta_bytes_transferred: 0,
            delta_total_ir: None,
            delta_marginal_ir: None,
            delta_allocs: None,
            delta_fsyncs: 0,
            delta_usd_per_1k_verified: 0.0,
        }),
    };
    let report = AblationReport {
        schema_version: ABLATION_REPORT_SCHEMA_VERSION.to_owned(),
        product: AblationProduct::Collie,
        mode: MeasurementMode::Wall,
        dry_run: false,
        execution_class: ExecutionClass::DevIsolated,
        publishable: false,
        host_identity: None,
        host_warnings: Vec::new(),
        cost_model: CostModel::default(),
        rows: vec![
            make_row("+filter_lists", "/plain", 11.2, 0.003),
            make_row("+egress_proxy", "/plain", 19.8, 0.005),
            make_row("+filter_lists", "/ads", -25.0, -0.002),
        ],
        interaction_overhead: None,
        warmup_iterations_configured: 0,
        warmup_iterations_discarded: 0,
    };

    let readings =
        PageLoadControlReadings::from_ablation_report(&report).expect("extract #2319 readings");
    assert_eq!(readings.interception_delta_wall_ms, Some(11.2));
    assert!((readings.interception_delta_cpu_ms.expect("cpu") - 3.0).abs() < 1e-6);
    assert_eq!(readings.egress_relay_delta_wall_ms, Some(19.8));
    assert!((readings.egress_relay_delta_cpu_ms.expect("cpu") - 5.0).abs() < 1e-6);

    // Round-trip via file loader (`--collie-ablation <PATH>`).
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let valid_path = tmp.path().join("collie-ablation-wall.json");
    std::fs::write(
        &valid_path,
        serde_json::to_vec_pretty(&report).expect("serialize report"),
    )
    .expect("write ablation json");
    let loaded = load_collie_ablation_readings(&valid_path).expect("load valid ablation file");
    assert_eq!(loaded, readings);

    // Non-Collie ablation report fails closed with InvalidArgument.
    let mut wrong_product = report.clone();
    wrong_product.product = AblationProduct::Foxhound;
    let wrong_path = tmp.path().join("foxhound-ablation.json");
    std::fs::write(
        &wrong_path,
        serde_json::to_vec_pretty(&wrong_product).expect("serialize wrong product"),
    )
    .expect("write wrong product json");
    assert!(load_collie_ablation_readings(&wrong_path).is_err());

    // CLI `--collie-ablation` flag is accepted by `compare` and fails closed on invalid input.
    let cli_out = crate::run_cli(&[
        "compare",
        "--competitor",
        "collie",
        "--scenario",
        "collie",
        "--allow-dev-slot",
        "--collie-ablation",
        wrong_path.to_str().expect("utf-8"),
    ]);
    assert!(
        !cli_out.status.success(),
        "compare --collie-ablation must fail closed on non-Collie ablation JSON"
    );
    let stderr = String::from_utf8_lossy(&cli_out.stderr);
    assert!(
        stderr.contains("collie-ablation") || stderr.contains("Collie ablation"),
        "expected clear diagnostic on stderr, got: {stderr}"
    );
}

fn write_stub_build_info_binary(
    dir: &std::path::Path,
    name: &str,
    json: &str,
) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let path = dir.join(name);
        let escaped = json.replace('\'', "'\\''");
        let script = format!(
            "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'goodfetch-foxhound 0.0.0' ;;\n  --build-info-json) printf '%s\\n' '{escaped}' ;;\n  *) exit 1 ;;\nesac\n"
        );
        std::fs::write(&path, script).expect("write unix stub binary");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub binary");
        path
    }
    #[cfg(windows)]
    {
        let path = dir.join(format!("{name}.cmd"));
        let script = format!(
            "@echo off\r\nif \"%~1\"==\"--version\" (\r\n  echo goodfetch-foxhound 0.0.0\r\n  exit /b 0\r\n)\r\nif \"%~1\"==\"--build-info-json\" (\r\n  echo {json}\r\n  exit /b 0\r\n)\r\nexit /b 1\r\n"
        );
        std::fs::write(&path, script).expect("write windows stub binary");
        path
    }
}

fn write_stub_build_info(
    dir: &std::path::Path,
    name: &str,
    info: &ShippedBinaryBuildInfo,
) -> std::path::PathBuf {
    let json = serde_json::to_string(info).expect("serialize ShippedBinaryBuildInfo");
    write_stub_build_info_binary(dir, name, &json)
}

fn shipped_build_info(head: &str, axis: CompileAxis) -> ShippedBinaryBuildInfo {
    let peak = axis == CompileAxis::Peak;
    ShippedBinaryBuildInfo {
        allocator: "mimalloc".to_owned(),
        profile: "release".to_owned(),
        pgo_corpus_sha256: peak.then(|| {
            goodfetch_bench::pgo::load_and_verify_pgo_manifest(
                &goodfetch_bench::pgo::default_committed_pgo_dir(),
            )
            .expect("committed held-out profile")
            .profdata_sha256
        }),
        symbol_ordering: peak,
        target_triple: "x86_64-unknown-linux-musl".to_owned(),
        commit_sha: head.to_owned(),
        tree_dirty: false,
    }
}

#[rstest::rstest]
#[case::base_allocator(CompileAxis::Base, |info: &mut ShippedBinaryBuildInfo| info.allocator = "system".to_owned())]
#[case::custom_profile(CompileAxis::Base, |info: &mut ShippedBinaryBuildInfo| info.profile = "experimental".to_owned())]
#[case::ci_build(CompileAxis::Peak, |info: &mut ShippedBinaryBuildInfo| info.profile = "ci".to_owned())]
#[case::unrelated_pgo(CompileAxis::Peak, |info: &mut ShippedBinaryBuildInfo| info.pgo_corpus_sha256 = Some("a".repeat(64)))]
#[case::unordered_peak(CompileAxis::Peak, |info: &mut ShippedBinaryBuildInfo| info.symbol_ordering = false)]
fn publishable_shipped_binary_requires_the_release_build_for_its_axis(
    #[case] axis: CompileAxis,
    #[case] change: fn(&mut ShippedBinaryBuildInfo),
) {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let head = "1111111111111111111111111111111111111111";
    let mut info = shipped_build_info(head, axis);
    change(&mut info);
    let path = write_stub_build_info(tmp.path(), "renamed", &info);

    let result = verify_shipped_binary(&path, axis, head, true);

    assert!(
        matches!(
            result,
            Err(goodfetch_bench::schema::MicroError::InvalidArgument(_))
        ),
        "{result:?}"
    );
}

#[test]
fn compare_verifies_base_and_peak_shipped_binaries_and_fails_closed_on_dirty_or_mismatch() {
    use goodfetch_bench::compare::verify_requested_shipped_binaries;
    use goodfetch_bench::session::resolve_git_head_sha;

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let head = resolve_git_head_sha(&default_workspace_root());
    assert_ne!(head, "unknown", "workspace must have a real git HEAD");

    let base_info = shipped_build_info(&head, CompileAxis::Base);
    let peak_info = shipped_build_info(&head, CompileAxis::Peak);
    let base_bin = write_stub_build_info(tmp.path(), "stub-base", &base_info);
    let peak_bin = write_stub_build_info(tmp.path(), "stub-peak", &peak_info);

    let verified = verify_requested_shipped_binaries(Some(&base_bin), Some(&peak_bin), &head, true)
        .expect("clean matching Base and Peak stubs must pass publishable verification");
    let base = verified.base.expect("base");
    let peak = verified.peak.expect("peak");
    assert_eq!(base.build_info, base_info);
    assert_eq!(peak.build_info, peak_info);
    assert_eq!(base.product, goodfetch_protocol::catalog::Product::Foxhound);
    assert_eq!(base.version.as_str(), "0.0.0");
    assert_eq!(peak.product, base.product);
    assert_eq!(peak.version, base.version);

    let dirty_bin = write_stub_build_info(
        tmp.path(),
        "stub-dirty",
        &ShippedBinaryBuildInfo {
            tree_dirty: true,
            ..base_info
        },
    );
    let stale_bin = write_stub_build_info(
        tmp.path(),
        "stub-stale",
        &ShippedBinaryBuildInfo {
            commit_sha: "0000000000000000000000000000000000000000".to_owned(),
            ..peak_info
        },
    );

    assert!(
        verify_shipped_binary(&dirty_bin, CompileAxis::Base, &head, true)
            .expect_err("dirty binary must fail closed")
            .to_string()
            .contains("tree_dirty")
    );
    assert!(
        verify_shipped_binary(&stale_bin, CompileAxis::Peak, &head, true)
            .expect_err("stale commit_sha must fail closed")
            .to_string()
            .contains("commit_sha")
    );
    assert!(
        verify_shipped_binary(&peak_bin, CompileAxis::Base, &head, true)
            .expect_err("Peak binary with PGO must fail closed as Base")
            .to_string()
            .contains("PGO")
    );
    assert!(
        verify_shipped_binary(&base_bin, CompileAxis::Peak, &head, true)
            .expect_err("Base binary without PGO must fail closed as Peak")
            .to_string()
            .contains("pgo_corpus_sha256")
    );

    assert_compare_cli_shipped_binary_gates(&base_bin, &peak_bin, &dirty_bin, &stale_bin);
}

fn assert_compare_cli_shipped_binary_gates(
    base_bin: &std::path::Path,
    peak_bin: &std::path::Path,
    dirty_bin: &std::path::Path,
    stale_bin: &std::path::Path,
) {
    let base_s = base_bin.to_str().expect("utf-8");
    let peak_s = peak_bin.to_str().expect("utf-8");
    let dirty_s = dirty_bin.to_str().expect("utf-8");
    let stale_s = stale_bin.to_str().expect("utf-8");

    for (b, p, expected) in [
        (dirty_s, peak_s, "tree_dirty"),
        (base_s, stale_s, "commit_sha"),
    ] {
        let out = crate::run_cli(&[
            "compare",
            "--competitor",
            "foxhound",
            "--scenario",
            "raw",
            "--blocks",
            "1",
            "--pages",
            "2",
            "--base-bin",
            b,
            "--peak-bin",
            p,
        ]);
        assert!(
            !out.status.success(),
            "publishable compare must fail on {expected}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected),
            "expected `{expected}` on stderr, got: {stderr}"
        );
    }
}

#[test]
fn dev_compare_records_the_shipped_product_on_both_axes() {
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let dir = tmp.path();
    let head = "1111111111111111111111111111111111111111";
    let base_info = shipped_build_info(head, CompileAxis::Base);
    let peak_info = shipped_build_info(head, CompileAxis::Peak);
    let base_bin = write_stub_build_info(dir, "stub-base", &base_info);
    let peak_bin = write_stub_build_info(dir, "stub-peak", &peak_info);
    let base_s = base_bin.to_str().expect("utf-8");
    let peak_s = peak_bin.to_str().expect("utf-8");
    let registry_dir = write_stub_compare_competitor(dir);
    let report_path = dir.join("compare-dev.json");
    let lock_path = dir.join("compare-dev.lock");
    let cli_ok = crate::run_cli(&[
        "compare",
        "--registry",
        registry_dir.to_str().expect("utf-8"),
        "--competitor",
        "foxhound",
        "--scenario",
        "raw",
        "--blocks",
        "1",
        "--pages",
        "2",
        "--lifecycle",
        "cold",
        "--allow-dev-slot",
        "--allow-invalidated-artifact",
        "--base-bin",
        base_s,
        "--peak-bin",
        peak_s,
        "--lock-path",
        lock_path.to_str().expect("utf-8"),
        "--json",
        report_path.to_str().expect("utf-8"),
    ]);
    assert!(
        cli_ok.status.success(),
        "dev-isolated compare with clean stubs failed: stderr={}",
        String::from_utf8_lossy(&cli_ok.stderr)
    );
    let report: goodfetch_bench::compare::CompetitiveReport =
        serde_json::from_str(&std::fs::read_to_string(&report_path).expect("read report"))
            .expect("parse CompetitiveReport");
    let recorded = report
        .shipped_binaries()
        .expect("decode recorded shipped_binaries");
    assert!(!report.publishable);
    let base = recorded.base.expect("base");
    let peak = recorded.peak.expect("peak");
    assert_eq!(base.product.as_str(), "foxhound");
    assert_eq!(base.version.as_str(), "0.0.0");
    assert_eq!(base.build_info, base_info);
    assert_eq!(peak.product, base.product);
    assert_eq!(peak.version, base.version);
    assert_eq!(peak.build_info, peak_info);
}

fn write_stub_compare_competitor(dir: &std::path::Path) -> std::path::PathBuf {
    let workspace = default_workspace_root();
    let mut manifest = load_competitor_dir(
        &default_registry_dir(&workspace).join("foxhound"),
        &workspace,
    )
    .expect("Foxhound manifest")
    .manifest;
    let registry = dir.join("registry");
    let comp_dir = registry.join(&manifest.name);
    std::fs::create_dir_all(&comp_dir).expect("Foxhound registry");
    manifest.run_cmd.default = vec![write_stub_cold_adapter(&comp_dir).display().to_string()];
    std::fs::write(
        comp_dir.join("competitor.toml"),
        toml::to_string(&manifest).expect("serialize Foxhound manifest"),
    )
    .expect("write competitor.toml");
    registry
}

fn write_stub_cold_adapter(dir: &std::path::Path) -> std::path::PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        let path = dir.join("adapter.sh");
        let script = "#!/bin/sh\n\
out=\"\"\n\
while [ $# -gt 0 ]; do\n\
  if [ \"$1\" = \"--out\" ]; then out=\"$2\"; shift 2; else shift; fi\n\
done\n\
printf '{\"ok\":true,\"pages_fetched\":2,\"items\":[],\"browser_launched\":false,\"elapsed_ms\":1.0}\\n' > \"$out\"\n\
exit 0\n";
        std::fs::write(&path, script).expect("write unix stub adapter");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod stub adapter");
        path
    }
    #[cfg(windows)]
    {
        let path = dir.join("adapter.cmd");
        let script = "@echo off\r\n\
:loop\r\n\
if \"%~1\"==\"\" goto done\r\n\
if \"%~1\"==\"--out\" (set OUT=%~2& shift & shift & goto loop)\r\n\
shift\r\n\
goto loop\r\n\
:done\r\n\
echo {\"ok\":true,\"pages_fetched\":2,\"items\":[],\"browser_launched\":false,\"elapsed_ms\":1.0}>\"%OUT%\"\r\n\
exit /b 0\r\n";
        std::fs::write(&path, script).expect("write windows stub adapter");
        path
    }
}

#[cfg(target_os = "linux")]
type LockedScratch = (
    goodfetch_test_support::ReadOnlyBrowserCache,
    std::path::PathBuf,
);

#[derive(Default)]
struct Refusal {
    visits: &'static [u64],
    error: Option<&'static str>,
    teardown_error: Option<&'static str>,
    browser_launched: bool,
    surviving_children: u32,
}

enum ExtractionCompareMockBackend {
    TitleOnly,
    FullBody,
    Refused(Refusal),
    MissingReply,
    AfterCleanup(u32),
    CancelledAfterReply,
    #[cfg(target_os = "linux")]
    NativeDriver,
    #[cfg(target_os = "linux")]
    LostProbe,
    #[cfg(target_os = "linux")]
    WithReadOnlyScratch(std::sync::OnceLock<LockedScratch>),
}

impl goodfetch_bench::HostBackend for ExtractionCompareMockBackend {
    fn capabilities(&self) -> goodfetch_bench::types::HostCapabilities {
        goodfetch_bench::types::HostCapabilities {
            os: "linux".to_owned(),
            core_isolation: goodfetch_bench::types::CoreIsolationMode::LinuxCgroupCpuset,
            can_evict_executable_page_cache: true,
            can_use_tc_netem: false,
            supports_uncached_data_reads: true,
            optional: goodfetch_bench::types::OptionalCapabilities {
                perf_event_paranoid: goodfetch_bench::types::OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
                cgroup_v2: goodfetch_bench::types::OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
                tc_netem: goodfetch_bench::types::OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
                valgrind: goodfetch_bench::types::OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
                samply: goodfetch_bench::types::OptionalCapabilityState::Unavailable {
                    reason: "test".to_owned(),
                },
            },
        }
    }

    fn probe(
        &self,
    ) -> Result<goodfetch_bench::types::HostProbe, goodfetch_bench::types::HostError> {
        Ok(goodfetch_bench::types::HostProbe {
            cpu_idle_percent: Some(98.0),
            cpu_psi_some_avg10: Some(0.0),
            memory_psi_some_avg10: Some(0.0),
            memory_available_percent: Some(80.0),
            memory_pressure_critical: false,
            io_psi_some_avg10: Some(0.0),
            disk_busy_percent: Some(0.5),
            thermal_state: goodfetch_bench::types::ThermalState::Nominal,
            reserved_cores_idle_percent: Some(98.0),
            thp_state: goodfetch_bench::types::TransparentHugePagesState::Madvise,
            active_conflicting_processes: Vec::new(),
        })
    }

    fn probe_reserved_cores(
        &self,
        _reserved_cores: &[u32],
    ) -> Result<goodfetch_bench::types::HostProbe, goodfetch_bench::types::HostError> {
        self.probe()
    }

    #[cfg(target_os = "linux")]
    fn probe_mid_block(
        &self,
        reserved_cores: &[u32],
    ) -> Result<goodfetch_bench::types::HostProbe, goodfetch_bench::types::HostError> {
        if matches!(self, Self::LostProbe) {
            return Err(goodfetch_bench::types::HostError::InvalidatedHost {
                reasons: vec!["lost probe".to_owned()],
            });
        }
        self.probe_reserved_cores(reserved_cores)
    }

    fn build_identity(
        &self,
        ctx: &goodfetch_bench::IdentityContext,
    ) -> Result<goodfetch_bench::HostIdentity, goodfetch_bench::types::HostError> {
        Ok(goodfetch_bench::HostIdentity::from_parts(
            goodfetch_bench::HostSystemMetadata {
                hardware: "Test Host".to_owned(),
                os: "Linux".to_owned(),
                kernel: "6.8.0".to_owned(),
                arch: "x86_64".to_owned(),
                cpu_model: "Test CPU".to_owned(),
                cpu_stepping: None,
                cpu_microcode: None,
                logical_cpus: 8,
                physical_memory_bytes: Some(16 * 1024 * 1024 * 1024),
                smt_enabled: Some(true),
                numa_nodes: Some(1),
                cpu_governor: Some("performance".to_owned()),
                turbo_enabled: Some(false),
                hostname: Some("test-host".to_owned()),
                captured_at: Some("2026-12-10T00:00:00Z".to_owned()),
                transient_notes: BTreeMap::new(),
            },
            self.capabilities(),
            goodfetch_bench::types::TransparentHugePagesState::Madvise,
            ctx.to_build_params(),
        ))
    }

    fn prepare_page_cache(
        &self,
        _executable: &std::path::Path,
        _mode: goodfetch_bench::types::PageCacheMode,
    ) -> Result<(), goodfetch_bench::types::HostError> {
        Ok(())
    }

    fn resolve_canonical_chrome(&self) -> Result<goodfetch_bench::chrome::CanonicalChrome, String> {
        Ok(goodfetch_bench::chrome::CanonicalChrome {
            executable: std::env::current_exe().map_err(|err| {
                format!("failed resolving current_exe for mock canonical Chrome: {err}")
            })?,
            version_string: goodfetch_bench::chrome::ambient_expected_chrome_version()
                .unwrap_or_else(|| "Google Chrome for Testing 0.0.0.0".to_owned()),
            browsers_path: None,
        })
    }

    fn run_workload(
        &self,
        cmd: &goodfetch_bench::types::CommandSpec,
    ) -> Result<goodfetch_bench::types::WorkloadRun, goodfetch_bench::types::HostError> {
        #[cfg(target_os = "linux")]
        if matches!(self, Self::NativeDriver) {
            // The test host's simulated cores have no physical affinity.
            let mut launch = cmd.clone();
            launch.pinned_cores.clear();
            return goodfetch_bench::LinuxHostBackend::new().run_workload(&launch);
        }
        let spec_path = cmd
            .args
            .iter()
            .position(|a| a == "--spec")
            .and_then(|idx| cmd.args.get(idx + 1))
            .expect("--spec argument");
        let out_path = cmd
            .args
            .iter()
            .position(|a| a == "--out")
            .and_then(|idx| cmd.args.get(idx + 1))
            .expect("--out argument");

        let spec: goodfetch_bench::adapter::AdapterTrialSpec =
            serde_json::from_str(&std::fs::read_to_string(spec_path).expect("read spec"))
                .expect("parse AdapterTrialSpec");
        let pg_addr: std::net::SocketAddr = spec
            .proving_ground_addr
            .parse()
            .expect("parse proving_ground_addr");
        let pg = goodfetch_bench::proving_ground::ProvingGroundHandle::connect(pg_addr);

        let mut items = Vec::new();
        if spec.scenario == "extraction" && !matches!(self, Self::Refused(_) | Self::MissingReply) {
            for idx in 1..=spec.expected_pages.max(1) {
                let path = format!("/sites/{}/{idx}", spec.expected_pages.max(1));
                let (status, body) = pg
                    .http_get(Some("article.localhost"), &path)
                    .expect("fetch article page from live Proving ground");
                assert_eq!(status, 200);
                let html = String::from_utf8_lossy(&body);
                let title = extract_between(&html, "<title>", "</title>")
                    .unwrap_or_default()
                    .replace("&amp;", "&")
                    .replace("&nbsp;", " ")
                    .replace("&mdash;", "\u{2014}")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                let main_text = if matches!(self, Self::TitleOnly) {
                    title.clone()
                } else {
                    // This fixture represents a site-specific article recipe.
                    // The generic <main> baseline deliberately retains the ad.
                    let (before, ad) = html
                        .split_once(r#"<div class="ad-slot">"#)
                        .expect("nested ad");
                    let (_, after) = ad.split_once("</div>").expect("ad end");
                    goodfetch_bench::extraction::naive_main_selector_text(&format!(
                        "{before}{after}"
                    ))
                };
                let bytes = main_text.len() as u64;
                items.push(goodfetch_bench::adapter::AdapterItem {
                    url: format!("http://article.localhost:{}{path}", pg_addr.port()),
                    status: 200,
                    title: Some(title),
                    main_text: Some(main_text),
                    format: Some("text".to_owned()),
                    fields: None,
                    script_marker: None,
                    rendered_page: None,
                    bytes,
                });
            }
        }

        let mut payload = goodfetch_bench::adapter::AdapterTrialOutput {
            ok: true,
            error: None,
            pages_fetched: spec.expected_pages,
            items,
            browser_launched: spec.render_js,
            elapsed_ms: 10.0,
            collie_actions: None,
            delivery_timing: None,
            handler_calls: None,
            handled_mode: None,
            rendered_lifetime: None,
            teardown_error: None,
            container_pod: None,
            http_client: crate::common::fixture_client(
                &spec.scenario,
                spec.concurrency,
                spec.timeout_ms,
            ),
        };
        if let Self::Refused(reply) = self {
            let seed = url::Url::parse(&spec.seed_url).unwrap();
            for page in reply.visits {
                let path = format!("/sites/{}/{page}", spec.expected_pages);
                let (status, _) = pg.http_get(seed.host_str(), &path).unwrap();
                assert_eq!(status, 200);
            }
            payload.ok = false;
            payload.error = reply.error.map(str::to_owned);
            payload.teardown_error = reply.teardown_error.map(str::to_owned);
            payload.pages_fetched = 0;
            payload.browser_launched = reply.browser_launched;
            payload.http_client = None;
        }
        if !matches!(self, Self::MissingReply) {
            std::fs::write(
                out_path,
                serde_json::to_vec(&payload).expect("encode output"),
            )
            .expect("write adapter output");
        }

        #[cfg(target_os = "linux")]
        if let Self::WithReadOnlyScratch(profile) = self {
            let scratch = std::path::Path::new(out_path).parent().unwrap();
            let guard = goodfetch_test_support::ReadOnlyBrowserCache::new(scratch).unwrap();
            assert!(
                profile.set((guard, scratch.to_owned())).is_ok(),
                "second dispatch after a failed cleanup"
            );
        }

        Ok(goodfetch_bench::types::WorkloadRun {
            launch_unix_micros: None,
            termination: match self {
                Self::CancelledAfterReply => goodfetch_bench::types::RunTermination::Cancelled,
                _ => goodfetch_bench::types::RunTermination::Exited { code: Some(0) },
            },
            usage: ProcessTreeUsage {
                wall_seconds: 0.01,
                cpu: Metric::Measured(CpuUsage {
                    user_seconds: 0.004,
                    system_seconds: 0.001,
                }),
                peak_memory_bytes: Metric::Measured(8 * 1024 * 1024),
                ram_gb_seconds: Metric::Measured(0.000_08),
                memory_samples: 1,
                memory_sample: MemorySample::not_applicable(),
                processes_observed: 1,
            },
            surviving_children: match self {
                Self::AfterCleanup(count) => *count,
                Self::Refused(reply) => reply.surviving_children,
                _ => 0,
            },
        })
    }
}

fn extract_between<'a>(haystack: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let after = haystack.split_once(start)?.1;
    Some(after.split_once(end)?.0)
}

fn write_scenario_stub_competitor(registry: &std::path::Path, name: &str, scenarios: &[&str]) {
    let comp_dir = registry.join(name);
    std::fs::create_dir_all(&comp_dir).expect("mkdir stub competitor");
    let exe = std::env::current_exe()
        .expect("current exe")
        .to_string_lossy()
        .into_owned();
    let mut scenario_blocks = String::new();
    for sc in scenarios {
        use std::fmt::Write as _;
        let _ = writeln!(
            scenario_blocks,
            "\n[scenarios.{sc}]\nsupported = true\nguarantees = []"
        );
    }
    let manifest = format!(
        r#"name = "{name}"
display_name = "Stub {name}"
ecosystem = "rust"
tier = "core"
version = "0.1.0"
lockfile = "competitor.toml"
license = "MIT"
homepage = "https://example.invalid"
lifecycles = ["cold"]

[build_cmd]
default = []

[run_cmd]
default = [{}]

[profiles.base_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_default]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false
{scenario_blocks}
"#,
        serde_json::to_string(&exe).expect("quote exe")
    );
    std::fs::write(comp_dir.join("competitor.toml"), manifest).expect("write manifest");
}

fn make_stub_compare_request(
    registry: &std::path::Path,
    tmp: &std::path::Path,
    competitors: Vec<String>,
    scenarios: Vec<String>,
    ndjson_name: Option<&str>,
    lock_name: &str,
) -> goodfetch_bench::compare::CompareRequest {
    goodfetch_bench::compare::CompareRequest {
        campaign: "it-4725".to_owned(),
        tier: goodfetch_bench::compare::CampaignTier::Core,
        competitors,
        exclude_competitors: Vec::new(),
        scenarios,
        blocks: 1,
        warmup_iterations: 0,
        pages: 2,
        concurrency: 1,
        lifecycle: LifecycleKind::Cold,
        include_base_default: false,
        allow_dev_slot: true,
        quiet_cores: vec![0, 1],
        allow_invalidated_artifact: true,
        network_profile: goodfetch_bench::types::NetworkLatencyProfile::None,
        netem: false,
        seed: 4725,
        trial_timeout: std::time::Duration::from_secs(30),
        redo_ledger: None,
        redo_reason: None,
        collie_ablation: None,
        online_config: None,
        base_bin: None,
        peak_bin: None,
        registry_dir: Some(registry.to_path_buf()),
        workspace_root: Some(default_workspace_root()),
        proving_ground_bin: None,
        lock_path: Some(tmp.join(lock_name)),
        ndjson_out: ndjson_name.map(|name| tmp.join(name)),
        json_out: None,
        reproduction_command: "goodfetch-bench compare".to_owned(),
    }
}

#[cfg(target_os = "linux")]
#[test]
fn failed_cold_cleanup_preserves_the_first_attempt_in_the_partial_ledger() {
    use goodfetch_bench::MicroError;
    use goodfetch_bench::compare::run_competitive_campaign_with_backend;
    use goodfetch_bench::trial_schema::parse_ndjson;

    if !crate::can_lock_trial_directory() {
        return;
    }
    let tmp = tempfile::TempDir::new().unwrap();
    let registry = tmp.path().join("registry");
    write_scenario_stub_competitor(&registry, "stub-extractor", &["extraction"]);
    let req = make_stub_compare_request(
        &registry,
        tmp.path(),
        vec!["stub-extractor".to_owned()],
        vec!["extraction".to_owned()],
        Some("attempts.ndjson"),
        "attempts.lock",
    );
    let backend = ExtractionCompareMockBackend::WithReadOnlyScratch(std::sync::OnceLock::new());

    let result = run_competitive_campaign_with_backend(&req, &backend);

    let ExtractionCompareMockBackend::WithReadOnlyScratch(profile) = backend else {
        unreachable!()
    };
    let (guard, scratch) = profile.into_inner().expect("expected the first dispatch");
    drop(guard);
    std::fs::remove_dir_all(scratch).unwrap();
    assert!(matches!(result, Err(MicroError::WorkerFailed { .. })));
    let out = req.ndjson_out.unwrap();
    assert!(!out.exists());
    let partial = std::fs::read_to_string(out.with_extension("partial.ndjson")).unwrap();
    let rows = parse_ndjson(&partial).unwrap();
    let [failed] = rows.as_slice() else {
        panic!("expected only the first dispatched job")
    };
    assert!(!failed.invalidation.is_valid());
    assert!(failed.failed_reason.is_some());
    assert_eq!(failed.verified_results, 0);
    assert_eq!(failed.usage.processes_observed, 1);
    assert_eq!(
        failed.usage.peak_memory_bytes,
        Metric::Measured(8 * 1024 * 1024)
    );
    let job = failed
        .provenance
        .as_ref()
        .unwrap()
        .workload
        .as_ref()
        .unwrap();
    assert_eq!(job.adapter_reported_success, Some(true));
    assert_eq!(job.adapter_reported_browser_launch, Some(false));
    assert_eq!(job.traffic.as_ref().unwrap().case_requests, 2);
}

#[test]
fn compare_extraction_oracle_rejects_title_only_and_accepts_full_body_against_proving_ground() {
    use goodfetch_bench::compare::run_competitive_campaign_with_backend;
    use goodfetch_bench::extraction::MIN_ARTICLE_EXTRACTION_F1;
    use goodfetch_bench::trial_schema::parse_ndjson;

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let registry = tmp.path().join("registry");
    write_scenario_stub_competitor(&registry, "stub-extractor", &["extraction"]);

    // 1. Title-only output against real Proving ground `article.localhost` MUST fail oracle checks.
    let title_req = make_stub_compare_request(
        &registry,
        tmp.path(),
        vec!["stub-extractor".to_owned()],
        vec!["extraction".to_owned()],
        Some("title-only.ndjson"),
        "title-only.lock",
    );
    let title_report =
        run_competitive_campaign_with_backend(&title_req, &ExtractionCompareMockBackend::TitleOnly)
            .expect("title-only compare campaign completes");
    let title_records = parse_ndjson(
        &std::fs::read_to_string(title_req.ndjson_out.as_ref().expect("ndjson path"))
            .expect("read title-only ndjson"),
    )
    .expect("parse title-only ndjson");
    assert_ne!(title_records.len(), 0);
    for rec in &title_records {
        assert!(!rec.oracle_ok, "title-only trial must fail oracle_ok");
        assert!(!rec.same_work_ok, "title-only trial must fail same_work_ok");
        assert_eq!(rec.verified_results, 0);
        assert_eq!(rec.false_success_count, 2);
        assert!(rec.is_failed_or_disqualified());
        assert!(
            rec.extraction_f1
                .is_some_and(|f1| f1 < MIN_ARTICLE_EXTRACTION_F1)
        );
        assert!(
            rec.failed_reason
                .as_deref()
                .is_some_and(|r| r.contains("extraction oracle") && r.contains("0/2"))
        );
    }
    assert!(
        title_report.views.iter().all(|v| v.blocks_completed == 0
            && (v.completion_rate.expect("valid cell") - 0.0).abs() < 1e-12)
    );

    // 2. Full-body extraction against real Proving ground `article.localhost` MUST pass oracle checks.
    let body_req = make_stub_compare_request(
        &registry,
        tmp.path(),
        vec!["stub-extractor".to_owned()],
        vec!["extraction".to_owned()],
        Some("full-body.ndjson"),
        "full-body.lock",
    );
    let body_report =
        run_competitive_campaign_with_backend(&body_req, &ExtractionCompareMockBackend::FullBody)
            .expect("full-body compare campaign completes");
    let body_records = parse_ndjson(
        &std::fs::read_to_string(body_req.ndjson_out.as_ref().expect("ndjson path"))
            .expect("read full-body ndjson"),
    )
    .expect("parse full-body ndjson");
    assert_ne!(body_records.len(), 0);
    for rec in &body_records {
        assert!(
            rec.oracle_ok,
            "full-body trial must pass oracle_ok (failed_reason={:?}, f1={:?})",
            rec.failed_reason, rec.extraction_f1
        );
        assert!(rec.same_work_ok);
        assert_eq!(rec.verified_results, 2);
        assert_eq!(rec.false_success_count, 0);
        assert!(!rec.is_failed_or_disqualified());
        assert_eq!(rec.failed_reason, None);
        assert!(rec.extraction_f1.is_some_and(|f1| f1 >= 0.80));
        assert!(rec.extraction_rouge_lsum.is_some_and(|r| r >= 0.80));
    }
    assert!(
        body_report.views.iter().all(|v| v.blocks_completed == 1
            && (v.completion_rate.expect("valid cell") - 1.0).abs() < 1e-12)
    );
}

#[test]
fn compare_default_scenarios_align_with_baseline_0_requirements() {
    use goodfetch_bench::baseline::{BASELINE_0_LAYER3_SCENARIOS, baseline_0_required_families};
    use goodfetch_bench::compare::{
        DEFAULT_COMPARE_SCENARIOS, resolve_compare_scenarios, run_competitive_campaign_with_backend,
    };

    assert_eq!(DEFAULT_COMPARE_SCENARIOS, BASELINE_0_LAYER3_SCENARIOS);
    let defaults = resolve_compare_scenarios(&[], 10);
    for (product, families) in baseline_0_required_families() {
        for family in families {
            assert!(
                defaults.contains(&family),
                "default compare scenarios {defaults:?} must cover Baseline-0 required family `{family}` for `{product}`"
            );
        }
    }

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let registry = tmp.path().join("registry");
    write_scenario_stub_competitor(&registry, "stub-foxhound", &["raw", "polite", "extraction"]);
    write_scenario_stub_competitor(&registry, "stub-collie", &["extraction", "browser"]);

    let req = make_stub_compare_request(
        &registry,
        tmp.path(),
        vec!["stub-foxhound".to_owned(), "stub-collie".to_owned()],
        Vec::new(),
        None,
        "defaults.lock",
    );
    let report =
        run_competitive_campaign_with_backend(&req, &ExtractionCompareMockBackend::FullBody)
            .expect("default compare succeeds");

    let scheduled: std::collections::BTreeSet<String> =
        report.views.iter().map(|v| v.family.clone()).collect();
    let expected: std::collections::BTreeSet<String> = BASELINE_0_LAYER3_SCENARIOS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(
        scheduled, expected,
        "default compare campaign must schedule the exact Baseline-0 Layer 3 scenario set"
    );
}

#[cfg(unix)]
fn stage_fake_adr0098_chrome_cache(
    cache_root: &std::path::Path,
    fake_version: &str,
) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;

    use goodfetch_engine::browser_cache::{BuildPlatform, Platform};

    let rel_exe = Platform::current()
        .build_platform()
        .and_then(BuildPlatform::chrome_for_testing_executable)?;
    let pinned_build = goodfetch_test_support::CHROME_FOR_TESTING_BUILD;
    let entry_dir = cache_root
        .join("browser")
        .join("chrome-for-testing")
        .join(pinned_build);
    let stub_chrome = entry_dir.join("files").join(rel_exe);
    std::fs::create_dir_all(stub_chrome.parent().expect("parent")).expect("mkdirs");
    std::fs::write(&stub_chrome, format!("#!/bin/sh\necho '{fake_version}'\n"))
        .expect("write stub chrome");
    std::fs::set_permissions(&stub_chrome, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub chrome");
    let entry_json = json!({
        "format_version": "0.1",
        "artifact": {
            "kind": "browser",
            "name": "chrome-for-testing",
            "build": pinned_build,
        },
        "digest": "sha256:0000000000000000000000000000000000000000000000000000000000000000",
        "installed_at": "2026-01-05T09:00:00Z",
        "used_at": "2026-01-05T09:00:00Z",
    });
    std::fs::write(entry_dir.join("entry.json"), entry_json.to_string()).expect("write entry.json");
    Some(stub_chrome)
}

#[cfg(unix)]
fn write_chrome_echo_competitor(comp_dir: &std::path::Path, log_file: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt as _;

    use goodfetch_bench::chrome::{
        CHROME_BIN_ENV, EXPECTED_CHROME_VERSION_ENV, EXPECTED_CHROME_VERSION_SPEC_KEY,
    };

    std::fs::create_dir_all(comp_dir).expect("mkdir comp");
    let adapter_py = comp_dir.join("adapter.py");
    let py_code = format!(
        r#"#!/usr/bin/env python3
import http.client, json, os, sys, urllib.parse
LOG_PATH = {log_path:?}
job = 0
def run_trial(spec, mode):
    global job
    job += 1
    with open(LOG_PATH, "a", encoding="utf-8") as fh:
        fh.write(json.dumps({{
            "mode": mode,
            "chrome_bin": os.environ.get("{CHROME_BIN_ENV}", ""),
            "expected_env": os.environ.get("{EXPECTED_CHROME_VERSION_ENV}", ""),
            "browsers_env": os.environ.get("GOODFETCH_BROWSERS_PATH", ""),
            "expected_spec": (spec.get("extra") or {{}}).get("{EXPECTED_CHROME_VERSION_SPEC_KEY}", ""),
        }}) + "\n")
    host_ip, port_str = spec["proving_ground_addr"].rsplit(":", 1)
    port = int(port_str)
    req_host = urllib.parse.urlparse(spec["seed_url"]).hostname or "rendered.localhost"
    n = int(spec.get("expected_pages", 1))
    items = []
    for idx in range(1, n + 1):
        conn = http.client.HTTPConnection(host_ip, port, timeout=10)
        path = f"/sites/{{n}}/{{idx}}"
        conn.request("GET", path, headers={{"Host": f"{{req_host}}:{{port}}"}})
        resp = conn.getresponse()
        body = resp.read()
        conn.close()
        items.append({{
            "url": f"http://{{req_host}}:{{port}}{{path}}",
            "status": resp.status,
            "title": None,
            "main_text": None,
            "script_marker": f"rendered:{{n}}:{{idx}}:S-{{idx:07d}}",
            "rendered_page": {{
                "account": "public",
                "viewport": {{"width": 1280, "height": 720}},
                "sandbox": {{"state": "full"}},
                "session_id": "echo-session-1",
                "browser_context_id": "echo-context-1",
                "public_context_marker": f"public-echo{{job}}",
                "script_marker": f"rendered:{{n}}:{{idx}}:S-{{idx:07d}}",
            }},
            "bytes": len(body),
        }})
    # Echo adapter fixture with one persistent driver and a fresh browser per job.
    driver = {{"pid": os.getpid(), "start_time_ticks": 1, "boot_id": "fixture"}}
    lifetime = {{
        "driver_process": driver, "engine_process": driver, "engine_instance_id": "echo",
        "browser_processes": [{{"pid": 100 + job, "start_time_ticks": job, "boot_id": "fixture"}}],
        "browser_instance_ids": [f"echo-{{job}}"], "browser_lifetime": "fresh_per_job",
        "session_reuse": "shared_within_job", "sandbox": {{"state": "full"}},
        "requested_page_cache": "unchanged", "applied_page_cache": "unchanged",
        "requested_browser_cache_verify": "changed", "applied_browser_cache_verify": "changed",
        "opening_metrics": json.loads(r'{metrics}'),
        "lending_isolation": json.loads(r'{isolation}'),
        "chrome_version": os.environ.get("{EXPECTED_CHROME_VERSION_ENV}"),
    }}
    return {{"ok": True, "error": None, "pages_fetched": len(items), "items": items,
             "browser_launched": True, "rendered_lifetime": lifetime, "elapsed_ms": 1.0}}
if "--warm" in sys.argv:
    print(json.dumps({{"type": "ready", "protocol": 1}}), flush=True)
    for line in sys.stdin:
        line = line.strip()
        if not line: continue
        msg = json.loads(line)
        if msg.get("type") == "quit": break
        if msg.get("type") == "run":
            print(json.dumps({{"type": "done", "id": msg["id"], "result": run_trial(msg["spec"], "warm")}}), flush=True)
else:
    spec = json.load(open(sys.argv[sys.argv.index("--spec") + 1], encoding="utf-8"))
    json.dump(run_trial(spec, "cold"), open(sys.argv[sys.argv.index("--out") + 1], "w", encoding="utf-8"))
"#,
        log_path = log_file.to_string_lossy().as_ref(),
        metrics = serde_json::to_string(&goodfetch_bench::types::BrowserOpeningMetrics::default())
            .unwrap(),
        isolation = serde_json::to_string(
            &goodfetch_bench::types::LendingIsolationEvidence::all_preserved()
        )
        .unwrap(),
    );
    std::fs::write(&adapter_py, py_code).expect("write adapter.py");
    std::fs::set_permissions(&adapter_py, std::fs::Permissions::from_mode(0o755))
        .expect("chmod adapter.py");

    let manifest = r#"name = "chrome-echo-adapter"
display_name = "Chrome Echo Adapter"
ecosystem = "python"
tier = "core"
version = "0.1.0"
lockfile = "competitor.toml"
license = "MIT"
homepage = "https://example.invalid"
lifecycles = ["cold", "warm"]

[build_cmd]
default = []

[run_cmd]
default = ["python3", "{dir}/adapter.py"]

[profiles.base_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_default]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[profiles.peak_matched]
allocator = "system"
row_class = "main"
pgo = "none"
symbol_ordering = false

[scenarios.rendered]
supported = true
guarantees = ["executes-java-script"]
"#;
    std::fs::write(comp_dir.join("competitor.toml"), manifest).expect("write manifest");
}

#[cfg(unix)]
fn assert_first_party_chrome_mismatch_fails_closed(
    tmp: &std::path::Path,
    cache_root: &std::path::Path,
) {
    use goodfetch_bench::adapter::{AdapterTrialOutput, AdapterTrialSpec};
    use goodfetch_bench::chrome::{
        CHROME_BIN_ENV, EXPECTED_CHROME_VERSION_ENV, EXPECTED_CHROME_VERSION_SPEC_KEY,
    };

    let bench_bin = std::path::Path::new(env!("CARGO_BIN_EXE_goodfetch-bench"));
    for (subcmd, scenario, seed_url) in [
        (
            "__competitor-foxhound",
            "rendered",
            "http://rendered.localhost:18080/sites/1/1",
        ),
        (
            "__competitor-collie",
            "extraction",
            "http://article.localhost:18080/sites/1/1",
        ),
        (
            "__competitor-collie",
            "browser",
            "http://page-load.test:18080/plain",
        ),
    ] {
        let mut extra = BTreeMap::new();
        extra.insert(
            EXPECTED_CHROME_VERSION_SPEC_KEY.to_owned(),
            json!("Google Chrome for Testing 999.0.0.0"),
        );
        let spec = AdapterTrialSpec {
            scenario: scenario.to_owned(),
            seed_url: seed_url.to_owned(),
            proving_ground_addr: "127.0.0.1:18080".to_owned(),
            expected_pages: 1,
            respect_robots: false,
            render_js: true,
            extract_main_content: scenario == "extraction",
            concurrency: 1,
            compile_axis: CompileAxis::Base,
            guarantee_axis: GuaranteeAxis::Matched,
            profile_name: "base-matched".to_owned(),
            timeout_ms: 10_000,
            extra,
        };
        let spec_file = tmp.join(format!("{subcmd}-{scenario}-spec.json"));
        let out_file = tmp.join(format!("{subcmd}-{scenario}-out.json"));
        std::fs::write(&spec_file, serde_json::to_string(&spec).expect("ser spec"))
            .expect("write spec");
        let status = std::process::Command::new(bench_bin)
            .args([
                subcmd,
                "--spec",
                spec_file.to_str().expect("utf8"),
                "--out",
                out_file.to_str().expect("utf8"),
            ])
            .env("GOODFETCH_BROWSERS_PATH", cache_root)
            .env_remove(CHROME_BIN_ENV)
            .env_remove(EXPECTED_CHROME_VERSION_ENV)
            .output()
            .expect("spawn first-party adapter");
        assert!(
            status.status.success(),
            "first-party adapter should write error JSON cleanly: stderr={}",
            String::from_utf8_lossy(&status.stderr)
        );
        let out: AdapterTrialOutput =
            serde_json::from_str(&std::fs::read_to_string(&out_file).expect("read adapter output"))
                .expect("parse adapter output");
        assert!(
            !out.ok,
            "{subcmd}/{scenario} must fail closed on mismatched expected_chrome_version"
        );
        assert!(
            out.error
                .as_deref()
                .is_some_and(|e| e.contains("CHROME_BIN version mismatch")),
            "{subcmd}/{scenario} expected CHROME_BIN version mismatch, got {:?}",
            out.error
        );
    }
}

#[cfg(unix)]
#[test]
fn canonical_chrome_bin_injected_into_external_adapter_and_mismatched_first_party_fails_closed() {
    let fake_version = "Google Chrome for Testing 136.0.7103.92";
    let tmp = tempfile::TempDir::new().expect("tempdir");
    let cache_root = tmp.path().join("browsers");
    let Some(stub_chrome) = stage_fake_adr0098_chrome_cache(&cache_root, fake_version) else {
        return;
    };

    let comp_dir = tmp.path().join("chrome-echo-adapter");
    let log_file = tmp.path().join("chrome-inject.log");
    write_chrome_echo_competitor(&comp_dir, &log_file);

    let mut req = ValidateRequest::for_target("chrome-echo-adapter");
    req.explicit_dir = Some(comp_dir);
    req.workspace_root = Some(default_workspace_root());
    req.browsers_path = Some(cache_root.clone());
    req.smoke_pages = 2;
    let report = validate_competitor(&req).expect("validate chrome-echo-adapter");
    assert!(
        report.passed,
        "external chrome injection validate failed: violations={:?} scenarios={:#?}",
        report.violations, report.scenarios
    );

    let log_lines: Vec<serde_json::Value> = std::fs::read_to_string(&log_file)
        .expect("read injection log")
        .lines()
        .map(|l| serde_json::from_str(l).expect("parse log json"))
        .collect();
    assert_eq!(
        log_lines.len(),
        3,
        "expected one cold and two warm jobs: {log_lines:?}"
    );
    let modes: std::collections::BTreeSet<&str> = log_lines
        .iter()
        .filter_map(|v| v["mode"].as_str())
        .collect();
    assert_eq!(modes, std::collections::BTreeSet::from(["cold", "warm"]));
    for entry in &log_lines {
        assert_eq!(
            entry["chrome_bin"].as_str(),
            Some(stub_chrome.to_string_lossy().as_ref())
        );
        assert_eq!(entry["expected_env"].as_str(), Some(fake_version));
        assert_eq!(
            entry["browsers_env"].as_str(),
            Some(cache_root.to_string_lossy().as_ref())
        );
        assert_eq!(entry["expected_spec"].as_str(), Some(fake_version));
    }

    assert_first_party_chrome_mismatch_fails_closed(tmp.path(), &cache_root);
}

#[cfg(unix)]
fn write_stub_shipped_foxhound_bin(
    path: &std::path::Path,
    log_path: &std::path::Path,
    axis: CompileAxis,
) {
    use std::os::unix::fs::PermissionsExt as _;

    let build_info = ShippedBinaryBuildInfo {
        target_triple: "x86_64-unknown-linux-gnu".to_owned(),
        ..shipped_build_info("1111111111111111111111111111111111111111", axis)
    };
    let script = format!(
        r#"#!/usr/bin/env python3
import http.client, json, sys, urllib.parse
BUILD_INFO = {build_info_str:?}
LOG_PATH = {log_path:?}
if len(sys.argv) >= 2 and sys.argv[1] == "--build-info-json":
    print(BUILD_INFO); sys.exit(0)
if len(sys.argv) >= 2 and sys.argv[1] == "--version":
    print("goodfetch-foxhound 0.0.0")
    sys.exit(0)
if len(sys.argv) >= 2 and sys.argv[1] == "attached-engine":
    with open(LOG_PATH, "a", encoding="utf-8") as fh: fh.write("attached-engine\n")
    fetched = 0
    outcomes = []
    for line in sys.stdin:
        line = line.strip()
        if not line: continue
        req = json.loads(line)
        method = req.get("method")
        if method == "hello":
            result = {{}}
        elif method == "crawl.start":
            params = req.get("params") or {{}}
            parsed = urllib.parse.urlparse(params["seeds"][0]["url"])
            host = parsed.hostname or "realistic.localhost"
            port = parsed.port or 80
            resolve_map = ((params.get("settings") or {{}}).get("network") or {{}}).get("resolve") or {{}}
            ip = (resolve_map.get(host) or ["127.0.0.1"])[0]
            parts = [p for p in parsed.path.split("/") if p]
            n = int(parts[1]) if len(parts) >= 2 and parts[0] == "sites" else 1
            for idx in range(1, n + 1):
                conn = http.client.HTTPConnection(ip, port, timeout=10)
                path = f"/sites/{{n}}/{{idx}}"
                conn.request("GET", path, headers={{"Host": f"{{host}}:{{port}}"}})
                resp = conn.getresponse(); body = resp.read(); conn.close()
                if resp.status == 200:
                    fetched += 1
                    outcomes.append({{
                        "position": idx,
                        "request": {{"id": f"r{{idx}}", "url": f"http://{{host}}:{{port}}{{path}}", "label": "page", "depth": 1}},
                        "attempts": 1,
                        "errors": [],
                        "ended_at": "2026-12-13T00:00:00Z",
                        "kind": "succeeded",
                        "records": [],
                    }})
            result = {{"run_id": params.get("run_id", "compare-layer3")}}
        elif method == "run.outcomes":
            result = {{"outcomes": outcomes, "next": len(outcomes), "ended": True}}
        elif method == "run.finish":
            result = {{"lifecycle": "finished", "requests": {{"succeeded": fetched}}, "usage": {{"browser_time": 0}}}}
        else:
            result = {{}}
        print(json.dumps({{"jsonrpc": "2.0", "id": req.get("id"), "result": result}}), flush=True)
    with open(LOG_PATH, "a", encoding="utf-8") as fh: fh.write("saw-eof\n")
    sys.exit(0)
sys.exit(2)
"#,
        build_info_str = serde_json::to_string(&build_info).expect("serialize build info"),
        log_path = log_path.to_string_lossy().as_ref(),
    );
    std::fs::write(path, script).expect("write stub shipped bin");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub shipped bin");
}

#[cfg(unix)]
#[test]
fn compare_base_bin_and_peak_bin_execute_verified_shipped_binaries_over_attached_engine() {
    use goodfetch_bench::compare::CompetitiveReport;
    use goodfetch_bench::trial_schema::parse_ndjson;

    let tmp = tempfile::TempDir::new().expect("tempdir");
    let base_log = tmp.path().join("base-invocations.log");
    let peak_log = tmp.path().join("peak-invocations.log");
    let base_bin = tmp.path().join("stub-foxhound-base");
    let peak_bin = tmp.path().join("stub-foxhound-peak");

    write_stub_shipped_foxhound_bin(&base_bin, &base_log, CompileAxis::Base);
    write_stub_shipped_foxhound_bin(&peak_bin, &peak_log, CompileAxis::Peak);

    let ndjson_path = tmp.path().join("trials.ndjson");
    let report_path = tmp.path().join("report.json");
    let lock_path = tmp.path().join("compare.lock");
    let bench_bin = std::path::Path::new(env!("CARGO_BIN_EXE_goodfetch-bench"));
    let ws = default_workspace_root();
    let registry = default_registry_dir(&ws);

    let out = std::process::Command::new(bench_bin)
        .current_dir(&ws)
        .args([
            "compare",
            "--competitor",
            "foxhound",
            "--scenario",
            "raw",
            "--blocks",
            "1",
            "--warmup",
            "0",
            "--pages",
            "2",
            "--allow-dev-slot",
            "--allow-invalidated-artifact",
            "--base-bin",
            base_bin.to_str().expect("utf8"),
            "--peak-bin",
            peak_bin.to_str().expect("utf8"),
            "--registry",
            registry.to_str().expect("utf8"),
            "--lock-path",
            lock_path.to_str().expect("utf8"),
            "--ndjson",
            ndjson_path.to_str().expect("utf8"),
            "--json",
            report_path.to_str().expect("utf8"),
        ])
        .output()
        .expect("run goodfetch-bench compare");
    let session = "attached-engine\nsaw-eof\n";
    assert_eq!(std::fs::read_to_string(&base_log).unwrap(), session);
    assert_eq!(
        std::fs::read_to_string(&peak_log).unwrap(),
        session.repeat(2)
    );
    assert!(
        out.status.success(),
        "goodfetch-bench compare failed:\nstdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let records = parse_ndjson(&std::fs::read_to_string(&ndjson_path).expect("read trials.ndjson"))
        .expect("parse trials.ndjson");
    assert_eq!(records.len(), 3);
    assert!(records.iter().all(|r| r.same_work_ok && r.oracle_ok));

    let report: CompetitiveReport =
        serde_json::from_str(&std::fs::read_to_string(&report_path).expect("read report.json"))
            .expect("parse report.json");
    let shipped = report.shipped_binaries().expect("shipped metadata");
    assert!(shipped.base.is_some() && shipped.peak.is_some());
}
