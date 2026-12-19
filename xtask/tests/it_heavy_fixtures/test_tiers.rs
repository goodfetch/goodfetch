//! Integration tests for `xtask test-tiers` and `.config/nextest.toml`
//! cost-tier filtersets and suite profiles (spec `#4187`, `#4207`).

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::common::workspace::{Workspace, finding};

fn minimal_workspace(nextest_toml: &str, it_main_rs: &str) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nmembers = [\"sample\"]\nresolver = \"3\"\n",
    );
    workspace.write(
        "sample/Cargo.toml",
        b"[package]\nname = \"sample\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n",
    );
    workspace.write("sample/src/lib.rs", b"");
    workspace.write("sample/tests/it/main.rs", it_main_rs.as_bytes());
    workspace.write("sample/tests/it/fast.rs", b"#[test]\nfn works() {}\n");
    workspace.write(
        "sample/tests/it/unclassified.rs",
        b"#[test]\nfn untagged() {}\n",
    );
    workspace.write(".config/nextest.toml", nextest_toml.as_bytes());
    workspace
}

#[test]
fn unclassified_it_module_fails_test_tiers_check() {
    let nextest = r#"
[profile.hermetic]
default-filter = "(binary_id(sample::it) & test(/^fast::/))"
[profile.browser]
default-filter = "none()"
[profile.container]
default-filter = "none()"
[profile.heavy]
default-filter = "none()"
[profile.t2]
default-filter = "kind(lib) | (binary_id(sample::it) & test(/^fast::/))"
[profile.smoke]
default-filter = "none()"
[profile.t3]
default-filter = "all()"
"#;
    let workspace = minimal_workspace(nextest, "mod fast;\nmod unclassified;\n");

    let outcome = workspace.xtask(&["test-tiers"]);

    assert_eq!(
        outcome.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        outcome.stdout, outcome.stderr
    );
    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unclassified-it-module",
            "sample::it::unclassified"
        )]
    );
}

#[test]
fn unclassified_standalone_test_binary_fails_and_classified_passes_test_tiers_check() {
    let nextest_missing = r#"
[profile.hermetic]
default-filter = "(binary_id(sample::it) & test(/^fast::/))"
[profile.browser]
default-filter = "none()"
[profile.container]
default-filter = "none()"
[profile.heavy]
default-filter = "none()"
[profile.t2]
default-filter = "kind(lib) | (binary_id(sample::it) & test(/^fast::/))"
[profile.smoke]
default-filter = "none()"
[profile.t3]
default-filter = "all()"
"#;
    let workspace = minimal_workspace(nextest_missing, "mod fast;\n");
    workspace.write("sample/tests/standalone.rs", b"#[test]\nfn solo() {}\n");

    let missing = workspace.xtask(&["test-tiers"]);
    assert_eq!(
        missing.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        missing.stdout, missing.stderr
    );
    assert_eq!(
        missing.findings(),
        vec![finding("unclassified-it-module", "sample::standalone")]
    );

    let nextest_classified = r#"
[profile.hermetic]
default-filter = "(binary_id(sample::it) & test(/^fast::/)) | binary_id(sample::standalone)"
[profile.browser]
default-filter = "none()"
[profile.container]
default-filter = "none()"
[profile.heavy]
default-filter = "none()"
[profile.t2]
default-filter = "kind(lib) | (binary_id(sample::it) & test(/^fast::/)) | binary_id(sample::standalone)"
[profile.smoke]
default-filter = "none()"
[profile.t3]
default-filter = "all()"
"#;
    workspace.write(".config/nextest.toml", nextest_classified.as_bytes());
    let passing = workspace.xtask(&["test-tiers"]);
    assert_eq!(
        passing.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        passing.stdout, passing.stderr
    );
    assert_eq!(passing.findings(), vec![]);
}

