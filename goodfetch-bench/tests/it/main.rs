//! Single consolidated integration test harness for `goodfetch-bench`
//! (`TESTING.md`, one harness per crate).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn the goodfetch-bench CLI, inspect fixtures, and read emitted JSON artifacts synchronously"
)]

mod ablation;
mod browser_cdp;
mod calibrate_baseline;
mod common;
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
    {
        eprintln!(
            "skipping {context}: {detail} (set GOODFETCH_BENCH_REQUIRE_ALL_SCAFFOLDS=1 to fail closed)"
        );
    }
}

/// A privileged or non-POSIX runner may bypass ordinary directory modes.
#[cfg(target_os = "linux")]
pub(crate) fn can_lock_trial_directory() -> bool {
    use goodfetch_test_support::ReadOnlyBrowserCache;
    let dir = TempDir::new().unwrap();
    let file = dir.path().join("Preferences");
    std::fs::write(&file, "{}").unwrap();
    let _locked = ReadOnlyBrowserCache::new(dir.path()).unwrap();
    match std::fs::remove_file(file) {
        Ok(()) => {
            skip_or_fail_missing_tool("profile cleanup", "directory permissions are bypassed");
            false
        }
        Err(error) => {
            assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
            true
        }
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

/// Whether this Linux process cannot enforce rootless `cgroup v2` scopes
/// (for example inside `ci/egress/under-deny.sh`'s `ip netns exec`, which
/// detaches `/sys/fs/cgroup`). Always `false` on non-Linux hosts and whenever
/// `cgroup v2` is available so assertions are never weakened where supported.
#[cfg(target_os = "linux")]
pub(crate) fn linux_lacks_rootless_cgroup_v2() -> bool {
    use goodfetch_bench::{HostBackend, LinuxHostBackend, OptionalCapabilityState};

    !matches!(
        LinuxHostBackend::new().capabilities().optional.cgroup_v2,
        OptionalCapabilityState::Available { .. }
    )
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn linux_lacks_rootless_cgroup_v2() -> bool {
    false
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

/// Runs a wall-mode CLI invocation with `--quiet-cores`. On Linux hosts where
/// rootless `cgroup v2` is unavailable, asserts the CLI fails closed with
/// `unsupported_on_os` for `AllowedCPUs` and returns `None` so callers skip
/// post-run metric checks without weakening any assertion when `cgroup v2` is
/// available.
pub(crate) fn run_wall_and_parse(args: &[&str]) -> Option<TrialArtifact> {
    if !linux_lacks_rootless_cgroup_v2() {
        return Some(run_and_parse(args));
    }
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
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "wall CLI with --quiet-cores must fail closed without rootless cgroup v2 for {args:?}; stderr={stderr}"
    );
    assert!(
        stderr.contains("unsupported_on_os") && stderr.contains("AllowedCPUs"),
        "expected fail-closed unsupported_on_os(AllowedCPUs) diagnostic for {args:?}, got: {stderr}"
    );
    None
}
