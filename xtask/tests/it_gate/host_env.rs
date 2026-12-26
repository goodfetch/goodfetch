//! Integration tests for `H1` (spec #4334, #4338):
//! - git-tracked `ci/gate-build-env.sh` portable defaults, override preservation,
//!   and missing-`mold` fallback
//! - `mold --version` inclusion in `xtask gate` host fingerprint
//! - `xtask gate host-check` backward-compatible `key=value` output and
//!   `--explain` secret-free diagnostic report.

use std::fs;
use std::path::Path;
use std::process::Command;

use crate::common::workspace::{Workspace, write_executable};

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

fn record_and_close_step_pass(
    workspace: &Path,
    bin: &Path,
    base_path: &str,
    records: &str,
    head: &str,
    host_tag: &str,
    step: &str,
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
            step,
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

fn record_and_close_quick_pass(
    workspace: &Path,
    bin: &Path,
    base_path: &str,
    records: &str,
    head: &str,
    host_tag: &str,
) {
    record_and_close_step_pass(workspace, bin, base_path, records, head, host_tag, "quick");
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
        !explain_out.contains("dpkg-query"),
        "explain output must omit removed dpkg-query probe:\n{explain_out}"
    );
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
fn gate_host_raise_nofile_limit_handles_numeric_and_unlimited_hard_limits() {
    let script = repo_root().join("ci/gate-host.sh");

    let run_case = |initial_soft: &str, hard: &str| -> (String, String) {
        let cmd_str = format!(
            r#"
source '{}'
_soft="{}"
_hard="{}"
ulimit() {{
  case "$1" in
    -Sn)
      if [[ $# -eq 2 ]]; then
        _soft="$2"
      else
        printf '%s\n' "$_soft"
      fi
      ;;
    -Hn)
      printf '%s\n' "$_hard"
      ;;
  esac
}}
gate_raise_nofile_limit
printf 'FINAL_SOFT=%s\n' "$_soft"
"#,
            script.display(),
            initial_soft,
            hard
        );
        let out = Command::new("bash")
            .args(["-euo", "pipefail", "-c", &cmd_str])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "gate_raise_nofile_limit failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };

    // 1. Linux typical: soft=1024, hard=524288 -> raises to 65536 cleanly.
    let (out, err) = run_case("1024", "524288");
    assert!(out.contains("FINAL_SOFT=65536\n"), "{out}");
    assert!(err.is_empty(), "unexpected warning: {err}");

    // 2. macOS typical: soft=256, hard=unlimited -> raises to 65536 cleanly.
    let (out, err) = run_case("256", "unlimited");
    assert!(out.contains("FINAL_SOFT=65536\n"), "{out}");
    assert!(err.is_empty(), "unexpected warning: {err}");

    // 3. Constrained container: soft=1024, hard=4096 -> raises to 4096 and warns (< 8192).
    let (out, err) = run_case("1024", "4096");
    assert!(out.contains("FINAL_SOFT=4096\n"), "{out}");
    assert!(
        err.contains("below 8192"),
        "expected < 8192 warning on stderr, got: {err}"
    );

    // 4. Already-high soft limit: soft=131072, hard=524288 -> never lowered.
    let (out, err) = run_case("131072", "524288");
    assert!(out.contains("FINAL_SOFT=131072\n"), "{out}");
    assert!(err.is_empty(), "unexpected warning: {err}");
}

fn run_narrowing_guard(extra_env: &[(&str, &str)]) -> String {
    let gate_host = repo_root().join("ci/gate-host.sh");
    let mut cmd = Command::new("bash");
    cmd.args([
        "-euo",
        "pipefail",
        "-c",
        &format!(
            "source '{}'\ngate_find_narrowing_variables\n",
            gate_host.display()
        ),
    ])
    .env_clear()
    .env("PATH", std::env::var_os("PATH").unwrap_or_default());
    for &(key, value) in extra_env {
        cmd.env(key, value);
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

#[test]
fn nextest_no_pager_is_allowed_by_narrowing_guard_and_excluded_from_host_fingerprint() {
    let gate_vars = repo_root().join("ci/gate-variables.sh");

    // 1. Narrowing guard permits `NEXTEST_NO_PAGER=1` while still rejecting `NEXTEST_FILTER`.
    assert_eq!(
        run_narrowing_guard(&[("NEXTEST_NO_PAGER", "1")]),
        "",
        "NEXTEST_NO_PAGER must be permitted by gate_find_narrowing_variables"
    );
    assert_eq!(
        run_narrowing_guard(&[
            ("NEXTEST_NO_PAGER", "1"),
            ("NEXTEST_FILTER", "test(only_one)")
        ]),
        "NEXTEST_FILTER",
        "NEXTEST_FILTER must remain rejected alongside NEXTEST_NO_PAGER"
    );

    // 2. `ci/gate-variables.sh` and `xtask gate plan` produce identical host fingerprints
    //    whether `NEXTEST_NO_PAGER` is unset or set to `1`.
    let run_vars = |with_no_pager: bool| {
        let mut cmd = Command::new("bash");
        cmd.arg(&gate_vars)
            .current_dir(repo_root())
            .env_remove("NEXTEST_NO_PAGER");
        if with_no_pager {
            cmd.env("NEXTEST_NO_PAGER", "1");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success());
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    assert_eq!(
        run_vars(false),
        run_vars(true),
        "ci/gate-variables.sh must exclude NEXTEST_NO_PAGER"
    );

    let workspace = crate::affected::repository();
    let records_dir = tempfile::tempdir().unwrap();
    let records = records_dir.path().join("gate-runs");
    let target = records_dir.path().join("target");
    let plan_host_tag = |env_arg: &str| {
        let out = Command::new(env!("CARGO_BIN_EXE_xtask"))
            .args([
                "gate",
                "plan",
                "--records",
                &records.to_string_lossy(),
                "--now",
                "1800000000",
                "--target-dir",
                &target.to_string_lossy(),
                "--environment",
                env_arg,
                "--form",
                "quick",
            ])
            .current_dir(workspace.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .find_map(|l| l.strip_prefix("host.tag="))
            .expect("host.tag line")
            .to_owned()
    };
    assert_eq!(
        plan_host_tag("CI="),
        plan_host_tag("CI=\nNEXTEST_NO_PAGER=1"),
        "host fingerprint must match with and without NEXTEST_NO_PAGER=1"
    );
}

#[test]
fn host_fingerprint_preserves_reuse_across_dpkg_query_mutations_while_mold_still_invalidates() {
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
        "#!/usr/bin/env bash\necho 'mold 2.35.0 (compatible with GNU ld)'\n",
    );
    write_executable(
        &bin_v1.path().join("dpkg-query"),
        "#!/usr/bin/env bash\nprintf 'libc6=2.43-2ubuntu2.7\\nlibexpat1=2.7.1-1\\nvalgrind=1:3.25.0-1\\n'\n",
    );

    let bin_dpkg_mutated = tempfile::tempdir().unwrap();
    write_executable(
        &bin_dpkg_mutated.path().join("mold"),
        "#!/usr/bin/env bash\necho 'mold 2.35.0 (compatible with GNU ld)'\n",
    );
    write_executable(
        &bin_dpkg_mutated.path().join("dpkg-query"),
        "#!/usr/bin/env bash\nprintf 'libc6=2.43-2ubuntu2.8\\nlibexpat1=2.7.1-2\\nperl=5.40.1-1\\nvalgrind=1:3.25.1-1\\n'\n",
    );

    let bin_mold_mutated = tempfile::tempdir().unwrap();
    write_executable(
        &bin_mold_mutated.path().join("mold"),
        "#!/usr/bin/env bash\necho 'mold 2.36.0 (compatible with GNU ld)'\n",
    );
    write_executable(
        &bin_mold_mutated.path().join("dpkg-query"),
        "#!/usr/bin/env bash\nprintf 'libc6=2.43-2ubuntu2.8\\nlibexpat1=2.7.1-2\\nperl=5.40.1-1\\nvalgrind=1:3.25.1-1\\n'\n",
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

    // Mutating `dpkg-query` output (even for libc6/valgrind/libexpat1) must
    // preserve the host fingerprint and reuse `quick`.
    let after_dpkg = run_xtask_with_path(
        workspace.path(),
        bin_dpkg_mutated.path(),
        &base_path,
        &plan_args,
    );
    assert!(
        after_dpkg.status.success(),
        "{}",
        String::from_utf8_lossy(&after_dpkg.stderr)
    );
    let after_dpkg_stdout = String::from_utf8_lossy(&after_dpkg.stdout);
    assert!(
        after_dpkg_stdout.contains("quick.action=reuse\n"),
        "dpkg-query mutation must preserve reuse:\n{after_dpkg_stdout}"
    );

    // Changing `mold --version` must still invalidate the host fingerprint.
    let after_mold = run_xtask_with_path(
        workspace.path(),
        bin_mold_mutated.path(),
        &base_path,
        &plan_args,
    );
    assert!(after_mold.status.success());
    let after_mold_stdout = String::from_utf8_lossy(&after_mold.stdout);
    assert!(
        after_mold_stdout.contains("quick.action=run\n"),
        "mold version change must still invalidate host fingerprint:\n{after_mold_stdout}"
    );
}

#[test]
fn host_fingerprint_invalidates_lint_reuse_when_shellcheck_changes_while_dpkg_query_preserves_reuse()
 {
    let workspace = crate::affected::repository();
    workspace.write(
        "ci/quality-register.toml",
        br#"version = 1

[[row]]
id = "F1.file_opens"
path = "F1"
family = "B1"
unit = "pages"
metric = "files opened per page"
tier = "enforced"
runs_at = "counts_fast"
scaling = "marginal_slope"
contract = { max = 0, text = "0" }
today = { value = 0 }
tolerance = 0
checked_by = "`just counts --fast`"
"#,
    );
    workspace.write("quarantine.toml", b"");
    crate::affected::commit_all(&workspace, "Add minimal register and quarantine files");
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
        &bin_v1.path().join("shellcheck"),
        "#!/usr/bin/env bash\necho 'ShellCheck - shell script analysis tool'\necho 'version: 0.9.0'\n",
    );
    write_executable(
        &bin_v1.path().join("dpkg-query"),
        "#!/usr/bin/env bash\nprintf 'libc6=2.43-2ubuntu2.7\\nlibexpat1=2.7.1-1\\n'\n",
    );

    let bin_dpkg_mutated = tempfile::tempdir().unwrap();
    write_executable(
        &bin_dpkg_mutated.path().join("shellcheck"),
        "#!/usr/bin/env bash\necho 'ShellCheck - shell script analysis tool'\necho 'version: 0.9.0'\n",
    );
    write_executable(
        &bin_dpkg_mutated.path().join("dpkg-query"),
        "#!/usr/bin/env bash\nprintf 'libc6=2.43-2ubuntu2.8\\nlibexpat1=2.7.1-2\\ncurl=8.12.1-1\\n'\n",
    );

    let bin_shellcheck_upgraded = tempfile::tempdir().unwrap();
    write_executable(
        &bin_shellcheck_upgraded.path().join("shellcheck"),
        "#!/usr/bin/env bash\necho 'ShellCheck - shell script analysis tool'\necho 'version: 0.11.0'\n",
    );
    write_executable(
        &bin_shellcheck_upgraded.path().join("dpkg-query"),
        "#!/usr/bin/env bash\nprintf 'libc6=2.43-2ubuntu2.8\\nlibexpat1=2.7.1-2\\ncurl=8.12.1-1\\n'\n",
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

    record_and_close_step_pass(
        workspace.path(),
        bin_v1.path(),
        &base_path,
        &records,
        &head,
        &host_tag,
        "lint",
    );

    // Mutating `dpkg-query` output must still preserve `lint` reuse.
    let after_dpkg = run_xtask_with_path(
        workspace.path(),
        bin_dpkg_mutated.path(),
        &base_path,
        &plan_args,
    );
    assert!(
        after_dpkg.status.success(),
        "{}",
        String::from_utf8_lossy(&after_dpkg.stderr)
    );
    let after_dpkg_stdout = String::from_utf8_lossy(&after_dpkg.stdout);
    assert!(
        after_dpkg_stdout.contains("lint.action=reuse\n"),
        "dpkg-query mutation must preserve lint reuse:\n{after_dpkg_stdout}"
    );

    // Upgrading `shellcheck --version` must invalidate the host fingerprint and force `lint` rerun.
    let after_shellcheck = run_xtask_with_path(
        workspace.path(),
        bin_shellcheck_upgraded.path(),
        &base_path,
        &plan_args,
    );
    assert!(
        after_shellcheck.status.success(),
        "{}",
        String::from_utf8_lossy(&after_shellcheck.stderr)
    );
    let after_shellcheck_stdout = String::from_utf8_lossy(&after_shellcheck.stdout);
    assert!(
        after_shellcheck_stdout.contains("lint.action=run\n"),
        "shellcheck version change must invalidate lint reuse:\n{after_shellcheck_stdout}"
    );
}
