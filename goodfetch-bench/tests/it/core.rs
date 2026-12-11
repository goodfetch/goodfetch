//! Core runner, fail-closed host contract, sync-vs-async calibration, schema
//! invariant validation, and Layer 1 vs Layer 3 disjointness tests (#4163).

use std::path::Path;
use std::time::Instant;

use goodfetch_bench::bricks::all_bricks;
use goodfetch_bench::lock::HostLockManager;
use goodfetch_bench::schema::{
    BenchmarkLayer, MeasurementMode, ProfileArtifact, ProfileStatus, TRIAL_SCHEMA_VERSION,
    TrialArtifact, TrialMode, ValgrindStatus,
};
use goodfetch_bench::types::{ExecutionClass, Metric, MissingReason};
use goodfetch_bench::workloads::{
    DEV_HOST_SUFFIX, DEV_PAGE_MARKER, DEV_PATH_PREFIX, DEV_SEED_BASE, DEV_WORKLOAD_NAMESPACE,
    LAYER3_RESERVED_HOSTS, LAYER3_RESERVED_PAGE_MARKERS, LAYER3_RESERVED_PATHS, dev_url,
    generate_dev_html_specimen, verify_layer3_disjointness,
};
use tempfile::TempDir;

use crate::{run_and_parse, run_cli};

#[test]
fn synthetic_cpu_bound_reports_high_on_cpu_share_under_30s() {
    let started = Instant::now();
    let artifact = run_and_parse(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
    ]);
    let elapsed = started.elapsed();
    assert!(
        elapsed.as_secs() < 30,
        "single brick took {}s (>= 30s)",
        elapsed.as_secs()
    );

    assert_eq!(artifact.schema_version, TRIAL_SCHEMA_VERSION);
    assert_eq!(artifact.layer, BenchmarkLayer::Layer1Micro);
    assert_eq!(artifact.mode, MeasurementMode::Wall);
    assert_eq!(artifact.execution_class, ExecutionClass::DevIsolated);
    assert!(!artifact.publishable);
    assert_eq!(artifact.host_identity.hard.allocator, "mimalloc");
    assert!(artifact.host_identity.host_hard_hash.starts_with("sha256:"));
    assert_eq!(artifact.workload.namespace, DEV_WORKLOAD_NAMESPACE);
    assert_eq!(artifact.trials.len(), 1);

    let trial = &artifact.trials[0];
    assert_eq!(trial.family, "synthetic");
    assert_eq!(trial.case, "cpu-bound");
    assert_eq!(trial.mode, TrialMode::Wall);
    let wall = trial.wall.as_ref().expect("wall metrics present");
    let on_cpu = wall
        .on_cpu_share
        .copied_value()
        .expect("measured on_cpu_share");
    assert!(
        on_cpu > 0.85,
        "expected on_cpu_share > 0.85 on CPU-bound fixture, got {:.3} (wall_ns={}, cpu_total_ns={:?})",
        on_cpu,
        wall.wall_ns,
        wall.cpu_total_ns
    );
    assert!(
        wall.memory_peak_bytes.copied_value().unwrap_or(0) > 0,
        "expected non-zero memory.peak"
    );
    let tokio_metrics = wall
        .tokio_runtime
        .as_ref()
        .expect("expected Tokio RuntimeMetrics");
    assert_eq!(tokio_metrics.blocking_queue_depth, None);
}

