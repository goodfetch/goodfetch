//! Integration tests for `xtask test-seams` (spec `#4190`, `#4223` / `#4225`):
//! proves that adding an unlisted `pub fn *_for_test` seam in a production
//! crate or adding a new `ScriptedBrowsers` / `Launcher::scripted` call fails
//! `just lint`'s test-seams check.

use crate::workspace::{Workspace, finding};

const GUIDE: &str = "docs/testing/dependencies-in-tests.md";
const STAND_IN: &str = "crates/goodfetch-test-support/src/certified_fake_cdp.rs";
const PROD_MASK: &str = "crates/goodfetch-engine/src/mask.rs";

const BASE_GUIDE: &str = "\
## Dependencies in tests

### Governed test-seam allowlist

| Seam | File | Kind | Rationale |
|---|---|---|---|
| `CertifiedFakeCdp` | `crates/goodfetch-test-support/src/certified_fake_cdp.rs` | Certified stand-in | Dual-target CDP stand-in. |
| `write_for_test` | `crates/goodfetch-engine/src/mask.rs` | `#[cfg(test)]` production seam | Panic-interruption test lock. |

### Transitional ScriptedBrowsers freeze list

- `crates/goodfetch-page/tests/it/existing.rs`
";

fn workspace(guide: &str, files: &[(&str, &str)]) -> Workspace {
    let workspace = Workspace::from_fixture("empty");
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
fn allowlisted_seams_and_frozen_files_pass() {
    let workspace = workspace(
        BASE_GUIDE,
        &[(
            "crates/goodfetch-page/tests/it/existing.rs",
            "fn t() { let _ = Launcher::scripted(None); }\n",
        )],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0);
}

#[test]
fn unlisted_pub_for_test_seam_in_production_crate_fails() {
    let workspace = workspace(
        BASE_GUIDE,
        &[
            (
                "crates/goodfetch-page/tests/it/existing.rs",
                "fn t() { let _ = Launcher::scripted(None); }\n",
            ),
            (
                "crates/goodfetch-page/src/extra.rs",
                "pub fn sneak_for_test() {}\n",
            ),
        ],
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
fn new_scripted_browsers_call_outside_freeze_list_fails() {
    let workspace = workspace(
        BASE_GUIDE,
        &[
            (
                "crates/goodfetch-page/tests/it/existing.rs",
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
        vec![finding(
            "frozen-scripted-browsers",
            "crates/goodfetch-page/tests/it/new_test.rs"
        )]
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn stale_transitional_freeze_entry_fails_so_migration_locks_in() {
    let workspace = workspace(
        BASE_GUIDE,
        &[(
            "crates/goodfetch-page/tests/it/existing.rs",
            "fn t() { /* migrated to real Chromium */ }\n",
        )],
    );

    let outcome = workspace.xtask(&["test-seams"]);

    assert_eq!(
        outcome.findings(),
        vec![finding(
            "stale-scripted-browsers-entry",
            "crates/goodfetch-page/tests/it/existing.rs"
        )]
    );
    assert_eq!(outcome.code, 1);
}
