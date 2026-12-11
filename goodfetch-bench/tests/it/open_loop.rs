//! Integration tests for Layer 2 coordinated-omission-free open-loop arrival
//! generator, NIST quantile floors, JSON-RPC error rejection, Generator Health
//! Tuple, and parameterized Live view acknowledgement window (#4169, #4692).

use std::collections::BTreeSet;
use std::time::Duration;

use goodfetch_bench::bricks::build_runtime;
use goodfetch_bench::open_loop::histogram::{
    HdrHistogram, QuantileMetric, QuantileMissingReason, QuantileSummary, merge_histograms,
};
use goodfetch_bench::open_loop::{
    ArrivalOutcome, ArrivalSchedule, GeneratorHealthTuple, IsolatedGeneratorConfig,
    OPEN_LOOP_REPORT_SCHEMA_VERSION, OpenLoopCorePlan, OpenLoopReport, OpenLoopTarget,
    build_pinned_runtime, drive_isolated_open_loop, drive_json_rpc_io_open_loop, drive_open_loop,
    generate_arrival_offsets_ns, run_live_view_trial_with_ack_window,
};
use goodfetch_bench::schema::MicroError;
use goodfetch_bench::types::ExecutionClass;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::task::JoinSet;

use crate::run_cli;

fn assert_target_open_loop_report(target: &goodfetch_bench::open_loop::TargetOpenLoopReport) {
    assert_eq!(target.trials_merged, 2);
    assert_eq!(target.trials.len(), 2);
    assert!(target.core_plan.is_disjoint());
    assert_eq!(target.errored_requests, 0);
    assert_eq!(target.dropped_arrivals, 0);

    let coalesced_total: u64 = target.trials.iter().map(|t| t.coalesced_frames).sum();
    assert_eq!(target.merged_response.sample_count + coalesced_total, 70);

    // Single trial had N <= 35 < 59, so per-trial p95 is BelowFloor.
    assert_eq!(target.trials[0].response_summary.p95_ns, None);
    assert!(
        target.trials[0]
            .response_summary
            .p95_metric
            .is_below_floor()
    );
    assert_eq!(target.trials[0].generator_health.scheduled_arrivals, 35);
    assert!(target.trials[0].schedule_lag_histogram.is_some());

    // Merged p99 is always BelowFloor at N <= 70 < 299.
    assert_eq!(target.merged_response.p99_ns, None);
    assert!(target.merged_response.p99_metric.is_below_floor());
    if target.merged_response.sample_count >= 59 {
        assert!(target.merged_response.p95_ns.is_some());
        assert!(target.merged_response.p95_metric.is_measured());
    }

    // Verify exact HdrHistogram merge equivalence against per-trial snapshots.
    let per_trial: Vec<HdrHistogram> = target
        .trials
        .iter()
        .map(|t| HdrHistogram::from_snapshot(&t.response_histogram).expect("restore trial hist"))
        .collect();
    let recomputed = merge_histograms(&per_trial).expect("merge trial hists");
    let reported =
        HdrHistogram::from_snapshot(&target.merged_response_histogram).expect("restore merged");
    assert_eq!(recomputed, reported);

    if target.target == "live-view" {
        assert_eq!(target.live_view_ack_window, Some(2));
    }

    if target.target == "politeness-jitter" {
        let jitter = target
            .merged_jitter
            .as_ref()
            .expect("politeness-jitter must report delay jitter histogram");
        assert_eq!(jitter.sample_count, 70);
        assert!(jitter.p50_ns.is_some());
        assert!(jitter.p95_ns.is_some());
        assert!(jitter.p95_metric.is_measured());
        let max_ns = target.merged_response.max_ns.unwrap_or(0);
        assert!(
            max_ns >= 10_000_000,
            "politeness-jitter must observe real Hold::Delay waits (>= 10ms), got max={max_ns}ns"
        );
    }
}

#[test]
fn cli_open_loop_instruments_all_five_real_services_and_merges_hdr_histograms() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("open-loop.json");
    let lock_path = dir.path().join("open-loop.lock");

    // 2 trials x 35 requests = 70 merged samples:
    // - Per-trial N=35 < 59 emits Missing(BelowFloor) for p95.
    // - Merged N=70 >= 59 unlocks p95 as Measured while N=70 < 299 emits
    //   Missing(BelowFloor) for p99.
    let out = run_cli(&[
        "open-loop",
        "--schedule",
        "poisson",
        "--rate",
        "500",
        "--requests",
        "35",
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
        stdout.contains("N=70"),
        "summary must print sample counts beside quantiles: {stdout}"
    );
    assert!(
        stdout.contains("suppressed"),
        "N=70 must suppress p99 with explicit modesty label: {stdout}"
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
        assert_target_open_loop_report(target);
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
        // 60 arrivals unlocks NIST p95 (>= 59 samples).
        let total_requests = 60_u64;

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
        let p95_ns = resp_summary
            .p95_ns
            .expect("p95_ns unlocked at N=60 (>= NIST floor 59)");
        let svc_p95_ns = svc_summary
            .p95_ns
            .expect("service p95_ns unlocked at N=60");
        assert_eq!(resp_summary.p95_metric, QuantileMetric::Measured(p95_ns));
        assert!(resp_summary.p99_metric.is_below_floor());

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
        // Contrast against service time (what a closed-loop harness sees): only 1 of 60 requests
        // stalled, so open-loop p95 must clearly exceed service p95 while service p95 stays bounded.
        assert!(
            p95_ns >= svc_p95_ns.saturating_mul(2),
            "open-loop p95_ns ({p95_ns}ns) must be at least 2x service p95_ns ({svc_p95_ns}ns)"
        );
        assert!(
            svc_p95_ns < 120_000_000,
            "pure service p95_ns should stay below 120ms ceiling (only 1/60 stalled), got {svc_p95_ns}ns"
        );
    });
}

