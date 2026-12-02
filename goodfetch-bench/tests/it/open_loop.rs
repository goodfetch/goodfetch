//! Integration tests for Layer 2 coordinated-omission-free open-loop arrival
//! generator and merged `HdrHistogram` service benchmarks (#4169).

use goodfetch_bench::open_loop::histogram::{HdrHistogram, merge_histograms};
use goodfetch_bench::open_loop::{OPEN_LOOP_REPORT_SCHEMA_VERSION, OpenLoopReport, OpenLoopTarget};
use goodfetch_bench::types::ExecutionClass;
use tempfile::TempDir;

use crate::run_cli;

#[test]
fn cli_open_loop_instruments_all_five_real_services_and_merges_hdr_histograms() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("open-loop.json");
    let lock_path = dir.path().join("open-loop.lock");

    // 2 trials x 15 requests = 30 merged samples (N=30 >= 20 unlocks p95,
    // N=30 < 100 suppresses p99, exercising merged HdrHistogram + modesty live).
    let out = run_cli(&[
        "open-loop",
        "--schedule",
        "poisson",
        "--rate",
        "500",
        "--requests",
        "15",
        "--trials",
        "2",
        "--concurrency",
        "2",
        "--allow-dev-slot",
        "--allow-invalidated-artifact",
        "--lock-path",
        lock_path.to_str().expect("utf-8"),
        "--json",
        json_path.to_str().expect("utf-8"),
    ]);
    assert!(
        out.status.success(),
        "open-loop CLI failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("N=30"),
        "summary must print sample counts beside quantiles: {stdout}"
    );
    assert!(
        stdout.contains("suppressed"),
        "N=30 must suppress p99 with explicit modesty label: {stdout}"
    );

    let raw = std::fs::read_to_string(&json_path).expect("read open-loop.json");
    let report: OpenLoopReport = serde_json::from_str(&raw).expect("parse OpenLoopReport");
    assert_eq!(report.schema_version, OPEN_LOOP_REPORT_SCHEMA_VERSION);
    assert!(report.host_identity.is_some());
    assert_eq!(report.execution_class, Some(ExecutionClass::DevIsolated));
    assert!(!report.publishable);
    assert_eq!(report.targets.len(), OpenLoopTarget::all().len());

    let names: Vec<&str> = report.targets.iter().map(|t| t.target.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "daemon-rpc",
            "goodfetch-mcp",
            "live-view",
            "collie-pool",
            "politeness-jitter",
        ]
    );

    for target in &report.targets {
        assert_eq!(target.trials_merged, 2);
        assert_eq!(target.trials.len(), 2);
        assert_eq!(target.merged_response.sample_count, 30);
        // Single trial had N=15 < 20, so per-trial p95 was suppressed while merged N=30 unlocks p95!
        assert_eq!(target.trials[0].response_summary.p95_ns, None);
        assert!(target.merged_response.p95_ns.is_some());
        assert_eq!(target.merged_response.p99_ns, None);

        // Verify exact HdrHistogram merge equivalence against per-trial snapshots.
        let per_trial: Vec<HdrHistogram> = target
            .trials
            .iter()
            .map(|t| {
                HdrHistogram::from_snapshot(&t.response_histogram).expect("restore trial hist")
            })
            .collect();
        let recomputed = merge_histograms(&per_trial).expect("merge trial hists");
        let reported =
            HdrHistogram::from_snapshot(&target.merged_response_histogram).expect("restore merged");
        assert_eq!(recomputed, reported);

        if target.target == "politeness-jitter" {
            let jitter = target
                .merged_jitter
                .as_ref()
                .expect("politeness-jitter must report delay jitter histogram");
            assert_eq!(jitter.sample_count, 30);
            assert!(jitter.p50_ns.is_some());
            assert!(jitter.p95_ns.is_some());
            // 15 requests across 2 domains with 12 ms per-domain delay in MemoryTables must trigger real Hold::Delay pacing.
            let max_ns = target.merged_response.max_ns.unwrap_or(0);
            assert!(
                max_ns >= 10_000_000,
                "politeness-jitter must observe real Hold::Delay waits (>= 10ms), got max={max_ns}ns"
            );
        }
    }
}
