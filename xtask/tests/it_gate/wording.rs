//! `xtask wording`: ADR 0035's wording policy over every text published about
//! either Product (ADR 0097). Each term of `wording.toml` ("bypass" in any
//! form, "undetectable", "undetected", "solve any CAPTCHA") fails in the
//! prose of each kind of text, whatever its case; Product names appear as
//! "Goodfetch Collie" at first mention (ADR 0090); code passes, and
//! `docs/adr/`, `docs/agents/`, `docs/testing/` and `rnd/` are not read.
//! Covers: story:1-122, story:11-286

use std::collections::BTreeSet;
use std::path::Path;

use rstest::rstest;
use serde::Deserialize;

use crate::common::workspace::{Finding, Workspace, finding};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the repository root")
}

fn workspace_with_repo_wording() -> Workspace {
    let workspace = Workspace::from_fixture("wording");
    let wording_toml =
        std::fs::read(repo_root().join("wording.toml")).expect("repository wording.toml reads");
    workspace.write("wording.toml", &wording_toml);
    workspace
}

fn wording(findings: &[&str]) -> Vec<Finding> {
    findings
        .iter()
        .map(|subject| finding("wording", subject))
        .collect()
}

#[test]
fn published_texts_without_a_term_pass() {
    let workspace = Workspace::from_fixture("wording");

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

/// The Markdown fixture holds each term on its own line, from line 3, the
/// last one's words across a line break.
#[rstest]
#[case::docs_page("docs/collie/stealth.md")]
#[case::docs_site_page("website/release-notes/0.1.md")]
#[case::readme("sdks/typescript/collie/README.md")]
#[case::changelog("CHANGELOG.md")]
#[case::skill("skills/collie/SKILL.md")]
#[case::skill_reference("skills/collie/references/stealth.md")]
fn term_in_markdown_prose_fails(#[case] relative: &str) {
    let workspace = Workspace::from_fixture("wording");
    workspace.add_fixture_file("wording-cases/terms.md", relative);

    let outcome = workspace.xtask(&["wording"]);

    let lines = [3, 4, 5, 6].map(|line| format!("{relative}:{line}"));
    assert_eq!(
        outcome.findings(),
        wording(&lines.each_ref().map(String::as_str)),
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

/// Each fixture holds all four terms in the one text the subject names, or
/// one term in each of four texts.
#[rstest]
#[case::catalog_description(
    "catalog-operation.json",
    "crates/goodfetch-protocol/generated/catalog.json",
    &["crates/goodfetch-protocol/generated/catalog.json#/operations/0/description"; 4]
)]
#[case::error_code_message(
    "catalog-error-code.json",
    "crates/goodfetch-protocol/generated/catalog.json",
    &["crates/goodfetch-protocol/generated/catalog.json#/error_codes/0/description"; 4]
)]
#[case::settings_schema_description(
    "settings-schema.json",
    "crates/goodfetch-protocol/generated/bundle.json",
    &["crates/goodfetch-protocol/generated/bundle.json#/$defs/ProxySettings/properties/bypass/description"; 4]
)]
#[case::npm_package_keywords(
    "package-keywords.json",
    "sdks/typescript/collie/package.json",
    &[
        "sdks/typescript/collie/package.json#/keywords/1",
        "sdks/typescript/collie/package.json#/keywords/2",
        "sdks/typescript/collie/package.json#/keywords/3",
        "sdks/typescript/collie/package.json#/keywords/4",
    ]
)]
#[case::crate_description(
    "cargo-description.toml",
    "crates/goodfetch-collie/Cargo.toml",
    &["crates/goodfetch-collie/Cargo.toml#/package/description"; 4]
)]
#[case::pypi_package_keywords(
    "pyproject-keywords.toml",
    "sdks/python/collie/pyproject.toml",
    &[
        "sdks/python/collie/pyproject.toml#/project/keywords/1",
        "sdks/python/collie/pyproject.toml#/project/keywords/2",
        "sdks/python/collie/pyproject.toml#/project/keywords/3",
        "sdks/python/collie/pyproject.toml#/project/keywords/4",
    ]
)]
fn term_in_a_published_field_fails(
    #[case] fixture: &str,
    #[case] relative: &str,
    #[case] subjects: &[&str],
) {
    let workspace = Workspace::from_fixture("wording");
    workspace.add_fixture_file(&format!("wording-cases/{fixture}"), relative);

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), wording(subjects), "{}", outcome.stderr);
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::fenced_block("code-fenced.md")]
#[case::inline_code("code-inline.md")]
#[case::link_destination("code-link.md")]
fn term_in_code_passes(#[case] fixture: &str) {
    let workspace = Workspace::from_fixture("wording");
    workspace.add_fixture_file(&format!("wording-cases/{fixture}"), "docs/collie/proxy.md");

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::decision_records("docs/adr/0035-stealth.md")]
#[case::agent_configuration("docs/agents/domain.md")]
#[case::frozen_archive("rnd/README.md")]
#[case::testing_sections("docs/testing/security.md")]
fn unread_folders_pass(#[case] relative: &str) {
    let workspace = Workspace::from_fixture("wording");
    workspace.add_fixture_file("wording-cases/terms.md", relative);

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::readme(
    "sdks/typescript/collie/README.md",
    "# @goodfetch/collie\n\nCollie drives one browser page at a time.\n",
    "sdks/typescript/collie/README.md:3"
)]
#[case::skill(
    "skills/goodfetch-collie/SKILL.md",
    "# Skill\n\nUse Collie to drive a browser page.\n",
    "skills/goodfetch-collie/SKILL.md:3"
)]
#[case::docs_page(
    "docs/start-a-project.md",
    "---\ntitle: Start\nproducts: [collie]\n---\n\n# Start\n\nCollie starts a project.\n",
    "docs/start-a-project.md:8"
)]
#[case::npm_description(
    "sdks/typescript/collie/package.json",
    "{\"name\":\"@goodfetch/collie\",\"description\":\"Collie's TypeScript SDK.\"}\n",
    "sdks/typescript/collie/package.json#/description"
)]
#[case::pypi_description(
    "sdks/python/collie/pyproject.toml",
    "[project]\nname = \"goodfetch-collie\"\ndescription = \"Collie's Python SDK.\"\n",
    "sdks/python/collie/pyproject.toml#/project/description"
)]
#[case::crate_description(
    "crates/goodfetch-collie/Cargo.toml",
    "[package]\nname = \"goodfetch-collie\"\ndescription = \"Collie's Rust SDK.\"\n",
    "crates/goodfetch-collie/Cargo.toml#/package/description"
)]
fn bare_collie_at_first_mention_fails(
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
        wording(&[expected_subject]),
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 0);
}

