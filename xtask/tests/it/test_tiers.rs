//! Integration tests for `xtask test-tiers` and `.config/nextest.toml`
//! cost-tier filtersets and suite profiles (spec `#4187`, `#4207`).

use std::path::Path;
use std::process::Command;

use crate::workspace::{Workspace, finding};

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
default-filter = "kind(lib)"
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

    // Verify every cost-tier profile and suite profile parses cleanly under
    // `cargo nextest list` and resolves the expected tests on `xtask` and
    // `goodfetch-counted-work`.
    let cases = [
        ("hermetic", "xtask", Some("test_tiers::")),
        ("container", "xtask", Some("release_oci_helm::")),
        ("heavy", "xtask", Some("codegen::")),
        ("heavy", "goodfetch-counted-work", Some("compile_fail::")),
        ("browser", "xtask", None),
        ("t2", "xtask", Some("test_tiers::")),
        ("smoke", "xtask", None),
        ("t3", "xtask", Some("test_tiers::")),
    ];
    for (profile, package, expected_substring) in cases {
        let output = Command::new("cargo")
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
            .unwrap_or_else(|e| {
                panic!("running cargo nextest list -P {profile} -p {package}: {e}")
            });
        assert!(
            output.status.success(),
            "cargo nextest list -P {profile} -p {package} failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        match expected_substring {
            Some(substr) => assert!(
                stdout.contains(substr),
                "expected `{substr}` in `cargo nextest list -P {profile} -p {package}`:\n{stdout}"
            ),
            None => assert!(
                !stdout.contains("test_tiers::"),
                "did not expect `test_tiers::` in `cargo nextest list -P {profile} -p {package}`:\n{stdout}"
            ),
        }
    }
}

#[test]
fn test_slice_and_journeys_aligned_flags_resolve_expected_commands() {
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
        slice_out.contains("vitest\tpnpm exec vitest run --project unit sdks/typescript/foxhound"),
        "unexpected test-slice output:\n{slice_out}"
    );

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
