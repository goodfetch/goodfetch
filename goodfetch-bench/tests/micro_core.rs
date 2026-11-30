//! End-to-end CLI and invariant tests for the `goodfetch-bench micro` core
//! runner, shared trial schema, sync-vs-async attribution, fail-closed
//! `--require-valgrind`, and Layer 1 vs Layer 3 workload disjointness (#4163).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn the goodfetch-bench CLI and read workspace source files synchronously"
)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use goodfetch_bench::bricks::all_bricks;
use goodfetch_bench::schema::{
    BenchmarkLayer, MeasurementMode, TRIAL_SCHEMA_VERSION, TrialArtifact, TrialMode, ValgrindStatus,
};
use goodfetch_bench::types::ExecutionClass;
use goodfetch_bench::workloads::{
    DEV_HOST_SUFFIX, DEV_PAGE_MARKER, DEV_PATH_PREFIX, DEV_SEED_BASE, DEV_WORKLOAD_NAMESPACE,
    LAYER3_RESERVED_HOSTS, LAYER3_RESERVED_PAGE_MARKERS, LAYER3_RESERVED_PATHS, dev_url,
    generate_dev_html_specimen, verify_layer3_disjointness,
};
use tempfile::TempDir;

fn bench_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_goodfetch-bench"))
}

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(bench_bin())
        .args(args)
        .output()
        .expect("goodfetch-bench binary must launch")
}

#[test]
fn synthetic_cpu_bound_reports_high_on_cpu_share_under_30s() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("cpu-bound.json");
    let started = Instant::now();
    let out = run_cli(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--json",
        json_path.to_str().expect("utf-8 path"),
    ]);
    let elapsed = started.elapsed();
    assert!(
        out.status.success(),
        "CLI failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed.as_secs() < 30,
        "single brick took {}s (>= 30s)",
        elapsed.as_secs()
    );

    let raw = std::fs::read_to_string(&json_path).expect("json artifact");
    let artifact: TrialArtifact = serde_json::from_str(&raw).expect("valid TrialArtifact JSON");
    artifact.validate().expect("artifact invariants hold");

    assert_eq!(artifact.schema_version, TRIAL_SCHEMA_VERSION);
    assert_eq!(artifact.layer, BenchmarkLayer::Layer1Micro);
    assert_eq!(artifact.mode, MeasurementMode::Wall);
    assert_eq!(artifact.execution_class, ExecutionClass::DevIsolated);
    assert!(!artifact.publishable);
    assert_eq!(artifact.workload.namespace, DEV_WORKLOAD_NAMESPACE);
    assert_eq!(artifact.trials.len(), 1);

    let trial = &artifact.trials[0];
    assert_eq!(trial.family, "synthetic");
    assert_eq!(trial.case, "cpu-bound");
    assert_eq!(trial.mode, TrialMode::Wall);
    let wall = trial.wall.as_ref().expect("wall metrics present");
    assert!(
        wall.on_cpu_share > 0.85,
        "expected on_cpu_share > 0.85 on CPU-bound fixture, got {:.3} (wall_ns={}, cpu_total_ns={})",
        wall.on_cpu_share,
        wall.wall_ns,
        wall.cpu_total_ns
    );
    assert!(wall.memory_peak_bytes > 0, "expected non-zero memory.peak");
    assert!(
        wall.tokio_runtime.is_some(),
        "expected Tokio RuntimeMetrics"
    );
}

