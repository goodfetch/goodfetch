//! Integration tests for Layer 2 Foxhound feature-by-feature ablation (#4170).

use goodfetch_bench::ablation::{
    ABLATION_REPORT_SCHEMA_VERSION, AblationProduct, AblationReport, AblationRowKind,
};
use goodfetch_bench::profiler::{
    RawPerfCounterReading, RawVpmuTrialReadings, VpmuCounterError, build_vpmu_metrics,
};
use goodfetch_bench::schema::VpmuCapabilityMask;
use goodfetch_bench::types::{ExecutionClass, Metric};
#[cfg(target_os = "linux")]
use goodfetch_bench::valgrind::FOXHOUND_ABLATION_TOGGLE_COLLECT;
use tempfile::TempDir;

use crate::{run_and_parse, run_cli};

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

#[cfg(target_os = "linux")]
fn write_stub_ablation_valgrind(
    dir: &std::path::Path,
    log_file: &std::path::Path,
) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let stub_vg = dir.join("stub-valgrind.sh");
    // Emits distinct Callgrind Ir for N1 (--pages 2) vs N2 (--pages 4) and distinct
    // single-PID vs multi-PID DHAT outputs with disjoint process peak timestamps.
    let script = format!(
        "#!/bin/sh\n\
if [ \"$1\" = \"--version\" ]; then echo 'valgrind-3.23.0'; exit 0; fi\n\
echo \"$*\" >> '{}'\n\
cg_out=''\n\
dhat_out=''\n\
pages='2'\n\
prev=''\n\
for arg in \"$@\"; do\n\
  case \"$arg\" in\n\
    --callgrind-out-file=*) cg_out=\"${{arg#*=}}\" ;;\n\
    --dhat-out-file=*) dhat_out=\"${{arg#*=}}\" ;;\n\
  esac\n\
  if [ \"$prev\" = \"--pages\" ]; then pages=\"$arg\"; fi\n\
  prev=\"$arg\"\n\
done\n\
if [ -n \"$cg_out\" ]; then\n\
  case \"$cg_out\" in\n\
    *%p*)\n\
      p1=$(echo \"$cg_out\" | sed 's/%p/1001/')\n\
      p2=$(echo \"$cg_out\" | sed 's/%p/1002/')\n\
      if [ \"$pages\" = \"2\" ]; then\n\
        printf 'events: Ir\\nsummary: 300000\\n' > \"$p1\"\n\
        printf 'events: Ir\\nsummary: 200000\\n' > \"$p2\"\n\
      else\n\
        printf 'events: Ir\\nsummary: 450000\\n' > \"$p1\"\n\
        printf 'events: Ir\\nsummary: 320000\\n' > \"$p2\"\n\
      fi\n\
      ;;\n\
    *)\n\
      if [ \"$pages\" = \"2\" ]; then\n\
        printf 'events: Ir\\nsummary: 100000\\n' > \"$cg_out\"\n\
      else\n\
        printf 'events: Ir\\nsummary: 160000\\n' > \"$cg_out\"\n\
      fi\n\
      ;;\n\
  esac\n\
fi\n\
if [ -n \"$dhat_out\" ]; then\n\
  case \"$dhat_out\" in\n\
    *%p*)\n\
      p1=$(echo \"$dhat_out\" | sed 's/%p/1001/')\n\
      p2=$(echo \"$dhat_out\" | sed 's/%p/1002/')\n\
      printf '{{\"dhatFileVersion\":2,\"mode\":\"heap\",\"pid\":1001,\"t_start\":0,\"tg\":100,\"te\":200,\"pps\":[{{\"tb\":20000,\"tbk\":10,\"mb\":10000,\"gb\":10000,\"fb\":0}}]}}\\n' > \"$p1\"\n\
      printf '{{\"dhatFileVersion\":2,\"mode\":\"heap\",\"pid\":1002,\"t_start\":300,\"tg\":500,\"te\":600,\"pps\":[{{\"tb\":16000,\"tbk\":8,\"mb\":8000,\"gb\":8000,\"fb\":0}}]}}\\n' > \"$p2\"\n\
      ;;\n\
    *)\n\
      printf '{{\"dhatFileVersion\":2,\"mode\":\"heap\",\"pid\":1000,\"t_start\":0,\"tg\":100,\"te\":200,\"pps\":[{{\"tb\":4096,\"tbk\":4,\"mb\":2048,\"gb\":2048,\"fb\":0}}]}}\\n' > \"$dhat_out\"\n\
      ;;\n\
  esac\n\
fi\n\
exit 0\n",
        log_file.display()
    );
    std::fs::write(&stub_vg, script).expect("write stub valgrind");
    std::fs::set_permissions(&stub_vg, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub valgrind");
    stub_vg
}

