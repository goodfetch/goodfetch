//! End-to-end CLI tests for the Collie `browser-cdp` Layer 1 brick family (#4167).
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
fn browser_cdp_bricks_cover_c1_c2_c3_c5_c7_and_adr0143_pool_recycling() {
    for case in [
        "browser-cdp/c1-encode-decode",
        "browser-cdp/c2-isolated-world",
        "browser-cdp/c3-guard-check",
        "browser-cdp/c5-fetch-vs-relay",
        "browser-cdp/c7-page-spare-reuse",
        "browser-cdp/pool-recycle",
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
        assert!(!counted.publishable);
        assert_eq!(counted.trials.len(), 1);
        assert_eq!(counted.trials[0].mode, TrialMode::Counted);
        assert_eq!(counted.trials[0].units_completed, 16);
    }

    // Verify isolated-world reuse creates zero extra worlds past each document's first.
    let c2 = run_and_parse(&[
        "micro",
        "browser-cdp/c2-isolated-world",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "24",
    ]);
    assert_eq!(
        c2.trials[0]
            .extra
            .get("extra_world_creations")
            .and_then(serde_json::Value::as_u64),
        Some(0)
    );
    assert!(
        c2.trials[0]
            .extra
            .get("world_reuses")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            > 0
    );

    // Verify ADR 0143 pool recycling triggers recycles cleanly past warm-up.
    let recycle = run_and_parse(&[
        "micro",
        "browser-cdp/pool-recycle",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--skip-valgrind",
        "--scale",
        "24",
    ]);
    assert!(
        recycle.trials[0]
            .extra
            .get("browser_recycles")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            > 0
    );

    // Exercise wall mode under Spec 1's HostBackend (drives local Chrome for Testing when present
    // or deterministic loopback CDP peer otherwise).
    let wall = run_and_parse(&[
        "micro",
        "browser-cdp/c7-page-spare-reuse",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "4",
    ]);
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}
