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
    assert_handle_signatures(&docs);
    assert_crawl_signatures(&docs.join("foxhound"));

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
    for product in ["collie", "foxhound"] {
        assert_reference_links(&docs, product, sidebars[product].as_array().unwrap());
    }
}

fn assert_reference_links(docs: &Path, product: &str, sidebar: &[Value]) {
    let reference = sidebar
        .iter()
        .find(|item| item["label"] == "Reference")
        .unwrap();
    assert_eq!(
        reference["link"]["id"],
        format!("{product}/reference/index")
    );
    let groups = reference["items"].as_array().unwrap();
    assert_eq!(groups.len(), 4);
    assert_eq!(groups[0]["label"], "API References");
    assert_eq!(
        groups[0]["items"],
        json!([
            format!("{product}/api/typescript/index"),
            format!("{product}/api/python/index"),
            format!("{product}/api/cli/index")
        ])
    );
    // Every generated entry appears exactly once, in its Product and category.
    for (group, label) in groups[1..]
        .iter()
        .zip(["Operations", "Settings", "Metrics"])
    {
        assert_eq!(group["label"], label);
        let directory = format!("{product}/reference/{}", label.to_ascii_lowercase());
        let mut files: Vec<_> = fs::read_dir(docs.join(directory))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let extension = if label == "Operations" { "mdx" } else { "md" };
        let mut linked: Vec<_> = group["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| docs.join(format!("{}.{extension}", id.as_str().unwrap())))
            .collect();
        linked.sort_unstable();
        files.sort_unstable();
        assert_eq!(linked, files, "{product} {label}");
    }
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
    assert!(wait_url.contains("Promise<types.Reached>"), "{wait_url}");
    assert!(wait_url.contains("-> models.Reached"), "{wait_url}");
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

/// A protocol projection can refer to models from both SDK layers.
fn assert_crawl_signatures(root: &Path) {
    let page = fs::read_to_string(root.join("reference/operations/crawl-start.mdx")).unwrap();
    let heading = "## [`crawl.start`](../../reference/operations/crawl-start.mdx)";
    for (language, namespace, client) in [
        ("typescript", "types", "collieTypes"),
        ("python", "models", "collie_models"),
    ] {
        let index = fs::read_to_string(root.join(format!("api/{language}/index.md"))).unwrap();
        let tab = tab_signature(&page, language);
        assert_eq!(text_block(between(&index, heading, "\n## ")), tab);
        assert!(tab.contains(&format!("seeds: {namespace}.Seeds")), "{tab}");
        assert!(tab.contains(&format!("{client}.RunLimit")), "{tab}");
        assert!(tab.contains(&format!("{client}.ProjectSettings")), "{tab}");
        assert!(
            tab.contains(&format!("{namespace}.CrawlDeclaration |")),
            "{tab}"
        );
        assert!(tab.contains(&format!("{namespace}.CrawlStarted")), "{tab}");
        assert!(tab.contains("Protocol projection of crawl.start"), "{tab}");
    }
    let rust = tab_signature(&page, "rust");
    assert!(rust.contains("seeds: Seeds"), "{rust}");
    assert!(page.contains("Returns `CrawlStarted`."), "{page}");
}

/// Compare the public async handles shipped with both Products. Only
/// this independent test reads the checked-in SDKs. The docs-site
/// fixture itself contains neither a catalog nor a generated SDK.
fn assert_handle_signatures(docs: &Path) {
    let source = |file: &str| {
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join(file)).unwrap()
    };
    let ts = source("sdks/typescript/collie-client/src/generated/handles.ts");
    let py = source("sdks/python/collie-client/src/goodfetch_collie_client/generated/handles.py");
    let rs = source("crates/goodfetch-collie-client/src/generated/handles.rs");
    let events = source("crates/goodfetch-collie-client/src/generated/events.rs");
    let signatures = handle_signatures(&ts, &py, &rs, &events);
    for product in ["collie", "foxhound"] {
        let root = docs.join(product);
        let operations = root.join("reference/operations");
        let ts_api = fs::read_to_string(root.join("api/typescript/index.md")).unwrap();
        let py_api = fs::read_to_string(root.join("api/python/index.md")).unwrap();
        for expected in &signatures {
            let operation = expected.operation;
            let receiver = expected.receiver;
            let slug = operation.replace(['.', '_'], "-");
            let page = fs::read_to_string(operations.join(format!("{slug}.mdx"))).unwrap();
            let header = format!("## [`{operation}`](../../reference/operations/{slug}.mdx)");
            for (language, api, class, actual) in [
                (
                    "typescript",
                    &ts_api,
                    format!("// {receiver}"),
                    expected.typescript,
                ),
                (
                    "python",
                    &py_api,
                    format!("# Async{receiver}"),
                    expected.python,
                ),
            ] {
                let tab = tab_signature(&page, language);
                let section = between(api, &header, "\n## ");
                assert_eq!(text_block(section), tab, "{product} {operation} {language}");
                let (owner, declaration) = tab.split_once('\n').unwrap();
                assert_eq!(owner, class, "{product} {operation} {language}");
                assert_eq!(
                    compact(declaration),
                    compact(actual),
                    "{product} {operation} {language}"
                );
            }
            let rust = tab_signature(&page, "rust");
            let (owner, declaration) = rust.split_once('\n').unwrap();
            assert_eq!(owner, format!("// {receiver}"), "{product} {operation}");
            let declaration = declaration.split("\n//").next().unwrap();
            assert_eq!(
                compact(declaration),
                compact(expected.rust),
                "{product} {operation} Rust"
            );
            for builder in expected.builders {
                assert!(
                    compact(rust).contains(*builder),
                    "{product} {operation} {rust}"
                );
            }
        }

        // All three SDK manifests list this listener as unreached.
        // The catalog entry and its wire fields still have a reference page.
        let cdp = fs::read_to_string(operations.join("cdp-session-on.mdx")).unwrap();
        let surfaces = between(&cdp, "## Surfaces\n", "\n## ");
        assert!(cdp.contains("| `cdp_session_id` |"), "{product} {cdp}");
        assert!(!surfaces.contains("<Tabs"), "{product} {surfaces}");
        assert!(!surfaces.contains("person"), "{product} {surfaces}");

        let pause = fs::read_to_string(operations.join("page-pause-answer.mdx")).unwrap();
        let surfaces = between(&pause, "## Surfaces\n", "\n## ");
        assert!(
            surfaces.to_ascii_lowercase().contains("person"),
            "{product} {surfaces}"
        );
        assert!(
            !surfaces.contains("Kennel") && !surfaces.contains("CLI prompt"),
            "{product} {surfaces}"
        );
        assert!(!surfaces.contains("<Tabs"), "{product} {surfaces}");
        for index in [&ts_api, &py_api] {
            assert!(!index.contains("## [`cdp_session.on`]"), "{product}");
            assert!(!index.contains("## [`page.pause_answer`]"), "{product}");
        }
    }
}

struct HandleSignature<'a> {
    operation: &'static str,
    receiver: &'static str,
    typescript: &'a str,
    python: &'a str,
    rust: &'a str,
    builders: &'static [&'static str],
}