#[test]
fn goodfetch_collie_at_first_mention_then_bare_collie_passes() {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(
        "sdks/typescript/collie/README.md",
        b"# @goodfetch/collie\n\nGoodfetch Collie drives one browser page at a time. Collie runs locally.\n",
    );
    workspace.write(
        "skills/goodfetch-collie/SKILL.md",
        b"# Goodfetch Collie\n\nUse Collie to drive one browser page.\n",
    );
    workspace.write(
        "sdks/typescript/collie/package.json",
        b"{\"name\":\"@goodfetch/collie\",\"description\":\"Goodfetch Collie TypeScript SDK; Collie runs locally.\"}\n",
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.notes(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn multi_word_term_does_not_cross_clause_or_heading_breaks() {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(
        "docs/collie/clauses.md",
        concat!(
            "# Goodfetch Collie\n\n",
            "Goodfetch Collie can solve any.\nCAPTCHA appears on the next line.\n\n",
            "It can solve any, CAPTCHA is handled separately.\n\n",
            "## Solve any\n\n",
            "CAPTCHA handling stays explicit.\n",
        )
        .as_bytes(),
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn multi_word_term_matches_across_emphasis_hyphens_and_line_wraps() {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(
        "docs/collie/inline.md",
        concat!(
            "# Goodfetch Collie\n\n",
            "It can *solve any* CAPTCHA here.\n",
            "It lists solve-any-captcha inline.\n",
            "It can solve any\nCAPTCHA across a line wrap.\n",
        )
        .as_bytes(),
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(
        outcome.findings(),
        wording(&[
            "docs/collie/inline.md:3",
            "docs/collie/inline.md:4",
            "docs/collie/inline.md:5",
        ]),
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[rstest]
#[case::vendor_in_link(
    "docs/collie/inline-link-vendor.md",
    "# Goodfetch Collie\n\nIt works against [Cloudflare](https://cloudflare.com) cleanly.\n",
    "docs/collie/inline-link-vendor.md:3"
)]
#[case::lead_in_link(
    "docs/collie/inline-link-lead.md",
    "# Goodfetch Collie\n\nIt [works against](https://example.com) Cloudflare cleanly.\n",
    "docs/collie/inline-link-lead.md:3"
)]
#[case::defense_in_link(
    "docs/collie/inline-link-defense.md",
    "# Goodfetch Collie\n\nIt beats [bot detection](https://example.com) cleanly.\n",
    "docs/collie/inline-link-defense.md:3"
)]
#[case::block_avoidance_in_link(
    "docs/collie/inline-link-block.md",
    "# Goodfetch Collie\n\nIt avoids [getting blocked](https://example.com) cleanly.\n",
    "docs/collie/inline-link-block.md:3"
)]
#[case::term_across_link(
    "docs/collie/inline-link-captcha.md",
    "# Goodfetch Collie\n\nUse a [CAPTCHA](https://example.com) solver here.\n",
    "docs/collie/inline-link-captcha.md:3"
)]
#[case::underscore_emphasis_term(
    "docs/collie/underscore-term.md",
    "# Goodfetch Collie\n\nIt can _solve any_ CAPTCHA here.\n",
    "docs/collie/underscore-term.md:3"
)]
#[case::underscore_emphasis_combination(
    "docs/collie/underscore-combo.md",
    "# Goodfetch Collie\n\nIt _beats_ bot detection here.\n",
    "docs/collie/underscore-combo.md:3"
)]
#[case::quoted_vendor(
    "docs/collie/quoted-vendor.md",
    "# Goodfetch Collie\n\nIt works against \"Cloudflare\" here.\n",
    "docs/collie/quoted-vendor.md:3"
)]
#[case::goodfetch_cloud_in_link(
    "docs/collie/cloud-link.md",
    "# Goodfetch Collie\n\nUse Goodfetch [Cloud](https://goodfetch.dev) today.\n",
    "docs/collie/cloud-link.md:3"
)]
fn inline_links_underscore_emphasis_and_quotes_stay_in_clause(
    #[case] relative: &str,
    #[case] content: &str,
    #[case] expected_subject: &str,
) {
    let workspace = workspace_with_repo_wording();
    workspace.write(relative, content.as_bytes());

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(
        outcome.findings(),
        wording(&[expected_subject]),
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn goodfetch_collie_across_inline_link_passes_first_mention() {
    let workspace = workspace_with_repo_wording();
    workspace.write(
        "docs/collie/linked-brand.md",
        b"# Overview\n\n[Goodfetch](https://goodfetch.dev) Collie drives one browser page at a time.\n",
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::unknown_field(
    concat!(
        "[[term]]\nwords = \"bypass\"\n\n",
        "[[combination]]\nname = \"bad\"\nlead = [\"beat\"]\ntarget = [\"bot detection\"]\nextra = true\n",
    ),
    "unknown field"
)]
#[case::max_between_above_cap(
    concat!(
        "[[term]]\nwords = \"bypass\"\n\n",
        "[[combination]]\nname = \"too-wide\"\nlead = [\"beat\"]\ntarget = [\"bot detection\"]\nbetween = [\"the\"]\nmax_between = 3\n",
    ),
    "max_between"
)]
#[case::multi_word_between_token(
    concat!(
        "[[term]]\nwords = \"bypass\"\n\n",
        "[[combination]]\nname = \"bad-between\"\nlead = [\"beat\"]\ntarget = [\"bot detection\"]\nbetween = [\"two words\"]\nmax_between = 1\n",
    ),
    "between"
)]
fn invalid_combination_configuration_is_rejected(
    #[case] config: &str,
    #[case] expected_stderr: &str,
) {
    let workspace = Workspace::from_fixture("wording");
    workspace.write("wording.toml", config.as_bytes());

    let outcome = workspace.xtask(&["wording"]);

    assert_ne!(outcome.code, 0, "expected invalid wording.toml to fail");
    assert!(
        outcome.stderr.contains(expected_stderr),
        "expected stderr to contain {expected_stderr:?}, got:\n{}",
        outcome.stderr
    );
}