#[test]
fn synthetic_async_wait_reports_high_off_cpu_and_nonzero_worker_parks() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("async-wait.json");
    let started = Instant::now();
    let out = run_cli(&[
        "micro",
        "synthetic/async-wait",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--json",
        json_path.to_str().expect("utf-8 path"),
    ]);
    let elapsed = started.elapsed();
    assert!(
        out.status.success(),
        "CLI failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        elapsed.as_secs() < 30,
        "single brick took {}s (>= 30s)",
        elapsed.as_secs()
    );

    let raw = std::fs::read_to_string(&json_path).expect("json artifact");
    let artifact: TrialArtifact = serde_json::from_str(&raw).expect("valid TrialArtifact JSON");
    artifact.validate().expect("artifact invariants hold");

    let trial = &artifact.trials[0];
    let wall = trial.wall.as_ref().expect("wall metrics present");
    let min_off_cpu = (wall.wall_ns * 8) / 10;
    assert!(
        wall.off_cpu_ns > min_off_cpu,
        "expected off_cpu_ns ({}) > 0.8 * wall_ns ({}), on_cpu_share={:.3}",
        wall.off_cpu_ns,
        min_off_cpu,
        wall.on_cpu_share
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
fn counted_mode_skips_quiet_sleep_and_require_valgrind_fails_closed_when_absent() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("counted.json");
    let started = Instant::now();
    let out = run_cli(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--valgrind-bin",
        "/nonexistent-goodfetch-valgrind",
        "--json",
        json_path.to_str().expect("utf-8 path"),
    ]);
    assert!(
        out.status.success(),
        "counted mode without --require-valgrind must succeed cleanly: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        started.elapsed().as_secs() < 15,
        "counted mode must have 0s quiet wait"
    );

    let raw = std::fs::read_to_string(&json_path).expect("json artifact");
    let artifact: TrialArtifact = serde_json::from_str(&raw).expect("valid TrialArtifact JSON");
    artifact.validate().expect("artifact invariants hold");
    let counted = artifact.trials[0]
        .counted
        .as_ref()
        .expect("counted metrics present");
    assert_eq!(counted.quiet_wait_seconds, 0);
    assert!(matches!(
        counted.valgrind_status,
        ValgrindStatus::UnsupportedOnOs { .. }
    ));

    // With --require-valgrind and absent binary, CLI must fail closed with unsupported_on_os.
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
fn both_mode_emits_counted_and_wall_trials_in_one_artifact() {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("both.json");
    let out = run_cli(&[
        "micro",
        "synthetic/cpu-bound",
        "--mode",
        "both",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "5000000",
        "--json",
        json_path.to_str().expect("utf-8 path"),
    ]);
    assert!(
        out.status.success(),
        "CLI failed: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = std::fs::read_to_string(&json_path).expect("json artifact");
    let artifact: TrialArtifact = serde_json::from_str(&raw).expect("valid TrialArtifact JSON");
    artifact.validate().expect("artifact invariants hold");
    assert_eq!(artifact.mode, MeasurementMode::Both);
    assert_eq!(artifact.trials.len(), 2);
    assert_eq!(artifact.trials[0].mode, TrialMode::Counted);
    assert_eq!(artifact.trials[1].mode, TrialMode::Wall);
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

    // Confirm the reserved Layer 3 hosts/paths/markers we guard against actually appear in Layer 3 sources.
    for host in ["rendered.localhost", "article.localhost", "page-load.test"] {
        assert!(
            combined_layer3.contains(host),
            "expected Layer 3 source to contain `{host}`"
        );
    }
    assert!(
        !combined_layer3.contains(DEV_HOST_SUFFIX),
        "Layer 3 source must never share Layer 1 host suffix `{DEV_HOST_SUFFIX}`"
    );
    assert!(
        !combined_layer3.contains(DEV_PATH_PREFIX),
        "Layer 3 source must never share Layer 1 path prefix `{DEV_PATH_PREFIX}`"
    );
    assert!(
        !combined_layer3.contains(DEV_PAGE_MARKER),
        "Layer 3 source must never share Layer 1 page marker `{DEV_PAGE_MARKER}`"
    );
    assert!(
        !combined_layer3.contains(&format!("{DEV_SEED_BASE:#x}")),
        "Layer 3 source must never share Layer 1 seed base"
    );

    // Verify every registered Layer 1 brick's descriptor, sample URLs, and sample HTML specimen
    // have zero overlap with Layer 3 reserved hosts, paths, seeds, or page markers.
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
