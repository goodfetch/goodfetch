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

    // 2. Test `+attached_ipc` (real sidecar JSON-RPC subprocess vs Linked in-process).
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
    assert!(
        ipc_report.rows[1]
            .metrics
            .as_ref()
            .expect("attached_ipc metrics")
            .verified_results
            >= 5
    );
}
