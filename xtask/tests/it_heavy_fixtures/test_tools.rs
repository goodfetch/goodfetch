//! `xtask test-tools`, which `just test` runs before any runner starts, in
//! every suite but Quick (ADRs 0062 and 0094; `test_recipe`): `build` builds the commit's executables that tests
//! run, those the workspace has, with the tests' own profile, and writes the
//! test tool manifest of their absolute paths; `path` reads one for a script.

use std::path::Path;

use serde_json::Value;

use crate::common::workspace::Workspace;

fn test_tools(workspace: &Workspace) -> Value {
    test_tools_with(workspace, &[])
}

fn test_tools_with(workspace: &Workspace, options: &[&str]) -> Value {
    let mut arguments = vec![
        "test-tools",
        "build",
        "--cargo-profile",
        "dev",
        "--out",
        "target/test-tools.json",
    ];
    arguments.extend_from_slice(options);
    let outcome = workspace.xtask(&arguments);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    serde_json::from_str(&workspace.read_text("target/test-tools.json")).unwrap()
}

/// `xtask test-tools path <tool>` on the manifest `text`.
fn path(text: &str, tool: &str) -> crate::common::workspace::Outcome {
    let workspace = Workspace::from_fixture("empty");
    workspace.write("tools.json", text.as_bytes());
    workspace.xtask(&["test-tools", "path", tool, "--manifest", "tools.json"])
}

#[test]
fn path_prints_the_tools_executable() {
    let outcome = path(
        r#"{"proving_ground": "/built/goodfetch-proving-ground"}"#,
        "proving_ground",
    );

    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(outcome.stdout, "/built/goodfetch-proving-ground\n");
}