#[test]
fn overlapping_it_module_fails_test_tiers_check() {
    let nextest = r#"
[profile.hermetic]
default-filter = "(binary_id(sample::it) & test(/^fast::/))"
[profile.browser]
default-filter = "(binary_id(sample::it) & test(/^fast::/))"
[profile.container]
default-filter = "none()"
[profile.heavy]
default-filter = "none()"
[profile.t2]
default-filter = "kind(lib) | (binary_id(sample::it) & test(/^fast::/))"
[profile.smoke]
default-filter = "none()"
[profile.t3]
default-filter = "all()"
"#;
    let workspace = minimal_workspace(nextest, "mod fast;\n");

    let outcome = workspace.xtask(&["test-tiers"]);

    assert_eq!(
        outcome.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        outcome.stdout, outcome.stderr
    );
    assert_eq!(
        outcome.findings(),
        vec![finding("overlapping-it-module", "sample::it::fast")]
    );
}

#[test]
fn unlisted_doctest_crate_fails_test_tiers_check() {
    let nextest = r#"
[profile.hermetic]
default-filter = "(binary_id(sample::it) & test(/^fast::/))"
[profile.browser]
default-filter = "none()"
[profile.container]
default-filter = "none()"
[profile.heavy]
default-filter = "none()"
[profile.t2]
default-filter = "kind(lib) | (binary_id(sample::it) & test(/^fast::/))"
[profile.smoke]
default-filter = "none()"
[profile.t3]
default-filter = "all()"
"#;
    let workspace = minimal_workspace(nextest, "mod fast;\n");
    workspace.write(
        "ci/just/test.just",
        b"_test-doctests *packages:\n    #!/usr/bin/env bash\n    doctest_crates=()\n",
    );
    workspace.write(
        "sample/src/lib.rs",
        b"/// Example:\n/// ```\n/// assert_eq!(1 + 1, 2);\n/// ```\npub fn add() -> usize { 2 }\n",
    );

    let outcome = workspace.xtask(&["test-tiers"]);

    assert_eq!(
        outcome.code, 1,
        "stdout:\n{}\nstderr:\n{}",
        outcome.stdout, outcome.stderr
    );
    assert_eq!(
        outcome.findings(),
        vec![finding("unlisted-doctest-crate", "sample")]
    );
}

#[test]
fn listed_doctest_crate_and_text_only_fence_pass_test_tiers_check() {
    let nextest = r#"
[profile.hermetic]
default-filter = "(binary_id(sample::it) & test(/^fast::/))"
[profile.browser]
default-filter = "none()"
[profile.container]
default-filter = "none()"
[profile.heavy]
default-filter = "none()"
[profile.t2]
default-filter = "kind(lib) | (binary_id(sample::it) & test(/^fast::/))"
[profile.smoke]
default-filter = "none()"
[profile.t3]
default-filter = "all()"
"#;
    let workspace = minimal_workspace(nextest, "mod fast;\n");
    workspace.write(
        "Cargo.toml",
        b"[workspace]\nmembers = [\"sample\", \"textonly\"]\nresolver = \"3\"\n",
    );
    workspace.write(
        "textonly/Cargo.toml",
        b"[package]\nname = \"textonly\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n",
    );
    workspace.write(
        "textonly/src/lib.rs",
        b"/// Diagram:\n/// ```text\n/// a -> b\n/// ```\npub fn diagram() {}\n",
    );
    workspace.write(
        "ci/just/test.just",
        b"_test-doctests *packages:\n    #!/usr/bin/env bash\n    doctest_crates=(sample)\n",
    );
    workspace.write(
        "sample/src/lib.rs",
        b"/// Example:\n/// ```rust\n/// assert_eq!(1 + 1, 2);\n/// ```\npub fn add() -> usize { 2 }\n",
    );

    let outcome = workspace.xtask(&["test-tiers"]);

    assert_eq!(
        outcome.code, 0,
        "stdout:\n{}\nstderr:\n{}",
        outcome.stdout, outcome.stderr
    );
}

