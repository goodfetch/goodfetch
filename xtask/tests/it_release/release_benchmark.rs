//! Tests for the release-candidate benchmark job and nightly Performance series
//! (spec #130, issue 147; ADRs 0025, 0064, 0071, 0076 and 0094).

use std::path::Path;

#[cfg(unix)]
use crate::common::workspace::Workspace;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

#[cfg(unix)]
fn bash_in(workspace: &Workspace, script: &Path) -> std::process::Command {
    let mut command = workspace.command("bash");
    command
        .arg(script)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    command
}

#[cfg(unix)]
fn real_bench_cli_bin() -> &'static Path {
    static BIN: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        let candidates = || {
            let sibling = Path::new(env!("CARGO_BIN_EXE_xtask"))
                .parent()
                .expect("xtask bin dir")
                .join("goodfetch-bench");
            [
                repo_root().join("target/release/goodfetch-bench"),
                sibling,
                repo_root().join("target/debug/goodfetch-bench"),
            ]
        };
        if let Some(existing) = candidates().into_iter().find(|path| path.is_file()) {
            return existing;
        }
        let status = goodfetch_test_support::child_cargo::command(env!("CARGO"))
            .args(["build", "--quiet", "--manifest-path"])
            .arg(repo_root().join("Cargo.toml"))
            .args(["-p", "goodfetch-bench", "--bin", "goodfetch-bench"])
            .status()
            .expect("build goodfetch-bench binary for rc-benchmark integration test");
        assert!(status.success(), "cargo build -p goodfetch-bench failed");
        candidates()
            .into_iter()
            .find(|path| path.is_file())
            .expect("goodfetch-bench binary must exist after cargo build")
    })
}

#[cfg(unix)]
fn benchmark_row(
    family: &str,
    product: &str,
    adapter: &str,
    false_success: u64,
    primary_metric_value: u64,
) -> serde_json::Value {
    serde_json::json!({
        "family": family,
        "product": product,
        "adapter": adapter,
        "is_competitor": false,
        "gate_passed": false_success == 0,
        "verified": 15,
        "false_success": false_success,
        "failed": 0,
        "incomplete": 0,
        "timeout": 0,
        "crashed": 0,
        "primary_metric_value": primary_metric_value
    })
}

#[cfg(unix)]
fn sample_gate_input(collie_false_success: u64, collie_p50_ms: u64) -> String {
    serde_json::json!({
        "mode": "release",
        "claims": [
            {
                "id": "RG-extraction",
                "family": "extraction",
                "product": "collie",
                "primary_metric": "task_p50_ms_verified",
                "delta": 0.1,
                "delta_approved_by_owner": true,
                "declared_at": "2026-11-28T00:00:00.000Z",
                "notes": "integration test claim"
            },
            {
                "id": "RG-http-crawl",
                "family": "http-crawl",
                "product": "foxhound",
                "primary_metric": "verified_tasks_per_second",
                "delta": 0.1,
                "delta_approved_by_owner": true,
                "declared_at": "2026-11-28T00:00:00.000Z",
                "notes": "integration test claim"
            }
        ],
        "candidate_rows": [
            benchmark_row("extraction", "collie", "goodfetch-collie", collie_false_success, collie_p50_ms),
            benchmark_row("http-crawl", "foxhound", "goodfetch-foxhound", 0, 200)
        ],
        "previous_release_rows": [
            benchmark_row("extraction", "collie", "goodfetch-collie", 0, 100),
            benchmark_row("http-crawl", "foxhound", "goodfetch-foxhound", 0, 200)
        ],
        "host": {
            "host_class": "local-controlled",
            "host_label": "owner-workstation",
            "refused_by_host_gates": false
        },
        "calibration": {
            "schema_version": 1,
            "calibrated": true,
            "source": "ccx53-release-test",
            "blocks": 12,
            "rope_delta": 0.05,
            "chromium_control_rope_delta": 0.02,
            "counted_work_rope_delta": 0.01,
            "alpha": 0.05,
            "adblock_callgrind_tolerance_pct": 1.0,
            "aa_replicates_tested": 299,
            "aa_false_positives": 0,
            "aa_zero_false_positives_met": true
        }
    })
    .to_string()
}

