//! Tests for the release-candidate benchmark job and nightly Performance series
//! (spec #130, issue 147; ADRs 0025, 0064, 0071, 0076 and 0094).

use std::path::Path;
#[cfg(unix)]
use std::process::Command;

#[cfg(unix)]
use crate::workspace::{Workspace, write_executable};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

/// Covers: story:1-74, story:1-92
#[cfg(unix)]
#[test]
fn rc_benchmark_writes_local_controlled_summary_digests_and_competitor_gaps_without_blocking() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");
    let raw_dir = workspace.path().join("raw");
    std::fs::create_dir_all(&raw_dir).expect("create raw dir");
    std::fs::write(raw_dir.join("collie-trials.ndjson"), "{\"ms\":12}\n").expect("write raw");
    let input = workspace.path().join("gate-input.json");
    std::fs::write(&input, "{}").expect("write gate input");

    // Fake bench CLI returning pass with one behind-competitor row (must not block).
    let fake_cli = workspace.path().join("fake-bench-cli.sh");
    write_executable(
        &fake_cli,
        r#"#!/usr/bin/env bash
cat <<'JSON'
{
  "decision": "pass",
  "reasons": [],
  "behind_competitors": [
    {
      "product": "foxhound",
      "family": "http-crawl",
      "competitor": "spider",
      "gap": "+8%",
      "measured_cause": "extra header clone",
      "next_cut": "v0.2.0"
    }
  ]
}
JSON
exit 0
"#,
    );

    let out = Command::new("bash")
        .arg(&script)
        .env("CANDIDATE_VERSION", "v0.1.0-rc.1")
        .env("BENCH_MODE", "release")
        .env("HOST_CLASS", "local-controlled")
        .env("HOST_LABEL", "owner-workstation")
        .env("BENCH_GATE_INPUT", &input)
        .env("RESULTS_ROOT", &results_root)
        .env("RAW_DIR", &raw_dir)
        .env("BENCH_CLI_BIN", &fake_cli)
        .output()
        .expect("run rc-benchmark pass");
    assert!(
        out.status.success(),
        "competitor gap alone must not block release:\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let version_dir = results_root.join("v0.1.0-rc.1");
    let summary_json =
        std::fs::read_to_string(version_dir.join("summary.json")).expect("read summary.json");
    assert!(
        summary_json.contains("\"host_class\": \"local-controlled\""),
        "{summary_json}"
    );
    assert!(
        summary_json.contains("\"host_label\": \"owner-workstation\""),
        "{summary_json}"
    );

    let summary_md =
        std::fs::read_to_string(version_dir.join("summary.md")).expect("read summary.md");
    assert!(summary_md.contains("foxhound"), "{summary_md}");
    assert!(summary_md.contains("spider"), "{summary_md}");
    assert!(summary_md.contains("extra header clone"), "{summary_md}");
    assert!(summary_md.contains("v0.2.0"), "{summary_md}");

    let raw_digests =
        std::fs::read_to_string(version_dir.join("raw-digests.json")).expect("read raw-digests");
    assert!(
        raw_digests.contains("collie-trials.ndjson"),
        "{raw_digests}"
    );
}

#[cfg(unix)]
#[test]
fn rc_benchmark_blocks_on_regression_refuses_reference_class_and_marks_missing_input_inconclusive()
{
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");

    // 1. Missing input -> exit 75 (inconclusive Live check).
    let inconclusive = Command::new("bash")
        .arg(&script)
        .env_remove("BENCH_GATE_INPUT")
        .env("CANDIDATE_VERSION", "v0.1.0-rc.2")
        .env("RESULTS_ROOT", &results_root)
        .output()
        .expect("run rc-benchmark inconclusive");
    assert_eq!(inconclusive.status.code(), Some(75));

    // 2. Host class `reference` refused while there is no revenue (ADR 0076).
    let refused = Command::new("bash")
        .arg(&script)
        .env("HOST_CLASS", "reference")
        .env_remove("GOODFETCH_REFERENCE_HOST_APPROVED")
        .env("RESULTS_ROOT", &results_root)
        .output()
        .expect("run rc-benchmark refused reference class");
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("ADR 0076"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // 3. Regression beyond delta -> non-zero exit (blocks release).
    let input = workspace.path().join("reg-input.json");
    std::fs::write(&input, "{}").expect("write input");
    let failing_cli = workspace.path().join("failing-bench-cli.sh");
    write_executable(
        &failing_cli,
        r#"#!/usr/bin/env bash
echo '{"decision":"block","reasons":["collie startup-binding regressed beyond delta"]}'
exit 1
"#,
    );
    let blocked = Command::new("bash")
        .arg(&script)
        .env("CANDIDATE_VERSION", "v0.1.0-rc.3")
        .env("BENCH_GATE_INPUT", &input)
        .env("RESULTS_ROOT", &results_root)
        .env("BENCH_CLI_BIN", &failing_cli)
        .output()
        .expect("run rc-benchmark block");
    assert_eq!(blocked.status.code(), Some(1));
    let md = std::fs::read_to_string(results_root.join("v0.1.0-rc.3/summary.md"))
        .expect("read blocked summary.md");
    assert!(md.contains("regressed beyond delta"), "{md}");
}

#[test]
fn rc_benchmark_workflow_never_runs_on_pull_requests() {
    let wf = std::fs::read_to_string(
        repo_root().join(".github/workflows/benchmark-release-candidate.yml"),
    )
    .expect("read benchmark-release-candidate.yml");
    let non_comment_lines: String = wf
        .lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!non_comment_lines.contains("pull_request"));
    assert!(non_comment_lines.contains("v*-rc.*"));
    assert!(non_comment_lines.contains("schedule:"));
    assert!(non_comment_lines.contains("workflow_dispatch:"));
    assert!(non_comment_lines.contains("local-controlled"));
}