#[test]
fn test_tiers_rust_only_succeeds_without_node_modules_even_with_vitest_config() {
    let nextest = r#"
[profile.hermetic]
default-filter = "(binary_id(sample::it) & test(/^alpha::/))"
[profile.browser]
default-filter = "none()"
[profile.container]
default-filter = "none()"
[profile.heavy]
default-filter = "none()"
[profile.t2]
default-filter = "kind(lib) | (binary_id(sample::it) & test(/^alpha::/))"
[profile.smoke]
default-filter = "none()"
[profile.t3]
default-filter = "all()"
"#;
    let workspace = minimal_workspace(nextest, "mod alpha;\n");
    workspace.write("vitest.config.ts", b"export default {};\n");
    assert!(!workspace.path().join("node_modules").exists());

    let outcome = workspace.xtask(&["test-tiers", "--rust-only"]);

    assert_eq!(
        outcome.code, 0,
        "xtask test-tiers --rust-only should skip Vitest without node_modules:\nstdout:\n{}\nstderr:\n{}",
        outcome.stdout, outcome.stderr
    );
}

#[test]
fn repository_test_tiers_and_nextest_profiles_pass_and_parse() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root");

    let xtask = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root)
        .arg("test-tiers")
        .output()
        .expect("running xtask test-tiers");
    assert!(
        xtask.status.success(),
        "xtask test-tiers failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&xtask.stdout),
        String::from_utf8_lossy(&xtask.stderr)
    );
}

struct PrebuiltNextestMetadata {
    binaries_metadata: PathBuf,
    cargo_metadata: PathBuf,
    target_dir_remap: Option<PathBuf>,
}

/// Returns prebuilt `(binaries-metadata.json, cargo-metadata.json)` (and any
/// target-dir remap) when the enclosing gate exported them and the binaries
/// metadata includes `package`.
fn prebuilt_nextest_metadata_for(package: &str) -> Option<PrebuiltNextestMetadata> {
    let binaries_metadata = PathBuf::from(std::env::var_os(
        "GOODFETCH_GATE_RUNTIME_NEXTEST_BINARIES_METADATA",
    )?);
    let cargo_metadata = PathBuf::from(std::env::var_os(
        "GOODFETCH_GATE_RUNTIME_NEXTEST_CARGO_METADATA",
    )?);
    if !binaries_metadata.is_file() || !cargo_metadata.is_file() {
        return None;
    }
    let raw = std::fs::read_to_string(&binaries_metadata).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let binaries = parsed.get("rust-binaries")?.as_object()?;
    let pkg_prefix = format!("{package}::");
    let covers_package = binaries
        .keys()
        .any(|id| id == package || id.starts_with(&pkg_prefix));
    let target_dir_remap = std::env::var_os("GOODFETCH_GATE_RUNTIME_NEXTEST_TARGET_DIR_REMAP")
        .filter(|val| !val.is_empty())
        .map(PathBuf::from);
    covers_package.then_some(PrebuiltNextestMetadata {
        binaries_metadata,
        cargo_metadata,
        target_dir_remap,
    })
}