#[cfg(unix)]
#[test]
fn rc_benchmark_writes_local_controlled_summary_and_digests_from_real_cli() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");
    let raw_dir = workspace.path().join("raw");
    std::fs::create_dir_all(&raw_dir).expect("create raw dir");
    std::fs::write(raw_dir.join("collie-trials.ndjson"), "{\"ms\":12}\n").expect("write raw");
    let input = workspace.path().join("gate-input.json");
    std::fs::write(&input, sample_gate_input(0, 100)).expect("write gate input");

    let out = bash_in(&workspace, &script)
        .env("CANDIDATE_VERSION", "v0.1.0-rc.1")
        .env("BENCH_MODE", "release")
        .env("HOST_CLASS", "local-controlled")
        .env("HOST_LABEL", "owner-workstation")
        .env("BENCH_GATE_INPUT", &input)
        .env("BENCH_CLI_BIN", real_bench_cli_bin())
        .env("RESULTS_ROOT", &results_root)
        .env("RAW_DIR", &raw_dir)
        .output()
        .expect("run rc-benchmark pass against real bench CLI");

    assert!(
        out.status.success(),
        "valid first-party summary should pass:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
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
    assert!(summary_md.contains("`pass`"), "{summary_md}");
    assert!(!summary_md.contains("spider"), "{summary_md}");

    let raw_digests =
        std::fs::read_to_string(version_dir.join("raw-digests.json")).expect("read raw-digests");
    assert!(
        raw_digests.contains("collie-trials.ndjson"),
        "{raw_digests}"
    );
}

#[cfg(unix)]
fn competitor_gap() -> serde_json::Value {
    serde_json::json!({
        "product": "foxhound",
        "family": "http-crawl",
        "competitor": "spider",
        "metric": "verified_tasks_per_second",
        "gap": "-8%",
        "measured_cause": "extra header clone",
        "next_cut": "v0.2.0"
    })
}

#[cfg(unix)]
#[test]
fn rc_benchmark_rejects_an_unverified_gap_in_the_input_summary() {
    let workspace = Workspace::from_fixture("empty");
    let results_root = workspace.path().join("bench/results");
    let input = workspace.path().join("gate-input.json");
    let mut summary: serde_json::Value = serde_json::from_str(&sample_gate_input(0, 100)).unwrap();
    summary["behind_competitors"] = serde_json::json!([competitor_gap()]);
    std::fs::write(&input, summary.to_string()).unwrap();

    let out = bash_in(&workspace, &repo_root().join("ci/release/rc-benchmark.sh"))
        .env("CANDIDATE_VERSION", "v0.1.0-rc.2")
        .env("BENCH_MODE", "release")
        .env("BENCH_GATE_INPUT", &input)
        .env("BENCH_CLI_BIN", real_bench_cli_bin())
        .env("RESULTS_ROOT", &results_root)
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(75));
    let version = results_root.join("v0.1.0-rc.2");
    let report: serde_json::Value =
        serde_json::from_slice(&std::fs::read(version.join("summary.json")).unwrap()).unwrap();
    let gate = &report["gate"];
    assert_eq!(gate["decision"], "insufficient_data");
    assert_eq!(
        gate["blocking_reasons"][0]["kind"],
        "unverified_competitor_claims"
    );
    assert_eq!(gate["behind_competitors"], serde_json::json!([]));
    let markdown = std::fs::read_to_string(version.join("summary.md")).unwrap();
    assert!(!markdown.contains("spider"), "{markdown}");
}

#[cfg(unix)]
#[test]
fn rc_benchmark_renders_a_gap_returned_by_the_gate_without_blocking() {
    // The report gets rival rows from the gate's decision. A summary input
    // cannot establish one. The benchmark suite checks the raw trial verdict.
    let workspace = Workspace::from_fixture("empty");
    let results_root = workspace.path().join("bench/results");
    let input = workspace.path().join("gate-input.json");
    std::fs::write(&input, sample_gate_input(0, 100)).unwrap();
    let stub = workspace.path().join("gate.sh");
    let decision = serde_json::json!({
        "decision": "pass",
        "blocking_reasons": [],
        "behind_competitors": [competitor_gap()]
    });
    write_executable_stub(&stub, &format!("#!/usr/bin/env bash\necho '{decision}'\n"));

    let out = bash_in(&workspace, &repo_root().join("ci/release/rc-benchmark.sh"))
        .env("CANDIDATE_VERSION", "v0.1.0-rc.4")
        .env("BENCH_MODE", "release")
        .env("BENCH_GATE_INPUT", &input)
        .env("BENCH_CLI_BIN", &stub)
        .env("RESULTS_ROOT", &results_root)
        .output()
        .unwrap();

    assert!(out.status.success(), "{out:?}");
    let markdown = std::fs::read_to_string(results_root.join("v0.1.0-rc.4/summary.md")).unwrap();
    assert!(markdown.contains(
        "| foxhound | http-crawl | spider | verified_tasks_per_second | -8% | extra header clone | v0.2.0 |"
    ), "{markdown}");
}

