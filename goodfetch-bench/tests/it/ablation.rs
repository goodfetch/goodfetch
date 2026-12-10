//! Integration tests for Layer 2 Foxhound feature-by-feature ablation (#4170).

use goodfetch_bench::ablation::{
    ABLATION_REPORT_SCHEMA_VERSION, AblationProduct, AblationReport, AblationRowKind,
};
use goodfetch_bench::types::ExecutionClass;
use tempfile::TempDir;

use crate::run_cli;

#[test]
fn foxhound_ablation_dry_run_verifies_minimal_core_and_single_setting_flips() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("foxhound-dry-run.json");
    let out = run_cli(&[
        "ablation",
        "--product",
        "foxhound",
        "--dry-run",
        "--json",
        json_path.to_str().expect("utf-8"),
    ]);
    assert!(
        out.status.success(),
        "foxhound --dry-run failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let raw = std::fs::read_to_string(&json_path).expect("read dry-run JSON");
    let report: AblationReport = serde_json::from_str(&raw).expect("parse AblationReport");
    assert_eq!(report.schema_version, ABLATION_REPORT_SCHEMA_VERSION);
    assert_eq!(report.product, AblationProduct::Foxhound);
    assert!(report.dry_run);
    // Defaults to strict-exclusive unless --allow-dev-slot is passed.
    assert_eq!(report.execution_class, ExecutionClass::StrictExclusive);
    assert!(!report.publishable);
    assert_eq!(report.rows.len(), 14);

    let single_toggles: Vec<_> = report
        .rows
        .iter()
        .filter(|r| r.plan.kind == AblationRowKind::SingleFeatureToggle)
        .collect();
    assert_eq!(single_toggles.len(), 12);
    for toggle in single_toggles {
        assert_eq!(
            toggle.plan.diff_from_core.len(),
            1,
            "toggle `{}` must flip strictly ONE setting relative to core, got {:?}",
            toggle.plan.name,
            toggle.plan.diff_from_core
        );
    }

    // Verify single-feature targeting via --feature <name>.
    let targeted_json = dir.path().join("targeted.json");
    let targeted = run_cli(&[
        "ablation",
        "--product",
        "foxhound",
        "--feature",
        "+durability:batch",
        "--dry-run",
        "--json",
        targeted_json.to_str().expect("utf-8"),
    ]);
    assert!(
        targeted.status.success(),
        "targeted --dry-run failed: stderr={}",
        String::from_utf8_lossy(&targeted.stderr)
    );
    let targeted_report: AblationReport =
        serde_json::from_str(&std::fs::read_to_string(&targeted_json).expect("read targeted"))
            .expect("parse targeted");
    let names: Vec<&str> = targeted_report
        .rows
        .iter()
        .map(|r| r.plan.name.as_str())
        .collect();
    assert_eq!(names, vec!["core", "+durability:batch"]);
}