#[test]
fn a_tool_the_manifest_does_not_name_fails() {
    let outcome = path(r#"{"collie": "/built/goodfetch-collie"}"#, "test_env");

    assert_ne!(outcome.code, 0, "{}", outcome.stdout);
    assert!(
        outcome.stderr.contains("names no executable of test_env"),
        "{}",
        outcome.stderr
    );
}

/// A renamed entry is an error at once, naming the entry, never a tool the
/// manifest seems to lack.
#[test]
fn an_entry_no_tool_has_fails_to_parse() {
    let outcome = path(
        r#"{"proving_ground": "/built/goodfetch-proving-ground", "provinggrounds": "/built/x"}"#,
        "proving_ground",
    );

    assert_ne!(outcome.code, 0, "{}", outcome.stdout);
    assert!(outcome.stderr.contains("parsing"), "{}", outcome.stderr);
    assert!(
        outcome.stderr.contains("provinggrounds"),
        "{}",
        outcome.stderr
    );
}

#[test]
fn the_manifest_names_each_executable_the_workspace_has_by_its_built_absolute_path() {
    let workspace = Workspace::from_fixture("test-tools");

    let manifest = test_tools(&workspace);

    let entries: Vec<&String> = manifest.as_object().unwrap().keys().collect();
    assert_eq!(entries, ["collie", "test_env"]);
    let path = Path::new(manifest["test_env"].as_str().unwrap());
    assert!(path.is_absolute(), "{}", path.display());
    assert!(path.is_file(), "{}", path.display());
    assert_eq!(path.file_stem().unwrap(), "goodfetch-test-env");
}

/// The input record `build` writes beside the manifest.
fn input_record(workspace: &Workspace) -> Value {
    serde_json::from_str(&workspace.read_text("target/test-tools.inputs.json")).unwrap()
}

/// What the tools were built from: the fixture's sources and the files that
/// decide their build, each with its size and time, and nothing of the
/// target folder.
#[test]
fn the_input_record_names_the_workspace_and_each_source_of_its_tools() {
    let workspace = Workspace::from_fixture("test-tools");
    // Bytes of its own, which a checkout's line endings leave as they are.
    workspace.write("crates/goodfetch-collie/src/main.rs", b"fn main() {}\n");

    test_tools(&workspace);

    let record = input_record(&workspace);
    assert_eq!(
        std::fs::canonicalize(record["root"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(workspace.path()).unwrap()
    );
    let inputs: Vec<&str> = record["inputs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|input| input[0].as_str().unwrap())
        .collect();
    assert_eq!(
        inputs,
        [
            "Cargo.lock",
            "Cargo.toml",
            "crates/goodfetch-collie/Cargo.toml",
            "crates/goodfetch-collie/src/main.rs",
            "crates/goodfetch-test-support/Cargo.toml",
            "crates/goodfetch-test-support/src/bin/goodfetch-test-env.rs",
            "crates/goodfetch-test-support/src/lib.rs",
        ]
    );
    let source = &record["inputs"][3];
    let metadata = std::fs::metadata(workspace.path().join(source[0].as_str().unwrap())).unwrap();
    assert_eq!(source[1], metadata.len());
    // The SHA-256 of `fn main() {}\n`.
    assert_eq!(
        source[3],
        "536e506bb90914c243a12b397b9a998f85ae2cbd9ba02dfd03a9e155ca5ca0f4"
    );
}

/// A check that writes a source back with its own bytes moves its time
/// alone: the writer's digest and the reader's agree, so a test still reads
/// the tools (issue 3236).
#[test]
fn a_test_reads_the_built_tools_once_a_source_of_theirs_is_rewritten_unchanged() {
    let workspace = Workspace::from_fixture("test-tools");
    let manifest = workspace.path().join("target/test-tools.json");
    test_tools(&workspace);
    let lockfile = workspace.path().join("Cargo.lock");
    let modified = std::fs::metadata(&lockfile).unwrap().modified().unwrap();
    let content = workspace.read("Cargo.lock").unwrap();
    workspace.write("Cargo.lock", &content);
    std::fs::File::options()
        .write(true)
        .open(&lockfile)
        .unwrap()
        .set_modified(modified + std::time::Duration::from_secs(3600))
        .unwrap();

    let read = goodfetch_test_support::Tools::read_built_from(Some(&manifest), workspace.path());

    assert!(read.is_ok(), "{}", read.unwrap_err());
}

/// The record's writer and its reader, `goodfetch-test-support`, agree on
/// its format: a test reads the tools as built.
#[test]
fn a_test_reads_the_tools_built_from_its_tree_as_it_is() {
    let workspace = Workspace::from_fixture("test-tools");
    let manifest = workspace.path().join("target/test-tools.json");
    test_tools(&workspace);

    let read = goodfetch_test_support::Tools::read_built_from(Some(&manifest), workspace.path());

    assert!(read.is_ok(), "{}", read.unwrap_err());
}

/// What a merge or an edit leaves: a source newer than the tools.
#[test]
fn a_test_is_refused_the_built_tools_once_a_source_of_theirs_changed() {
    use goodfetch_test_support::{Tools, ToolsError};

    let workspace = Workspace::from_fixture("test-tools");
    let manifest = workspace.path().join("target/test-tools.json");
    test_tools(&workspace);
    workspace.append(
        "crates/goodfetch-test-support/src/lib.rs",
        "\npub fn merged() {}\n",
    );

    let read = Tools::read_built_from(Some(&manifest), workspace.path());

    let error = read.unwrap_err();
    assert!(
        matches!(&error, ToolsError::Stale { input, .. }
            if input == Path::new("crates/goodfetch-test-support/src/lib.rs")),
        "{error}"
    );
}

#[test]
fn a_test_reads_the_tools_again_once_they_are_rebuilt() {
    let workspace = Workspace::from_fixture("test-tools");
    let manifest = workspace.path().join("target/test-tools.json");
    test_tools(&workspace);
    workspace.append(
        "crates/goodfetch-test-support/src/lib.rs",
        "\npub fn merged() {}\n",
    );
    test_tools(&workspace);

    let read = goodfetch_test_support::Tools::read_built_from(Some(&manifest), workspace.path());

    assert!(read.is_ok(), "{}", read.unwrap_err());
}

/// A skew run's engine was built elsewhere: the record is of the tools built
/// here.
#[test]
fn an_engine_built_elsewhere_leaves_the_record_of_the_tools_built_here() {
    let workspace = Workspace::from_fixture("test-tools");
    let engine = workspace.path().join("engine");

    test_tools_with(&workspace, &["--engine", engine.to_str().unwrap()]);

    let record = input_record(&workspace);
    let inputs = record["inputs"].as_array().unwrap();
    assert!(
        inputs
            .iter()
            .any(|input| input[0] == "crates/goodfetch-collie/src/main.rs"),
        "{record}"
    );
}

/// The fixture's tools were built from the fixture's copy, not from the
/// tree these tests were built from.
#[test]
fn a_test_of_another_tree_is_refused_the_built_tools() {
    use goodfetch_test_support::{Tools, ToolsError};

    let workspace = Workspace::from_fixture("test-tools");
    let manifest = workspace.path().join("target/test-tools.json");
    test_tools(&workspace);

    let read = Tools::read(Some(&manifest));

    let error = read.unwrap_err();
    assert!(matches!(error, ToolsError::OtherTree { .. }), "{error}");
}

#[test]
fn a_workspace_without_those_executables_gets_an_empty_manifest() {
    let workspace = Workspace::from_fixture("test-tools");
    workspace.remove_folder("crates/goodfetch-collie");
    workspace.remove_folder("crates/goodfetch-test-support");

    let manifest = test_tools(&workspace);

    assert_eq!(manifest, serde_json::json!({}));
}

#[test]
fn a_named_tool_alone_is_built() {
    let workspace = Workspace::from_fixture("test-tools");

    let manifest = test_tools_with(&workspace, &["--tool", "test_env"]);

    let entries: Vec<&String> = manifest.as_object().unwrap().keys().collect();
    assert_eq!(entries, ["test_env"]);
}

/// A skew run's engine (`GOODFETCH_TEST_ENGINE`) is each Product's entry.
#[test]
fn an_engine_is_both_products_executable() {
    let workspace = Workspace::from_fixture("test-tools");
    let engine = workspace.path().join("engine");

    let manifest = test_tools_with(&workspace, &["--engine", engine.to_str().unwrap()]);

    assert_eq!(manifest["collie"], engine.to_str().unwrap());
    assert_eq!(manifest["foxhound"], engine.to_str().unwrap());
    assert!(
        Path::new(manifest["test_env"].as_str().unwrap())
            .file_stem()
            .is_some_and(|stem| stem == "goodfetch-test-env"),
        "{manifest}"
    );
}

/// Two copies of one fixture alive at once build into target folders of
/// their own, so the tests that build a fixture crate can run in parallel
/// without one copy's build replacing the other's (`.config/nextest.toml`,
/// the `fixture-builds` group).
#[test]
fn copies_alive_at_once_build_into_target_folders_of_their_own() {
    let first = Workspace::from_fixture("test-tools");
    let second = Workspace::from_fixture("test-tools");

    let first_manifest = test_tools(&first);
    let second_manifest = test_tools(&second);

    assert_ne!(first_manifest["test_env"], second_manifest["test_env"]);
}

/// A static musl build runs through the musl toolchain's Cargo,
/// `ci/musl/cargo` (Zig through cargo-zigbuild, ADR 0024's note), as the
/// Release suite's musl cells build: here a stand-in that records what it
/// was asked and fails.
#[cfg(unix)]
#[rstest::rstest]
#[case::named_target(&["--target", "aarch64-unknown-linux-musl"])]
#[cfg_attr(target_os = "linux", case::shipped_target_on_linux(&["--shipped-target"]))]
fn a_musl_build_runs_through_the_musl_toolchains_cargo(#[case] target: &[&str]) {
    use std::os::unix::fs::PermissionsExt as _;

    let workspace = Workspace::from_fixture("test-tools");
    workspace.write(
        "ci/musl/cargo",
        b"#!/bin/sh\necho \"$@\" > \"$(dirname \"$0\")/asked\"\nexit 1\n",
    );
    let script = workspace.path().join("ci/musl/cargo");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut arguments = vec!["test-tools", "build", "--cargo-profile", "dev"];
    arguments.extend_from_slice(target);
    arguments.extend(["--out", "target/test-tools.json"]);

    let outcome = workspace.xtask(&arguments);

    assert_ne!(outcome.code, 0, "{}", outcome.stderr);
    let asked = workspace.read_text("ci/musl/asked");
    assert!(
        asked.starts_with("build ") && asked.contains("-unknown-linux-musl "),
        "{asked}"
    );
}