#[cfg(unix)]
#[test]
fn rc_benchmark_blocks_and_renders_blocking_reasons_from_real_cli() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");
    let input = workspace.path().join("reg-input.json");
    std::fs::write(&input, sample_gate_input(1, 130)).expect("write failing gate input");

    let blocked = bash_in(&workspace, &script)
        .env("CANDIDATE_VERSION", "v0.1.0-rc.3")
        .env("BENCH_MODE", "release")
        .env("BENCH_GATE_INPUT", &input)
        .env("BENCH_CLI_BIN", real_bench_cli_bin())
        .env("RESULTS_ROOT", &results_root)
        .output()
        .expect("run rc-benchmark block against real bench CLI");

    assert_eq!(
        blocked.status.code(),
        Some(1),
        "real release-gate CLI must exit 1 on correctness/regression failure:\nstderr: {}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    let md = std::fs::read_to_string(results_root.join("v0.1.0-rc.3/summary.md"))
        .expect("read blocked summary.md");
    assert!(md.contains("`block`"), "{md}");
    assert!(
        md.contains("[collie / extraction] correctness_failure:"),
        "summary.md must render real blocking_reasons entries, not drop them:\n{md}"
    );
    assert!(
        !md.contains("## Blocking reasons\n\nNone."),
        "summary.md must not report None. when blocking_reasons is non-empty:\n{md}"
    );
}

#[cfg(unix)]
#[test]
fn rc_benchmark_marks_missing_input_inconclusive() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");

    let inconclusive = bash_in(&workspace, &script)
        .env("CANDIDATE_VERSION", "v0.1.0-rc.2")
        .env("RESULTS_ROOT", &results_root)
        .output()
        .expect("run rc-benchmark inconclusive");

    assert_eq!(inconclusive.status.code(), Some(75));
}

#[cfg(unix)]
#[test]
fn rc_benchmark_refuses_reference_host_class_without_approval() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");

    let refused = bash_in(&workspace, &script)
        .env("HOST_CLASS", "reference")
        .env("RESULTS_ROOT", &results_root)
        .output()
        .expect("run rc-benchmark refused reference class");

    assert_eq!(refused.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("ADR 0076"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
}

#[test]
fn rc_benchmark_workflow_never_runs_on_pull_requests_uses_live_tier_junit_and_sanitizes_artifact() {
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
    assert!(non_comment_lines.contains("junit-benchmark-live-linux-x64-1"));
    assert!(non_comment_lines.contains("steps.artifact-name.outputs.suffix"));
}

#[cfg(unix)]
fn write_executable_stub(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create stub parent dir");
    }
    std::fs::write(path, body).expect("write stub script");
    let mut perms = std::fs::metadata(path).expect("stat stub").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(path, perms).expect("chmod +x stub");
}

#[cfg(unix)]
#[test]
fn rc_benchmark_fails_closed_when_gate_exits_zero_with_empty_stdout() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");
    let input = workspace.path().join("gate-input.json");
    std::fs::write(&input, sample_gate_input(0, 100)).expect("write gate input");

    let stub = workspace.path().join("stub-empty-exit-0.sh");
    write_executable_stub(&stub, "#!/usr/bin/env bash\nexit 0\n");

    let out = bash_in(&workspace, &script)
        .env("CANDIDATE_VERSION", "v0.1.0-rc.empty")
        .env("BENCH_MODE", "release")
        .env("BENCH_GATE_INPUT", &input)
        .env("RESULTS_ROOT", &results_root)
        .env("BENCH_CLI_BIN", &stub)
        .output()
        .expect("run rc-benchmark with empty-stdout stub");

    assert_eq!(
        out.status.code(),
        Some(1),
        "empty gate output with exit 0 must fail closed (exit 1), got {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !results_root.join("v0.1.0-rc.empty/summary.json").exists(),
        "empty gate output must not write summary.json"
    );
}

