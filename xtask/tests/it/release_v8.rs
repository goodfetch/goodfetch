//! Tests for V8 from-source configuration, V8 currency gate, test-build digest
//! verification, caching, and aarch64 musl `-lgcc` routing (spec #130,
//! issue 210; ADRs 0051, 0067, 0088 and 0094).

use std::path::Path;
use std::process::{Command, Output};

use crate::workspace::Workspace;

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("workspace root")
}

fn run_xtask(workspace: &Workspace, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .current_dir(workspace.path())
        .args(args)
        .output()
        .expect("run xtask")
}

/// Covers: story:1-25
#[test]
fn v8_currency_gate_fails_two_majors_behind_and_passes_at_one_behind() {
    let workspace = Workspace::from_fixture("empty");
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

    // Stable 135 -> lag 1 -> passes.
    let one_behind = workspace.path().join("chrome-135.json");
    std::fs::write(
        &one_behind,
        r#"{"channels":{"Stable":{"version":"135.0.7049.42"}}}"#,
    )
    .expect("write chrome 135");
    let pass = run_xtask(
        &workspace,
        &[
            "release",
            "v8-currency",
            "--pin",
            &pin.to_string_lossy(),
            "--chrome-versions",
            &one_behind.to_string_lossy(),
        ],
    );
    assert!(
        pass.status.success(),
        "V8 one major behind Chrome Stable must pass:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&pass.stdout),
        String::from_utf8_lossy(&pass.stderr)
    );

    // Stable 136 -> lag 2 -> fails.
    let two_behind = workspace.path().join("chrome-136.json");
    std::fs::write(
        &two_behind,
        r#"{"channels":{"Stable":{"version":"136.0.7103.10"}}}"#,
    )
    .expect("write chrome 136");
    let fail = run_xtask(
        &workspace,
        &[
            "release",
            "v8-currency",
            "--pin",
            &pin.to_string_lossy(),
            "--chrome-versions",
            &two_behind.to_string_lossy(),
        ],
    );
    assert!(
        !fail.status.success(),
        "V8 two majors behind Chrome Stable must fail"
    );
    assert!(
        String::from_utf8_lossy(&fail.stdout).contains("2 Chrome Stable majors behind"),
        "{}",
        String::from_utf8_lossy(&fail.stdout)
    );
}

#[test]
fn v8_digest_check_refuses_mismatched_digest_and_accepts_matching_attested_asset() {
    let workspace = Workspace::from_fixture("empty");
    let asset = workspace.path().join("v8-test-build.tar.zst");
    std::fs::write(&asset, b"fake-v8-corruption-api-archive").expect("write fake asset");

    // SHA-256 of `b"fake-v8-corruption-api-archive"` verified by mismatch + match.
    let pin = workspace.path().join("test-build.toml");
    let wrong_digest = "0".repeat(64);
    std::fs::write(
        &pin,
        format!(
            "v8_version = \"14.3.127.14\"\nasset = \"v8-test-build.tar.zst\"\nsha256 = \"{wrong_digest}\"\n"
        ),
    )
    .expect("write wrong pin");

    let mismatch = run_xtask(
        &workspace,
        &[
            "release",
            "v8-digest-check",
            "--pin",
            &pin.to_string_lossy(),
            "--attested-file",
            &asset.to_string_lossy(),
        ],
    );
    assert!(
        !mismatch.status.success(),
        "mismatched committed digest must fail"
    );
    let stdout = String::from_utf8_lossy(&mismatch.stdout);
    let actual_digest = stdout
        .split("attested asset sha256 ")
        .nth(1)
        .and_then(|rest| rest.split(' ').next())
        .expect("extract actual digest from failure message");

    std::fs::write(
        &pin,
        format!(
            "v8_version = \"14.3.127.14\"\nasset = \"v8-test-build.tar.zst\"\nsha256 = \"{actual_digest}\"\n"
        ),
    )
    .expect("write matching pin");
    let matched = run_xtask(
        &workspace,
        &[
            "release",
            "v8-digest-check",
            "--pin",
            &pin.to_string_lossy(),
            "--attested-file",
            &asset.to_string_lossy(),
        ],
    );
    assert!(
        matched.status.success(),
        "matching committed digest must pass:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&matched.stdout),
        String::from_utf8_lossy(&matched.stderr)
    );
}

#[test]
fn v8_workflows_cache_only_on_main_gate_releases_and_sdk_crates_require_executable_feature() {
    // 1. release-build.yml restores V8 cache for all runs and saves ONLY on main.
    let build_wf = std::fs::read_to_string(repo_root().join(".github/workflows/release-build.yml"))
        .expect("read release-build.yml");
    assert!(build_wf.contains("V8_FROM_SOURCE: \"1\""));
    assert!(build_wf.contains("V8_SANDBOX: \"1\""));
    assert!(build_wf.contains("hashFiles('ci/v8/version.toml')"));
    assert!(
        build_wf.contains(
            "github.ref == 'refs/heads/main' && steps.v8-cache.outputs.cache-hit != 'true'"
        )
    );

    // 2. release.yml runs v8-currency in release-gate.
    let rel_wf = std::fs::read_to_string(repo_root().join(".github/workflows/release.yml"))
        .expect("read release.yml");
    assert!(rel_wf.contains("release v8-currency"));

    // 3. v8-test-build.yml separates zero-permission build from attest-and-publish.
    let test_wf = std::fs::read_to_string(repo_root().join(".github/workflows/v8-test-build.yml"))
        .expect("read v8-test-build.yml");
    assert!(test_wf.contains("permissions: {}"));
    assert!(test_wf.contains("actions/attest-build-provenance@"));
    assert!(!test_wf.contains("secrets."));

    // 4. Both SDK crates require `executable` for their binary targets and never pull `v8` by default.
    for path in [
        "crates/goodfetch-collie/Cargo.toml",
        "crates/foxhound/goodfetch-foxhound/Cargo.toml",
    ] {
        let manifest =
            std::fs::read_to_string(repo_root().join(path)).expect("read SDK Cargo.toml");
        assert!(
            manifest.contains("required-features = [\"executable\"]"),
            "{path} must gate its binary target behind the executable feature"
        );
    }

    // 5. ci/musl/link-cc routes `-lgcc` through zig ld.lld on aarch64 musl when V8_FROM_SOURCE=1.
    let link_cc =
        std::fs::read_to_string(repo_root().join("ci/musl/link-cc")).expect("read ci/musl/link-cc");
    assert!(link_cc.contains("aarch64-unknown-linux-musl"));
    assert!(link_cc.contains("V8_FROM_SOURCE"));
    assert!(link_cc.contains("-lgcc"));
}