#[test]
fn synthetic_async_wait_reports_high_off_cpu_and_nonzero_worker_parks() {
    let started = Instant::now();
    let artifact = run_and_parse(&[
        "micro",
        "synthetic/async-wait",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
    ]);
    assert!(started.elapsed().as_secs() < 30);

    let wall = artifact.trials[0]
        .wall
        .as_ref()
        .expect("wall metrics present");
    let on_cpu = wall
        .on_cpu_share
        .copied_value()
        .expect("measured on_cpu_share");
    assert!(
        on_cpu < 0.25,
        "expected low on_cpu_share (< 0.25) on async-wait fixture, got {on_cpu:.3} (wall_ns={}, cpu_total_ns={:?})",
        wall.wall_ns,
        wall.cpu_total_ns
    );
    assert_eq!(
        wall.off_cpu_ns,
        Metric::Missing(MissingReason::NotInstrumented),
        "off_cpu_ns must never be fabricated by saturating wall_ns - cpu_total_ns"
    );
    let tokio_metrics = wall
        .tokio_runtime
        .as_ref()
        .expect("Tokio RuntimeMetrics must be present");
    assert!(
        tokio_metrics.worker_park_count > 0,
        "expected non-zero worker_park_count on async-wait fixture, got {tokio_metrics:?}"
    );
}

#[test]
fn dev_isolated_wall_run_fails_closed_without_quiet_cores_and_acquires_host_lock() {
    let dir = TempDir::new().expect("temp dir");
    let lock_path = dir.path().join("contended.lock");
    let lock_str = lock_path.to_str().expect("utf-8 path");

    // 1. Omitting --quiet-cores on a dev-isolated timed wall run must fail closed (no core fabrication).
    let no_cores = run_cli(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "1000",
        "--lock-path",
        lock_str,
    ]);
    assert!(
        !no_cores.status.success(),
        "dev-isolated wall run without --quiet-cores must fail closed"
    );
    let stderr = String::from_utf8_lossy(&no_cores.stderr);
    assert!(
        stderr.contains("reserved quiet-share cores"),
        "expected missing quiet-cores breach diagnostic, got: {stderr}"
    );

    // 2. Holding the exclusive host lock must reject a dev-isolated wall run (lock required for timed wall runs).
    let _held = HostLockManager::acquire(&lock_path, "test-holder").expect("acquire lock");
    let blocked = run_cli(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "1000",
        "--lock-path",
        lock_str,
    ]);
    assert!(
        !blocked.status.success(),
        "dev-isolated wall run must fail closed when host lock is held"
    );
}

#[test]
fn counted_mode_skips_quiet_sleep_and_require_valgrind_fails_closed_when_absent() {
    let started = Instant::now();
    let artifact = run_and_parse(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--valgrind-bin",
        "/nonexistent-goodfetch-valgrind",
    ]);
    assert!(
        started.elapsed().as_secs() < 15,
        "counted mode must have 0s quiet wait"
    );

    let counted = artifact.trials[0]
        .counted
        .as_ref()
        .expect("counted metrics present");
    assert_eq!(counted.quiet_wait_seconds, 0);
    assert!(matches!(
        counted.valgrind_status,
        ValgrindStatus::UnsupportedOnOs { .. }
    ));

    let fail = run_cli(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--require-valgrind",
        "--valgrind-bin",
        "/nonexistent-goodfetch-valgrind",
    ]);
    assert!(
        !fail.status.success(),
        "--require-valgrind must fail closed when valgrind is unavailable"
    );
    let stderr = String::from_utf8_lossy(&fail.stderr);
    assert!(
        stderr.contains("unsupported_on_os") && stderr.contains("valgrind"),
        "expected unsupported_on_os(valgrind) diagnostic, got: {stderr}"
    );
}

#[test]
fn both_mode_emits_counted_and_wall_trials_and_validates_invariants() {
    let mut artifact = run_and_parse(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "both",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--skip-valgrind",
        "--scale",
        "5000000",
    ]);
    assert_eq!(artifact.mode, MeasurementMode::Both);
    assert_eq!(artifact.trials.len(), 2);
    assert_eq!(artifact.trials[0].mode, TrialMode::Counted);
    assert_eq!(artifact.trials[1].mode, TrialMode::Wall);

    // Mutating a counted trial to drop its counted payload must fail `validate()`.
    artifact.trials[0].counted = None;
    assert!(
        artifact.validate().is_err(),
        "counted trial without counted metrics must fail validate()"
    );

    // Closed ProfileArtifact enum must reject invalid status/missing path on deserialization.
    let bad_profile =
        serde_json::from_str::<ProfileArtifact>(r#"{"profiler":"samply","status":"captured"}"#);
    assert!(
        bad_profile.is_err(),
        "captured without path must be rejected"
    );
    let good_profile: ProfileArtifact = serde_json::from_str(
        r#"{"profiler":"samply","status":"unavailable","detail":"no perf permission"}"#,
    )
    .expect("valid unavailable profile");
    assert!(matches!(
        good_profile.outcome,
        ProfileStatus::Unavailable { .. }
    ));
}

