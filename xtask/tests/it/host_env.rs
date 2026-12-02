//! Integration tests for `H1` (spec #4334, #4338):
//! - git-tracked `ci/gate-build-env.sh` portable defaults, override preservation,
//!   and missing-`mold` fallback
//! - `mold --version` inclusion in `xtask gate` host fingerprint
//! - `xtask gate host-check` backward-compatible `key=value` output and
//!   `--explain` secret-free diagnostic report.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::workspace::{Workspace, write_executable};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap()
}

#[test]
fn gate_build_env_sets_portable_defaults_and_respects_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("bin");
    write_executable(
        &bin.join("mold"),
        "#!/usr/bin/env bash\necho 'mold 2.35.0'\n",
    );
    let script = repo_root().join("ci/gate-build-env.sh");
    let current_path = std::env::var("PATH").unwrap_or_default();

    // 1. Clean environment with `mold` + sccache wrapper sets tracked defaults.
    let defaults = Command::new("bash")
        .args([
            "-euo",
            "pipefail",
            "-c",
            &format!(
                "source '{}'; \
                 printf 'INC=%s\\nDEV=%s\\nTEST=%s\\nRF=%s\\nSC=%s\\n' \
                 \"${{CARGO_INCREMENTAL:-}}\" \
                 \"${{CARGO_PROFILE_DEV_DEBUG:-}}\" \
                 \"${{CARGO_PROFILE_TEST_DEBUG:-}}\" \
                 \"${{CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-}}\" \
                 \"${{SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS:-}}\"",
                script.display()
            ),
        ])
        .env("PATH", format!("{}:{current_path}", bin.display()))
        .env("RUSTC_WRAPPER", "/usr/bin/sccache")
        .env_remove("CARGO_INCREMENTAL")
        .env_remove("CARGO_PROFILE_DEV_DEBUG")
        .env_remove("CARGO_PROFILE_TEST_DEBUG")
        .env_remove("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS")
        .env_remove("SCCACHE_BASEDIRS_VERBATIM_ENV_DEPS")
        .output()
        .unwrap();
    assert!(
        defaults.status.success(),
        "{}",
        String::from_utf8_lossy(&defaults.stderr)
    );
    let out = String::from_utf8_lossy(&defaults.stdout);
    assert!(out.contains("INC=0\n"), "{out}");
    assert!(out.contains("DEV=line-tables-only\n"), "{out}");
    assert!(out.contains("TEST=line-tables-only\n"), "{out}");
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        assert!(out.contains("RF=-C link-arg=-fuse-ld=mold\n"), "{out}");
    }
    assert!(
        out.contains(
            "SC=CARGO_MANIFEST_DIR,CARGO_MANIFEST_PATH,OUT_DIR,MIME_TYPES_GENERATED_PATH\n"
        ),
        "{out}"
    );

    // 2. Explicit caller overrides are never clobbered.
    let overrides = Command::new("bash")
        .args([
            "-euo",
            "pipefail",
            "-c",
            &format!(
                "source '{}'; \
                 printf 'INC=%s\\nDEV=%s\\nRF=%s\\n' \
                 \"${{CARGO_INCREMENTAL:-}}\" \
                 \"${{CARGO_PROFILE_DEV_DEBUG:-}}\" \
                 \"${{CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-}}\"",
                script.display()
            ),
        ])
        .env("PATH", format!("{}:{current_path}", bin.display()))
        .env("CARGO_INCREMENTAL", "1")
        .env("CARGO_PROFILE_DEV_DEBUG", "full")
        .env(
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "-C link-arg=-fuse-ld=lld",
        )
        .output()
        .unwrap();
    assert!(overrides.status.success());
    let over_out = String::from_utf8_lossy(&overrides.stdout);
    assert!(over_out.contains("INC=1\n"), "{over_out}");
    assert!(over_out.contains("DEV=full\n"), "{over_out}");
    assert!(
        over_out.contains("RF=-C link-arg=-fuse-ld=lld\n"),
        "{over_out}"
    );
}

#[test]
fn gate_build_env_falls_back_cleanly_when_mold_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let empty_bin = dir.path().join("no-mold-bin");
    fs::create_dir_all(&empty_bin).unwrap();
    // Link only `uname` so `command -v mold` is guaranteed absent.
    if let Ok(path) = Command::new("which").arg("uname").output()
        && path.status.success()
    {
        let target = String::from_utf8_lossy(&path.stdout).trim().to_owned();
        if !target.is_empty() {
            let _ = std::os::unix::fs::symlink(target, empty_bin.join("uname"));
        }
    }

    let script = repo_root().join("ci/gate-build-env.sh");
    let output = Command::new("bash")
        .args([
            "-euo",
            "pipefail",
            "-c",
            &format!(
                "PATH='{}'; source '{}'; printf 'RF=%s\\n' \"${{CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS:-<unset>}}\"",
                empty_bin.display(),
                script.display()
            ),
        ])
        .env_remove("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&output.stdout), "RF=<unset>\n");
}

