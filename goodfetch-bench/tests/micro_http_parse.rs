//! End-to-end CLI tests for `http-fetch` and `parse-extract` Layer 1 brick
//! families (#4164).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn goodfetch-bench CLI and read emitted JSON artifacts synchronously"
)]

use std::path::PathBuf;
use std::process::Command;

use goodfetch_bench::schema::{CallgrindAggregation, TrialArtifact, TrialMode};
use goodfetch_bench::types::ExecutionClass;
use tempfile::TempDir;

fn run_cli(args: &[&str]) -> std::process::Output {
    Command::new(PathBuf::from(env!("CARGO_BIN_EXE_goodfetch-bench")))
        .args(args)
        .output()
        .expect("goodfetch-bench must launch")
}

fn run_and_parse(args: &[&str]) -> TrialArtifact {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("artifact.json");
    let json_str = json_path.to_str().expect("utf-8 path").to_owned();
    let mut full_args: Vec<&str> = args.to_vec();
    full_args.extend(["--json", &json_str]);
    let out = run_cli(&full_args);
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
fn http_fetch_bricks_run_in_counted_and_wall_modes() {
    for case in [
        "http-fetch/h1-reuse",
        "http-fetch/h2-loopback",
        "http-fetch/tls-h2-loopback",
        "http-fetch/pool-scaling",
        "http-fetch/decode-plain",
        "http-fetch/decode-gzip",
        "http-fetch/decode-br",
        "http-fetch/decode-zstd",
        "http-fetch/decode-odd-charsets",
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
        assert_eq!(counted.trials.len(), 1);
        assert_eq!(counted.trials[0].mode, TrialMode::Counted);
        assert_eq!(counted.trials[0].units_completed, 8);
    }

    let wall = run_and_parse(&[
        "micro",
        "http-fetch/h1-reuse",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "32",
    ]);
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(!wall.publishable);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);
}

#[test]
fn parse_extract_bricks_run_in_counted_and_wall_modes_with_adblock_median_of_3() {
    for case in [
        "parse-extract/lol-html-stream",
        "parse-extract/dom-query-tree",
        "parse-extract/adblock-cleanup",
        "parse-extract/adblock-host-cache",
        "parse-extract/dom-smoothie",
        "parse-extract/rs-trafilatura",
        "parse-extract/serialize-html-md",
    ] {
        let counted = run_and_parse(&[
            "micro",
            case,
            "--mode",
            "counted",
            "--allow-dev-slot",
            "--skip-valgrind",
            "--scale",
            "4",
        ]);
        assert_eq!(counted.execution_class, ExecutionClass::DevIsolated);
        assert_eq!(counted.trials.len(), 1);
        assert_eq!(counted.trials[0].units_completed, 4);
    }

    let wall = run_and_parse(&[
        "micro",
        "parse-extract/dom-smoothie",
        "--mode",
        "wall",
        "--allow-dev-slot",
        "--scale",
        "4",
    ]);
    assert_eq!(wall.execution_class, ExecutionClass::DevIsolated);
    assert!(wall.trials[0].wall.as_ref().expect("wall metrics").wall_ns > 0);

    // Verify median-of-3 Callgrind aggregation on adblock-seeded brick when Valgrind is present.
    let adblock_counted = run_and_parse(&[
        "micro",
        "parse-extract/adblock-cleanup",
        "--mode",
        "counted",
        "--allow-dev-slot",
        "--scale",
        "4",
    ]);
    let metrics = adblock_counted.trials[0]
        .counted
        .as_ref()
        .expect("counted metrics");
    if let Some(cg) = metrics.callgrind.as_ref() {
        assert_eq!(cg.aggregation, CallgrindAggregation::MedianOf3);
        assert_eq!(cg.runs, 3);
        assert_eq!(cg.raw_ir_samples.len(), 3);
        assert!(cg.ir > 0);
    }
}
