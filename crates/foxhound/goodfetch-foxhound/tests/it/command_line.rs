//! The command line Foxhound's executable prints for `xtask codegen` (ADR
//! 0072), plus the hidden early-exit `--build-info-json` fast path (spec #4660,
//! ticket #4716): the committed command lines hold Foxhound's tree as the
//! executable prints it, hidden commands included, and Collie's committed
//! namespaces file is the one its catalog gives. `xtask codegen --check` reads
//! both files without building the executable; this is where they are checked
//! against it.
#![expect(
    clippy::disallowed_methods,
    reason = "integration test reads git HEAD to verify the embedded commit SHA"
)]

use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

use goodfetch_test_support::{TestEnv, cli};
use serde_json::Value;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");

/// Both executables' command lines, which `xtask codegen` commits.
const COMMAND_LINES: &str =
    include_str!("../../../../goodfetch-protocol/generated/command_lines.json");

/// The namespaces of the generated commands, which `xtask codegen` commits.
const NAMESPACES: &str = include_str!("../../../../goodfetch-collie/generated/namespaces.rs");

/// Covers: `command:command-line`
#[test]
fn the_committed_command_line_is_the_one_the_executable_prints() {
    let env = TestEnv::new();

    let output = cli(&env, FOXHOUND).arg("command-line").run().unwrap();

    assert_eq!(output.exit, Some(0), "{output}");
    let printed: Value = serde_json::from_str(&output.stdout).unwrap();
    let committed: Value = serde_json::from_str(COMMAND_LINES).unwrap();
    assert_eq!(
        (&printed["command_line"], printed["namespaces"].as_str()),
        (&committed["foxhound"], Some(NAMESPACES)),
        "run `just codegen` and commit what it writes"
    );
}

fn git_head_sha() -> Option<String> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let output = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(workspace)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|sha| !sha.is_empty())
}

#[test]
fn foxhound_build_info_json_prints_all_required_fields_and_exits_early() {
    let env = TestEnv::new();

    // Passing an unknown `GOODFETCH_*` variable and a non-existent home proves
    // `--build-info-json` exits before `identity` validates deployment
    // variables, builds clap, or touches `GOODFETCH_HOME`.
    let untouched_home = env.folder().join("untouched-home");
    let output = env
        .process_command(FOXHOUND)
        .env("GOODFETCH_HOME", &untouched_home)
        .env("GOODFETCH_UNKNOWN_EARLY_EXIT_CHECK", "1")
        .arg("--build-info-json")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout={stdout}\nstderr={stderr}"
    );
    assert!(stderr.is_empty(), "expected empty stderr, got: {stderr}");
    assert_eq!(
        stdout.lines().count(),
        1,
        "expected single-line JSON, got: {stdout}"
    );

    let parsed: Value = serde_json::from_str(&stdout).unwrap();
    let object = parsed.as_object().expect("BuildInfo must be a JSON object");
    let keys: BTreeSet<&str> = object.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        BTreeSet::from([
            "allocator",
            "commit_sha",
            "pgo_corpus_sha256",
            "profile",
            "symbol_ordering",
            "target_triple",
            "tree_dirty",
        ])
    );

    assert_eq!(object["allocator"].as_str(), Some("mimalloc"));
    assert!(
        object["profile"]
            .as_str()
            .is_some_and(|profile| !profile.is_empty()),
        "profile must be a non-empty string: {parsed}"
    );
    match &object["pgo_corpus_sha256"] {
        Value::Null => {}
        Value::String(hex) => {
            assert_eq!(hex.len(), 64, "pgo_corpus_sha256 must be 64 hex chars");
            assert!(
                hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
                "pgo_corpus_sha256 must be lowercase hex: {hex}"
            );
        }
        other => panic!("pgo_corpus_sha256 must be null or string, got {other}"),
    }
    assert!(
        object["symbol_ordering"].is_boolean(),
        "symbol_ordering must be boolean: {parsed}"
    );
    assert!(
        object["target_triple"]
            .as_str()
            .is_some_and(|triple| triple.contains('-')),
        "target_triple must look like a Rust target triple: {parsed}"
    );
    if let Some(expected_sha) = git_head_sha() {
        assert_eq!(object["commit_sha"].as_str(), Some(expected_sha.as_str()));
    } else {
        assert!(
            object["commit_sha"]
                .as_str()
                .is_some_and(|sha| !sha.is_empty())
        );
    }
    assert!(
        object["tree_dirty"].is_boolean(),
        "tree_dirty must be boolean: {parsed}"
    );
    assert!(
        !untouched_home.exists(),
        "early-exit --build-info-json must not initialize GOODFETCH_HOME"
    );
}

#[test]
fn foxhound_build_info_json_with_extra_arguments_falls_through_to_cli_parser() {
    let env = TestEnv::new();

    let output = env
        .process_command(FOXHOUND)
        .args(["--build-info-json", "--extra"])
        .output()
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(2),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}
