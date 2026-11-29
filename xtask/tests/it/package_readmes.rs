//! Published Collie package READMEs and install pages:
//! - every Collie package README opens with "Goodfetch Collie" and its
//!   glossary sentence, gives an install line and a runnable docs sample, and
//!   never leads with stealth, blocks or access (ADRs 0090, 0097);
//! - Collie client package READMEs state when to install them directly;
//! - install pages read measured download sizes from release artifacts at
//!   build time rather than quoting ceilings (ADR 0097).
//!
//! Covers: story:11-279, story:11-287

use std::path::Path;

use rstest::rstest;
use serde_json::{Value, json};

use crate::workspace::{Workspace, finding};

const COLLIE_PACKAGE_READMES: [(&str, &str); 11] = [
    (
        "crates/goodfetch-collie/README.md",
        "crates/goodfetch-collie/Cargo.toml",
    ),
    (
        "crates/goodfetch-collie-client/README.md",
        "crates/goodfetch-collie-client/Cargo.toml",
    ),
    (
        "sdks/typescript/collie/README.md",
        "sdks/typescript/collie/package.json",
    ),
    (
        "sdks/typescript/collie-client/README.md",
        "sdks/typescript/collie-client/package.json",
    ),
    (
        "sdks/python/collie/README.md",
        "sdks/python/collie/pyproject.toml",
    ),
    (
        "sdks/python/collie-client/README.md",
        "sdks/python/collie-client/pyproject.toml",
    ),
    (
        "adapters/collie/ai-sdk/README.md",
        "adapters/collie/ai-sdk/package.json",
    ),
    (
        "adapters/collie/langchain/README.md",
        "adapters/collie/langchain/package.json",
    ),
    (
        "adapters/collie/mastra/README.md",
        "adapters/collie/mastra/package.json",
    ),
    (
        "integrations/collie/n8n/README.md",
        "integrations/collie/n8n/package.json",
    ),
    (
        "integrations/collie/activepieces/README.md",
        "integrations/collie/activepieces/package.json",
    ),
];

const COLLIE_CLIENT_READMES: [&str; 3] = [
    "crates/goodfetch-collie-client/README.md",
    "sdks/typescript/collie-client/README.md",
    "sdks/python/collie-client/README.md",
];

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root")
}