#[test]
fn foxhound_ablation_executes_representative_toggles_end_to_end_against_proving_ground() {
    let dir = TempDir::new().expect("temp dir");

    // 1. Test `+durability:full` in counted mode (skips Valgrind for quick CI) -> verifies
    // real Foxhound crawl against local Proving ground + CountingVfs fsync delta > 0!
    let full_json = dir.path().join("durability-full.json");
    let out = run_cli(&[
        "ablation",
        "--product",
        "foxhound",
        "--feature",
        "+durability:full",
        "--mode",
        "counted",
        "--skip-valgrind",
        "--allow-dev-slot",
        "--pages",
        "5",
        "--json",
        full_json.to_str().expect("utf-8"),
    ]);
    assert!(
        out.status.success(),
        "foxhound +durability:full failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: AblationReport =
        serde_json::from_str(&std::fs::read_to_string(&full_json).expect("read json"))
            .expect("parse report");
    assert_eq!(report.rows.len(), 2);
    let core = report.rows[0].metrics.as_ref().expect("core metrics");
    let full = report.rows[1].metrics.as_ref().expect("full metrics");
    let delta = report.rows[1].marginal.as_ref().expect("marginal delta");
    assert!(core.verified_results >= 5);
    assert!(full.verified_results >= 5);
    assert!(
        delta.delta_fsyncs > 0,
        "durability:full must execute strictly more CountingVfs fsyncs than durability:off (core={}, full={})",
        core.fsyncs,
        full.fsyncs
    );
    assert!(delta.delta_usd_per_1k_verified.is_finite());

    // 2. Test `+attached_ipc` (real Attached engine JSON-RPC subprocess vs Linked in-process).
    let ipc_json = dir.path().join("attached-ipc.json");
    let ipc_out = run_cli(&[
        "ablation",
        "--product",
        "foxhound",
        "--feature",
        "+attached_ipc",
        "--mode",
        "counted",
        "--skip-valgrind",
        "--allow-dev-slot",
        "--pages",
        "5",
        "--json",
        ipc_json.to_str().expect("utf-8"),
    ]);
    assert!(
        ipc_out.status.success(),
        "foxhound +attached_ipc failed: stderr={}",
        String::from_utf8_lossy(&ipc_out.stderr)
    );
    let ipc_report: AblationReport =
        serde_json::from_str(&std::fs::read_to_string(&ipc_json).expect("read ipc json"))
            .expect("parse ipc report");
    assert_eq!(ipc_report.rows.len(), 2);
    let attached_metrics = ipc_report.rows[1]
        .metrics
        .as_ref()
        .expect("attached_ipc metrics");
    assert!(attached_metrics.verified_results >= 5);
    assert!(
        attached_metrics
            .counted_work
            .value()
            .is_some_and(|m| !m.is_empty()),
        "+attached_ipc must propagate engine-side CountedWork from the Attached engine child"
    );
    assert!(
        ipc_report.format_markdown_table().contains("Δbytes"),
        "ablation Markdown table must include the Δbytes column"
    );
}

#[test]
fn collie_ablation_dry_run_verifies_row0_six_toggles_delegated_guard_and_both_pages() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("collie-dry-run.json");
    let out = run_cli(&[
        "ablation",
        "--product",
        "collie",
        "--dry-run",
        "--json",
        json_path.to_str().expect("utf-8"),
    ]);
    assert!(
        out.status.success(),
        "collie --dry-run failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report: AblationReport =
        serde_json::from_str(&std::fs::read_to_string(&json_path).expect("read collie dry-run"))
            .expect("parse collie dry-run");
    assert_eq!(report.schema_version, ABLATION_REPORT_SCHEMA_VERSION);
    assert_eq!(report.product, AblationProduct::Collie);
    assert!(report.dry_run);
    assert_eq!(report.execution_class, ExecutionClass::StrictExclusive);
    // 8 rows (`row0` + 6 toggles + `default`) x 2 pages (`/plain` + `/ads`) = 16 planned entries.
    assert_eq!(report.rows.len(), 16);

    for page in ["/plain", "/ads"] {
        let page_rows: Vec<_> = report
            .rows
            .iter()
            .filter(|r| r.plan.page.as_deref() == Some(page))
            .collect();
        assert_eq!(page_rows.len(), 8);

        let row0 = &page_rows[0].plan;
        assert_eq!(row0.name, "row0");
        assert_eq!(row0.kind, AblationRowKind::Core);
        assert_eq!(
            row0.resolved_settings["filter_lists"],
            serde_json::json!({ "ads": false, "trackers": false, "annoyances": false })
        );
        assert_eq!(
            row0.resolved_settings["consent.handling"],
            serde_json::json!("off")
        );
        assert_eq!(
            row0.resolved_settings["live_view.hiding"],
            serde_json::json!("off")
        );
        assert_eq!(
            row0.resolved_settings["session.page_check"],
            serde_json::json!({ "off": true })
        );
        assert_eq!(
            row0.resolved_settings["security.raw_cdp_egress_proxy"],
            serde_json::json!(false)
        );
        assert_eq!(
            row0.resolved_settings["action.force"],
            serde_json::json!(true)
        );

        let toggles: Vec<_> = page_rows
            .iter()
            .filter(|r| r.plan.kind == AblationRowKind::SingleFeatureToggle)
            .collect();
        assert_eq!(toggles.len(), 6);
        for toggle in toggles {
            assert_eq!(
                toggle.plan.diff_from_core.len(),
                1,
                "Collie toggle `{}` on `{page}` must flip strictly ONE control, got {:?}",
                toggle.plan.name,
                toggle.plan.diff_from_core
            );
            if toggle.plan.name == "+guard" {
                assert!(matches!(
                    toggle.plan.status,
                    goodfetch_bench::ablation::AblationRowStatus::MeasuredSeparately { ref scenario, .. }
                        if scenario == "compare --scenario collie"
                ));
                assert_eq!(
                    toggle.plan.resolved_settings["action.force"],
                    serde_json::json!(false)
                );
            }
        }
    }
    assert!(
        report
            .format_markdown_table()
            .contains("measured via `compare --scenario collie`"),
        "Collie ablation Markdown table must disclose that +guard is measured via `compare --scenario collie`"
    );
}

#[test]
fn collie_ablation_executes_representative_rows_across_plain_and_ads_when_chrome_installed() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("collie-live.json");
    let out = run_cli(&[
        "ablation",
        "--product",
        "collie",
        "--feature",
        "+filter_lists",
        "--mode",
        "counted",
        "--skip-valgrind",
        "--allow-dev-slot",
        "--json",
        json_path.to_str().expect("utf-8"),
    ]);
    assert!(
        out.status.success(),
        "collie live ablation failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report: AblationReport =
        serde_json::from_str(&std::fs::read_to_string(&json_path).expect("read collie live json"))
            .expect("parse collie live report");
    // 2 rows (`row0`, `+filter_lists`) x 2 pages (`/plain`, `/ads`) = 4 entries.
    assert_eq!(report.rows.len(), 4);

    // If pinned Chrome for Testing is installed on this host, verify real metrics AND
    // net byte savings on `/ads` when `+filter_lists` blocks EasyList ad hosts!
    if matches!(
        report.rows[0].plan.status,
        goodfetch_bench::ablation::AblationRowStatus::Active
    ) {
        let ads_filter = report
            .rows
            .iter()
            .find(|r| r.plan.name == "+filter_lists" && r.plan.page.as_deref() == Some("/ads"))
            .expect("ads +filter_lists row");
        let ads_delta = ads_filter
            .marginal
            .as_ref()
            .expect("marginal delta on /ads");
        assert!(
            ads_delta.delta_bytes_transferred < 0,
            "enabling +filter_lists on /ads must save network bytes vs Row 0, got delta_bytes={}",
            ads_delta.delta_bytes_transferred
        );
    } else {
        assert!(
            !report.publishable,
            "an ablation report with zero measured rows must never be marked publishable"
        );
    }
}