#[test]
fn profile_flag_writes_persistent_path_when_captured_or_honest_unavailable() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("profiled.json");
    let lock_path = dir.path().join("profiled.lock");
    let out = run_cli(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "5000000",
        "--profile",
        "--json",
        json_path.to_str().expect("utf-8"),
        "--lock-path",
        lock_path.to_str().expect("utf-8"),
    ]);
    assert!(
        out.status.success(),
        "profiled run failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = std::fs::read_to_string(&json_path).expect("json");
    let artifact: TrialArtifact = serde_json::from_str(&raw).expect("valid TrialArtifact");
    let profile = artifact.trials[0]
        .wall
        .as_ref()
        .expect("wall")
        .profile_artifact
        .as_ref()
        .expect("profile_artifact present when --profile is set");
    match &profile.outcome {
        ProfileStatus::Captured { path } => {
            assert!(
                Path::new(path).exists(),
                "captured profile path `{path}` must persist after run_micro returns"
            );
        }
        ProfileStatus::Unavailable { detail } => {
            assert_ne!(detail, "");
        }
    }
}

#[test]
fn layer1_dev_workloads_are_strictly_disjoint_from_layer3_proving_ground_manifests() {
    let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root");

    let layer3_sources = [
        workspace_root.join("proving-ground/src/crawl/comparison.rs"),
        workspace_root.join("proving-ground/src/crawl/comparison/article.rs"),
        workspace_root.join("proving-ground/src/crawl/comparison/realistic.rs"),
        workspace_root.join("proving-ground/src/page_load.rs"),
    ];

    let mut combined_layer3 = String::new();
    for path in &layer3_sources {
        let content = std::fs::read_to_string(path).unwrap_or_else(|err| {
            panic!("failed to read Layer 3 source {}: {err}", path.display())
        });
        combined_layer3.push_str(&content);
        combined_layer3.push('\n');
    }

    for host in ["rendered.localhost", "article.localhost", "page-load.test"] {
        assert!(
            combined_layer3.contains(host),
            "expected Layer 3 source to contain `{host}`"
        );
    }
    assert!(!combined_layer3.contains(DEV_HOST_SUFFIX));
    assert!(!combined_layer3.contains(DEV_PATH_PREFIX));
    assert!(!combined_layer3.contains(DEV_PAGE_MARKER));
    assert!(!combined_layer3.contains(&format!("{DEV_SEED_BASE:#x}")));

    for brick in all_bricks() {
        let descriptor = brick.workload_descriptor(None);
        let sample_urls: Vec<String> = (0..8)
            .map(|idx| dev_url(brick.family, idx % 4, idx))
            .collect();
        let sample_html = generate_dev_html_specimen(brick.family, brick.case, 6, true);
        if let Err(violations) = verify_layer3_disjointness(&descriptor, &sample_urls, &sample_html)
        {
            panic!(
                "brick `{}` violated Layer 1 / Layer 3 disjointness: {violations:?}",
                brick.id()
            );
        }
        for host in LAYER3_RESERVED_HOSTS {
            assert!(!descriptor.url_template.contains(host));
        }
        for path in LAYER3_RESERVED_PATHS {
            assert!(!descriptor.url_template.contains(path));
        }
        for marker in LAYER3_RESERVED_PAGE_MARKERS {
            assert!(!sample_html.contains(marker));
        }
    }
}