#[test]
fn open_loop_json_rpc_driver_rejects_error_payloads_and_excludes_them_from_histograms() {
    let sut_rt = build_pinned_runtime("it/rpc-err-sut", "it-sut", 2, 1, &[]).expect("sut rt");
    let gen_rt = build_pinned_runtime("it/rpc-err-gen", "it-gen", 2, 1, &[]).expect("gen rt");

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (mut srv_rx, mut srv_tx) = tokio::io::split(server_io);
    let (cli_rx, cli_tx) = tokio::io::split(client_io);

    // Real JSON-RPC 2.0 server running on the separate SUT runtime: every 3rd
    // request returns a JSON-RPC `"error"` payload immediately while valid
    // requests return `"result"`.
    let mut sut_set = JoinSet::new();
    sut_set.spawn_on(
        async move {
            let mut lines = BufReader::new(&mut srv_rx).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).expect("valid request JSON");
                let id = req["id"].as_u64().expect("numeric id");
                let reply = if id.is_multiple_of(3) {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32000, "message": format!("injected error {id}") }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "ok": true, "id": id }
                    })
                };
                let mut out = reply.to_string();
                out.push('\n');
                if srv_tx.write_all(out.as_bytes()).await.is_err() || srv_tx.flush().await.is_err()
                {
                    break;
                }
            }
        },
        sut_rt.handle(),
    );

    let offsets: Vec<u64> = (0..18_u64).map(|i| i * 1_000_000).collect();
    let cfg = IsolatedGeneratorConfig::for_run(Vec::new(), offsets.len());
    let outcome = gen_rt
        .block_on(drive_json_rpc_io_open_loop(
            cli_rx,
            cli_tx,
            &offsets,
            2,
            "it/json-rpc-errors",
            "engine.info",
            &cfg,
        ))
        .expect("drive_json_rpc_io_open_loop");

    sut_set.abort_all();
    sut_rt.block_on(async { while sut_set.join_next().await.is_some() {} });

    // Request IDs are 1..=18; multiples of 3 are 6 errored replies (3, 6, 9, 12, 15, 18).
    assert_eq!(outcome.scheduled_arrivals, 18);
    assert_eq!(outcome.errored_requests, 6);
    assert_eq!(outcome.samples.len(), 12);
    assert!(
        outcome
            .samples
            .iter()
            .all(|s| !(s.request_index + 1).is_multiple_of(3)),
        "errored JSON-RPC replies must never appear in success samples"
    );
    assert!(
        outcome
            .error_samples
            .iter()
            .any(|msg| msg.contains("injected error")),
        "error diagnostics must capture JSON-RPC error payload: {:?}",
        outcome.error_samples
    );
}

