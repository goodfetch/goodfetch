//! End-to-end CLI tests for `memory`, `politeness`, and `ipc-runtime` Layer 1
//! brick families (#4166).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn goodfetch-bench CLI and read emitted JSON artifacts synchronously"
)]

use std::path::PathBuf;
use std::process::Command;

use goodfetch_bench::schema::{TrialArtifact, TrialMode};
use goodfetch_bench::types::ExecutionClass;
use tempfile::TempDir;

fn run_and_parse(args: &[&str]) -> TrialArtifact {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("artifact.json");
    let json_str = json_path.to_str().expect("utf-8 path").to_owned();
    let mut full_args: Vec<&str> = args.to_vec();
    full_args.extend(["--json", &json_str]);
    let out = Command::new(PathBuf::from(env!("CARGO_BIN_EXE_goodfetch-bench")))
        .args(&full_args)
        .output()
        .expect("goodfetch-bench must launch");
    assert!(
        out.status.success(),
        "CLI failed for {args:?}: stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let raw = std::fs::read_to_string(&json_path).expect("json artifact");
    let artifact: TrialArtifact = serde_json::from_str(&raw).expect("valid TrialArtifact JSON");
    artifact.validate().expect("artifact invariants hold");
    artifact
}

#[test]
fn memory_bricks_report_dhat_idle_resident_thp_and_soak_heap_wrappers() {
    for case in [
        "memory/dhat-per-page",
        "memory/idle-attached",
        "memory/idle-daemon",
        "memory/resident-breakdown",
        "memory/thp-madvise",
        "memory/thp-huge-pages",
        "memory/daemon-soak",
        "memory/engine-heap",
    ] {
        let counted = run_and_parse(&[
            "micro",
            case,
            "--mode",
            "counted",
            "--allow-dev-slot",
            "--skip-valgrind",
            "--scale",
            "2",
        ]);
        assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
        assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    }

    let wall = run_and_parse(&[
        "micro",
        "memory/resident-breakdown",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "4",
    ]);
    let wall_metrics = wall.trials[0].wall.as_ref().expect("wall metrics");
    assert!(wall_metrics.memory_peak_bytes > 0);
    assert!(wall_metrics.ram_gb_seconds >= 0.0);
}

#[test]
fn politeness_bricks_cover_private_pacing_delegations_contention_and_robots_txt() {
    for case in [
        "politeness/run-private-pacing",
        "politeness/sqlite-delegations",
        "politeness/shared-contention",
        "politeness/robots-txt",
    ] {
        let counted = run_and_parse(&[
            "micro",
            case,
            "--mode",
            "counted",
            "--allow-dev-slot",
            "--skip-valgrind",
            "--scale",
            "32",
        ]);
        assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
        assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    }

    let wall = run_and_parse(&[
        "micro",
        "politeness/shared-contention",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "32",
    ]);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}

#[test]
fn ipc_runtime_bricks_cover_transports_framing_pool_handoff_and_actor_contention() {
    for case in [
        "ipc-runtime/transport-stdio",
        "ipc-runtime/transport-websocket",
        "ipc-runtime/transport-linked",
        "ipc-runtime/framing-small",
        "ipc-runtime/framing-large",
        "ipc-runtime/tokio-pool-handoff",
        "ipc-runtime/run-state-actor",
    ] {
        let counted = run_and_parse(&[
            "micro",
            case,
            "--mode",
            "counted",
            "--allow-dev-slot",
            "--skip-valgrind",
            "--scale",
            "16",
        ]);
        assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
        assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    }

    let wall = run_and_parse(&[
        "micro",
        "ipc-runtime/tokio-pool-handoff",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "64",
    ]);
    let wall_metrics = wall.trials[0].wall.as_ref().expect("wall metrics");
    assert!(wall_metrics.wall_ns > 0);
    assert!(
        wall_metrics
            .tokio_runtime
            .as_ref()
            .expect("Tokio metrics")
            .blocking_queue_depth
            > 0,
        "expected non-zero blocking_queue_depth on tokio-pool-handoff"
    );
}
