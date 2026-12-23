//! The command line Collie's executable prints for `xtask codegen` (ADR
//! 0072), plus the hidden early-exit `--build-info-json` fast path (spec #4660,
//! ticket #4716): the committed command lines hold Collie's tree as the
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
use sha2::{Digest as _, Sha256};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

#[path = "../../build.rs"]
#[expect(
    dead_code,
    reason = "integration test exercises build.rs PGO, symbol-ordering, and SHA-256 helpers directly"
)]
mod build_script;

/// Both executables' command lines, which `xtask codegen` commits.
const COMMAND_LINES: &str =
    include_str!("../../../goodfetch-protocol/generated/command_lines.json");

/// The namespaces of the generated commands, which `xtask codegen` commits.
const NAMESPACES: &str = include_str!("../../generated/namespaces.rs");

/// Covers: command:command-line
#[test]
fn the_committed_command_line_is_the_one_the_executable_prints() {
    let env = TestEnv::new();

    let output = cli(&env, COLLIE).arg("command-line").run().unwrap();

    assert_eq!(output.exit, Some(0), "{output}");
    let printed: Value = serde_json::from_str(&output.stdout).unwrap();
    let committed: Value = serde_json::from_str(COMMAND_LINES).unwrap();
    assert_eq!(
        (&printed["command_line"], printed["namespaces"].as_str()),
        (&committed["collie"], Some(NAMESPACES)),
        "run `just codegen` and commit what it writes"
    );
}

fn git_head_sha() -> Option<String> {
    let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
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
fn collie_build_info_json_prints_all_required_fields_and_exits_early() {
    let env = TestEnv::new();

    // Passing an unknown `GOODFETCH_*` variable and a non-existent home proves
    // `--build-info-json` exits before `identity` validates deployment
    // variables, builds clap, or touches `GOODFETCH_HOME`.
    let untouched_home = env.folder().join("untouched-home");
    let output = env
        .process_command(COLLIE)
        .env("GOODFETCH_HOME", &untouched_home)
        .env("GOODFETCH_UNKNOWN_EARLY_EXIT_CHECK", "1")
        .arg("--build-info-json")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).expect("UTF-8 stdout");
    let stderr = String::from_utf8(output.stderr).expect("UTF-8 stderr");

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
fn collie_build_info_json_with_extra_arguments_falls_through_to_cli_parser() {
    let env = TestEnv::new();

    let output = env
        .process_command(COLLIE)
        .args(["--build-info-json", "--extra"])
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2), "{output:?}");
}

#[test]
fn build_script_detects_both_pgo_flag_spellings_and_musl_symbol_ordering() {
    let hyphen = build_script::effective_rustflags(
        Some("-Copt-level=3\x1f-Cprofile-use=/cache/merged.profdata"),
        None,
    );
    assert_eq!(
        build_script::detect_pgo_profile_path(&hyphen).as_deref(),
        Some("/cache/merged.profdata")
    );

    // `ci/musl/cargo` passes `-Cprofile_use=<path>` (underscore) as an sccache workaround.
    let underscore = build_script::effective_rustflags(
        Some(
            "-Cmetadata=goodfetch-stable-metadata\x1f-Cprofile_use=/cache/pgo/merged.profdata\x1f-Cllvm-args=-no-pgo-warn-mismatch",
        ),
        None,
    );
    assert_eq!(
        build_script::detect_pgo_profile_path(&underscore).as_deref(),
        Some("/cache/pgo/merged.profdata")
    );

    let two_token =
        build_script::effective_rustflags(None, Some("-C profile_use=/tmp/two-token.profdata"));
    assert_eq!(
        build_script::detect_pgo_profile_path(&two_token).as_deref(),
        Some("/tmp/two-token.profdata")
    );

    let generate_only =
        build_script::effective_rustflags(Some("-Cprofile-generate=/tmp/pgo-raw"), None);
    assert_eq!(build_script::detect_pgo_profile_path(&generate_only), None);

    // Symbol ordering from GOODFETCH_MUSL_ORDER_FILE (outside RUSTFLAGS) or linker flag.
    assert!(build_script::detect_symbol_ordering(&underscore, true));
    assert!(!build_script::detect_symbol_ordering(&underscore, false));
    let linker_flag = build_script::effective_rustflags(
        Some("-Clink-arg=-Wl,--symbol-ordering-file=/cache/order.txt"),
        None,
    );
    assert!(build_script::detect_symbol_ordering(&linker_flag, false));
}

#[test]
fn build_script_sha256_matches_independent_sha2_crate_across_block_boundaries() {
    let cases: [Vec<u8>; 7] = [
        Vec::new(),
        b"abc".to_vec(),
        vec![b'a'; 55],
        vec![b'b'; 56],
        vec![b'c'; 63],
        vec![b'd'; 64],
        (0..100_000u32)
            .map(|i| u8::try_from(i % 251).unwrap())
            .collect(),
    ];
    for bytes in &cases {
        let expected = data_encoding::HEXLOWER.encode(&Sha256::digest(bytes));
        assert_eq!(
            build_script::sha256_reader(std::io::Cursor::new(bytes)).unwrap(),
            expected
        );
    }

    let dir = tempfile::tempdir().unwrap();
    let profdata = dir.path().join("merged.profdata");
    std::fs::write(&profdata, &cases[6]).unwrap();
    let expected = data_encoding::HEXLOWER.encode(&Sha256::digest(&cases[6]));
    assert_eq!(build_script::sha256_file(&profdata).unwrap(), expected);
}

#[test]
fn build_script_formats_valid_escaped_build_info_json() {
    let digest = "a".repeat(64);
    let json = build_script::format_build_info_json(&build_script::RawBuildInfo {
        allocator: "mimalloc".to_owned(),
        profile: "release".to_owned(),
        pgo_corpus_sha256: Some(digest.clone()),
        symbol_ordering: true,
        target_triple: "x86_64-unknown-linux-musl".to_owned(),
        commit_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
        tree_dirty: false,
    });
    let parsed: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["allocator"], "mimalloc");
    assert_eq!(parsed["profile"], "release");
    assert_eq!(parsed["pgo_corpus_sha256"], digest);
    assert_eq!(parsed["symbol_ordering"], true);
    assert_eq!(parsed["target_triple"], "x86_64-unknown-linux-musl");
    assert_eq!(
        parsed["commit_sha"],
        "0123456789abcdef0123456789abcdef01234567"
    );
    assert_eq!(parsed["tree_dirty"], false);
}