#[cfg(target_os = "linux")]
#[test]
fn foxhound_ablation_valgrind_scopes_toggle_collect_computes_simultaneous_dhat_and_splits_ir() {
    let dir = TempDir::new().expect("temp dir");
    let log_file = dir.path().join("valgrind-args.log");
    let stub_vg = write_stub_ablation_valgrind(dir.path(), &log_file);

    let json_path = dir.path().join("ablation-valgrind.json");
    let out = run_cli(&[
        "ablation",
        "--product",
        "foxhound",
        "--feature",
        "+attached_ipc",
        "--mode",
        "counted",
        "--require-valgrind",
        "--allow-dev-slot",
        "--pages",
        "2",
        "--valgrind-bin",
        stub_vg.to_str().expect("utf-8"),
        "--json",
        json_path.to_str().expect("utf-8"),
    ]);
    assert!(
        out.status.success(),
        "ablation with stub valgrind failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report: AblationReport =
        serde_json::from_str(&std::fs::read_to_string(&json_path).expect("read ablation json"))
            .expect("parse AblationReport");
    assert_eq!(report.rows.len(), 2);

    let core = report.rows[0].metrics.as_ref().expect("core metrics");
    let attached = report.rows[1].metrics.as_ref().expect("attached metrics");
    let delta = report.rows[1].marginal.as_ref().expect("attached delta");

    // Distinct total_ir vs 2-point marginal_ir:
    // core: N1 = 100_000, N2 = 160_000 -> total_ir = 100_000, marginal_ir = 60_000.
    assert_eq!(core.total_ir, Some(100_000));
    assert_eq!(core.marginal_ir, Some(60_000));
    // +attached_ipc: N1 = 300k + 200k = 500_000, N2 = 450k + 320k = 770_000 -> marginal_ir = 270_000.
    assert_eq!(attached.total_ir, Some(500_000));
    assert_eq!(attached.marginal_ir, Some(270_000));
    assert_eq!(delta.delta_total_ir, Some(400_000));
    assert_eq!(delta.delta_marginal_ir, Some(210_000));

    // Multi-PID DHAT peak must be simultaneous peak (10_000), NOT disjoint sum (18_000).
    let dhat = attached.dhat.as_ref().expect("attached dhat");
    assert_eq!(dhat.allocs, 18);
    assert_eq!(dhat.total_bytes, 36_000);
    assert_eq!(
        dhat.peak_bytes, 10_000,
        "multi-PID DHAT must report simultaneous peak 10_000 rather than disjoint sum 18_000"
    );

    // Every Callgrind invocation must pass --collect-atstart=no and entrypoint --toggle-collect.
    let log = std::fs::read_to_string(&log_file).expect("read valgrind log");
    let cg_lines: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("--tool=callgrind"))
        .collect();
    assert_eq!(
        cg_lines.len(),
        4,
        "expected N1+N2 for core and +attached_ipc"
    );
    let expected_toggle = format!("--toggle-collect={FOXHOUND_ABLATION_TOGGLE_COLLECT}");
    for line in cg_lines {
        assert!(
            line.contains("--collect-atstart=no"),
            "missing --collect-atstart=no in Callgrind invocation: {line}"
        );
        assert!(
            line.contains(&expected_toggle),
            "missing {expected_toggle} in Callgrind invocation: {line}"
        );
    }

    let markdown = report.format_markdown_table();
    assert!(markdown.contains("Δtotal_Ir"));
    assert!(markdown.contains("Δmarginal_Ir"));
}

#[test]
fn micro_wall_trial_records_vpmu_capability_mask_and_zero_running_time_reports_unsupported() {
    let artifact = run_and_parse(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--allow-invalidated-artifact",
    ]);
    assert_eq!(artifact.trials.len(), 1);
    let wall = artifact.trials[0].wall.as_ref().expect("wall metrics");
    let vpmu = wall
        .vpmu
        .as_ref()
        .expect("wall trial must record per-trial vPMU metrics and capability mask");
    assert_eq!(vpmu.capability_mask.cycles, vpmu.cycles.value().is_some());
    assert_eq!(
        vpmu.capability_mask.instructions,
        vpmu.instructions.value().is_some()
    );
    assert_eq!(
        vpmu.capability_mask.cache_misses,
        vpmu.cache_misses.value().is_some()
    );
    assert_eq!(
        vpmu.capability_mask.branch_misses,
        vpmu.branch_misses.value().is_some()
    );

    // Explicit zero running-time check across the public library seam.
    let zero_run = build_vpmu_metrics(RawVpmuTrialReadings {
        cycles: Ok(RawPerfCounterReading {
            value: 0,
            time_enabled: 2_000_000,
            time_running: 0,
        }),
        instructions: Ok(RawPerfCounterReading {
            value: 900_000,
            time_enabled: 2_000_000,
            time_running: 2_000_000,
        }),
        cache_misses: Ok(RawPerfCounterReading {
            value: 42,
            time_enabled: 2_000_000,
            time_running: 0,
        }),
        branch_misses: Err(VpmuCounterError::Unsupported),
    });
    assert_eq!(zero_run.cycles, Metric::Unsupported);
    assert_eq!(zero_run.instructions, Metric::Measured(900_000));
    assert_eq!(zero_run.cache_misses, Metric::Unsupported);
    assert_eq!(zero_run.branch_misses, Metric::Unsupported);
    assert_eq!(
        zero_run.capability_mask,
        VpmuCapabilityMask::from_bits(VpmuCapabilityMask::INSTRUCTIONS_BIT)
    );
}
