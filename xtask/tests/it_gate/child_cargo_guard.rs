//! Integration tests for `xtask child-cargo` (Spec #4301 / #4305):
//! proves that raw Cargo command construction in test files or `xtask/src/`
//! fails the static-scan guard, while routing through `child_cargo` passes.

use crate::common::workspace::{Workspace, finding};

fn workspace(files: &[(&str, &str)]) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    for (path, source) in files {
        workspace.write(path, source.as_bytes());
    }
    workspace
}

#[test]
fn sanitized_child_cargo_calls_pass_guard() {
    let workspace = workspace(&[
        (
            "crates/goodfetch-collie/tests/it/clean.rs",
            r#"
fn vendor() {
    let _ = goodfetch_test_support::child_cargo::command_with_target_dir("cargo", "/tmp/t");
}
"#,
        ),
        (
            "xtask/tests/it/clean.rs",
            r#"
fn list() {
    let _ = goodfetch_test_support::child_cargo::command("cargo");
    let _ = std::process::Command::new(env!("CARGO_BIN_EXE_xtask"));
}
"#,
        ),
        (
            "xtask/src/child_cargo.rs",
            "pub(crate) fn command(cargo: &std::ffi::OsStr) -> std::process::Command {\n    std::process::Command::new(cargo)\n}\n",
        ),
        (
            "crates/goodfetch-test-support/src/child_cargo.rs",
            "pub fn command(cargo: impl AsRef<std::ffi::OsStr>) -> std::process::Command {\n    std::process::Command::new(cargo)\n}\n",
        ),
    ]);

    let outcome = workspace.xtask(&["child-cargo"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn planted_raw_cargo_spawn_in_test_file_fails_guard() {
    let workspace = workspace(&[
        (
            "crates/goodfetch-collie/tests/it/raw_spawn.rs",
            "fn bad() {\n    let _ = std::process::Command::new(\"cargo\");\n}\n",
        ),
        (
            "xtask/tests/it/raw_env.rs",
            "fn bad() {\n    let _ = Command::new(env!(\"CARGO\"));\n}\n",
        ),
    ]);

    let outcome = workspace.xtask(&["child-cargo"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "raw-cargo-command",
                "crates/goodfetch-collie/tests/it/raw_spawn.rs:2"
            ),
            finding("raw-cargo-command", "xtask/tests/it/raw_env.rs:2"),
        ]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn planted_raw_cargo_spawn_in_xtask_src_fails_guard() {
    let workspace = workspace(&[(
        "xtask/src/rogue.rs",
        "fn run(environment: &Env) {\n    let _ = Command::new(&environment.cargo);\n}\n",
    )]);

    let outcome = workspace.xtask(&["child-cargo"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("raw-cargo-command", "xtask/src/rogue.rs:2")]
    );
    assert_eq!(outcome.code, 1);
}