#[cfg(unix)]
#[test]
fn rc_benchmark_fails_closed_when_gate_exits_zero_with_invalid_json() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");
    let input = workspace.path().join("gate-input.json");
    std::fs::write(&input, sample_gate_input(0, 100)).expect("write gate input");

    for (label, body) in [
        (
            "malformed",
            "#!/usr/bin/env bash\necho 'not valid json'\nexit 0\n",
        ),
        (
            "missing-decision",
            "#!/usr/bin/env bash\necho '{}'\nexit 0\n",
        ),
    ] {
        let stub = workspace.path().join(format!("stub-{label}.sh"));
        write_executable_stub(&stub, body);

        let out = bash_in(&workspace, &script)
            .env("CANDIDATE_VERSION", format!("v0.1.0-rc.{label}"))
            .env("BENCH_MODE", "release")
            .env("BENCH_GATE_INPUT", &input)
            .env("RESULTS_ROOT", &results_root)
            .env("BENCH_CLI_BIN", &stub)
            .output()
            .expect("run rc-benchmark with invalid-json stub");

        assert_eq!(
            out.status.code(),
            Some(1),
            "case `{label}` with exit 0 must fail closed (exit 1), got {:?}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[cfg(unix)]
#[test]
fn rc_benchmark_preserves_nonzero_exit_code_on_empty_stdout() {
    let workspace = Workspace::from_fixture("empty");
    let script = repo_root().join("ci/release/rc-benchmark.sh");
    let results_root = workspace.path().join("bench/results");
    let input = workspace.path().join("gate-input.json");
    std::fs::write(&input, sample_gate_input(0, 100)).expect("write gate input");

    let stub = workspace.path().join("stub-exit-75.sh");
    write_executable_stub(&stub, "#!/usr/bin/env bash\nexit 75\n");

    let out = bash_in(&workspace, &script)
        .env("CANDIDATE_VERSION", "v0.1.0-rc.inconclusive")
        .env("BENCH_MODE", "release")
        .env("BENCH_GATE_INPUT", &input)
        .env("RESULTS_ROOT", &results_root)
        .env("BENCH_CLI_BIN", &stub)
        .output()
        .expect("run rc-benchmark with exit-75 stub");

    assert_eq!(
        out.status.code(),
        Some(75),
        "non-zero exit code 75 from release-gate must be preserved:\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(unix)]
#[test]
fn rc_benchmark_refuses_debug_only_environment_without_release_binary() {
    let workspace = Workspace::from_fixture("empty");
    let copied_script = workspace.path().join("ci/release/rc-benchmark.sh");
    std::fs::create_dir_all(copied_script.parent().expect("script parent"))
        .expect("create ci/release dir");
    std::fs::copy(
        repo_root().join("ci/release/rc-benchmark.sh"),
        &copied_script,
    )
    .expect("copy rc-benchmark.sh into isolated workspace");

    let marker = workspace.path().join("debug-binary-was-executed");
    let debug_bin = workspace.path().join("target/debug/goodfetch-bench");
    write_executable_stub(
        &debug_bin,
        &format!(
            "#!/usr/bin/env bash\ntouch '{}'\necho '{{\"decision\":\"pass\",\"blocking_reasons\":[],\"behind_competitors\":[]}}'\nexit 0\n",
            marker.display()
        ),
    );

    let results_root = workspace.path().join("bench/results");
    let input = workspace.path().join("gate-input.json");
    std::fs::write(&input, sample_gate_input(0, 100)).expect("write gate input");

    let out = bash_in(&workspace, &copied_script)
        .env_remove("BENCH_CLI_BIN")
        .env("CANDIDATE_VERSION", "v0.1.0-rc.debug-only")
        .env("BENCH_MODE", "release")
        .env("BENCH_GATE_INPUT", &input)
        .env("RESULTS_ROOT", &results_root)
        .output()
        .expect("run rc-benchmark in debug-only workspace");

    assert!(
        !out.status.success(),
        "rc-benchmark.sh must fail closed when only a debug binary exists\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !marker.exists(),
        "rc-benchmark.sh must never execute target/debug/goodfetch-bench"
    );
}