fn run_xtask_with_path(
    workspace: &Path,
    bin: &Path,
    base_path: &str,
    args: &[&str],
) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .env("PATH", format!("{}:{base_path}", bin.display()))
        .current_dir(workspace)
        .output()
        .unwrap()
}

fn record_and_close_quick_pass(
    workspace: &Path,
    bin: &Path,
    base_path: &str,
    records: &str,
    head: &str,
    host_tag: &str,
) {
    let record = run_xtask_with_path(
        workspace,
        bin,
        base_path,
        &[
            "gate",
            "record",
            "--by",
            "merge",
            "--records",
            records,
            "--head",
            head,
            "--now",
            "1800000000",
            "--step",
            "quick",
            "--status",
            "pass",
            "--host-tag",
            host_tag,
        ],
    );
    assert!(
        record.status.success(),
        "{}",
        String::from_utf8_lossy(&record.stderr)
    );
    let close = run_xtask_with_path(
        workspace,
        bin,
        base_path,
        &[
            "gate",
            "close",
            "--records",
            records,
            "--head",
            head,
            "--host-tag",
            host_tag,
        ],
    );
    assert!(
        close.status.success(),
        "{}",
        String::from_utf8_lossy(&close.stderr)
    );
}

#[test]
fn host_fingerprint_changes_when_mold_version_changes() {
    let workspace = crate::affected::repository();
    let records_dir = tempfile::tempdir().unwrap();
    let records = records_dir
        .path()
        .join("gate-runs")
        .to_string_lossy()
        .into_owned();
    let target = records_dir
        .path()
        .join("target")
        .to_string_lossy()
        .into_owned();

    let bin_v1 = tempfile::tempdir().unwrap();
    write_executable(
        &bin_v1.path().join("mold"),
        "#!/usr/bin/env bash\necho 'mold 2.34.0 (compatible with GNU ld)'\n",
    );
    let bin_v2 = tempfile::tempdir().unwrap();
    write_executable(
        &bin_v2.path().join("mold"),
        "#!/usr/bin/env bash\necho 'mold 2.35.0 (compatible with GNU ld)'\n",
    );

    let base_path = std::env::var("PATH").unwrap_or_default();
    let plan_args = [
        "gate",
        "plan",
        "--records",
        &records,
        "--now",
        "1800000000",
        "--target-dir",
        &target,
        "--environment",
        "CI=",
        "--form",
        "quick",
    ];
    let first = run_xtask_with_path(workspace.path(), bin_v1.path(), &base_path, &plan_args);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let first_stdout = String::from_utf8_lossy(&first.stdout);
    let head = first_stdout
        .lines()
        .find_map(|l| l.strip_prefix("head="))
        .unwrap()
        .to_owned();
    let host_tag = first_stdout
        .lines()
        .find_map(|l| l.strip_prefix("host.tag="))
        .unwrap()
        .to_owned();

    record_and_close_quick_pass(
        workspace.path(),
        bin_v1.path(),
        &base_path,
        &records,
        &head,
        &host_tag,
    );

    // Re-plan on the exact same tree under mold 2.34.0 -> reuses `quick`.
    let same = run_xtask_with_path(workspace.path(), bin_v1.path(), &base_path, &plan_args);
    assert!(same.status.success());
    let same_stdout = String::from_utf8_lossy(&same.stdout);
    assert!(
        same_stdout.contains("quick.action=reuse\n"),
        "{same_stdout}"
    );

    // Re-plan on the exact same tree under mold 2.35.0 -> fingerprint changed, must rerun `quick`.
    let upgraded = run_xtask_with_path(workspace.path(), bin_v2.path(), &base_path, &plan_args);
    assert!(upgraded.status.success());
    let upgraded_stdout = String::from_utf8_lossy(&upgraded.stdout);
    assert!(
        upgraded_stdout.contains("quick.action=run\n"),
        "mold version change must invalidate host fingerprint:\n{upgraded_stdout}"
    );
}

