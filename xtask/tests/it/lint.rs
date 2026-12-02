//! Integration tests for `xtask lint` and `ci/lint.sh` (spec #4334, #4335).

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::workspace::Workspace;

fn write_executable(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, body).unwrap();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(path, perms).unwrap();
}

fn copy_ci_scripts(workspace: &Workspace) {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    for rel in ["ci/lint.sh", "ci/keep-going.sh"] {
        let dst = workspace.path().join(rel);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::copy(repo_root.join(rel), &dst).unwrap();
        let mut perms = fs::metadata(&dst).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&dst, perms).unwrap();
    }
}

fn path_with_prefix(prefix: &Path) -> String {
    let current = std::env::var("PATH").unwrap_or_default();
    format!("{}:{current}", prefix.display())
}

#[test]
fn list_mode_prints_declarative_checks_without_running_them() {
    let workspace = Workspace::from_fixture("empty");
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["lint", "--profile", "all", "--list"])
        .current_dir(workspace.path())
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cargo fmt --all --check  # cargo-fmt"));
    assert!(stdout.contains("xtask -- register check  # xtask-register"));
    assert!(
        stdout.contains("ci/clippy-excluded.sh  # clippy-excluded, after cargo-lock kennel-lock")
    );
    assert!(stdout.contains("xtask -- notices --competitors-dir goodfetch-bench/competitors  # xtask-notices, after competitors-install"));
    assert!(!workspace.path().join("target").exists());
}

#[test]
fn fmt_profile_runs_checks_keeps_going_and_records_logs_and_timing() {
    let workspace = Workspace::from_fixture("empty");
    fs::create_dir_all(workspace.path().join("kennel")).unwrap();
    let bin = workspace.path().join("stand-in-bin");
    let calls = workspace.path().join("calls.log");
    let timing = workspace.path().join("timing.tsv");

    // `cargo fmt` fails; `pnpm` and `uv` succeed and must still run (keep-going).
    write_executable(
        &bin.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\necho \"cargo $*\" >> '{}'\necho 'rustfmt diff' >&2\nexit 1\n",
            calls.display()
        ),
    );
    write_executable(
        &bin.join("pnpm"),
        &format!(
            "#!/usr/bin/env bash\necho \"pnpm $*\" >> '{}'\nexit 0\n",
            calls.display()
        ),
    );
    write_executable(
        &bin.join("uv"),
        &format!(
            "#!/usr/bin/env bash\necho \"uv $*\" >> '{}'\nexit 0\n",
            calls.display()
        ),
    );

    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["lint", "--profile", "fmt", "--jobs", "2"])
        .env("PATH", path_with_prefix(&bin))
        .env("GOODFETCH_GATE_TIMING_FILE", &timing)
        .current_dir(workspace.path())
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("== fmt-check: 2 passed, 2 failed, 0 skipped."),
        "{stdout}"
    );

    let recorded_calls = fs::read_to_string(&calls).unwrap();
    assert!(
        recorded_calls.contains("pnpm exec oxfmt --check ."),
        "{recorded_calls}"
    );
    assert!(
        recorded_calls.contains("uv run ruff format --check ."),
        "{recorded_calls}"
    );

    let cargo_fmt_log = workspace
        .path()
        .join("target/steps/fmt-check/cargo-fmt.log");
    assert!(
        fs::read_to_string(&cargo_fmt_log)
            .unwrap()
            .contains("rustfmt diff")
    );

    let timing_text = fs::read_to_string(&timing).unwrap();
    assert!(
        timing_text.contains("substep\tcargo-fmt\t"),
        "{timing_text}"
    );
    assert!(timing_text.contains("substep\toxfmt\t"), "{timing_text}");
    assert!(
        timing_text.contains("substep\truff-format\t"),
        "{timing_text}"
    );
}

#[test]
fn fallback_lane_runs_formatting_and_non_cargo_checks_when_xtask_fails_to_build() {
    let workspace = Workspace::from_fixture("empty");
    copy_ci_scripts(&workspace);
    fs::create_dir_all(workspace.path().join("kennel")).unwrap();

    let bin = workspace.path().join("stand-in-bin");
    let ran = workspace.path().join("fallback.ran");

    // `cargo build` fails (simulating broken xtask), while `cargo fmt` succeeds.
    write_executable(
        &bin.join("cargo"),
        &format!(
            "#!/usr/bin/env bash\n\
             if [[ $1 == build ]]; then echo 'compile error in xtask' >&2; exit 101; fi\n\
             echo \"cargo $*\" >> '{}'\n\
             exit 0\n",
            ran.display()
        ),
    );
    write_executable(
        &bin.join("pnpm"),
        &format!(
            "#!/usr/bin/env bash\necho \"pnpm $*\" >> '{}'\nexit 0\n",
            ran.display()
        ),
    );
    write_executable(
        &bin.join("uv"),
        &format!(
            "#!/usr/bin/env bash\necho \"uv $*\" >> '{}'\nexit 0\n",
            ran.display()
        ),
    );
    write_executable(
        &workspace.path().join("ci/tool.sh"),
        &format!(
            "#!/usr/bin/env bash\necho \"tool $*\" >> '{}'\nexit 0\n",
            ran.display()
        ),
    );
    write_executable(
        &workspace.path().join("ci/repository-files.sh"),
        &format!(
            "#!/usr/bin/env bash\necho 'repository-files' >> '{}'\nexit 0\n",
            ran.display()
        ),
    );

    let output = Command::new("bash")
        .args(["ci/lint.sh", "documents"])
        .env("PATH", path_with_prefix(&bin))
        .env_remove("GOODFETCH_XTASK_BIN")
        .env_remove("GOODFETCH_STEPS_DIR")
        .current_dir(workspace.path())
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "fallback lane must exit non-zero when xtask fails to build"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("failed to compile; running fallback"),
        "stderr: {stderr}"
    );
    assert!(
        stdout.contains("xtask-register: skipped, because xtask did not pass"),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("xtask-docs-samples: skipped, because xtask did not pass"),
        "stdout: {stdout}"
    );

    let ran_text = fs::read_to_string(&ran).unwrap();
    assert!(ran_text.contains("cargo fmt --all --check"), "{ran_text}");
    assert!(ran_text.contains("pnpm exec oxfmt --check ."), "{ran_text}");
    assert!(
        ran_text.contains("uv run ruff format --check ."),
        "{ran_text}"
    );
    assert!(ran_text.contains("tool typos typos"), "{ran_text}");
    assert!(ran_text.contains("repository-files"), "{ran_text}");
    let _ = PathBuf::new();
}