#[test]
fn micro_cli_distinguishes_unmeasured_counted_work_from_measured_zero_counts() {
    use goodfetch_bench::types::{Metric, MissingReason};

    let unmeasured_artifact = run_and_parse(&[
        "micro",
        "frontier/normalize-key",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "16",
    ]);
    let unmeasured_counted = unmeasured_artifact.trials[0]
        .counted
        .as_ref()
        .expect("counted metrics");
    assert_eq!(
        unmeasured_counted.counted_work,
        Metric::Missing(MissingReason::NotInstrumented)
    );
    assert_eq!(unmeasured_counted.counting_vfs, Metric::NotApplicable);

    let synthetic_artifact = run_and_parse(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "1000",
    ]);
    let synthetic_counted = synthetic_artifact.trials[0]
        .counted
        .as_ref()
        .expect("counted metrics");
    assert_eq!(
        synthetic_counted.counted_work,
        Metric::Missing(MissingReason::NotInstrumented)
    );

    let measured_artifact = run_and_parse(&[
        "micro",
        "parse-extract/dom-query-tree",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "4",
    ]);
    let measured_counted = measured_artifact.trials[0]
        .counted
        .as_ref()
        .expect("counted metrics");
    assert!(
        matches!(measured_counted.counted_work, Metric::Measured(ref map) if !map.is_empty()),
        "expected genuinely CountedWork-instrumented brick to emit non-empty Metric::Measured, got {:?}",
        measured_counted.counted_work
    );
    assert_ne!(
        unmeasured_counted.counted_work,
        measured_counted.counted_work
    );
}

#[test]
fn micro_cli_accepts_no_worker_rebuild_flag_and_public_freshness_api_rejects_stale_worker() {
    use goodfetch_bench::runner::{
        COUNTED_WORKER_PROFILE, CountedWorkerFreshnessInputs, WorkerFreshnessStatus,
        WorkerRebuildPolicy, WorkerStaleReason, ensure_fresh_counted_worker_with,
        sha256_file_prefixed, verify_counted_worker_freshness,
    };

    let artifact = run_and_parse(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--no-worker-rebuild",
        "--scale",
        "1000",
    ]);
    assert_eq!(artifact.trials.len(), 1);
    assert_eq!(artifact.trials[0].mode, TrialMode::Counted);

    let dir = TempDir::new().expect("temp dir");
    let current_exe = dir.path().join("goodfetch-bench");
    let bench_exe = dir
        .path()
        .join("bench-worker")
        .join("release")
        .join("goodfetch-bench");
    std::fs::create_dir_all(bench_exe.parent().expect("parent")).expect("mkdir bench-worker");
    std::fs::write(&current_exe, b"parent-release-binary").expect("write current exe");
    std::fs::write(&bench_exe, b"preexisting-unstamped-worker").expect("write unstamped worker");

    let expected = CountedWorkerFreshnessInputs {
        git_head: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        worktree_digest: "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            .to_owned(),
        current_exe_sha256: sha256_file_prefixed(&current_exe).expect("hash current exe"),
        profile: COUNTED_WORKER_PROFILE.to_owned(),
    };

    assert_eq!(
        verify_counted_worker_freshness(&bench_exe, &expected).expect("verify unstamped"),
        WorkerFreshnessStatus::Stale(WorkerStaleReason::MissingStamp)
    );

    let mut rebuilds = 0usize;
    let err = ensure_fresh_counted_worker_with(
        &bench_exe,
        &expected,
        WorkerRebuildPolicy::FailClosed,
        "synthetic/cpu-bound",
        || {
            rebuilds += 1;
            Ok(())
        },
    )
    .expect_err("unstamped worker must fail closed when rebuilds are disabled");
    assert_eq!(rebuilds, 0);
    assert!(
        err.to_string().contains("--no-worker-rebuild"),
        "expected fail-closed diagnostic mentioning --no-worker-rebuild, got: {err}"
    );
}