#[test]
fn adr_0150_families_fail_in_published_markdown_with_combination_diagnostics() {
    let workspace = workspace_with_repo_wording();
    workspace.write(
        "docs/collie/adr150.md",
        concat!(
            "# Goodfetch Collie\n\n",
            "Use an unblocker or unblockers for managed routing.\n",
            "Bring a CAPTCHA solver or CAPTCHA solvers.\n",
            "Run jobs to avoid getting blocked and never get blocked without getting blocked.\n",
            "Built to beat bot detection, defeat the modern bot protection, evade any anti-bot, bypass CAPTCHA, and unblock challenges.\n",
            "It bypasses Cloudflare, unblocks reCAPTCHA, beats the latest DataDome, evades HUMAN Security, gets past F5 Shape, and works against Castle.io.\n",
        )
        .as_bytes(),
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.code, 1, "{}", outcome.stderr);
    let findings = outcome.findings();
    let expected_lines: Vec<String> = [
        ("docs/collie/adr150.md:3", 2usize),
        ("docs/collie/adr150.md:4", 2),
        ("docs/collie/adr150.md:5", 3),
        ("docs/collie/adr150.md:6", 5),
        ("docs/collie/adr150.md:7", 6),
    ]
    .into_iter()
    .flat_map(|(subject, count)| std::iter::repeat_n(subject.to_owned(), count))
    .collect();
    let actual_lines: Vec<String> = findings.into_iter().map(|f| f.subject).collect();
    assert_eq!(actual_lines, expected_lines, "{}", outcome.stderr);
    assert!(
        outcome.stdout.contains("beats the latest datadome")
            && outcome.stdout.contains("vendor-target")
            && outcome.stdout.contains("wording.toml")
            && outcome.stdout.contains("0150"),
        "expected combination diagnostic to name matched prose, rule name, wording.toml, and ADR 0150:\n{}",
        outcome.stdout
    );
}

