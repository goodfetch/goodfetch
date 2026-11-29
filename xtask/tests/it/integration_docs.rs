//! Integration docs for n8n and Activepieces: each page states whether it
//! works with a local Daemon, an Exposed Daemon or a tunnel, omits Goodfetch
//! Cloud until it exists, and carries runnable code samples (ADRs 0027, 0097).
//! Covers: story:11-256

use std::path::Path;

use rstest::rstest;
use serde_json::Value;

use crate::workspace::{Workspace, finding};

const INTEGRATION_PAGES: [&str; 2] = [
    "docs/integrations/n8n.md",
    "docs/integrations/activepieces.md",
];

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask sits directly under the workspace root")
}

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
fn integration_docs_state_reach_omit_cloud_and_extract_runnable_samples() {
    let root = repo_root();
    let workspace = Workspace::from_fixture("wording");

    for relative in INTEGRATION_PAGES {
        let source = root.join(relative);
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
        workspace.write(relative, text.as_bytes());
    }

    let wording = workspace.xtask(&["wording"]);
    assert_eq!(wording.code, 0, "wording failed:\n{}", wording.stderr);

    let rendered = workspace.xtask(&["docs-site", "render"]);
    assert_eq!(
        rendered.code, 0,
        "docs-site render failed:\n{}",
        rendered.stderr
    );
    for product in ["collie", "foxhound"] {
        for page in ["integrations/n8n.md", "integrations/activepieces.md"] {
            let output = format!("target/docs-site/source/docs/{product}/{page}");
            assert!(
                workspace.read(&output).is_some(),
                "expected rendered page at {output}"
            );
        }
    }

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
    for relative in INTEGRATION_PAGES {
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
}