#[rstest]
#[case::stealth("Goodfetch Collie brings stealth browser automation.\n")]
#[case::access("Goodfetch Collie gives reliable access to any website.\n")]
#[case::blocks("Goodfetch Collie avoids blocks on every site.\n")]
#[case::anti_bot("Goodfetch Collie defeats anti-bot defenses.\n")]
fn readme_opening_leading_with_stealth_or_access_fails_wording(#[case] opening_line: &str) {
    let workspace = Workspace::from_fixture("wording");
    let content = format!("# @goodfetch/collie\n\n{opening_line}");
    workspace.write("sdks/typescript/collie/README.md", content.as_bytes());

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("wording", "sdks/typescript/collie/README.md:3")],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn stealth_in_later_section_of_readme_passes_wording() {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(
        "sdks/typescript/collie/README.md",
        b"# @goodfetch/collie\n\nGoodfetch Collie drives one browser page at a time.\n\n## Capabilities\n\nStealth settings follow ADR 0035.\n",
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn collie_package_readmes_are_true_and_extract_runnable_samples() {
    let root = repo_root();
    let workspace = Workspace::from_fixture("wording");

    for (readme_rel, manifest_rel) in COLLIE_PACKAGE_READMES {
        let readme_path = root.join(readme_rel);
        let text = std::fs::read_to_string(&readme_path)
            .unwrap_or_else(|error| panic!("reading {}: {error}", readme_path.display()));
        let opening = text.split("\n## ").next().unwrap_or(&text);
        assert!(
            opening.contains("Goodfetch Collie"),
            "{readme_rel} opening must use first-mention name \"Goodfetch Collie\""
        );
        assert!(
            opening.contains("drives one browser page at a time"),
            "{readme_rel} opening must include the glossary sentence"
        );
        assert!(
            text.contains("https://goodfetch.dev/docs/collie/")
                && text.contains("https://goodfetch.dev/docs/"),
            "{readme_rel} must link to Collie's docs and the chooser"
        );
        workspace.write(readme_rel, text.as_bytes());
        let manifest_text = std::fs::read(root.join(manifest_rel))
            .unwrap_or_else(|error| panic!("reading {manifest_rel}: {error}"));
        workspace.write(manifest_rel, &manifest_text);
    }

    for client_readme in COLLIE_CLIENT_READMES {
        let text = std::fs::read_to_string(root.join(client_readme)).expect("client readme");
        let lower = text.to_ascii_lowercase();
        assert!(
            lower.contains("library") && lower.contains("both products"),
            "{client_readme} must state that a program installs a Product's package and only a library serving both Products installs the client package directly"
        );
    }

    let wording = workspace.xtask(&["wording"]);
    assert_eq!(wording.code, 0, "wording failed:\n{}", wording.stderr);

    let extracted = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(
        extracted.code, 0,
        "docs-samples extract failed:\n{}",
        extracted.stderr
    );
    let manifest: Value =
        serde_json::from_str(&workspace.read_text("target/docs-samples/manifest.json"))
            .expect("valid manifest.json");
    let samples = manifest["samples"]
        .as_array()
        .expect("samples array in manifest.json");
    for (readme_rel, _) in COLLIE_PACKAGE_READMES {
        let has_runnable = samples.iter().any(|sample| {
            sample["page"] == readme_rel
                && sample["rendering"] == "collie"
                && sample["product"] == "collie"
                && sample["check"] == "run"
        });
        assert!(
            has_runnable,
            "{readme_rel} must have at least one runnable Collie docs sample"
        );
    }
}

#[test]
fn install_page_reads_measured_download_sizes_from_release_artifacts() {
    let root = repo_root();
    let install_text =
        std::fs::read_to_string(root.join("docs/install.md")).expect("reading docs/install.md");
    assert!(
        install_text.contains("{/* release-sizes */}"),
        "docs/install.md must use the {{/* release-sizes */}} directive rather than typed figures"
    );

    let workspace = Workspace::from_fixture("docs-site");
    workspace.write("docs/install.md", install_text.as_bytes());
    let report = json!({
        "tree": "0000000000000000000000000000000000000000",
        "profile": "release",
        "files": [
            {
                "product": "collie",
                "kind": "release-archive",
                "target": "x86_64-unknown-linux-musl",
                "name": "goodfetch-collie-x86_64-unknown-linux-musl.tar.xz",
                "bytes": 31_450_000u64
            },
            {
                "product": "collie",
                "kind": "release-archive",
                "target": "aarch64-apple-darwin",
                "name": "goodfetch-collie-aarch64-apple-darwin.tar.xz",
                "bytes": 29_120_000u64
            },
            {
                "product": "foxhound",
                "kind": "release-archive",
                "target": "x86_64-unknown-linux-musl",
                "name": "goodfetch-foxhound-x86_64-unknown-linux-musl.tar.xz",
                "bytes": 44_000_000u64
            }
        ]
    });
    workspace.write(
        "target/release-sizes.json",
        serde_json::to_string_pretty(&report)
            .expect("serialize report")
            .as_bytes(),
    );

    let outcome = workspace.xtask(&["docs-site", "render"]);
    assert_eq!(
        outcome.code, 0,
        "docs-site render failed:\n{}",
        outcome.stderr
    );

    let rendered = workspace.read_text("target/docs-site/source/docs/collie/install.md");
    assert!(
        rendered.contains("goodfetch-collie-x86_64-unknown-linux-musl.tar.xz")
            && rendered.contains("31.45 MB"),
        "rendered install page must include measured Collie Linux archive size:\n{rendered}"
    );
    assert!(
        rendered.contains("goodfetch-collie-aarch64-apple-darwin.tar.xz")
            && rendered.contains("29.12 MB"),
        "rendered install page must include measured Collie macOS archive size:\n{rendered}"
    );
    assert!(
        !rendered.contains("goodfetch-foxhound-"),
        "Collie install page must not include Foxhound release artifacts:\n{rendered}"
    );
}