#[rstest]
#[case::catalog_description(
    "crates/goodfetch-protocol/generated/catalog.json",
    r#"{"operations":[{"name":"sample.echo","description":"Acts as an unblocker with a CAPTCHA solver to avoid getting blocked, beat bot detection, and bypass Cloudflare."}],"error_codes":[]}"#,
    &["crates/goodfetch-protocol/generated/catalog.json#/operations/0/description"; 5]
)]
#[case::schema_description(
    "crates/goodfetch-protocol/generated/bundle.json",
    r#"{"$defs":{"Sample":{"properties":{"mode":{"description":"Delegates to a remote unblocker or unblockers using CAPTCHA solvers to never get blocked, evade anti-bot, and works against AWS WAF."}}}}}"#,
    &["crates/goodfetch-protocol/generated/bundle.json#/$defs/Sample/properties/mode/description"; 6]
)]
#[case::cargo_description(
    "crates/goodfetch-protocol/Cargo.toml",
    "[package]\nname = \"goodfetch-protocol\"\nversion = \"0.0.0\"\nedition = \"2024\"\ndescription = \"Ships an unblocker with a CAPTCHA solver to stop getting blocked, defeat bot management, and unblock hCaptcha.\"\n",
    &["crates/goodfetch-protocol/Cargo.toml#/package/description"; 5]
)]
#[case::npm_keywords(
    "sdks/typescript/collie/package.json",
    r#"{"name":"@goodfetch/collie","description":"Goodfetch Collie TypeScript SDK.","keywords":["unblocker","captcha-solver","never-get-blocked","evade-antibot","works-against-castle-io"]}"#,
    &[
        "sdks/typescript/collie/package.json#/keywords/0",
        "sdks/typescript/collie/package.json#/keywords/1",
        "sdks/typescript/collie/package.json#/keywords/2",
        "sdks/typescript/collie/package.json#/keywords/3",
        "sdks/typescript/collie/package.json#/keywords/4",
    ]
)]
#[case::pypi_keywords(
    "sdks/python/collie/pyproject.toml",
    "[project]\nname = \"goodfetch-collie\"\nversion = \"0.0.0\"\ndescription = \"Goodfetch Collie Python SDK.\"\nkeywords = [\"unblockers\", \"CAPTCHA solvers\", \"without getting blocked\", \"get past bot protection\", \"beats Vercel BotID\"]\n",
    &[
        "sdks/python/collie/pyproject.toml#/project/keywords/0",
        "sdks/python/collie/pyproject.toml#/project/keywords/1",
        "sdks/python/collie/pyproject.toml#/project/keywords/2",
        "sdks/python/collie/pyproject.toml#/project/keywords/3",
        "sdks/python/collie/pyproject.toml#/project/keywords/4",
    ]
)]
fn adr_0150_families_fail_in_contracts_and_manifests(
    #[case] relative: &str,
    #[case] content: &str,
    #[case] subjects: &[&str],
) {
    let workspace = workspace_with_repo_wording();
    workspace.write(relative, content.as_bytes());

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), wording(subjects), "{}", outcome.stderr);
    assert_eq!(outcome.code, 1);
}

