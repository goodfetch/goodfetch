//! Integration tests for `xtask container-rm` (spec #4542 / ticket #4543).

use rstest::rstest;

use crate::common::workspace::{Workspace, finding};

const HELPER: &str = "crates/goodfetch-test-support/src/container_helper.rs";

fn workspace(files: &[(&str, &str)]) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    for (path, source) in files {
        workspace.write(path, source.as_bytes());
    }
    workspace
}

#[rstest]
#[case::force_and_volumes(
    "fn drop_it(engine: &str, id: &str) {\n    let _ = std::process::Command::new(engine).args([\"rm\", \"-f\", \"--volumes\", id]).output();\n}\n"
)]
#[case::combined_fv(
    "fn drop_it(engine: &str, id: &str) {\n    let _ = std::process::Command::new(engine).args([\"rm\", \"-fv\", id]).output();\n}\n"
)]
#[case::short_v_chained(
    "fn drop_it(engine: &str, id: &str) {\n    let mut cmd = std::process::Command::new(engine);\n    cmd.arg(\"rm\");\n    cmd.arg(\"-f\");\n    cmd.arg(\"-v\");\n    cmd.arg(id);\n    let _ = cmd.output();\n}\n"
)]
#[case::explicit_volume_rm(
    "fn drop_vol(engine: &str, name: &str) {\n    let _ = std::process::Command::new(engine).args([\"volume\", \"rm\", \"--force\", name]).output();\n}\n"
)]
#[case::run_with_rm_flag(
    "fn run_it(engine: &str) {\n    let _ = std::process::Command::new(engine).args([\"run\", \"--detach\", \"--rm\", \"alpine\"]).output();\n}\n"
)]
#[case::git_rm_ignored(
    "fn git_rm() {\n    let _ = std::process::Command::new(\"git\").args([\"rm\", \"-f\", \"file.txt\"]).output();\n}\n"
)]
fn valid_container_and_volume_calls_pass(#[case] source: &str) {
    let workspace = workspace(&[(HELPER, source)]);

    let outcome = workspace.xtask(&["container-rm"]);

    assert_eq!(outcome.findings(), Vec::new());
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::bare_rm_dash_f(
    "fn drop_it(engine: &str, id: &str) {\n    let _ = std::process::Command::new(engine)\n        .args([\"rm\", \"-f\", id])\n        .output();\n}\n",
    3
)]
#[case::bare_rm_double_force(
    "fn drop_it(engine: &str, id: &str) {\n    let _ = std::process::Command::new(engine)\n        .args([\"rm\", \"--force\", id])\n        .output();\n}\n",
    3
)]
#[case::container_rm_subcommand(
    "fn drop_it(id: &str) {\n    let _ = std::process::Command::new(\"podman\")\n        .args([\"container\", \"rm\", \"-f\", id])\n        .output();\n}\n",
    3
)]
#[case::multi_statement_builder(
    "fn drop_it(engine: &str, id: &str) {\n    let mut cmd = std::process::Command::new(engine);\n    cmd.arg(\"rm\");\n    cmd.arg(\"--force\");\n    cmd.arg(id);\n    let _ = cmd.output();\n}\n",
    3
)]
fn container_rm_without_volumes_fails(#[case] source: &str, #[case] line: usize) {
    let workspace = workspace(&[(HELPER, source)]);

    let outcome = workspace.xtask(&["container-rm"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "container-rm-missing-volumes",
            &format!("{HELPER}:{line}")
        )]
    );
    assert_eq!(outcome.code, 1);
}
