//! Published Collie package READMEs and install pages:
//! - every Collie package README opens with "Goodfetch Collie" and its
//!   glossary sentence, gives an install line and a runnable docs sample, and
//!   never leads with stealth, blocks or access (ADRs 0090, 0097);
//! - Collie client package READMEs state when to install them directly;
//! - install pages read measured download sizes from release artifacts at
//!   build time rather than quoting ceilings (ADR 0097).
//!
//! Covers: story:11-279, story:11-287

use std::ffi::OsStr;

use rstest::rstest;
use serde_json::{Value, json};

use crate::common::workspace::{Workspace, finding, repo_root};

#[rstest]
#[case::stealth("Goodfetch Collie brings stealth browser automation.\n")]
#[case::unblock("Goodfetch Collie unblocks every site automatically.\n")]
#[case::circumvent("Goodfetch Collie circumvents site defenses.\n")]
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

#[rstest]
#[case::npm_stealth(
    "sdks/typescript/collie/package.json",
    r#"{"name": "@goodfetch/collie", "description": "Goodfetch Collie with stealth automation."}"#,
    "sdks/typescript/collie/package.json#/description"
)]
#[case::cargo_evade(
    "crates/goodfetch-collie/Cargo.toml",
    "[package]\nname = \"goodfetch-collie\"\ndescription = \"Goodfetch Collie evades site checks.\"\n",
    "crates/goodfetch-collie/Cargo.toml#/package/description"
)]
#[case::pyproject_anti_bot(
    "sdks/python/collie/pyproject.toml",
    "[project]\nname = \"goodfetch-collie\"\ndescription = \"Goodfetch Collie beats anti-bot systems.\"\n",
    "sdks/python/collie/pyproject.toml#/project/description"
)]
fn published_manifest_description_leading_with_stealth_or_access_fails_wording(
    #[case] manifest_rel: &str,
    #[case] content: &str,
    #[case] expected_subject: &str,
) {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(manifest_rel, content.as_bytes());

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("wording", expected_subject)],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn opening_with_ordinary_access_blocks_or_challenge_words_passes_wording() {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(
        "sdks/typescript/collie/README.md",
        b"# @goodfetch/collie\n\nGoodfetch Collie manages access, blocks, blocked runs, and challenge events.\n",
    );
    workspace.write(
        "crates/goodfetch-collie/Cargo.toml",
        b"[package]\nname = \"goodfetch-collie\"\ndescription = \"Goodfetch Collie reports access and challenge states.\"\n",
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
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
fn opening_lead_ignores_sentence_breaks_and_mismatched_fences() {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(
        "sdks/typescript/collie/README.md",
        concat!(
            "# @goodfetch/collie\n\n",
            "Goodfetch Collie drives one browser page at a time; anti.\n\n",
            "Bot examples stay outside the lead.\n\n",
            "````md\n",
            "```\n",
            "## Not a real heading\n",
            "```\n",
            "````\n\n",
            "## Capabilities\n\n",
            "Stealth settings follow ADR 0035.\n",
        )
        .as_bytes(),
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::heading_break(
    "docs/install.md",
    "# Goodfetch\n\nCollie drives one page.\n",
    "docs/install.md:3"
)]
#[case::sentence_break(
    "docs/install.md",
    "# Install\n\nBuilt by Goodfetch. Collie drives one page.\n",
    "docs/install.md:3"
)]
#[case::hyphenated_prose(
    "docs/install.md",
    "# Install\n\nCollie-only mode drives one page.\n",
    "docs/install.md:3"
)]
#[case::slashed_prose(
    "docs/install.md",
    "# Install\n\nCollie/Foxhound share one engine.\n",
    "docs/install.md:3"
)]
#[case::root_readme("README.md", "# Goodfetch\n\nCollie drives one page.\n", "README.md:3")]
#[case::changelog("CHANGELOG.md", "# Changelog\n\nCollie 0.1.0.\n", "CHANGELOG.md:3")]
#[case::release_notes_template(
    "docs/release-notes-template.md",
    "# Template\n\nCollie release.\n",
    "docs/release-notes-template.md:3"
)]
#[case::skill_topic(
    "skills/browser-driving/SKILL.md",
    "# Skill\n\nCollie drives one page.\n",
    "skills/browser-driving/SKILL.md:3"
)]
fn bare_collie_first_mention_fails_wording(
    #[case] relative: &str,
    #[case] content: &str,
    #[case] expected_subject: &str,
) {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(relative, content.as_bytes());

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(
        outcome.notes(),
        vec![finding("wording", expected_subject)],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::rust_collie(
    "crates/goodfetch-collie/README.md",
    "crates/goodfetch-collie/Cargo.toml"
)]
#[case::rust_client(
    "crates/goodfetch-collie-client/README.md",
    "crates/goodfetch-collie-client/Cargo.toml"
)]
#[case::ts_collie(
    "sdks/typescript/collie/README.md",
    "sdks/typescript/collie/package.json"
)]
#[case::ts_client(
    "sdks/typescript/collie-client/README.md",
    "sdks/typescript/collie-client/package.json"
)]
#[case::py_collie("sdks/python/collie/README.md", "sdks/python/collie/pyproject.toml")]
#[case::py_client(
    "sdks/python/collie-client/README.md",
    "sdks/python/collie-client/pyproject.toml"
)]
#[case::ai_sdk(
    "adapters/collie/ai-sdk/README.md",
    "adapters/collie/ai-sdk/package.json"
)]
#[case::langchain_ts(
    "adapters/collie/langchain/README.md",
    "adapters/collie/langchain/package.json"
)]
#[case::langchain_py(
    "adapters/collie/langchain/README.md",
    "adapters/collie/langchain/pyproject.toml"
)]
#[case::mastra(
    "adapters/collie/mastra/README.md",
    "adapters/collie/mastra/package.json"
)]
#[case::n8n(
    "integrations/collie/n8n/README.md",
    "integrations/collie/n8n/package.json"
)]
#[case::activepieces(
    "integrations/collie/activepieces/README.md",
    "integrations/collie/activepieces/package.json"
)]
fn collie_package_readme_and_manifest_pass_wording(
    #[case] readme_rel: &str,
    #[case] manifest_rel: &str,
) {
    let root = repo_root();
    let text = std::fs::read_to_string(root.join(readme_rel))
        .unwrap_or_else(|error| panic!("reading {readme_rel}: {error}"));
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

    let workspace = Workspace::from_fixture("wording");
    workspace.write(readme_rel, text.as_bytes());
    let manifest_text = std::fs::read(root.join(manifest_rel))
        .unwrap_or_else(|error| panic!("reading {manifest_rel}: {error}"));
    workspace.write(manifest_rel, &manifest_text);

    let wording = workspace.xtask(&["wording"]);
    assert_eq!(wording.code, 0, "wording failed:\n{}", wording.stderr);
}