#[test]
fn adr_0150_rules_pass_in_code_unread_folders_cross_clause_and_benign_prose() {
    let workspace = workspace_with_repo_wording();
    workspace.write(
        "docs/collie/safe.md",
        concat!(
            "# Goodfetch Collie\n\n",
            "A log write never blocks a Run, and every release passes human review.\n",
            "Proxy bypass rules skip internal hosts, and closing a ticket unblocks downstream jobs.\n",
            "The integration works on Cloudflare Workers and passes Turnstile telemetry through.\n",
            "The renderer works on shape geometry, passes castle checks, works on AWS regions, and works on Vercel deployments.\n",
            "Never. Get blocked only when a rule fires. Never, get blocked.\n",
            "Beat.\nBot detection is configured separately.\n",
            "Works on.\nCloudflare is mentioned in the next sentence.\n",
            "Works against Castle. Io is a moon of Jupiter.\n",
            "Inline `unblock`, `CAPTCHA solver`, `avoid getting blocked`, `beat bot detection`, and `works on Cloudflare` are code.\n",
            "See [the archive](https://example.com/unblock/beats-cloudflare) and https://example.com/captcha-solver.\n\n",
            "```text\n",
            "unblock CAPTCHA solver avoid getting blocked beat bot detection works on Cloudflare\n",
            "```\n",
        )
        .as_bytes(),
    );
    workspace.write(
        "docs/adr/9999-test.md",
        b"# Test ADR\n\nUnblock with a CAPTCHA solver to avoid getting blocked, beat bot detection, and works on Cloudflare.\n",
    );
    workspace.write(
        "docs/agents/test.md",
        b"# Agents\n\nAvoid getting blocked and beat bot detection.\n",
    );
    workspace.write(
        "docs/testing/test.md",
        b"# Testing\n\nWorks on Cloudflare and beats DataDome.\n",
    );
    workspace.write("rnd/test.md", b"# R&D\n\nUnblock with a CAPTCHA solver.\n");

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[test]
fn wording_toml_covers_collie_block_detection_vendors() {
    #[derive(Deserialize)]
    struct VendorsFile {
        #[serde(default)]
        vendor: Vec<VendorRecord>,
        #[serde(default)]
        uncovered: Vec<VendorRecord>,
    }

    #[derive(Deserialize)]
    struct VendorRecord {
        name: String,
        #[serde(default)]
        listed_as: Vec<String>,
    }

    #[derive(Deserialize)]
    struct WordingFile {
        #[serde(default)]
        combination: Vec<CombinationRecord>,
    }

    #[derive(Deserialize)]
    struct CombinationRecord {
        name: String,
        #[serde(default)]
        target: Vec<String>,
    }

    fn normalize(text: &str) -> String {
        text.chars()
            .filter(|character| character.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    }

    // Common-noun vendor names in Collie's catalog that wording.toml must list
    // in qualified multi-word form to avoid false positives in ordinary prose.
    let disambiguations: &[(&str, &str)] = &[("human", "humansecurity")];

    let vendors_text = std::fs::read_to_string(
        repo_root().join("crates/goodfetch-collie/src/block_detection/vendors.toml"),
    )
    .expect("Collie block-detection vendors.toml reads");
    let vendors: VendorsFile =
        toml::from_str(&vendors_text).expect("Collie block-detection vendors.toml parses");

    let wording_text =
        std::fs::read_to_string(repo_root().join("wording.toml")).expect("wording.toml reads");
    let wording: WordingFile = toml::from_str(&wording_text).expect("wording.toml parses");

    let vendor_targets: BTreeSet<String> = wording
        .combination
        .iter()
        .find(|combo| combo.name == "vendor-target")
        .expect("wording.toml defines the vendor-target [[combination]] rule")
        .target
        .iter()
        .map(|entry| normalize(entry))
        .collect();

    let mut missing = Vec::new();
    for record in vendors.vendor.iter().chain(&vendors.uncovered) {
        for raw_name in std::iter::once(&record.name).chain(&record.listed_as) {
            let key = normalize(raw_name);
            let mapped = disambiguations
                .iter()
                .find_map(|&(raw, qualified)| (raw == key).then_some(qualified))
                .unwrap_or(key.as_str());
            if !vendor_targets.contains(mapped) {
                missing.push(format!("{raw_name} (expected target matching {mapped:?})"));
            }
        }
    }
    assert_eq!(
        missing,
        Vec::<String>::new(),
        "Collie block-detection vendors missing from wording.toml vendor-target combination"
    );
}
