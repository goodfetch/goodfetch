//! Integration docs for n8n and Activepieces: each page states whether it
//! works with a local Daemon, an Exposed Daemon or a tunnel, omits Goodfetch
//! Cloud until it exists, and carries runnable code samples (ADRs 0027, 0097).
//! Covers: story:11-256

use rstest::rstest;
use serde_json::Value;

use crate::common::workspace::{Workspace, finding, repo_root};

#[rstest]
#[case::integration_page("docs/integrations/n8n.md")]
#[case::docs_page("docs/collie/index.md")]
#[case::docs_site_page("website/release-notes/0.1.md")]
fn goodfetch_cloud_in_published_docs_fails_wording(#[case] relative: &str) {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(
        relative,
        b"# Integration\n\nConnect Goodfetch Collie through Goodfetch Cloud.\n",
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(
        outcome.findings(),
        vec![finding("wording", &format!("{relative}:3"))],
        "{}",
        outcome.stderr
    );
    assert_eq!(outcome.code, 1);
}

#[test]
fn goodfetch_cloud_across_sentence_break_passes_wording() {
    let workspace = Workspace::from_fixture("wording");
    workspace.write(
        "docs/integrations/n8n.md",
        b"# Integration\n\nUse Goodfetch Collie with Goodfetch.\n\nCloud providers run it over a tunnel.\n",
    );

    let outcome = workspace.xtask(&["wording"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
}

#[rstest]
#[case::n8n("docs/integrations/n8n.md")]
#[case::activepieces("docs/integrations/activepieces.md")]
fn integration_doc_states_reach_omits_cloud_and_passes_wording(#[case] relative: &str) {
    let source = repo_root().join(relative);
    let text = std::fs::read_to_string(&source)
        .unwrap_or_else(|error| panic!("reading {}: {error}", source.display()));
    let lower = text.to_ascii_lowercase();
    assert!(
        lower.contains("local daemon"),
        "{relative} must state local Daemon reachability"
    );
    assert!(
        lower.contains("exposed daemon"),
        "{relative} must state Exposed Daemon reachability"
    );
    assert!(
        lower.contains("tunnel"),
        "{relative} must state tunnel reachability"
    );
    assert!(
        !lower.contains("goodfetch cloud"),
        "{relative} must not name Goodfetch Cloud before it exists"
    );

    let workspace = Workspace::from_fixture("wording");
    workspace.write(relative, text.as_bytes());

    let wording = workspace.xtask(&["wording"]);
    assert_eq!(wording.code, 0, "wording failed:\n{}", wording.stderr);
}

#[rstest]
#[case::n8n("n8n.md")]
#[case::activepieces("activepieces.md")]
fn integration_doc_renders_for_collie_and_foxhound(#[case] page: &str) {
    let relative = format!("docs/integrations/{page}");
    let text = std::fs::read(repo_root().join(&relative))
        .unwrap_or_else(|error| panic!("reading {relative}: {error}"));
    let workspace = Workspace::from_fixture("wording");
    workspace.write(&relative, &text);

    let rendered = workspace.xtask(&["docs-site", "render"]);
    assert_eq!(
        rendered.code, 0,
        "docs-site render failed:\n{}",
        rendered.stderr
    );
    assert!(
        workspace
            .read(&format!(
                "target/docs-site/source/docs/collie/integrations/{page}"
            ))
            .is_some(),
        "expected Collie rendering for {page}"
    );
    assert!(
        workspace
            .read(&format!(
                "target/docs-site/source/docs/foxhound/integrations/{page}"
            ))
            .is_some(),
        "expected Foxhound rendering for {page}"
    );
}

#[rstest]
#[case::n8n("docs/integrations/n8n.md")]
#[case::activepieces("docs/integrations/activepieces.md")]
fn integration_doc_extracts_runnable_collie_sample(#[case] relative: &str) {
    let text = std::fs::read(repo_root().join(relative))
        .unwrap_or_else(|error| panic!("reading {relative}: {error}"));
    let workspace = Workspace::from_fixture("wording");
    workspace.write(relative, &text);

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
    let has_runnable_collie = samples.iter().any(|sample| {
        sample["page"] == relative
            && sample["rendering"] == "collie"
            && sample["product"] == "collie"
            && sample["check"] == "run"
    });
    assert!(
        has_runnable_collie,
        "{relative} must have at least one runnable Collie docs sample"
    );
}