#[test]
fn host_check_preserves_key_value_default_and_renders_secret_free_explain() {
    let workspace = Workspace::from_fixture("empty");
    let lock_file = workspace.path().join("quiet.lock");

    // Default `host-check` without `--explain` preserves `key=value` output.
    let plain = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "gate",
            "host-check",
            "--quiet-share-lock",
            &lock_file.to_string_lossy(),
            "--cores",
            "4",
        ])
        .current_dir(workspace.path())
        .output()
        .unwrap();
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    let plain_out = String::from_utf8_lossy(&plain.stdout);
    assert!(plain_out.contains("allocated_cpus="), "{plain_out}");
    assert!(plain_out.contains("nextest_test_threads="), "{plain_out}");
    assert!(plain_out.contains("cargo_build_jobs="), "{plain_out}");
    assert!(!plain_out.contains("Host capacity:"), "{plain_out}");

    // `--explain` prints full diagnostic breakdown and never leaks secrets.
    let secret_sentinel = "fake-secret-must-never-appear-in-explain";
    let explain = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args([
            "gate",
            "host-check",
            "--quiet-share-lock",
            &lock_file.to_string_lossy(),
            "--cores",
            "4",
            "--explain",
        ])
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_PROFILE_DEV_DEBUG", "full")
        .env("GITHUB_TOKEN", secret_sentinel)
        .env("GH_TOKEN", secret_sentinel)
        .env("GOODFETCH_PRIVATE_GATES_TOKEN", secret_sentinel)
        .current_dir(workspace.path())
        .output()
        .unwrap();
    assert!(
        explain.status.success(),
        "{}",
        String::from_utf8_lossy(&explain.stderr)
    );
    let explain_out = String::from_utf8_lossy(&explain.stdout);
    assert!(explain_out.contains("Host capacity:"), "{explain_out}");
    assert!(
        explain_out.contains("Computed gate budget:"),
        "{explain_out}"
    );
    assert!(
        explain_out.contains("Tracked gate build environment (ci/gate-build-env.sh):"),
        "{explain_out}"
    );
    assert!(
        explain_out.contains("CARGO_INCREMENTAL=0 (tracked-default)"),
        "{explain_out}"
    );
    assert!(
        explain_out
            .contains("CARGO_PROFILE_DEV_DEBUG=full (override; tracked-default=line-tables-only)"),
        "{explain_out}"
    );
    assert!(explain_out.contains("Linker:"), "{explain_out}");
    assert!(explain_out.contains("mold_version="), "{explain_out}");
    assert!(
        explain_out.contains("Host fingerprint inputs (secret values excluded):"),
        "{explain_out}"
    );
    assert!(explain_out.contains("mold --version"), "{explain_out}");
    assert!(
        explain_out.contains("Shared quiet-share host lock:"),
        "{explain_out}"
    );
    assert!(explain_out.contains("status=free"), "{explain_out}");
    assert!(
        !explain_out.contains(secret_sentinel),
        "explain output leaked secret:\n{explain_out}"
    );
}

#[test]
fn host_fingerprint_is_invariant_under_goodfetch_gate_skip_stress() {
    let vars_script = repo_root().join("ci/gate-variables.sh");
    let without = Command::new("bash")
        .arg(&vars_script)
        .env_remove("GOODFETCH_GATE_SKIP_STRESS")
        .output()
        .unwrap();
    assert!(without.status.success());
    let with_flag = Command::new("bash")
        .arg(&vars_script)
        .env("GOODFETCH_GATE_SKIP_STRESS", "1")
        .output()
        .unwrap();
    assert!(with_flag.status.success());
    assert_eq!(
        without.stdout, with_flag.stdout,
        "ci/gate-variables.sh must exclude GOODFETCH_GATE_SKIP_STRESS"
    );
    assert!(
        !String::from_utf8_lossy(&with_flag.stdout).contains("GOODFETCH_GATE_SKIP_STRESS"),
        "GOODFETCH_GATE_SKIP_STRESS must never appear in ci/gate-variables.sh output"
    );

    let workspace = crate::affected::repository();
    let records_dir = tempfile::tempdir().unwrap();
    let records = records_dir.path().join("gate-runs").display().to_string();
    let target = records_dir.path().join("target").display().to_string();
    let base_path = std::env::var("PATH").unwrap_or_default();
    let empty_bin = tempfile::tempdir().unwrap();
    let plan_env = |env_arg: &str| {
        let out = run_xtask_with_path(
            workspace.path(),
            empty_bin.path(),
            &base_path,
            &[
                "gate",
                "plan",
                "--records",
                &records,
                "--now",
                "1800000000",
                "--target-dir",
                &target,
                "--environment",
                env_arg,
                "--form",
                "quick",
            ],
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    };

    let first_stdout = plan_env("CI=");
    let head = first_stdout
        .lines()
        .find_map(|l| l.strip_prefix("head="))
        .unwrap();
    let host_tag_without = first_stdout
        .lines()
        .find_map(|l| l.strip_prefix("host.tag="))
        .unwrap();

    record_and_close_quick_pass(
        workspace.path(),
        empty_bin.path(),
        &base_path,
        &records,
        head,
        host_tag_without,
    );

    let second_stdout = plan_env("CI=\nGOODFETCH_GATE_SKIP_STRESS=1");
    let host_tag_with = second_stdout
        .lines()
        .find_map(|l| l.strip_prefix("host.tag="))
        .unwrap();
    assert_eq!(
        host_tag_without, host_tag_with,
        "GOODFETCH_GATE_SKIP_STRESS=1 must produce byte-identical host_fingerprint / host.tag"
    );
    assert!(
        second_stdout.contains("quick.action=reuse\n"),
        "GOODFETCH_GATE_SKIP_STRESS=1 must preserve incremental reuse:\n{second_stdout}"
    );
}