#[test]
fn wall_worker_uses_mimalloc_and_dedicated_dhat_worker_uses_system_allocator() {
    use goodfetch_bench::schema::WorkerOutput;
    use goodfetch_bench::valgrind::resolve_dhat_worker_sibling;

    let dir = TempDir::new().expect("temp dir");

    // 1. Main `goodfetch-bench` wall-time worker allocates through shipped `MiMalloc`.
    let mimalloc_out = dir.path().join("wall-worker.json");
    let mimalloc_status = run_cli(&[
        "__worker",
        "--brick",
        "synthetic/cpu-bound",
        "--mode",
        "wall",
        "--scale",
        "1000",
        "--out",
        mimalloc_out.to_str().expect("utf-8"),
    ]);
    assert!(
        mimalloc_status.status.success(),
        "goodfetch-bench __worker failed: {}",
        String::from_utf8_lossy(&mimalloc_status.stderr)
    );
    let mimalloc_payload: WorkerOutput =
        serde_json::from_str(&std::fs::read_to_string(&mimalloc_out).expect("read wall output"))
            .expect("parse wall worker output");
    assert_eq!(
        mimalloc_payload
            .extra
            .get("worker_allocator")
            .and_then(serde_json::Value::as_str),
        Some("mimalloc")
    );

    // 2. Dedicated `goodfetch-bench-dhat-worker` allocates through `std::alloc::System`.
    let dhat_bin = Path::new(env!("CARGO_BIN_EXE_goodfetch-bench-dhat-worker"));
    let dhat_out = dir.path().join("dhat-worker.json");
    let dhat_status = std::process::Command::new(dhat_bin)
        .args([
            "__worker",
            "--brick",
            "synthetic/cpu-bound",
            "--mode",
            "counted",
            "--scale",
            "1000",
            "--out",
            dhat_out.to_str().expect("utf-8"),
        ])
        .output()
        .expect("run goodfetch-bench-dhat-worker");
    assert!(
        dhat_status.status.success(),
        "goodfetch-bench-dhat-worker failed: {}",
        String::from_utf8_lossy(&dhat_status.stderr)
    );
    let dhat_payload: WorkerOutput =
        serde_json::from_str(&std::fs::read_to_string(&dhat_out).expect("read dhat output"))
            .expect("parse dhat worker output");
    assert_eq!(
        dhat_payload
            .extra
            .get("worker_allocator")
            .and_then(serde_json::Value::as_str),
        Some("system")
    );

    // 3. Sibling discovery locates `goodfetch-bench-dhat-worker` next to `goodfetch-bench`.
    let bench_bin = Path::new(env!("CARGO_BIN_EXE_goodfetch-bench"));
    assert_eq!(
        resolve_dhat_worker_sibling(bench_bin),
        Some(dhat_bin.to_path_buf())
    );

    #[cfg(target_os = "linux")]
    assert_valgrind_routes_callgrind_and_dhat_to_distinct_workers(dir.path(), bench_bin, dhat_bin);
}

