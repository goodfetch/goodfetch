//! End-to-end CLI tests for `frontier` and `storage-sqlite` Layer 1 brick
//! families (#4165).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn goodfetch-bench CLI and read emitted JSON artifacts synchronously"
)]

use std::path::PathBuf;
use std::process::Command;

use goodfetch_bench::bricks::resolve_target;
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
fn frontier_bricks_cover_normalization_admission_and_spill_tiers_with_opt_in_10m() {
    // Whole-family selector excludes opt-in 10M scale mode; explicit case selects it.
    let family_cases = resolve_target("frontier").expect("frontier family");
    assert!(!family_cases.iter().any(|b| b.case == "spill-10m"));
    let opt_in = resolve_target("frontier/spill-10m").expect("explicit spill-10m");
    assert_eq!(opt_in.len(), 1);
    assert_eq!(opt_in[0].default_scale, 10_000_000);

    for case in [
        "frontier/normalize-key",
        "frontier/admit-ram",
        "frontier/spill-10k",
        "frontier/spill-100k",
        "frontier/spill-1m",
        "frontier/spill-10m",
    ] {
        let counted = run_and_parse(&[
            "micro",
            case,
            "--mode",
            "counted",
            "--allow-dev-slot",
            "--skip-valgrind",
            "--scale",
            "6000",
        ]);
        assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
        assert_eq!(counted.trials[0].mode, TrialMode::Counted);
        assert_eq!(counted.trials[0].units_completed, 6_000);
    }

    let wall = run_and_parse(&[
        "micro",
        "frontier/spill-10k",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "10000",
    ]);
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(!wall.publishable);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
    assert!(
        wall.trials[0]
            .extra
            .get("spilled_lookups")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            > 0,
        "expected spilled disk lookups when 10k URLs exceed 4,096-entry RAM budget"
    );
}

#[test]
fn storage_sqlite_bricks_cover_all_durability_levels_fsync_and_concurrent_readers() {
    let off = run_and_parse(&[
        "micro",
        "storage-sqlite/durability-off",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "16",
    ]);
    assert_eq!(
        off.trials[0]
            .counted
            .as_ref()
            .expect("counted")
            .counting_vfs
            .syncs,
        0,
        "Durability::Off must issue zero fsyncs"
    );

    let full = run_and_parse(&[
        "micro",
        "storage-sqlite/durability-full",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "8",
    ]);
    assert_eq!(
        full.trials[0]
            .counted
            .as_ref()
            .expect("counted")
            .counting_vfs
            .syncs,
        8,
        "Durability::Full must fsync every commit"
    );

    for case in [
        "storage-sqlite/durability-fast",
        "storage-sqlite/durability-batch",
        "storage-sqlite/durability-periodic",
        "storage-sqlite/batch-sizing",
        "storage-sqlite/fsync-latency",
        "storage-sqlite/concurrent-readers",
    ] {
        let counted = run_and_parse(&[
            "micro",
            case,
            "--mode",
            "counted",
            "--allow-dev-slot",
            "--skip-valgrind",
            "--scale",
            "8",
        ]);
        assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
        assert!(
            counted.trials[0]
                .counted
                .as_ref()
                .expect("counted")
                .counting_vfs
                .syncs
                > 0,
            "{case} must report non-zero CountingVfs syncs"
        );
    }

    let wall = run_and_parse(&[
        "micro",
        "storage-sqlite/concurrent-readers",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "16",
    ]);
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}
