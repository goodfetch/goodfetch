//! Core runner, fail-closed host contract, sync-vs-async calibration, schema
//! invariant validation, and Layer 1 vs Layer 3 disjointness tests (#4163).

mod adapter_lifecycle;
#[cfg(unix)]
mod worker_shutdown;

use std::path::Path;

use goodfetch_bench::bricks::all_bricks;
use goodfetch_bench::lock::HostLockManager;
use goodfetch_bench::schema::{
    BenchmarkLayer, MeasurementMode, ProfileArtifact, ProfileStatus, TRIAL_SCHEMA_VERSION,
    TrialArtifact, TrialMode, ValgrindStatus,
};
use goodfetch_bench::types::{ExecutionClass, Metric, MissingReason};
use goodfetch_bench::workloads::{
    DEV_HOST_SUFFIX, DEV_PAGE_MARKER, DEV_PATH_PREFIX, DEV_SEED_BASE, DEV_WORKLOAD_NAMESPACE,
    LAYER3_RESERVED_PAGE_MARKERS, dev_url, generate_dev_html_specimen, layer3_exclusions,
    verify_layer3_disjointness,
};
use tempfile::TempDir;

use crate::{run_and_parse, run_cli, run_wall_and_parse};

#[test]
fn synthetic_cpu_bound_reports_high_on_cpu_share_under_30s() {
    let Some(artifact) = run_wall_and_parse(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
    ]) else {
        return;
    };

    artifact.validate().expect("trial artifact invariants hold");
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
    assert!(wall.wall_ns > 0, "expected non-zero measured wall_ns");
    let on_cpu = wall
        .on_cpu_share
        .copied_value()
        .expect("measured on_cpu_share");
    // Keep the strict > 0.85 floor whenever CPUs are uncontended (including when
    // only unrelated disk I/O PSI/busy warnings occur). Under explicit CPU
    // contention, thermal throttling, or hypervisor CPU steal recorded by pre- or
    // post-trial host telemetry, enforce > 0.70 — still catching severe starvation
    // and keeping a wide margin above `synthetic_async_wait` (< 0.25).
    let cpu_contended = artifact.host_warnings.iter().any(|warning| {
        warning.contains("cores idle")
            || warning.contains("CPU idle")
            || warning.contains("CPU PSI")
            || warning.contains("CPU steal")
            || warning.contains("thermal state")
    });
    let min_on_cpu_share = if cpu_contended { 0.70 } else { 0.85 };
    assert!(
        on_cpu > min_on_cpu_share,
        "expected on_cpu_share > {min_on_cpu_share:.2} on CPU-bound fixture (cpu_contended={cpu_contended}, host_status={:?}, host_warnings={:?}), got {on_cpu:.3} (wall_ns={}, cpu_total_ns={:?})",
        artifact.host_identity.host_status,
        artifact.host_warnings,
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
    let Some(artifact) = run_wall_and_parse(&[
        "micro",
        "synthetic/async-wait",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
    ]) else {
        return;
    };

    artifact.validate().expect("trial artifact invariants hold");
    assert_eq!(artifact.schema_version, TRIAL_SCHEMA_VERSION);
    assert_eq!(artifact.layer, BenchmarkLayer::Layer1Micro);
    assert_eq!(artifact.mode, MeasurementMode::Wall);
    assert_eq!(artifact.execution_class, ExecutionClass::DevIsolated);
    assert!(!artifact.publishable);
    assert_eq!(artifact.trials.len(), 1);
    let trial = &artifact.trials[0];
    assert_eq!(trial.family, "synthetic");
    assert_eq!(trial.case, "async-wait");
    assert_eq!(trial.mode, TrialMode::Wall);

    let wall = trial.wall.as_ref().expect("wall metrics present");
    assert!(wall.wall_ns > 0, "expected non-zero measured wall_ns");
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
        Metric::Missing(MissingReason::NotInstrumented {}),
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
    let artifact = run_and_parse(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--valgrind-bin",
        "/nonexistent-goodfetch-valgrind",
    ]);

    artifact.validate().expect("trial artifact invariants hold");
    assert_eq!(artifact.mode, MeasurementMode::Counted);
    assert_eq!(artifact.trials.len(), 1);
    assert_eq!(artifact.trials[0].mode, TrialMode::Counted);
    assert!(artifact.trials[0].wall.is_none());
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

    let Some(mut artifact) = run_wall_and_parse(&[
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
    ]) else {
        return;
    };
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
}