fn handle_signatures<'a>(
    ts: &'a str,
    py: &'a str,
    rs: &'a str,
    events: &'a str,
) -> [HandleSignature<'a>; 5] {
    let typescript = |receiver: &str| between(ts, &format!("export class {receiver} "), "\n}");
    let python = |receiver: &str| between(py, &format!("class Async{receiver}("), "\nclass ");
    let rust = |receiver: &str| between(rs, &format!("impl {receiver} {{"), "\n}");
    let listener = |receiver: &str| {
        let handle = between(
            events,
            &format!("impl super::handles::{receiver} {{"),
            "\n}",
        );
        sdk_method(handle, "pub fn events<", "{")
    };
    [
        HandleSignature {
            operation: "run.new_page",
            receiver: "Run",
            typescript: sdk_method(typescript("Run"), "async newPage(", " {\n"),
            python: sdk_method(python("Run"), "async def new_page(", ":\n"),
            rust: sdk_method(rust("Run"), "pub fn new_page(", "{"),
            builders: &[".settings(Settings)"],
        },
        HandleSignature {
            operation: "page.goto",
            receiver: "Page",
            typescript: sdk_method(typescript("Page"), "async goto(", " {\n"),
            python: sdk_method(python("Page"), "async def goto(", ":\n"),
            rust: sdk_method(rust("Page"), "pub fn goto(", "{"),
            builders: &[".timeout(Duration)", ".wait_until(WaitUntil)"],
        },
        HandleSignature {
            operation: "run.started_as",
            receiver: "Run",
            typescript: sdk_method(typescript("Run"), "startedAs(", " {\n"),
            python: sdk_method(python("Run"), "@property\n    def started_as(", ":\n"),
            rust: sdk_method(rust("Run"), "pub fn started_as(", "{"),
            builders: &[],
        },
        HandleSignature {
            operation: "session.on",
            receiver: "Session",
            typescript: sdk_method(typescript("Session"), "on<Name", " {\n"),
            python: sdk_method(python("Session"), "def on(", ":\n"),
            rust: listener("Session"),
            builders: &[],
        },
        HandleSignature {
            operation: "page.on",
            receiver: "Page",
            typescript: sdk_method(typescript("Page"), "on<Name", " {\n"),
            python: sdk_method(
                python("Page"),
                "@overload\n    def on(",
                "\n    def on(self, event: str",
            ),
            rust: listener("Page"),
            builders: &[],
        },
    ]
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> &'a str {
    let (_, rest) = text
        .split_once(start)
        .unwrap_or_else(|| panic!("missing {start:?}"));
    rest.split_once(end)
        .unwrap_or_else(|| panic!("missing {end:?} after {start:?}"))
        .0
}

fn sdk_method<'a>(owner: &'a str, method: &str, body: &str) -> &'a str {
    let start = owner
        .find(method)
        .unwrap_or_else(|| panic!("missing {method}"));
    owner[start..].split_once(body).unwrap().0
}

fn tab_signature<'a>(page: &'a str, language: &str) -> &'a str {
    text_block(between(
        page,
        &format!("<TabItem value=\"{language}\""),
        "</TabItem>",
    ))
}

fn text_block(section: &str) -> &str {
    between(section, "```text\n", "\n```").trim()
}

/// Ignore layout, trailing separators and Rust paths the docs shorten.
fn compact(declaration: &str) -> String {
    declaration
        .split_whitespace()
        .collect::<String>()
        .replace("::goodfetch_protocol::page::", "")
        .replace("::goodfetch_protocol::run::", "")
        .replace("crate::events::", "")
        .replace("crate::", "")
        .replace("settings::Settings", "Settings")
        .replace("std::time::Duration", "Duration")
        .replace(",)", ")")
        .replace(";}", "}")
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}