/// Extracts only the `package`'s sections from `cargo nextest list` plain-text
/// output (`<binary-id>:` headers followed by indented test names).
fn filter_nextest_list_for_package(stdout: &str, package: &str) -> String {
    let pkg_prefix = format!("{package}::");
    let mut out = String::new();
    let mut in_package = false;
    for line in stdout.lines() {
        if !line.starts_with(char::is_whitespace) {
            let binary_id = line.trim().trim_end_matches(':');
            in_package = binary_id == package || binary_id.starts_with(&pkg_prefix);
        }
        if in_package {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

fn assert_nextest_profile_list(
    repo_root: &Path,
    prebuilt: Option<&PrebuiltNextestMetadata>,
    scratch: Option<&Path>,
    profile: &str,
    package: &str,
    expected_substring: Option<&str>,
) -> Result<(), String> {
    let output = if let Some(meta) = prebuilt {
        let mut cmd = goodfetch_test_support::child_cargo::command("cargo");
        cmd.current_dir(repo_root)
            .env("GOODFETCH_TEST_TOOLS", "")
            .env("NEXTEST_NO_PAGER", "1")
            .args(["nextest", "list", "--no-pager", "--binaries-metadata"])
            .arg(&meta.binaries_metadata)
            .arg("--cargo-metadata")
            .arg(&meta.cargo_metadata)
            .arg("--workspace-remap")
            .arg(repo_root);
        if let Some(target_dir_remap) = &meta.target_dir_remap {
            cmd.arg("--target-dir-remap").arg(target_dir_remap);
        }
        cmd.args(["-P", profile]).output().map_err(|e| {
            format!("running cargo nextest list --binaries-metadata -P {profile}: {e}")
        })?
    } else {
        let target_dir = scratch.expect("fallback nextest list requires a scratch target dir");
        goodfetch_test_support::child_cargo::command_with_target_dir("cargo", target_dir)
            .current_dir(repo_root)
            .env("GOODFETCH_TEST_TOOLS", "")
            .env("NEXTEST_NO_PAGER", "1")
            .args([
                "nextest",
                "list",
                "--no-pager",
                "--cargo-quiet",
                "-P",
                profile,
                "-p",
                package,
            ])
            .output()
            .map_err(|e| format!("running cargo nextest list -P {profile} -p {package}: {e}"))?
    };
    if !output.status.success() {
        return Err(format!(
            "cargo nextest list -P {profile} -p {package} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let raw_stdout = String::from_utf8_lossy(&output.stdout);
    let stdout = filter_nextest_list_for_package(&raw_stdout, package);
    match expected_substring {
        Some(substr) if !stdout.contains(substr) => Err(format!(
            "expected `{substr}` in `cargo nextest list -P {profile} -p {package}`:\n{stdout}"
        )),
        None if stdout.contains("test_tiers::") => Err(format!(
            "did not expect `test_tiers::` in `cargo nextest list -P {profile} -p {package}`:\n{stdout}"
        )),
        _ => Ok(()),
    }
}

#[rstest::rstest]
#[case::xtask_profiles(
    "xtask",
    &[
        ("hermetic", Some("test_tiers::")),
        ("container", Some("release_oci_helm::")),
        ("heavy", Some("codegen::")),
        ("browser", None),
        ("t2", Some("test_tiers::")),
        ("smoke", None),
        ("t3", Some("test_tiers::")),
    ],
)]
#[case::heavy_counted_work(
    "goodfetch-counted-work",
    &[("heavy", Some("compile_fail::"))],
)]
#[case::standalone_hermetic_filter_broker(
    "goodfetch-filter-broker",
    &[
        ("hermetic", Some("broker_authenticates_attested_goodfetch_caller_and_refuses_others")),
        ("t2", Some("broker_authenticates_attested_goodfetch_caller_and_refuses_others")),
    ],
)]
fn nextest_cost_and_suite_profiles_resolve_expected_tests(
    #[case] package: &str,
    #[case] profiles: &[(&str, Option<&str>)],
) {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root");
    let prebuilt = prebuilt_nextest_metadata_for(package);
    // Share one isolated scratch target dir across every profile checked for
    // `package` so fallback builds compile `package` once instead of once per
    // profile, while still avoiding contention on a shared `.cargo-lock` (#4382).
    let scratch = prebuilt
        .is_none()
        .then(|| tempfile::tempdir().expect("creating isolated nextest scratch dir"));
    let mut failures = Vec::new();
    for &(profile, expected_substring) in profiles {
        if let Err(err) = assert_nextest_profile_list(
            repo_root,
            prebuilt.as_ref(),
            scratch.as_ref().map(tempfile::TempDir::path),
            profile,
            package,
            expected_substring,
        ) {
            failures.push(format!("[{profile}] {err}"));
        }
    }
    assert!(
        failures.is_empty(),
        "nextest profile list checks failed for `{package}`:\n{}",
        failures.join("\n\n")
    );
}

