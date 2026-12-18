//! End-to-end CLI tests for `memory`, `politeness`, and `ipc-runtime` Layer 1
//! brick families (#4166), parameterized with `rstest` named cases.

use goodfetch_bench::schema::TrialMode;
use goodfetch_bench::types::ExecutionClass;
use rstest::rstest;

use crate::{run_and_parse, run_wall_and_parse};

#[rstest]
#[case::dhat_per_page("memory/dhat-per-page")]
#[case::idle_attached("memory/idle-attached")]
#[case::idle_daemon("memory/idle-daemon")]
#[case::resident_breakdown("memory/resident-breakdown")]
#[case::thp_madvise("memory/thp-madvise")]
#[case::thp_huge_pages("memory/thp-huge-pages")]
#[case::daemon_soak("memory/daemon-soak")]
#[case::engine_heap("memory/engine-heap")]
fn memory_brick_runs_in_counted_mode(#[case] target: &str) {
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "4",
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    if target == "memory/thp-huge-pages" && cfg!(target_os = "linux") {
        assert_eq!(
            counted.trials[0].extra.get("madv_hugepage_errno"),
            None,
            "page-aligned MADV_HUGEPAGE on Linux must not fail with EINVAL"
        );
    }
}

#[test]
fn memory_resident_breakdown_runs_in_wall_mode() {
    let Some(wall) = run_wall_and_parse(&[
        "micro",
        "memory/resident-breakdown",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "4",
    ]) else {
        return;
    };
    let wall_metrics = wall.trials[0].wall.as_ref().expect("wall metrics");
    assert!(wall_metrics.memory_peak_bytes.copied_value().unwrap_or(0) > 0);
    assert!(
        wall_metrics
            .ram_gb_seconds
            .copied_value()
            .is_some_and(|v| v >= 0.0)
    );
}

#[rstest]
#[case::run_private_pacing("politeness/run-private-pacing", false)]
#[case::sqlite_delegations("politeness/sqlite-delegations", true)]
#[case::shared_contention("politeness/shared-contention", true)]
#[case::robots_txt("politeness/robots-txt", false)]
fn politeness_brick_runs_in_counted_mode(#[case] target: &str, #[case] expects_sqlite_opens: bool) {
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "32",
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    assert_ne!(
        counted.trials[0].unit_label, "leases",
        "politeness bricks must use GLOSSARY.md terms (permits/evaluations), never `_Avoid_` leases"
    );
    let metrics = counted.trials[0].counted.as_ref().expect("counted");
    if expects_sqlite_opens {
        assert!(
            metrics
                .counting_vfs
                .copied_value()
                .is_some_and(|v| v.opens > 0),
            "{target} must open real SQLite Politeness file through CountingVfs"
        );
    }
}

#[test]
fn politeness_shared_contention_runs_in_wall_mode() {
    let Some(wall) = run_wall_and_parse(&[
        "micro",
        "politeness/shared-contention",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "32",
    ]) else {
        return;
    };
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}

#[rstest]
#[case::transport_stdio("ipc-runtime/transport-stdio")]
#[case::transport_websocket("ipc-runtime/transport-websocket")]
#[case::transport_linked("ipc-runtime/transport-linked")]
#[case::framing_small("ipc-runtime/framing-small")]
#[case::framing_large("ipc-runtime/framing-large")]
#[case::tokio_pool_handoff("ipc-runtime/tokio-pool-handoff")]
#[case::run_state_actor("ipc-runtime/run-state-actor")]
fn ipc_runtime_brick_runs_in_counted_mode(#[case] target: &str) {
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "16",
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    if target == "ipc-runtime/run-state-actor" {
        assert!(
            counted.trials[0]
                .counted
                .as_ref()
                .expect("counted")
                .counting_vfs
                .copied_value()
                .is_some_and(|v| v.opens > 0)
        );
    }
}

#[test]
fn ipc_runtime_tokio_pool_handoff_measures_pending_queue_depth_in_wall_mode() {
    let Some(wall) = run_wall_and_parse(&[
        "micro",
        "ipc-runtime/tokio-pool-handoff",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "64",
    ]) else {
        return;
    };
    let wall_metrics = wall.trials[0].wall.as_ref().expect("wall metrics");
    assert!(wall_metrics.wall_ns > 0);
    let tokio = wall_metrics.tokio_runtime.as_ref().expect("Tokio metrics");
    assert!(
        tokio.blocking_queue_depth.is_some(),
        "tokio-pool-handoff must explicitly instrument queued-before-start blocking_queue_depth"
    );
}
