//! Integration tests for Layer 2 coordinated-omission-free open-loop arrival
//! generator and merged `HdrHistogram` service benchmarks (#4169).

use std::time::Duration;

use goodfetch_bench::bricks::build_runtime;
use goodfetch_bench::open_loop::histogram::{HdrHistogram, QuantileSummary, merge_histograms};
use goodfetch_bench::open_loop::{
    ArrivalSchedule, OPEN_LOOP_REPORT_SCHEMA_VERSION, OpenLoopReport, OpenLoopTarget,
    drive_open_loop, generate_arrival_offsets_ns,
};
use goodfetch_bench::schema::MicroError;
use goodfetch_bench::types::ExecutionClass;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::task::JoinSet;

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

#[test]
#[expect(
    clippy::disallowed_types,
    reason = "integration test opens a local loopback stall fixture outside engine transport (ADR 0060)"
)]
fn open_loop_poisson_captures_full_queueing_delay_across_loopback_server_stall() {
    use tokio::net::{TcpListener, TcpStream};

    let rt = build_runtime("open-loop/loopback-stall", 2, 2).expect("build runtime");

    rt.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback stall target");
        let addr = listener.local_addr().expect("local addr");

        let stall_duration = Duration::from_millis(180);
        let stall_request_idx = 10_u64;
        let total_requests = 40_u64;

        // Single-server FIFO loopback target that injects a real 180 ms stall on request #10.
        let mut server_tasks = JoinSet::new();
        server_tasks.spawn(async move {
            for req_idx in 0..total_requests {
                let (mut sock, _) = listener.accept().await.expect("accept request");
                let mut byte = [0_u8; 1];
                sock.read_exact(&mut byte).await.expect("read probe byte");
                if req_idx == stall_request_idx {
                    tokio::time::sleep(stall_duration).await;
                }
                sock.write_all(&[1_u8]).await.expect("write ack byte");
            }
        });

        let schedule = ArrivalSchedule::Poisson {
            rate_per_sec: 100.0,
            seed: 4169,
        };
        let offsets =
            generate_arrival_offsets_ns(schedule, total_requests).expect("generate poisson");

        // Drive the real production open-loop scheduler with concurrency 1 so arrivals
        // landing during the server stall queue behind it without Coordinated Omission.
        let samples = drive_open_loop(&offsets, 1, "open-loop/loopback-stall", |_req_idx| {
            async move {
                let mut stream = TcpStream::connect(addr).await.map_err(|source| {
                    MicroError::Io {
                        context: "connect loopback target".to_owned(),
                        source,
                    }
                })?;
                stream
                    .write_all(&[1_u8])
                    .await
                    .map_err(|source| MicroError::Io {
                        context: "write probe".to_owned(),
                        source,
                    })?;
                let mut ack = [0_u8; 1];
                stream
                    .read_exact(&mut ack)
                    .await
                    .map_err(|source| MicroError::Io {
                        context: "read ack".to_owned(),
                        source,
                    })?;
                Ok(())
            }
        })
        .await
        .expect("drive_open_loop succeeded");

        while let Some(res) = server_tasks.join_next().await {
            res.expect("server task succeeded");
        }

        let mut resp_hist = HdrHistogram::default_nanos();
        let mut svc_hist = HdrHistogram::default_nanos();
        let mut max_queue_depth = 0_u64;
        for sample in &samples {
            resp_hist.record(sample.response_time_ns);
            svc_hist.record(sample.service_time_ns);
            max_queue_depth = max_queue_depth.max(sample.queue_depth);
        }

        let resp_summary = QuantileSummary::from_histogram(&resp_hist);
        let svc_summary = QuantileSummary::from_histogram(&svc_hist);
        assert_eq!(resp_summary.sample_count, total_requests);

        let max_ns = resp_summary.max_ns.expect("max_ns present");
        let p95_ns = resp_summary.p95_ns.expect("p95_ns unlocked at N=40");
        let svc_p95_ns = svc_summary.p95_ns.expect("service p95_ns unlocked at N=40");

        // Open-loop response time (from scheduled_at) MUST expose the full >=150 ms stall
        // AND the queueing tail across arrivals that landed during the stall.
        assert!(
            max_ns >= 150_000_000,
            "open-loop max_ns must capture full >=150ms stall, got {max_ns}ns"
        );
        assert!(
            p95_ns >= 100_000_000,
            "open-loop p95_ns must reflect stall queueing delay (>=100ms), got {p95_ns}ns"
        );
        assert!(
            max_queue_depth >= 5,
            "arrivals during 180ms stall at 100 req/s must build queue depth >= 5, got {max_queue_depth}"
        );
        // Contrast against service time (what a closed-loop harness sees): only 1 of 40 requests
        // stalled, so open-loop p95 must clearly exceed service p95 while service p95 stays bounded.
        assert!(
            p95_ns >= svc_p95_ns.saturating_mul(2),
            "open-loop p95_ns ({p95_ns}ns) must be at least 2x service p95_ns ({svc_p95_ns}ns)"
        );
        assert!(
            svc_p95_ns < 120_000_000,
            "pure service p95_ns should stay below 120ms ceiling (only 1/40 stalled), got {svc_p95_ns}ns"
        );
    });
}
