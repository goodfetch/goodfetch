//! Generated per-Product reference pages and `xtask docs-samples check`
//! (ADRs 0050, 0068, 0095 and 0097; issue 150).

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::common::workspace::Workspace;

mod adr;

/// `xtask docs-site render` generates per-Product reference pages for every
/// Operation, Setting, and Metric, plus native TypeScript, Python, and CLI API
/// reference pages: Foxhound's section carries both Collie's and Foxhound's
/// entries, while Collie's section carries only Collie's entries.
///
/// Covers: story:1-41, story:1-42, story:1-43, story:1-47, story:1-119
#[test]
fn docs_site_render_generates_scoped_reference_pages_for_each_product() {
    let workspace = Workspace::from_fixture("docs-site");

    let output = workspace.xtask(&["docs-site", "render"]);
    assert_eq!(output.code, 0, "{}", output.stderr);

    let docs = workspace.path().join("target/docs-site/source/docs");

    // Both Products get a reference index linking generated local API pages and docs.rs.
    for (product, pkg) in [
        ("collie", "goodfetch-collie"),
        ("foxhound", "goodfetch-foxhound"),
    ] {
        let index = fs::read_to_string(docs.join(product).join("reference/index.md")).unwrap();
        assert!(index.contains("TypeDoc"), "{product}: {index}");
        assert!(index.contains("Griffe"), "{product}: {index}");
        assert!(index.contains("docs.rs"), "{product}: {index}");
        assert!(index.contains("clap-markdown"), "{product}: {index}");
        assert!(
            index.contains("../api/typescript/index.md"),
            "{product}: {index}"
        );
        assert!(
            index.contains("../api/python/index.md"),
            "{product}: {index}"
        );
        assert!(index.contains("../api/cli/index.md"), "{product}: {index}");
        assert!(index.contains(pkg), "{product}: {index}");
        assert!(docs.join(product).join("api/typescript/index.md").is_file());
        assert!(docs.join(product).join("api/python/index.md").is_file());
        assert!(docs.join(product).join("api/cli/index.md").is_file());
    }

    assert_operation_reference_pages(&docs);

    // Foxhound-only setting (`crawl.max_requests`) appears ONLY in Foxhound's reference,
    // with type, authority, and per-language spellings.
    assert!(
        !docs
            .join("collie/reference/settings/crawl-max-requests.md")
            .exists(),
        "Collie reference must not include Foxhound-only setting crawl.max_requests"
    );
    let fox_setting =
        fs::read_to_string(docs.join("foxhound/reference/settings/crawl-max-requests.md")).unwrap();
    assert!(fox_setting.contains("Goodfetch Foxhound"));
    assert!(fox_setting.contains("Added in:"));
    assert!(fox_setting.contains("**Type:**"));
    assert!(fox_setting.contains("**Authority:**"));
    assert!(fox_setting.contains("## Spellings"), "{fox_setting}");
    assert!(fox_setting.contains("`crawl.maxRequests`"), "{fox_setting}");
    assert!(
        fox_setting.contains("`crawl::MAX_REQUESTS`"),
        "{fox_setting}"
    );

    // Metric pages never double `goodfetch.` and show both OTel and Prometheus names.
    let metric_page =
        fs::read_to_string(docs.join("collie/reference/metrics/goodfetch-browser-memory.md"))
            .unwrap();
    assert!(
        !metric_page.contains("goodfetch.goodfetch."),
        "{metric_page}"
    );
    assert!(
        metric_page.contains("`goodfetch.browser.memory`"),
        "{metric_page}"
    );
    assert!(
        metric_page.contains("`goodfetch_browser_memory_bytes`"),
        "{metric_page}"
    );

    // Sidebars register the Reference category for both Products.
    let sidebars: Value = serde_json::from_str(
        &fs::read_to_string(
            workspace
                .path()
                .join("target/docs-site/source/sidebars.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let collie_bar = sidebars["collie"].as_array().unwrap();
    let fox_bar = sidebars["foxhound"].as_array().unwrap();
    assert!(collie_bar.iter().any(|item| item["label"] == "Reference"));
    assert!(fox_bar.iter().any(|item| item["label"] == "Reference"));
}

/// `xtask docs-samples check --language-check` passes against a complete
/// unified docs + README `language-check.json`, and fails naming the missing
/// README sample when it is dropped from `manifest.json` (issue 150).
///
/// Covers: story:1-43, story:1-119
#[test]
fn docs_samples_check_fails_when_a_readme_sample_is_missing_from_manifest() {
    let workspace = Workspace::from_fixture("docs-samples");
    let pkg = workspace.path().join("sdks/typescript/collie");
    fs::create_dir_all(&pkg).unwrap();
    fs::write(pkg.join("package.json"), r#"{"name":"@goodfetch/collie"}"#).unwrap();
    fs::write(
        pkg.join("README.md"),
        "# Collie\n\n```ts\nimport { Collie } from \"@goodfetch/collie\";\n```\n",
    )
    .unwrap();

    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stderr);

    // Build a complete unified language-check.json (docs + README) from the extracted manifest.
    let manifest_path = workspace.path().join("target/docs-samples/manifest.json");
    let mut manifest: Value =
        serde_json::from_str(&fs::read_to_string(&manifest_path).unwrap()).unwrap();
    let lc_entries: Vec<Value> = manifest["samples"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sample| {
            json!({
                "page": sample["page"],
                "rendering": sample["rendering"],
                "line": sample["line"],
                "language": sample["language"],
            })
        })
        .collect();
    let lc = workspace.path().join("target/language-check.json");
    write_json(&lc, &json!({ "samples": lc_entries }));

    let ok_lc = workspace.xtask(&[
        "docs-samples",
        "check",
        "--language-check",
        lc.to_str().unwrap(),
    ]);
    assert_eq!(
        ok_lc.code, 0,
        "complete unified language-check.json must pass: {}",
        ok_lc.stderr
    );

    // Drop ONLY the README sample from manifest.json and verify `--language-check`
    // fails naming `sdks/typescript/collie/README.md`.
    let samples = manifest["samples"].as_array_mut().unwrap();
    let before = samples.len();
    samples.retain(|sample| sample["page"].as_str() != Some("sdks/typescript/collie/README.md"));
    assert!(
        samples.len() < before,
        "README sample was extracted into manifest.json"
    );
    fs::write(
        &manifest_path,
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    let red_lc = workspace.xtask(&[
        "docs-samples",
        "check",
        "--language-check",
        lc.to_str().unwrap(),
    ]);
    assert_ne!(
        red_lc.code, 0,
        "missing README sample must fail against unified language-check.json"
    );
    let combined = format!("{}{}", red_lc.stdout, red_lc.stderr);
    assert!(
        combined.contains("sdks/typescript/collie/README.md"),
        "failure should name the missing README sample: {combined}"
    );
}

fn assert_operation_reference_pages(docs: &Path) {
    let collie_op =
        fs::read_to_string(docs.join("collie/reference/operations/run-start.mdx")).unwrap();
    let foxhound_op =
        fs::read_to_string(docs.join("foxhound/reference/operations/run-start.mdx")).unwrap();
    assert!(collie_op.contains("Goodfetch Collie"));
    assert!(collie_op.contains("Added in:"));
    assert!(collie_op.contains("import Tabs from \"@theme/Tabs\";"));
    assert!(collie_op.contains("import TabItem from \"@theme/TabItem\";"));
    assert!(collie_op.contains("<Tabs groupId=\"surface\">"));
    assert!(collie_op.contains("label=\"TypeScript\""));
    assert!(collie_op.contains("label=\"Python\""));
    assert!(collie_op.contains("label=\"Rust\""));
    assert!(collie_op.contains("label=\"CLI\""));
    assert!(collie_op.contains("label=\"MCP\""));
    assert!(!collie_op.contains("async run.start("), "{collie_op}");
    assert!(!collie_op.contains("async def run.start("), "{collie_op}");
    assert!(!collie_op.contains("pub fn run.start("), "{collie_op}");
    assert!(!collie_op.contains("| None | None = None"), "{collie_op}");
    assert!(collie_op.contains("async start("), "{collie_op}");
    assert!(collie_op.contains("async def start("), "{collie_op}");
    assert!(collie_op.contains("pub fn start("), "{collie_op}");
    assert!(collie_op.contains("goodfetch-collie run start"));
    assert!(foxhound_op.contains("goodfetch-foxhound run start"));

    let sample_echo =
        fs::read_to_string(docs.join("collie/reference/operations/sample-echo.mdx")).unwrap();
    assert!(sample_echo.contains("Deprecated in 0.1"), "{sample_echo}");
    assert!(
        sample_echo.contains("removed no earlier than"),
        "expected full Deprecation::message() text:\n{sample_echo}"
    );

    let wait_url =
        fs::read_to_string(docs.join("collie/reference/operations/page-wait-for-url.mdx")).unwrap();
    assert!(wait_url.contains("Promise<Reached>"), "{wait_url}");
    assert!(wait_url.contains("-> Reached"), "{wait_url}");
    assert!(wait_url.contains("Call<Answer<Reached>"), "{wait_url}");
    assert!(!wait_url.contains("pageId"), "{wait_url}");
    assert!(!wait_url.contains("label=\"CLI\""), "{wait_url}");
    assert!(!wait_url.contains("label=\"MCP\""), "{wait_url}");

    let page_on = fs::read_to_string(docs.join("collie/reference/operations/page-on.mdx")).unwrap();
    assert!(page_on.contains("Subscription"), "{page_on}");
    assert!(page_on.contains("EventStream<"), "{page_on}");
    assert!(!page_on.contains("label=\"CLI\""), "{page_on}");
    assert!(!page_on.contains("label=\"MCP\""), "{page_on}");

    let page_body =
        fs::read_to_string(docs.join("collie/reference/operations/page-body.mdx")).unwrap();
    assert!(page_body.contains("label=\"CLI\""), "{page_body}");
    assert!(!page_body.contains("label=\"MCP\""), "{page_body}");
    assert!(
        page_body.contains("goodfetch-collie page body --run-id <runid> --body <string> --follow"),
        "{page_body}"
    );
    assert!(page_body.contains("--follow"), "{page_body}");
    assert!(!page_body.contains("async body("), "{page_body}");
    assert!(page_body.contains("AsyncIterable<"), "{page_body}");

    let usage_raise =
        fs::read_to_string(docs.join("collie/reference/operations/usage-raise.mdx")).unwrap();
    assert!(!usage_raise.contains("import Tabs"), "{usage_raise}");
    assert!(!usage_raise.contains("<Tabs"), "{usage_raise}");
    assert!(!usage_raise.contains("label=\"CLI\""), "{usage_raise}");

    for entry in fs::read_dir(docs.join("foxhound/reference/operations")).unwrap() {
        let path = entry.unwrap().path();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("| None | None = None"),
            "doubled None in {}",
            path.display()
        );
        for segment in text.split('`').skip(1).step_by(2) {
            assert!(
                !segment.contains("&lt;") && !segment.contains("&gt;"),
                "HTML entity inside inline code in {}: `{segment}`",
                path.display()
            );
        }
    }
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}
