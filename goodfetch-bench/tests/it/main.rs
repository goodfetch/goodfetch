//! Single consolidated integration test harness for `goodfetch-bench`
//! (`TESTING.md`, one harness per crate).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn the goodfetch-bench CLI, inspect fixtures, and read emitted JSON artifacts synchronously"
)]

mod ablation;
mod browser_cdp;
mod calibrate_baseline;
mod compare_two_axis_pgo;
mod core;
mod extraction;
mod frontier_storage;
mod http_parse;
#[cfg(target_os = "linux")]
mod linux_host_backend;
#[cfg(target_os = "macos")]
mod macos_host_backend;
mod memory_politeness_ipc;
mod network_shaping;
mod open_loop;
mod publish_results;
mod validate_core_competitors;
mod validate_scaffolds;
mod views_stats_release_gate;
#[cfg(target_os = "windows")]
mod windows_host_backend;

use std::path::PathBuf;
use std::process::{Command, Output};

use goodfetch_bench::schema::TrialArtifact;
use tempfile::TempDir;

pub(crate) fn require_all_scaffolds() -> bool {
    std::env::var("GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS")
        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

pub(crate) fn skip_or_fail_missing_tool(context: &str, detail: &str) {
    assert!(
        !require_all_scaffolds(),
        "GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1: {context}: {detail}"
    );
    #[expect(
        clippy::print_stderr,
        reason = "a skipped test says why in its own output, which the test harness keeps"
    )]
    {
        eprintln!(
            "skipping {context}: {detail} (set GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1 to fail closed)"
        );
    }
}

pub(crate) fn bench_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_goodfetch-bench"))
}

pub(crate) fn run_cli(args: &[&str]) -> Output {
    Command::new(bench_bin())
        .args(args)
        .output()
        .expect("goodfetch-bench binary must launch")
}

/// Runs `goodfetch-bench` with `--json <tmp>/artifact.json` (and an isolated
/// `--lock-path` for wall runs so parallel nextest cases do not contend on one
/// shared temp lock file), deserializes the [`TrialArtifact`], and asserts
/// `artifact.validate()` succeeds.
pub(crate) fn run_and_parse(args: &[&str]) -> TrialArtifact {
    let dir = TempDir::new().expect("temp dir");
    let json_path = dir.path().join("artifact.json");
    let lock_path = dir.path().join("bench.lock");
    let json_str = json_path.to_str().expect("utf-8 path").to_owned();
    let lock_str = lock_path.to_str().expect("utf-8 path").to_owned();
    let mut full_args: Vec<&str> = args.to_vec();
    full_args.extend(["--json", &json_str]);
    if !args.contains(&"--lock-path") {
        full_args.extend(["--lock-path", &lock_str]);
    }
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
