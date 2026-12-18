//! End-to-end CLI tests for `frontier` and `storage-sqlite` Layer 1 brick
//! families (#4165), parameterized with `rstest` named cases.

use goodfetch_bench::bricks::resolve_target;
use goodfetch_bench::schema::TrialMode;
use goodfetch_bench::types::ExecutionClass;
use rstest::rstest;

use crate::{run_and_parse, run_wall_and_parse};

#[test]
fn frontier_whole_family_excludes_opt_in_10m_scale_tier() {
    let family_cases = resolve_target("frontier").expect("frontier family");
    assert!(!family_cases.iter().any(|b| b.case == "spill-10m"));
    let opt_in = resolve_target("frontier/spill-10m").expect("explicit spill-10m");
    assert_eq!(opt_in.len(), 1);
    assert_eq!(opt_in[0].default_scale, 10_000_000);
}

#[rstest]
#[case::normalize_key("frontier/normalize-key", 600)]
#[case::admit_ram("frontier/admit-ram", 600)]
#[case::spill_10k("frontier/spill-10k", 1500)]
#[case::spill_100k("frontier/spill-100k", 1500)]
#[case::spill_1m("frontier/spill-1m", 1500)]
#[case::spill_10m("frontier/spill-10m", 1500)]
fn frontier_brick_runs_in_counted_mode(#[case] target: &str, #[case] scale: u64) {
    let scale_str = scale.to_string();
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        &scale_str,
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    assert_eq!(counted.trials[0].mode, TrialMode::Counted);
    assert_eq!(counted.trials[0].units_completed, scale);

    if target.starts_with("frontier/spill-") {
        let rows = counted.trials[0]
            .extra
            .get("sqlite_visited_rows")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        let spilled = counted.trials[0]
            .extra
            .get("spilled_batches")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0);
        assert!(rows > 0, "{target} must write real SQLite visited rows");
        assert!(
            spilled > 0,
            "{target} must actually trigger SQLite disk spill in counted mode"
        );
    }
}

#[test]
fn frontier_spill_runs_in_wall_mode() {
    let Some(wall) = run_wall_and_parse(&[
        "micro",
        "frontier/spill-10k",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "2000",
    ]) else {
        return;
    };
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(!wall.publishable);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}

#[rstest]
#[case::durability_off("storage-sqlite/durability-off", false)]
#[case::durability_fast("storage-sqlite/durability-fast", false)]
#[case::durability_batch("storage-sqlite/durability-batch", true)]
#[case::durability_periodic("storage-sqlite/durability-periodic", false)]
#[case::durability_full("storage-sqlite/durability-full", true)]
#[case::batch_sizing("storage-sqlite/batch-sizing", true)]
#[case::fsync_latency("storage-sqlite/fsync-latency", true)]
#[case::concurrent_readers("storage-sqlite/concurrent-readers", false)]
fn storage_sqlite_brick_runs_real_run_state_with_counting_vfs(
    #[case] target: &str,
    #[case] expects_syncs: bool,
) {
    let counted = run_and_parse(&[
        "micro",
        target,
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "8",
    ]);
    assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
    let metrics = counted.trials[0].counted.as_ref().expect("counted");
    let vfs = metrics
        .counting_vfs
        .copied_value()
        .expect("measured counting_vfs");
    assert!(
        vfs.opens > 0,
        "{target} must open real SQLite databases through CountingVfs"
    );
    if expects_syncs {
        assert!(
            vfs.syncs > 0,
            "{target} must record real CountingVfs xSync calls"
        );
    }
    if target == "storage-sqlite/durability-off" {
        assert_eq!(
            vfs.syncs, 0,
            "Durability::OFF must issue zero fsyncs through CountingVfs"
        );
    }
}

#[test]
fn storage_sqlite_concurrent_readers_runs_in_wall_mode() {
    let Some(wall) = run_wall_and_parse(&[
        "micro",
        "storage-sqlite/concurrent-readers",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--quiet-cores",
        "0,1",
        "--allow-invalidated-artifact",
        "--scale",
        "16",
    ]) else {
        return;
    };
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}