#[test]
fn isolated_generator_runs_on_separate_thread_and_invalidates_breached_health_tuple() {
    let logical_cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    let core_plan = OpenLoopCorePlan::resolve(None, logical_cpus);
    assert!(core_plan.is_disjoint());

    let sut_rt = build_pinned_runtime("it/iso-sut", "it-iso-sut", 2, 1, &core_plan.sut_cores)
        .expect("sut runtime");
    let gen_rt = build_pinned_runtime("it/iso-gen", "it-iso-gen", 2, 1, &core_plan.harness_cores)
        .expect("gen runtime");

    let (tid_tx, mut tid_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let (req_tx, mut req_rx) =
        tokio::sync::mpsc::unbounded_channel::<tokio::sync::oneshot::Sender<()>>();
    let mut sut_set = JoinSet::new();
    sut_set.spawn_on(
        async move {
            while let Some(reply) = req_rx.recv().await {
                let _ = tid_tx.send(format!("{:?}", std::thread::current().id()));
                tokio::time::sleep(Duration::from_millis(10)).await;
                let _ = reply.send(());
            }
        },
        sut_rt.handle(),
    );

    // Drive a burst with `queue_capacity = 1` against a slower single-concurrency SUT
    // so the isolated pacer runs on a strictly disjoint OS thread and drops arrivals
    // non-blockingly (> 0.1%), invalidating the trial via GeneratorHealthTuple.
    let offsets: Vec<u64> = (0..25_u64).map(|i| i * 1_000_000).collect();
    let drop_cfg = IsolatedGeneratorConfig {
        harness_cores: core_plan.harness_cores.clone(),
        queue_capacity: 1,
    };
    let outcome = gen_rt
        .block_on(drive_isolated_open_loop(
            &offsets,
            1,
            "it/isolated-drops",
            &drop_cfg,
            |_idx| {
                let tx = req_tx.clone();
                async move {
                    let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                    tx.send(reply_tx).map_err(|_| MicroError::WorkerFailed {
                        brick: "it/isolated-drops".to_owned(),
                        detail: "SUT closed".to_owned(),
                    })?;
                    reply_rx.await.map_err(|_| MicroError::WorkerFailed {
                        brick: "it/isolated-drops".to_owned(),
                        detail: "SUT dropped reply".to_owned(),
                    })?;
                    Ok(ArrivalOutcome::Succeeded { jitter_ns: None })
                }
            },
        ))
        .expect("drive isolated open loop");

    drop(req_tx);
    sut_set.abort_all();
    sut_rt.block_on(async { while sut_set.join_next().await.is_some() {} });

    let mut observed_sut_threads = BTreeSet::new();
    while let Ok(tid) = tid_rx.try_recv() {
        observed_sut_threads.insert(tid);
    }
    assert!(
        !observed_sut_threads.contains(&outcome.pacer_thread_id),
        "pacer thread {} must be strictly disjoint from SUT runtime threads {:?}",
        outcome.pacer_thread_id,
        observed_sut_threads
    );
    assert!(
        outcome.dropped_arrivals > 0,
        "expected non-blocking generator drops under saturated queue_capacity=1"
    );
    assert!(!outcome.generator_health.healthy);
    assert!(
        outcome
            .generator_health
            .invalidation_reasons
            .iter()
            .any(|r| r.contains("dropped arrival fraction"))
    );

    // Deterministic drop-rate & lag-ratio boundary checks on GeneratorHealthTuple.
    assert!(GeneratorHealthTuple::evaluate(1_000, 1, Some(50_000), Some(1_000_000)).healthy);
    assert!(!GeneratorHealthTuple::evaluate(1_000, 2, Some(50_000), Some(1_000_000)).healthy);
    let lag_breach = GeneratorHealthTuple::evaluate(1_000, 0, Some(50_001), Some(1_000_000));
    assert!(!lag_breach.healthy);
    assert!(
        lag_breach
            .invalidation_reasons
            .iter()
            .any(|r| r.contains("schedule_lag p99"))
    );
}

#[test]
fn nist_quantile_floor_boundaries_serialize_typed_below_floor_metrics() {
    let mut hist = HdrHistogram::default_nanos();
    for i in 1..=58_u64 {
        hist.record(i * 1_000_000);
    }
    let s58 = QuantileSummary::from_histogram(&hist);
    assert_eq!(
        s58.p95_metric,
        QuantileMetric::Missing(QuantileMissingReason::BelowFloor {
            observed: 58,
            required: 59,
        })
    );
    hist.record(59_000_000);
    let s59 = QuantileSummary::from_histogram(&hist);
    assert!(s59.p95_metric.is_measured());

    for i in 60..=298_u64 {
        hist.record(i * 1_000_000);
    }
    let s298 = QuantileSummary::from_histogram(&hist);
    assert_eq!(
        s298.p99_metric,
        QuantileMetric::Missing(QuantileMissingReason::BelowFloor {
            observed: 298,
            required: 299,
        })
    );
    hist.record(299_000_000);
    let s299 = QuantileSummary::from_histogram(&hist);
    assert!(s299.p99_metric.is_measured());

    for i in 300..=2_994_u64 {
        hist.record(i * 100_000);
    }
    let s2994 = QuantileSummary::from_histogram(&hist);
    assert_eq!(
        s2994.p999_metric,
        QuantileMetric::Missing(QuantileMissingReason::BelowFloor {
            observed: 2_994,
            required: 2_995,
        })
    );
    hist.record(2_995 * 100_000);
    let s2995 = QuantileSummary::from_histogram(&hist);
    assert!(s2995.p999_metric.is_measured());
}

#[test]
fn live_view_ack_window_parameterization_handles_single_and_concurrent_windows() {
    let offsets: Vec<u64> = (0..10_u64).map(|i| i * 500_000).collect();
    let plan = OpenLoopCorePlan::default();

    let single = run_live_view_trial_with_ack_window(&offsets, 1, &plan)
        .expect("ack_window=1 live-view trial");
    assert_eq!(single.samples.len(), 10);
    assert_eq!(single.coalesced_frames, 0);

    let windowed = run_live_view_trial_with_ack_window(&offsets, 4, &plan)
        .expect("ack_window=4 live-view trial");
    assert_eq!(
        windowed.samples.len() as u64 + windowed.coalesced_frames,
        10
    );
    assert!(
        windowed
            .samples
            .last()
            .is_some_and(|s| s.request_index == 9)
    );
}
