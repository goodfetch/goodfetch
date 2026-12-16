//! Integration tests for `xtask test-seams` (spec `#4190`, `#4223` / `#4225`):
//! proves that adding an unlisted production `pub fn *_for_test` seam,
//! referencing retired `ScriptedBrowsers` / `Launcher::scripted` /
//! `Launcher::Scripted`, letting a `ci/test-seams.toml` entry go stale, or
//! reintroducing the retired transitional freeze list fails `just lint`'s
//! test-seams check, while `#[cfg(test)]` test-only items are skipped.

use crate::common::workspace::{Workspace, finding};

const MANIFEST: &str = "ci/test-seams.toml";
const GUIDE: &str = "docs/testing/dependencies-in-tests.md";
const STAND_IN: &str = "crates/goodfetch-test-support/src/certified_fake_cdp.rs";
const PROD_MASK: &str = "crates/goodfetch-engine/src/mask.rs";

const BASE_MANIFEST: &str = r#"
[[seam]]
seam = "CertifiedFakeCdp"
file = "crates/goodfetch-test-support/src/certified_fake_cdp.rs"
kind = "certified-stand-in"
rationale = "Dual-target CDP stand-in."

[[seam]]
seam = "write_for_test"
file = "crates/goodfetch-engine/src/mask.rs"
kind = "cfg-test-seam"
rationale = "Panic-interruption test lock."
"#;

const BASE_GUIDE: &str = "\
## Dependencies in tests

### Governed test-seam allowlist

The canonical allowlist lives in `ci/test-seams.toml`.
";

fn workspace(manifest: &str, guide: &str, files: &[(&str, &str)]) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
    workspace.write(MANIFEST, manifest.as_bytes());
    workspace.write(GUIDE, guide.as_bytes());
    workspace.write(STAND_IN, b"pub struct CertifiedFakeCdp;\n");
    workspace.write(
        PROD_MASK,
        b"pub struct Mask;\nimpl Mask { #[cfg(test)] pub(crate) fn write_for_test(&self) {} }\n",
    );
    for (path, source) in files {
        workspace.write(path, source.as_bytes());
    }
    workspace
}

#[test]
fn allowlisted_seams_pass_with_zero_scripted_usage() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[(
            "crates/goodfetch-page/tests/it/clean.rs",
            "fn t() { /* CertifiedFakeCdp or real Chrome */ }\n",
        )],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn unlisted_pub_for_test_seam_in_production_crate_fails() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[(
            "crates/goodfetch-page/src/extra.rs",
            "pub fn sneak_for_test() {}\n",
        )],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unlisted-test-seam",
            "crates/goodfetch-page/src/extra.rs:1"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn cfg_test_items_and_out_of_line_test_mods_are_ignored() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[
            (
                "crates/goodfetch-page/src/lib.rs",
                r"
#[cfg(test)]
mod out_of_line;

#[cfg(test)]
mod inline_tests {
    pub fn helper_for_test() {}
}

#[cfg(all(test, unix))]
pub fn unix_helper_for_test() {}
",
            ),
            (
                "crates/goodfetch-page/src/out_of_line.rs",
                "pub fn sub_helper_for_test() {}\n",
            ),
        ],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn stale_cfg_test_seam_in_manifest_fails() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[(PROD_MASK, "pub struct Mask;\n")],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "stale-test-seam",
            "crates/goodfetch-engine/src/mask.rs#write_for_test"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn unguarded_for_test_seam_listed_as_cfg_test_fails() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[(
            PROD_MASK,
            "pub struct Mask;\nimpl Mask { pub(crate) fn write_for_test(&self) {} }\n",
        )],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "unlisted-test-seam",
            "crates/goodfetch-engine/src/mask.rs:2"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn any_scripted_browsers_or_launcher_scripted_usage_fails() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[
            (
                "crates/goodfetch-page/tests/it/old_launcher.rs",
                "fn t() { let _ = Launcher::scripted(None); }\n",
            ),
            (
                "crates/goodfetch-page/tests/it/new_test.rs",
                "use goodfetch_page::ScriptedBrowsers;\nfn t(_b: ScriptedBrowsers) {}\n",
            ),
        ],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "forbidden-scripted-browsers",
                "crates/goodfetch-page/tests/it/new_test.rs"
            ),
            finding(
                "forbidden-scripted-browsers",
                "crates/goodfetch-page/tests/it/old_launcher.rs"
            ),
        ]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn reintroducing_transitional_freeze_list_fails() {
    let guide_with_freeze = format!(
        "{BASE_GUIDE}\n### Transitional ScriptedBrowsers freeze list\n\n- `crates/goodfetch-page/tests/it/existing.rs`\n"
    );
    let workspace = workspace(BASE_MANIFEST, &guide_with_freeze, &[]);

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("retired-scripted-browsers-freeze-list", GUIDE)]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn pub_trait_and_trait_impl_for_test_seams_fail_and_file_cfg_test_is_skipped() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[
            (
                "crates/goodfetch-engine/src/trait_seam.rs",
                "pub trait Backdoor {\n    fn bypass_for_test(&self);\n}\n",
            ),
            (
                "crates/goodfetch-engine/src/trait_impl_seam.rs",
                "trait Internal { fn hidden_for_test(&self); }\nstruct S;\nimpl Internal for S {\n    fn hidden_for_test(&self) {}\n}\n",
            ),
            (
                "crates/goodfetch-engine/src/only_tests.rs",
                "#![cfg(test)]\npub fn helper_for_test() {}\n",
            ),
        ],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(
        outcome.findings(),
        vec![
            finding(
                "unlisted-test-seam",
                "crates/goodfetch-engine/src/trait_impl_seam.rs:4"
            ),
            finding(
                "unlisted-test-seam",
                "crates/goodfetch-engine/src/trait_seam.rs:2"
            ),
        ]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn scripted_token_after_url_literal_fails_and_block_comment_is_ignored() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[
            (
                "crates/goodfetch-page/tests/it/url_and_scripted.rs",
                "fn t() { let _ = (\"https://example.com\", Launcher::scripted(None)); }\n",
            ),
            (
                "crates/goodfetch-page/tests/it/comment_only.rs",
                "/* ScriptedBrowsers and Launcher::scripted */\nfn t() {}\n",
            ),
        ],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "forbidden-scripted-browsers",
            "crates/goodfetch-page/tests/it/url_and_scripted.rs"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn pre_push_static_reports_debt_ratchets_and_test_seams_findings() {
    let workspace = workspace(
        BASE_MANIFEST,
        BASE_GUIDE,
        &[
            ("ci/debt-ratchets.toml", "version = 1\n"),
            (
                "crates/goodfetch-page/src/extra.rs",
                "#![expect(clippy::disallowed_methods, reason = \"unlisted\")]\npub fn sneak_for_test() {}\n",
            ),
        ],
    );

    let outcome = workspace.xtask(&["pre-push-static"]);

    assert_eq!(outcome.code, 1);
    let findings = outcome.findings();
    assert!(
        findings.contains(&finding(
            "debt-ratchet-grown",
            "goodfetch-page/blanket_disallowed_expects"
        )),
        "expected debt-ratchets finding from pre-push-static, got: {findings:?}\nstdout:\n{}\nstderr:\n{}",
        outcome.stdout,
        outcome.stderr
    );
    assert!(
        findings.contains(&finding(
            "unlisted-test-seam",
            "crates/goodfetch-page/src/extra.rs:2"
        )),
        "expected test-seams finding from pre-push-static, got: {findings:?}\nstdout:\n{}\nstderr:\n{}",
        outcome.stdout,
        outcome.stderr
    );
}