#[test]
fn test_slice_dry_run_resolves_foxhound_ts_hermetic_command() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root");
    let slice = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root)
        .args([
            "test-slice",
            "--dry-run",
            "--product",
            "foxhound",
            "--surface",
            "sdk-ts",
            "--cost",
            "hermetic",
        ])
        .output()
        .expect("running xtask test-slice --dry-run");
    assert!(
        slice.status.success(),
        "xtask test-slice failed:\nstderr:\n{}",
        String::from_utf8_lossy(&slice.stderr)
    );
    let slice_out = String::from_utf8_lossy(&slice.stdout);
    assert!(
        slice_out.contains(
            "vitest\tpnpm exec vitest run --tags-filter=!browser && !container && !registry sdks/typescript/foxhound"
        ),
        "unexpected test-slice output:\n{slice_out}"
    );
}

#[test]
fn test_slice_conformance_dry_run_resolves_nextest_conformance_command() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root");
    let conf = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root)
        .args([
            "test-slice",
            "--conformance",
            "--dry-run",
            "--cost",
            "hermetic",
            "--surface",
            "cli",
        ])
        .output()
        .expect("running xtask test-slice --conformance --dry-run");
    assert!(
        conf.status.success(),
        "xtask test-slice --conformance failed:\nstderr:\n{}",
        String::from_utf8_lossy(&conf.stderr)
    );
    let conf_out = String::from_utf8_lossy(&conf.stdout);
    assert!(
        conf_out.contains("nextest\tcargo nextest run -P hermetic -p goodfetch-conformance"),
        "unexpected conformance slice output:\n{conf_out}"
    );
    assert!(
        conf_out.contains(
            "(package(goodfetch-conformance) | (package(goodfetch-foxhound) & test(/client_conformance/)))"
        ),
        "expected scoped goodfetch-foxhound client_conformance filter:\n{conf_out}"
    );

    let full_conf = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root)
        .args(["test-slice", "--conformance", "--dry-run"])
        .output()
        .expect("running xtask test-slice --conformance --dry-run");
    assert!(
        full_conf.status.success(),
        "xtask test-slice --conformance failed:\nstderr:\n{}",
        String::from_utf8_lossy(&full_conf.stderr)
    );
    let full_out = String::from_utf8_lossy(&full_conf.stdout);
    assert!(
        full_out.contains("vitest\tpnpm exec vitest run conformance/mcp/tests"),
        "expected unfiltered MCP Vitest invocation:\n{full_out}"
    );
    assert!(
        full_out.contains(
            "vitest\tpnpm exec vitest run --tags-filter=client_case/* sdks/typescript/collie"
        ),
        "expected tagged TS SDK conformance invocation:\n{full_out}"
    );
    assert!(
        full_out.contains("pytest\tuv run pytest conformance/mcp/python"),
        "expected unfiltered MCP pytest invocation:\n{full_out}"
    );
    assert!(
        full_out.contains("pytest\tuv run pytest -m client_case sdks/python/collie"),
        "expected marked Python SDK conformance invocation:\n{full_out}"
    );
}

#[test]
fn journeys_select_test_flag_resolves_single_variant_filter() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root");
    let journey = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(repo_root)
        .args([
            "journeys",
            "select",
            "--test",
            "J-001@cli",
            "--product",
            "collie",
        ])
        .output()
        .expect("running xtask journeys select --test J-001@cli");
    assert!(
        journey.status.success(),
        "xtask journeys select failed:\nstderr:\n{}",
        String::from_utf8_lossy(&journey.stderr)
    );
    let journey_out = String::from_utf8_lossy(&journey.stdout);
    assert!(
        journey_out.contains("journeys::j001::cli"),
        "unexpected journeys select output:\n{journey_out}"
    );
}