#[cfg(target_os = "linux")]
fn assert_valgrind_routes_callgrind_and_dhat_to_distinct_workers(
    dir: &Path,
    bench_bin: &Path,
    dhat_bin: &Path,
) {
    use std::os::unix::fs::PermissionsExt as _;

    use goodfetch_bench::valgrind::{
        ValgrindConfig, ValgrindPolicy, run_callgrind_and_dhat_with_dhat_worker,
    };

    let log_file = dir.join("valgrind-invocations.log");
    let stub_valgrind = dir.join("stub-valgrind.sh");
    let script = format!(
        "#!/bin/sh\n\
if [ \"$1\" = \"--version\" ]; then echo 'valgrind-3.23.0'; exit 0; fi\n\
echo \"$*\" >> '{}'\n\
for arg in \"$@\"; do\n\
  case \"$arg\" in\n\
    --callgrind-out-file=*) printf 'events: Ir\\nsummary: 123456\\n' > \"${{arg#*=}}\" ;;\n\
    --dhat-out-file=*) printf '{{\"dhatFileVersion\":2,\"mode\":\"heap\",\"pps\":[{{\"tb\":4096,\"tbk\":4,\"mb\":2048,\"gb\":1024}}]}}\\n' > \"${{arg#*=}}\" ;;\n\
  esac\n\
done\n\
exit 0\n",
        log_file.display()
    );
    std::fs::write(&stub_valgrind, script).expect("write stub valgrind");
    std::fs::set_permissions(&stub_valgrind, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub valgrind");

    let cfg = ValgrindConfig {
        policy: ValgrindPolicy::Require,
        valgrind_bin: Some(stub_valgrind),
        container_image: None,
        build_profile: "bench".to_owned(),
        adblock_seeded: false,
        trace_children: false,
    };
    let outcome = run_callgrind_and_dhat_with_dhat_worker(
        "synthetic/cpu-bound",
        bench_bin,
        dhat_bin,
        &[
            "__worker".to_owned(),
            "--brick".to_owned(),
            "synthetic/cpu-bound".to_owned(),
            "--mode".to_owned(),
            "counted".to_owned(),
        ],
        1,
        &cfg,
    )
    .expect("stub valgrind run succeeds");
    assert_eq!(outcome.callgrind.expect("callgrind").ir, 123_456);
    assert_eq!(outcome.dhat.expect("dhat").total_bytes, 4_096);

    let log = std::fs::read_to_string(&log_file).expect("read valgrind invocation log");
    let lines: Vec<&str> = log.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "expected 1 callgrind + 1 dhat invocation: {lines:?}"
    );
    assert!(lines[0].contains("--tool=callgrind"));
    assert!(
        lines[0].contains(bench_bin.to_str().expect("utf-8"))
            && !lines[0].contains("goodfetch-bench-dhat-worker"),
        "Callgrind must invoke main MiMalloc worker, got: {}",
        lines[0]
    );
    assert!(lines[1].contains("--tool=dhat"));
    assert!(
        lines[1].contains("goodfetch-bench-dhat-worker"),
        "DHAT must invoke dedicated System worker, got: {}",
        lines[1]
    );
}

#[cfg(unix)]
fn write_stub_oha_script(dir: &Path, log_file: &Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let stub_oha = dir.join("stub-oha.sh");
    let script = format!(
        "#!/bin/sh\n\
if [ \"$1\" = \"--version\" ]; then echo 'oha 1.4.0'; exit 0; fi\n\
echo \"$*\" >> '{}'\n\
cat <<'EOF'\n\
{{\"summary\":{{\"successRate\":1.0,\"total\":1.0,\"average\":0.0015,\"requestsPerSec\":600.0}},\"latencyPercentiles\":{{\"p95\":0.003,\"p99\":0.005}},\"statusCodeDistribution\":{{\"200\":600}},\"errorDistribution\":{{}}}}\n\
EOF\n",
        log_file.display()
    );
    std::fs::write(&stub_oha, script).expect("write stub oha");
    std::fs::set_permissions(&stub_oha, std::fs::Permissions::from_mode(0o755))
        .expect("chmod stub oha");
    stub_oha
}

