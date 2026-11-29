//! Packaged-crate verification for the Rust SDK crates (ADR 0069; issue 1419).
//!
//! Verifies that `goodfetch-collie-client` and `goodfetch-collie` list their
//! manifests and entry points under `cargo package --list`, and that
//! `goodfetch-collie`'s `[package.metadata.binstall]` names its GitHub Release
//! archive with the expected format and binary path. Temporary consumer builds
//! from `.crate` archives are exercised in
//! `crates/goodfetch-test-support/tests/it/cargo_consumer.rs`.
//!
//! These tests declare no story of their own (issue 1419): they are the
//! crates.io side of `story:11-1`, made tested by the npm install suite.

use goodfetch_test_support::{TestEnv, cargo_command};
use rstest::rstest;

const WORKSPACE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
const COLLIE_MANIFEST: &str = include_str!("../../Cargo.toml");

#[rstest]
#[case::collie_client("goodfetch-collie-client", &["Cargo.toml", "src/lib.rs"])]
#[case::collie("goodfetch-collie", &["Cargo.toml", "src/lib.rs", "src/main.rs", "README.md"])]
fn published_crate_package_list_includes_entry_points(
    #[case] package: &str,
    #[case] required_files: &[&str],
) {
    let env = TestEnv::new();
    let list = cargo_command(&env)
        .current_dir(WORKSPACE_ROOT)
        .args([
            "package",
            "--offline",
            "--no-verify",
            "--allow-dirty",
            "--list",
            "-p",
            package,
        ])
        .output()
        .expect("cargo package --list runs");
    assert!(
        list.status.success(),
        "cargo package --list -p {package} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&list.stdout),
        String::from_utf8_lossy(&list.stderr),
    );
    let listed: Vec<&str> = std::str::from_utf8(&list.stdout)
        .expect("cargo package --list output is UTF-8")
        .lines()
        .collect();
    for file in required_files {
        assert!(
            listed.contains(file),
            "cargo package --list -p {package} omitted {file}"
        );
    }
}

#[test]
fn collie_crate_binstall_metadata_points_at_release_candidate_archive() {
    let parsed: toml::Value =
        toml::from_str(COLLIE_MANIFEST).expect("parse goodfetch-collie Cargo.toml");
    let binstall = &parsed["package"]["metadata"]["binstall"];
    assert_eq!(
        binstall["pkg-url"].as_str(),
        Some("{ repo }/releases/download/v{ version }/{ name }-{ target }.tar.xz"),
    );
    assert_eq!(binstall["pkg-fmt"].as_str(), Some("txz"));
    assert_eq!(binstall["bin-dir"].as_str(), Some("{ bin }{ binary-ext }"));
}
