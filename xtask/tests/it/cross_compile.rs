//! The early `CrossCompile` guard step in the full gate forms (ADR 0135;
//! spec #4185, issue 4195; 2026-11-30 18:30Z owner decision): proves
//! `xtask gate steps` schedules `cross-compile` in the `all` and `changed`
//! forms (and omits it in `quick`, `batch`, and `docs`), and proves
//! `ci/cross-compile.sh` fails red when a `tests/it/` integration binary, a
//! benchmark target, or a Windows/musl target-gated module fails to compile.
#![cfg(unix)]

use std::path::Path;
use std::process::Command;

use rstest::rstest;
use tempfile::TempDir;

use crate::affected::value;
use crate::workspace::{Workspace, repo_root};

fn minimal_workspace(lib_rs: &str, it_rs: &str, bench_rs: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let write = |rel: &str, content: &str| {
        let path = dir.path().join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    };
    write(
        "Cargo.toml",
        r#"[workspace]
members = ["sample"]
resolver = "3"
"#,
    );
    write(
        "sample/Cargo.toml",
        r#"[package]
name = "sample"
version = "0.0.0"
edition = "2024"

[[bench]]
name = "sample_bench"
harness = false
"#,
    );
    write("sample/src/lib.rs", lib_rs);
    write("sample/tests/it.rs", it_rs);
    write("sample/benches/sample_bench.rs", bench_rs);
    dir
}

fn run_cross_compile(workspace: &Path) -> std::process::Output {
    let script = repo_root().join("ci/cross-compile.sh");
    Command::new("bash")
        .arg(script)
        .current_dir(workspace)
        .env("GOODFETCH_CROSS_COMPILE_DIRECT", "1")
        .env("CARGO_TARGET_DIR", workspace.join("target"))
        .env_remove("GOODFETCH_GATE_TIMING_FILE")
        .output()
        .expect("run ci/cross-compile.sh")
}

#[rstest]
#[case::all("all")]
#[case::changed("changed")]
fn gate_steps_include_cross_compile_before_lint(#[case] form: &str) {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&["gate", "steps", "--form", form]);
    assert_eq!(outcome.code, 0, "form {form}: {}", outcome.stderr);
    let steps_raw = value(&outcome, "steps");
    let steps: Vec<&str> = steps_raw.split(' ').collect();
    let cross = steps
        .iter()
        .position(|step| *step == "cross-compile")
        .unwrap_or_else(|| panic!("form {form} missing cross-compile: {steps:?}"));
    let lint = steps
        .iter()
        .position(|step| *step == "lint")
        .unwrap_or_else(|| panic!("form {form} missing lint: {steps:?}"));
    assert!(
        cross < lint,
        "cross-compile must run before lint in form {form}: {steps:?}"
    );
    assert_eq!(value(&outcome, "cross-compile.just"), "cross-compile");
}

#[rstest]
#[case::quick("quick")]
#[case::batch("batch")]
fn gate_steps_omit_cross_compile_in_quick_and_batch_forms(#[case] form: &str) {
    let workspace = Workspace::from_fixture("empty");

    let outcome = workspace.xtask(&["gate", "steps", "--form", form]);
    assert_eq!(outcome.code, 0, "form {form}: {}", outcome.stderr);
    let steps_raw = value(&outcome, "steps");
    let steps: Vec<&str> = steps_raw.split(' ').collect();
    assert!(
        !steps.contains(&"cross-compile"),
        "{form} form must not run cross-compile: {steps:?}"
    );
}

#[test]
fn gate_steps_omit_cross_compile_in_docs_form() {
    let workspace = Workspace::from_fixture("empty");

    let docs = workspace.xtask(&["gate", "steps", "--form", "docs"]);
    assert_eq!(docs.code, 0, "{}", docs.stderr);
    let docs_raw = value(&docs, "steps");
    let docs_steps: Vec<&str> = docs_raw.split(' ').collect();
    assert!(
        !docs_steps.contains(&"cross-compile"),
        "docs form must not run cross-compile: {docs_steps:?}"
    );
}

#[test]
fn cross_compile_passes_on_clean_workspace() {
    let workspace = minimal_workspace(
        r#"
pub fn answer() -> u32 { 42 }

#[cfg(windows)]
pub fn windows_only() -> u32 { 1 }

#[cfg(target_env = "musl")]
pub fn musl_only() -> u32 { 2 }
"#,
        "#[test]\nfn it_compiles() { assert_eq!(sample::answer(), 42); }\n",
        "fn main() { let _ = sample::answer(); }\n",
    );

    let output = run_cross_compile(workspace.path());
    assert!(
        output.status.success(),
        "expected clean workspace to pass\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[rstest]
#[case::integration_test_error(
    "pub fn answer() -> u32 { 42 }\n",
    "#[test]\nfn broken_it() { let _: u32 = \"not a u32\"; }\n",
    "fn main() {}\n"
)]
#[case::benchmark_error(
    "pub fn answer() -> u32 { 42 }\n",
    "#[test]\nfn ok() {}\n",
    "fn main() { let _: u32 = \"not a u32\"; }\n"
)]
#[case::windows_target_gated_error(
    "pub fn answer() -> u32 { 42 }\n#[cfg(windows)]\npub fn broken_win() -> u32 { \"not a u32\" }\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n"
)]
#[case::musl_target_gated_error(
    "pub fn answer() -> u32 { 42 }\n#[cfg(target_env = \"musl\")]\npub fn broken_musl() -> u32 { \"not a u32\" }\n",
    "#[test]\nfn ok() {}\n",
    "fn main() {}\n"
)]
fn cross_compile_fails_on_planted_compile_errors(
    #[case] lib_rs: &str,
    #[case] it_rs: &str,
    #[case] bench_rs: &str,
) {
    let workspace = minimal_workspace(lib_rs, it_rs, bench_rs);

    let output = run_cross_compile(workspace.path());
    assert!(
        !output.status.success(),
        "expected planted compile error to fail cross-compile\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