#[cfg(unix)]
fn run_headroom_cli_case(
    target_rps: &str,
    quiet_cores: &str,
    oha_bin: &str,
    json_out: Option<&Path>,
    lock_path: &Path,
) -> std::process::Output {
    let mut args = vec![
        "certify-headroom".to_owned(),
        "--target-rps".to_owned(),
        target_rps.to_owned(),
        "--duration-secs".to_owned(),
        "1".to_owned(),
        "--concurrency".to_owned(),
        "4".to_owned(),
        "--allow-dev-slot".to_owned(),
        "--quiet-cores".to_owned(),
        quiet_cores.to_owned(),
        "--allow-invalidated-artifact".to_owned(),
        "--oha-bin".to_owned(),
        oha_bin.to_owned(),
        "--lock-path".to_owned(),
        lock_path.to_str().expect("utf-8").to_owned(),
    ];
    if let Some(json) = json_out {
        args.push("--json".to_owned());
        args.push(json.to_str().expect("utf-8").to_owned());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_cli(&refs)
}

#[cfg(unix)]
#[test]
fn certify_headroom_cli_passes_with_stub_oha_and_fails_closed_on_breach_or_missing_binary() {
    use goodfetch_bench::headroom::{
        HEADROOM_REPORT_SCHEMA_VERSION, HeadroomBreach, HeadroomReport,
    };
    use goodfetch_bench::session::discover_host_topology;

    let dir = TempDir::new().expect("temp dir");
    let lock_path = dir.path().join("headroom.lock");
    let log_file = dir.path().join("oha-invocations.log");
    let stub_oha = write_stub_oha_script(dir.path(), &log_file);
    let quiet_cores_arg = discover_host_topology()
        .filter(|topo| topo.physical_cores.len() >= 3)
        .map_or_else(
            || "0,1,2".to_owned(),
            |topo| {
                format!(
                    "{},{},{}",
                    topo.physical_cores[0].primary_cpu,
                    topo.physical_cores[1].primary_cpu,
                    topo.physical_cores[2].primary_cpu
                )
            },
        );
    let oha_str = stub_oha.to_str().expect("utf-8");

    // 1. Passing certification: 600 req/s >= 3 * 150 req/s, low PG CPU, 0 listen overflows.
    let pass_json = dir.path().join("headroom-pass.json");
    let pass = run_headroom_cli_case(
        "150",
        &quiet_cores_arg,
        oha_str,
        Some(&pass_json),
        &lock_path,
    );
    assert!(
        pass.status.success(),
        "passing headroom certification failed: stderr={}",
        String::from_utf8_lossy(&pass.stderr)
    );
    let pass_report: HeadroomReport =
        serde_json::from_str(&std::fs::read_to_string(&pass_json).expect("read pass json"))
            .expect("parse pass HeadroomReport");
    assert_eq!(pass_report.schema_version, HEADROOM_REPORT_SCHEMA_VERSION);
    assert!(pass_report.certified);
    assert!(pass_report.achieved_ratio >= 3.0);
    assert!(pass_report.benchmark_observations_enabled);
    assert_eq!(pass_report.proving_ground_workers, 1);
    assert_eq!(pass_report.breaches, Vec::<HeadroomBreach>::new());
    let invoked = std::fs::read_to_string(&log_file).expect("read oha log");
    assert!(
        invoked.contains("--no-tui --output-format json -z 1s -c 4 -H Host: realistic.localhost:")
    );

    // 2. Fail-closed headroom ratio breach: 600 req/s / 250 req/s = 2.4x < 3.0x.
    let fail_json = dir.path().join("headroom-fail.json");
    let fail = run_headroom_cli_case(
        "250",
        &quiet_cores_arg,
        oha_str,
        Some(&fail_json),
        &lock_path,
    );
    assert!(
        !fail.status.success(),
        "headroom ratio breach (< 3x) must fail closed"
    );
    assert!(String::from_utf8_lossy(&fail.stderr).contains("insufficient_headroom_ratio"));
    let fail_report: HeadroomReport =
        serde_json::from_str(&std::fs::read_to_string(&fail_json).expect("read fail json"))
            .expect("parse fail HeadroomReport");
    assert!(!fail_report.certified);
    assert!(
        fail_report
            .breaches
            .iter()
            .any(|b| matches!(b, HeadroomBreach::InsufficientHeadroomRatio { .. }))
    );

    // 3. Fail-closed missing oha binary.
    let missing = run_headroom_cli_case(
        "100",
        &quiet_cores_arg,
        "/nonexistent-goodfetch-oha",
        None,
        &lock_path,
    );
    assert!(
        !missing.status.success(),
        "missing oha binary must fail closed"
    );
    let missing_stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(missing_stderr.contains("unsupported_on_os") && missing_stderr.contains("oha"));
}