#[test]
fn profile_flag_writes_persistent_path_when_captured_or_honest_unavailable() {
    // Keep `dir` alive across the existence check so profile artifacts written
    // alongside `--json` (such as macOS `xcrun xctrace` `.trace` bundles) are
    // not deleted before the assertion inspects them.
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("artifact.json");
    let lock_path = dir.path().join("bench.lock");
    let json_str = json_path.to_str().expect("utf-8 path");
    let lock_str = lock_path.to_str().expect("utf-8 path");
    let args = [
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
        json_str,
        "--lock-path",
        lock_str,
    ];
    let out = run_cli(&args);
    if crate::linux_lacks_rootless_cgroup_v2() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !out.status.success(),
            "wall CLI with --quiet-cores must fail closed without rootless cgroup v2 for {args:?}; stderr={stderr}"
        );
        assert!(
            stderr.contains("unsupported_on_os") && stderr.contains("AllowedCPUs"),
            "expected fail-closed unsupported_on_os(AllowedCPUs) diagnostic for {args:?}, got: {stderr}"
        );
        return;
    }
    assert!(
        out.status.success(),
        "CLI failed for {args:?}: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = std::fs::read_to_string(&json_path).expect("json artifact");
    let artifact: TrialArtifact = serde_json::from_str(&raw).expect("valid TrialArtifact JSON");
    artifact.validate().expect("artifact invariants hold");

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

    let exclusions = layer3_exclusions().unwrap();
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
        for &host in &exclusions.hosts {
            assert!(!descriptor.url_template.contains(host));
        }
        for &path in &exclusions.paths {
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
        Metric::Missing(MissingReason::NotInstrumented {})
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
        Metric::Missing(MissingReason::NotInstrumented {})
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
cap=\"\"\n\
prev=\"\"\n\
for arg in \"$@\"; do\n\
  if [ \"$prev\" = \"-q\" ]; then cap=\"$arg\"; prev=\"\"; continue; fi\n\
  prev=\"$arg\"\n\
done\n\
rps=480\n\
if [ -n \"$cap\" ] && [ \"$cap\" -lt \"$rps\" ] 2>/dev/null; then rps=\"$cap\"; fi\n\
printf '{{\"summary\":{{\"successRate\":1.0,\"total\":1.0,\"average\":0.0015,\"requestsPerSec\":%s.0}},\"latencyPercentiles\":{{\"p95\":0.003,\"p99\":0.005}},\"statusCodeDistribution\":{{\"200\":%s}},\"errorDistribution\":{{}}}}\\n' \"$rps\" \"$rps\"\n",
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
    #[cfg(target_os = "linux")]
    {
        // Isolate `/proc/net/netstat` (`TcpExt.ListenOverflows`) from parallel Proving ground
        // tests in other nextest slots without modifying production code or nextest config.
        let test_unshare = Path::new("/usr/local/libexec/goodfetch-test-tools/unshare");
        if test_unshare.is_file() {
            let bench = crate::bench_bin();
            return std::process::Command::new(test_unshare)
                .args([
                    "-Urn",
                    "sh",
                    "-c",
                    "PATH=\"/usr/sbin:/sbin:$PATH\" ip link set lo up && exec \"$@\"",
                    "--",
                ])
                .arg(&bench)
                .args(&refs)
                .output()
                .expect("goodfetch-bench binary must launch inside isolated test netns");
        }
    }
    run_cli(&refs)
}

#[cfg(unix)]
fn assert_oha_invocation_rate_cap(log_file: &Path, expected_count: usize, expected_qps: u64) {
    let invoked = std::fs::read_to_string(log_file).expect("read oha log");
    let lines: Vec<&str> = invoked.lines().collect();
    assert_eq!(
        lines.len(),
        expected_count,
        "expected {expected_count} oha invocation(s): {invoked}"
    );
    let last = lines[expected_count - 1];
    assert!(
        last.contains("--no-tui --output-format json -z 1s -c 4 -H Host: realistic.localhost:"),
        "unexpected oha prefix: {last}"
    );
    assert!(
        last.contains(&format!(" -q {expected_qps} http://")),
        "expected computed rate cap `-q {expected_qps}`, got: {last}"
    );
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
        .filter(|topo| !topo.physical_cores.is_empty())
        .map_or_else(
            || {
                let cpus = std::thread::available_parallelism()
                    .map_or(1, std::num::NonZero::get)
                    .min(3);
                (0..cpus)
                    .map(|cpu| cpu.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            },
            |topo| {
                topo.physical_cores
                    .iter()
                    .take(3)
                    .map(|core| core.primary_cpu.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            },
        );
    let oha_str = stub_oha.to_str().expect("utf-8");

    // 1. Passing certification: 480 req/s (<= -q 495) >= 3 * 150 req/s, low PG CPU, 0 listen overflows.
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
    assert_oha_invocation_rate_cap(&log_file, 1, 495);

    // 2. Fail-closed headroom ratio breach: 480 req/s (<= -q 825) / 250 req/s = 1.92x < 3.0x.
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
    assert_oha_invocation_rate_cap(&log_file, 2, 825);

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

mod wan_network_shaping {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::Duration;

    use goodfetch_bench::compare::{
        CampaignTier, CompareRequest, run_competitive_campaign_with_backend,
    };
    use goodfetch_bench::competitor::LifecycleKind;
    use goodfetch_bench::identity::{HostIdentity, HostSystemMetadata};
    use goodfetch_bench::network::{
        NetAdminPrivilege, NetworkShapingCapabilities, ResolvedNetworkPlan, WanProfileSpec,
        validate_wan_shaping_capability,
    };
    use goodfetch_bench::proving_ground::{
        build_serve_command_args, build_veth_serve_command_args,
    };
    use goodfetch_bench::schema::MicroError;
    use goodfetch_bench::session::format_utc_now;
    use goodfetch_bench::types::{
        CommandSpec, CoreIsolationMode, ExecutionClass, HostCapabilities, HostError,
        HostFailureStatus, HostProbe, NetworkLatencyProfile, NetworkShaperMode,
        OptionalCapabilities, OptionalCapabilityState, PageCacheMode, ThermalState,
        TransparentHugePagesState, WorkloadRun,
    };
    use goodfetch_bench::{HostBackend, IdentityContext};

    struct UnprivilegedLinuxBackend;

    impl HostBackend for UnprivilegedLinuxBackend {
        fn capabilities(&self) -> HostCapabilities {
            HostCapabilities {
                os: "linux".to_owned(),
                core_isolation: CoreIsolationMode::LinuxCgroupCpuset,
                can_evict_executable_page_cache: true,
                can_use_tc_netem: false,
                supports_uncached_data_reads: true,
                optional: OptionalCapabilities {
                    perf_event_paranoid: OptionalCapabilityState::Available {
                        detail: "1".to_owned(),
                    },
                    cgroup_v2: OptionalCapabilityState::Available {
                        detail: "user.slice delegated".to_owned(),
                    },
                    tc_netem: OptionalCapabilityState::Unavailable {
                        reason: "CAP_NET_ADMIN and netns/ifb unavailable".to_owned(),
                    },
                    valgrind: OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
                    },
                    samply: OptionalCapabilityState::Unavailable {
                        reason: "test".to_owned(),
                    },
                },
            }
        }

        fn probe(&self) -> Result<HostProbe, HostError> {
            Ok(HostProbe {
                cpu_idle_percent: Some(98.0),
                cpu_psi_some_avg10: Some(0.0),
                memory_psi_some_avg10: Some(0.0),
                memory_available_percent: Some(85.0),
                memory_pressure_critical: false,
                io_psi_some_avg10: Some(0.0),
                disk_busy_percent: Some(0.1),
                thermal_state: ThermalState::Nominal,
                reserved_cores_idle_percent: Some(98.0),
                thp_state: TransparentHugePagesState::Madvise,
                active_conflicting_processes: Vec::new(),
            })
        }

        fn build_identity(&self, ctx: &IdentityContext) -> Result<HostIdentity, HostError> {
            Ok(HostIdentity::from_parts(
                HostSystemMetadata {
                    hardware: "Test Node".to_owned(),
                    os: "Linux".to_owned(),
                    kernel: "7.0.0".to_owned(),
                    arch: "x86_64".to_owned(),
                    cpu_model: "AMD EPYC".to_owned(),
                    cpu_stepping: Some("1".to_owned()),
                    cpu_microcode: Some("0x1".to_owned()),
                    logical_cpus: 8,
                    physical_memory_bytes: Some(16 * 1024 * 1024 * 1024),
                    smt_enabled: Some(false),
                    numa_nodes: Some(1),
                    cpu_governor: Some("performance".to_owned()),
                    turbo_enabled: Some(false),
                    hostname: Some("test-node".to_owned()),
                    captured_at: Some(format_utc_now()),
                    transient_notes: BTreeMap::new(),
                },
                self.capabilities(),
                TransparentHugePagesState::Madvise,
                ctx.to_build_params(),
            ))
        }

        fn prepare_page_cache(
            &self,
            _executable: &Path,
            _mode: PageCacheMode,
        ) -> Result<(), HostError> {
            Ok(())
        }

        fn run_workload(&self, _spec: &CommandSpec) -> Result<WorkloadRun, HostError> {
            Err(HostError::ExecutionFailed {
                detail: "unused in fail-closed network capability test".to_owned(),
            })
        }
    }

    #[test]
    fn strict_exclusive_wan_compare_fails_closed_with_invalidated_network_without_degrading() {
        let dir = tempfile::tempdir().expect("tempdir");
        let lock_path = dir.path().join("compare-wan.lock");
        let backend = UnprivilegedLinuxBackend;

        for profile in [
            NetworkLatencyProfile::Rtt20,
            NetworkLatencyProfile::Rtt100,
            NetworkLatencyProfile::Rtt300,
        ] {
            // Even with `netem = false`, strict-exclusive + non-local WAN MUST NOT
            // silently degrade to loopback or proxy sleep timers; it must fail closed
            // with HostError::InvalidatedNetwork.
            let req = CompareRequest {
                campaign: "wan-fail-closed".to_owned(),
                tier: CampaignTier::Core,
                competitors: vec!["foxhound".to_owned()],
                exclude_competitors: Vec::new(),
                scenarios: vec!["raw".to_owned()],
                blocks: 1,
                warmup_iterations: 0,
                pages: 1,
                concurrency: 1,
                lifecycle: LifecycleKind::Cold,
                include_base_default: false,
                allow_dev_slot: false,
                quiet_cores: Vec::new(),
                allow_invalidated_artifact: false,
                network_profile: profile,
                netem: false,
                seed: 4691,
                trial_timeout: Duration::from_secs(10),
                redo_ledger: None,
                redo_reason: None,
                collie_ablation: None,
                online_config: None,
                base_bin: None,
                peak_bin: None,
                registry_dir: None,
                workspace_root: None,
                proving_ground_bin: None,
                lock_path: Some(lock_path.clone()),
                ndjson_out: None,
                json_out: None,
                reproduction_command: format!(
                    "goodfetch-bench compare --network-profile {}",
                    profile.proving_ground_arg()
                ),
            };
            let err = run_competitive_campaign_with_backend(&req, &backend)
                .expect_err("strict-exclusive WAN without shaping capability must fail closed");
            match &err {
                MicroError::Host(host_err) => {
                    assert_eq!(
                        host_err.failure_status(),
                        Some(HostFailureStatus::InvalidatedNetwork),
                        "expected InvalidatedNetwork for {}, got: {err}",
                        profile.proving_ground_arg()
                    );
                }
                other => panic!(
                    "expected MicroError::Host(InvalidatedNetwork) for {}, got: {other:?}",
                    profile.proving_ground_arg()
                ),
            }
            assert!(
                err.to_string()
                    .contains(HostFailureStatus::InvalidatedNetwork.code()),
                "error text must carry invalidated_network status: {err}"
            );
        }
    }

    #[test]
    fn proxy_args_never_simulate_sleep_loss_and_veth_args_disable_loopback_shaping() {
        let proxy_args = build_serve_command_args(
            4691,
            "127.0.0.1:0",
            NetworkLatencyProfile::Rtt100,
            NetworkShaperMode::ProvingGroundUserSpace,
        );
        assert!(proxy_args.windows(2).any(|w| w == ["--shaper", "proxy"]));
        assert!(
            proxy_args.windows(2).any(|w| w == ["--loss", "0"]),
            "proxy link shaping must pin --loss 0 (no async-sleep packet-loss simulation): {proxy_args:?}"
        );

        let veth_args = build_veth_serve_command_args(4691, "10.201.1.2:0");
        assert!(
            veth_args
                .windows(2)
                .any(|w| w == ["--address", "10.201.1.2:0"])
        );
        assert!(
            veth_args
                .windows(2)
                .any(|w| w == ["--network-profile", "none"]),
            "veth/IFB server runs with --network-profile none so kernel veth/IFB owns shaping: {veth_args:?}"
        );
        assert!(!veth_args.iter().any(|a| a == "--shaper"));

        let missing_caps = NetworkShapingCapabilities {
            os: "linux".to_owned(),
            has_ip_command: true,
            has_tc_command: true,
            privilege: NetAdminPrivilege::Unavailable {
                reason: "no CAP_NET_ADMIN".to_owned(),
            },
            has_veth_support: true,
            has_ifb_support: true,
            has_netem_support: true,
            has_netns_support: false,
        };
        let loss_spec = WanProfileSpec::for_profile(NetworkLatencyProfile::Rtt100)
            .expect("rtt-100")
            .with_loss_bps(50)
            .expect("0.5% loss");
        let err = validate_wan_shaping_capability(
            ExecutionClass::DevIsolated,
            NetworkLatencyProfile::Rtt100,
            NetworkShaperMode::ProvingGroundUserSpace,
            Some(loss_spec),
            &missing_caps,
        )
        .expect_err("proxy shaper must reject sleep-timer packet loss");
        assert_eq!(
            err.failure_status(),
            Some(HostFailureStatus::InvalidatedNetwork)
        );

        let ready = NetworkShapingCapabilities {
            os: "linux".to_owned(),
            has_ip_command: true,
            has_tc_command: true,
            privilege: NetAdminPrivilege::SudoNonInteractive,
            has_veth_support: true,
            has_ifb_support: true,
            has_netem_support: true,
            has_netns_support: true,
        };
        let plan = validate_wan_shaping_capability(
            ExecutionClass::StrictExclusive,
            NetworkLatencyProfile::Rtt100,
            NetworkShaperMode::KernelTcNetem,
            Some(loss_spec),
            &ready,
        )
        .expect("strict-exclusive WAN with ready caps selects SymmetricVethIfb");
        assert!(matches!(plan, ResolvedNetworkPlan::SymmetricVethIfb { .. }));
    }
}
