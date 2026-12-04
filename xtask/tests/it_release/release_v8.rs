//! Tests for V8 currency gate and test-build digest verification tooling
//! (spec #130, issue 210; ADRs 0051, 0067, 0088 and 0094).

use std::path::Path;

use rstest::rstest;

use crate::common::workspace::Workspace;

/// Independent SHA-256 of `b"fake-v8-corruption-api-archive"`.
const FAKE_ARCHIVE_BYTES: &[u8] = b"fake-v8-corruption-api-archive";
const FAKE_ARCHIVE_SHA256: &str =
    "241e2c1a0c810f3b870ee7f2d378d9fbd68f82ad97c27a291992d33554a591df";

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

fn write_version_pin(workspace: &Workspace) -> std::path::PathBuf {
    let pin = workspace.path().join("v8-pin.toml");
    std::fs::write(
        &pin,
        r#"
v8_crate_version = "134.0.0"
v8_version = "13.4.114.21"
chrome_major = 134
from_source = true
sandbox = true
"#,
    )
    .expect("write v8 pin");
    pin
}

/// Covers: story:1-25
#[test]
fn v8_currency_gate_passes_at_one_major_behind() {
    let workspace = Workspace::from_fixture("empty");
    let pin = write_version_pin(&workspace);
    let one_behind = workspace.path().join("chrome-135.json");
    std::fs::write(
        &one_behind,
        r#"{"channels":{"Stable":{"version":"135.0.7049.42"}}}"#,
    )
    .expect("write chrome 135");

    let outcome = workspace.xtask(&[
        "release",
        "v8-currency",
        "--pin",
        &pin.to_string_lossy(),
        "--chrome-versions",
        &one_behind.to_string_lossy(),
    ]);

    assert_eq!(
        outcome.code, 0,
        "V8 one major behind Chrome Stable must pass:\nstdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
}

/// Covers: story:1-25
#[test]
fn v8_currency_gate_fails_at_two_majors_behind() {
    let workspace = Workspace::from_fixture("empty");
    let pin = write_version_pin(&workspace);
    let two_behind = workspace.path().join("chrome-136.json");
    std::fs::write(
        &two_behind,
        r#"{"channels":{"Stable":{"version":"136.0.7103.10"}}}"#,
    )
    .expect("write chrome 136");

    let outcome = workspace.xtask(&[
        "release",
        "v8-currency",
        "--pin",
        &pin.to_string_lossy(),
        "--chrome-versions",
        &two_behind.to_string_lossy(),
    ]);

    assert_ne!(
        outcome.code, 0,
        "V8 two majors behind Chrome Stable must fail"
    );
    assert!(
        outcome.stdout.contains("2 Chrome Stable majors behind"),
        "{}",
        outcome.stdout
    );
}

#[test]
fn v8_digest_check_refuses_mismatched_digest() {
    let workspace = Workspace::from_fixture("empty");
    let asset = workspace.path().join("v8-test-build.tar.zst");
    std::fs::write(&asset, FAKE_ARCHIVE_BYTES).expect("write fake asset");
    let pin = workspace.path().join("test-build.toml");
    let wrong_digest = "0".repeat(64);
    std::fs::write(
        &pin,
        format!(
            "v8_version = \"15.6.100.0\"\nasset = \"v8-test-build.tar.zst\"\nsha256 = \"{wrong_digest}\"\n"
        ),
    )
    .expect("write wrong pin");

    let outcome = workspace.xtask(&[
        "release",
        "v8-digest-check",
        "--pin",
        &pin.to_string_lossy(),
        "--attested-file",
        &asset.to_string_lossy(),
    ]);

    assert_ne!(outcome.code, 0, "mismatched committed digest must fail");
    assert!(
        outcome.stdout.contains(FAKE_ARCHIVE_SHA256),
        "failure output should report the computed asset digest:\n{}",
        outcome.stdout
    );
}

#[test]
fn v8_digest_check_accepts_matching_attested_asset() {
    let workspace = Workspace::from_fixture("empty");
    let asset = workspace.path().join("v8-test-build.tar.zst");
    std::fs::write(&asset, FAKE_ARCHIVE_BYTES).expect("write fake asset");
    let pin = workspace.path().join("test-build.toml");
    std::fs::write(
        &pin,
        format!(
            "v8_version = \"15.6.100.0\"\nasset = \"v8-test-build.tar.zst\"\nsha256 = \"{FAKE_ARCHIVE_SHA256}\"\n"
        ),
    )
    .expect("write matching pin");

    let outcome = workspace.xtask(&[
        "release",
        "v8-digest-check",
        "--pin",
        &pin.to_string_lossy(),
        "--attested-file",
        &asset.to_string_lossy(),
    ]);

    assert_eq!(
        outcome.code, 0,
        "matching committed digest must pass:\nstdout: {}\nstderr: {}",
        outcome.stdout, outcome.stderr
    );
}

#[test]
fn v8_digest_check_requires_attested_source_argument() {
    let workspace = Workspace::from_fixture("empty");
    let pin = workspace.path().join("test-build.toml");
    std::fs::write(
        &pin,
        format!(
            "v8_version = \"15.6.100.0\"\nasset = \"v8-test-build.tar.zst\"\nsha256 = \"{FAKE_ARCHIVE_SHA256}\"\n"
        ),
    )
    .expect("write pin");

    let outcome = workspace.xtask(&[
        "release",
        "v8-digest-check",
        "--pin",
        &pin.to_string_lossy(),
    ]);

    assert_ne!(
        outcome.code, 0,
        "clap group must reject invoking v8-digest-check without --attested-digest or --attested-file"
    );
}

#[rstest]
#[case::collie("crates/goodfetch-collie/Cargo.toml")]
#[case::foxhound("crates/foxhound/goodfetch-foxhound/Cargo.toml")]
fn sdk_crates_require_executable_feature_for_binary_targets(#[case] path: &str) {
    let manifest = std::fs::read_to_string(repo_root().join(path)).expect("read SDK Cargo.toml");

    assert!(
        manifest.contains("required-features = [\"executable\"]"),
        "{path} must gate its binary target behind the executable feature"
    );
}