#[rstest]
#[case::rust_client("crates/goodfetch-collie-client/README.md")]
#[case::ts_client("sdks/typescript/collie-client/README.md")]
#[case::py_client("sdks/python/collie-client/README.md")]
fn collie_client_readme_states_direct_install_rule(#[case] client_readme: &str) {
    let text = std::fs::read_to_string(repo_root().join(client_readme)).expect("client readme");
    let lower = text.to_ascii_lowercase();
    assert!(
        lower.contains("library") && lower.contains("both products"),
        "{client_readme} must state that a program installs a Product's package and only a library serving both Products installs the client package directly"
    );
}

#[rstest]
#[case::rust_collie(
    "crates/goodfetch-collie/README.md",
    "crates/goodfetch-collie/Cargo.toml"
)]
#[case::rust_client(
    "crates/goodfetch-collie-client/README.md",
    "crates/goodfetch-collie-client/Cargo.toml"
)]
#[case::ts_collie(
    "sdks/typescript/collie/README.md",
    "sdks/typescript/collie/package.json"
)]
#[case::ts_client(
    "sdks/typescript/collie-client/README.md",
    "sdks/typescript/collie-client/package.json"
)]
#[case::py_collie("sdks/python/collie/README.md", "sdks/python/collie/pyproject.toml")]
#[case::py_client(
    "sdks/python/collie-client/README.md",
    "sdks/python/collie-client/pyproject.toml"
)]
#[case::ai_sdk(
    "adapters/collie/ai-sdk/README.md",
    "adapters/collie/ai-sdk/package.json"
)]
#[case::langchain(
    "adapters/collie/langchain/README.md",
    "adapters/collie/langchain/package.json"
)]
#[case::mastra(
    "adapters/collie/mastra/README.md",
    "adapters/collie/mastra/package.json"
)]
#[case::n8n(
    "integrations/collie/n8n/README.md",
    "integrations/collie/n8n/package.json"
)]
#[case::activepieces(
    "integrations/collie/activepieces/README.md",
    "integrations/collie/activepieces/package.json"
)]
fn collie_package_readme_extracts_runnable_sample(
    #[case] readme_rel: &str,
    #[case] manifest_rel: &str,
) {
    let root = repo_root();
    let text = std::fs::read(root.join(readme_rel))
        .unwrap_or_else(|error| panic!("reading {readme_rel}: {error}"));
    let manifest_bytes = std::fs::read(root.join(manifest_rel))
        .unwrap_or_else(|error| panic!("reading {manifest_rel}: {error}"));
    let workspace = Workspace::from_fixture("wording");
    workspace.write(readme_rel, &text);
    workspace.write(manifest_rel, &manifest_bytes);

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
                "bytes": 31_450_001u64
            },
            {
                "product": "collie",
                "kind": "executable",
                "target": "x86_64-unknown-linux-musl",
                "name": "goodfetch-collie",
                "bytes": 95_000_000u64
            },
            {
                "product": "collie",
                "kind": "browser-archive",
                "target": "x86_64-unknown-linux-gnu",
                "name": "goodfetch-chromium-x86_64-unknown-linux-gnu.tar.xz",
                "bytes": 172_340_000u64
            },
            {
                "product": "collie",
                "kind": "release-archive",
                "target": "aarch64-apple-darwin",
                "name": "goodfetch-collie-aarch64-apple-darwin.tar.xz",
                "bytes": 29_120_000u64
            },
            {
                "product": "collie",
                "kind": "browser-archive",
                "target": "aarch64-apple-darwin",
                "name": "goodfetch-chromium-aarch64-apple-darwin.tar.xz",
                "bytes": 165_400_000u64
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

    let outcome = workspace.xtask_with_env(
        &["docs-site", "render"],
        &[("GOODFETCH_RELEASE_SIZE_REPORT", OsStr::new(""))],
    );
    assert_eq!(
        outcome.code, 0,
        "docs-site render failed:\n{}",
        outcome.stderr
    );

    let rendered = workspace.read_text("target/docs-site/source/docs/collie/install.md");
    assert!(
        rendered.contains(
            "| `x86_64-unknown-linux-musl` | `goodfetch-collie-x86_64-unknown-linux-musl.tar.xz` | 31.45 MB | 172.34 MB |"
        ),
        "rendered install page must round to nearest hundredth and show browser download beside Linux musl archive:\n{rendered}"
    );
    assert!(
        rendered.contains(
            "| `aarch64-apple-darwin` | `goodfetch-collie-aarch64-apple-darwin.tar.xz` | 29.12 MB | 165.40 MB |"
        ),
        "rendered install page must include measured Collie macOS archive and browser download sizes:\n{rendered}"
    );
    assert!(
        !rendered.contains("| `goodfetch-collie` |"),
        "rendered download sizes must exclude raw unarchived executables:\n{rendered}"
    );
    assert!(
        !rendered.contains("goodfetch-foxhound-"),
        "Collie install page must not include Foxhound release artifacts:\n{rendered}"
    );
}
