//! Generated per-Product reference pages and `xtask docs-samples check`
//! (ADRs 0050, 0068, 0095 and 0097; issue 150).

use std::fs;
use std::path::Path;

use rstest::rstest;
use serde_json::{Value, json};

use crate::common::workspace::{Workspace, repo_root};

mod adr;

const DOCS: &str = "target/docs-site/source/docs";

fn rendered_site() -> Workspace {
    Workspace::made_once_per_run("docs-reference", || {
        let workspace = Workspace::from_fixture("docs-site");
        let output = workspace.xtask(&["docs-site", "render"]);
        assert_eq!(output.code, 0, "{}", output.stderr);
        workspace
    })
}

/// Foxhound's reference carries both Products' entries. Collie's carries only its own.
///
/// Covers: `story:1-41`, `story:1-42`, `story:1-43`, `story:1-119`
#[test]
fn docs_site_render_generates_scoped_reference_pages_for_each_product() {
    let workspace = rendered_site();
    let docs = workspace.path().join(DOCS);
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
}

/// Covers: `story:1-42`, `story:1-47`, `story:1-119`
#[rstest]
#[case::collie("collie", "goodfetch-collie")]
#[case::foxhound("foxhound", "goodfetch-foxhound")]
fn the_reference_index_and_sidebar_link_each_products_pages(
    #[case] product: &str,
    #[case] pkg: &str,
) {
    let workspace = rendered_site();
    let docs = workspace.path().join(DOCS);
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

    let sidebars: Value = serde_json::from_str(
        &fs::read_to_string(
            workspace
                .path()
                .join("target/docs-site/source/sidebars.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_reference_links(&docs, product, sidebars[product].as_array().unwrap());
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
    for (group, (label, extension)) in
        groups[1..]
            .iter()
            .zip([("Operations", "mdx"), ("Settings", "md"), ("Metrics", "md")])
    {
        assert_eq!(group["label"], label);
        let directory = format!("{product}/reference/{}", label.to_ascii_lowercase());
        let mut files: Vec<_> = fs::read_dir(docs.join(directory))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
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
///
/// Covers: `story:1-42`, `story:1-47`
#[rstest]
#[case::typescript("typescript", "types", "collieTypes")]
#[case::python("python", "models", "collie_models")]
fn crawl_start_names_models_from_both_sdk_layers(
    #[case] language: &str,
    #[case] namespace: &str,
    #[case] client: &str,
) {
    let workspace = rendered_site();
    let root = workspace.path().join(DOCS).join("foxhound");
    let page = fs::read_to_string(root.join("reference/operations/crawl-start.mdx")).unwrap();
    let tab = indexed_tab(&root, &page, "crawl.start", language);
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

/// Covers: `story:1-42`
#[test]
fn crawl_start_names_the_rust_seed_and_result_types() {
    let workspace = rendered_site();
    let root = workspace.path().join(DOCS).join("foxhound");
    let page = fs::read_to_string(root.join("reference/operations/crawl-start.mdx")).unwrap();
    let rust = tab_signature(&page, "rust");
    assert!(rust.contains("seeds: Seeds"), "{rust}");
    assert!(page.contains("Returns `CrawlStarted`."), "{page}");
}

/// Covers: `story:1-42`
#[rstest]
#[case::collie("collie")]
#[case::foxhound("foxhound")]
fn person_only_operations_omit_surface_tabs(#[case] product: &str) {
    let workspace = rendered_site();
    let operations = workspace
        .path()
        .join(DOCS)
        .join(product)
        .join("reference/operations");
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
}

/// Covers: `story:1-42`, `story:1-47`
#[rstest]
#[case::collie("collie")]
#[case::foxhound("foxhound")]
fn cdp_session_on_renders_sdk_tabs_and_api_index_entries(#[case] product: &str) {
    let workspace = rendered_site();
    let root = workspace.path().join(DOCS).join(product);
    let cdp = fs::read_to_string(root.join("reference/operations/cdp-session-on.mdx")).unwrap();
    let surfaces = between(&cdp, "## Surfaces\n", "\n## ");
    assert!(cdp.contains("| `cdp_session_id` |"), "{product} {cdp}");
    assert!(
        surfaces.contains("<Tabs groupId=\"surface\">"),
        "{product} {surfaces}"
    );
    assert!(!surfaces.contains("label=\"CLI\""), "{product} {surfaces}");
    assert!(!surfaces.contains("label=\"MCP\""), "{product} {surfaces}");

    let ts = Sdk::TypeScript.source("generated/handles.ts");
    let ts_class = between(&ts, "export class CDPSession ", "\n}");
    let ts_tab = indexed_tab(&root, &cdp, "cdp_session.on", "typescript");
    assert_handle(ts_tab, "// CDPSession", sdk_method(ts_class, "on(", " {\n"));

    let py = Sdk::Python.source("generated/handles.py");
    let py_class = between(&py, "class AsyncCDPSession(", "\nclass ");
    let py_tab = indexed_tab(&root, &cdp, "cdp_session.on", "python");
    assert_handle(
        py_tab,
        "# AsyncCDPSession",
        sdk_method(py_class, "def on(", ":\n"),
    );

    let rs = Sdk::Rust.source("generated/handles.rs");
    let rs_handle = between(&rs, "impl CdpSession {", "\n}");
    let rs_tab = tab_signature(&cdp, "rust");
    assert_handle(
        rs_tab,
        "// CDPSession",
        sdk_method(rs_handle, "pub fn on(", "{"),
    );
}

/// Covers: `story:1-47`
#[rstest]
#[case::page_pause_answer("page.pause_answer")]
#[case::usage_raise("usage.raise")]
fn the_api_index_omits_operations_without_sdk_handles(
    #[case] operation: &str,
    #[values("collie", "foxhound")] product: &str,
    #[values("typescript", "python")] language: &str,
) {
    let workspace = rendered_site();
    let root = workspace.path().join(DOCS).join(product);
    let index = fs::read_to_string(root.join(format!("api/{language}/index.md"))).unwrap();
    assert!(
        !index.contains(&format!("## [`{operation}`]")),
        "{product} {language} {operation}"
    );
}

enum Sdk {
    TypeScript,
    Python,
    Rust,
}

impl Sdk {
    fn source(&self, path: &str) -> String {
        let client = match self {
            Self::TypeScript => "sdks/typescript/collie-client/src",
            Self::Python => "sdks/python/collie-client/src/goodfetch_collie_client",
            Self::Rust => "crates/goodfetch-collie-client/src",
        };
        fs::read_to_string(repo_root().join(client).join(path)).unwrap()
    }
}

enum RustHandle {
    Method(&'static str, &'static [&'static str]),
    Listener,
}

/// The docs-site fixture itself contains neither a catalog nor a generated SDK.
///
/// Covers: `story:1-42`
#[rstest]
#[case::run_new_page(
    "run.new_page", "Run", "async newPage(", ("async def new_page(", ":\n"),
    RustHandle::Method("pub fn new_page(", &[".settings(Settings)"])
)]
#[case::page_goto(
    "page.goto", "Page", "async goto(", ("async def goto(", ":\n"),
    RustHandle::Method("pub fn goto(", &[".timeout(Duration)", ".wait_until(WaitUntil)"])
)]
#[case::run_started_as(
    "run.started_as", "Run", "startedAs(", ("@property\n    def started_as(", ":\n"),
    RustHandle::Method("pub fn started_as(", &[])
)]
#[case::session_on(
    "session.on", "Session", "on<Name", ("def on(", ":\n"), RustHandle::Listener
)]
#[case::page_on(
    "page.on", "Page", "on<Name", ("@overload\n    def on(", "\n    def on(self, event: str"),
    RustHandle::Listener
)]
fn operation_tab_matches_the_generated_handle(
    #[case] operation: &str,
    #[case] receiver: &str,
    #[case] typescript: &str,
    #[case] python: (&str, &str),
    #[case] rust: RustHandle,
    #[values("collie", "foxhound")] product: &str,
    #[values(Sdk::TypeScript, Sdk::Python, Sdk::Rust)] sdk: Sdk,
) {
    let workspace = rendered_site();
    let root = workspace.path().join(DOCS).join(product);
    let slug = operation.replace(['.', '_'], "-");
    let page = fs::read_to_string(root.join(format!("reference/operations/{slug}.mdx"))).unwrap();
    match sdk {
        Sdk::TypeScript => {
            let ts = sdk.source("generated/handles.ts");
            let class = between(&ts, &format!("export class {receiver} "), "\n}");
            let tab = indexed_tab(&root, &page, operation, "typescript");
            assert_handle(
                tab,
                &format!("// {receiver}"),
                sdk_method(class, typescript, " {\n"),
            );
        }
        Sdk::Python => {
            let py = sdk.source("generated/handles.py");
            let class = between(&py, &format!("class Async{receiver}("), "\nclass ");
            let tab = indexed_tab(&root, &page, operation, "python");
            let (method, body) = python;
            assert_handle(
                tab,
                &format!("# Async{receiver}"),
                sdk_method(class, method, body),
            );
        }
        Sdk::Rust => {
            let rust_tab = tab_signature(&page, "rust");
            let tab = rust_tab.split("\n//").next().unwrap();
            let owner = format!("// {receiver}");
            match rust {
                RustHandle::Method(method, builders) => {
                    let rs = sdk.source("generated/handles.rs");
                    let handle = between(&rs, &format!("impl {receiver} {{"), "\n}");
                    assert_handle(tab, &owner, sdk_method(handle, method, "{"));
                    let declaration = compact(rust_tab);
                    for builder in builders {
                        assert!(
                            declaration.contains(*builder),
                            "{product} {operation} {rust_tab}"
                        );
                    }
                }
                RustHandle::Listener => {
                    let events = sdk.source("generated/events.rs");
                    let handle = between(
                        &events,
                        &format!("impl super::handles::{receiver} {{"),
                        "\n}",
                    );
                    assert_handle(tab, &owner, sdk_method(handle, "pub fn events<", "{"));
                }
            }
        }
    }
}

/// The Connection and Run are handwritten. Their Session uses the generated method.
///
/// Covers: `story:1-42`, `story:1-47`
#[rstest]
#[case::typescript(Sdk::TypeScript)]
#[case::python(Sdk::Python)]
#[case::rust(Sdk::Rust)]
fn config_explain_shows_each_settings_scope(
    #[case] sdk: Sdk,
    #[values("collie", "foxhound")] product: &str,
) {
    let workspace = rendered_site();
    let root = workspace.path().join(DOCS).join(product);
    let page = fs::read_to_string(root.join("reference/operations/config-explain.mdx")).unwrap();
    let tab = match sdk {
        Sdk::TypeScript => indexed_tab(&root, &page, "config.explain", "typescript"),
        Sdk::Python => indexed_tab(&root, &page, "config.explain", "python"),
        Sdk::Rust => tab_signature(&page, "rust"),
    };
    let scopes = tab.split("\n\n").collect::<Vec<_>>();
    let [connection, run, session] = scopes.as_slice() else {
        panic!("expected Connection, Run and Session in {tab}");
    };
    match sdk {
        Sdk::TypeScript => {
            let interface = sdk.source("connection.ts");
            let runs = sdk.source("run.ts");
            let handles = sdk.source("generated/handles.ts");
            let sessions = between(&handles, "export class Session ", "\n}");
            assert_handle(
                connection,
                "// Connection",
                sdk_method(&interface, "explainSettings(", ";"),
            );
            assert_handle(
                run,
                "// Run",
                sdk_method(&runs, "async explainSettings(", " {"),
            );
            assert_handle(
                session,
                "// Session",
                sdk_method(sessions, "async explainSettings(", " {"),
            );
        }
        Sdk::Python => {
            let interface = sdk.source("connection_type.py");
            let runs = sdk.source("run.py");
            let handles = sdk.source("generated/handles.py");
            let sessions = between(&handles, "class AsyncSession(", "\nclass ");
            let method = "async def explain_settings(";
            assert_handle(
                connection,
                "# AsyncConnection",
                sdk_method(&interface, method, ":\n"),
            );
            assert_handle(run, "# AsyncRun", sdk_method(&runs, method, ":\n"));
            assert_handle(
                session,
                "# AsyncSession",
                sdk_method(sessions, method, ":\n"),
            );
        }
        Sdk::Rust => {
            let interface = sdk.source("connection_type.rs");
            let runs = sdk.source("run.rs");
            let handles = sdk.source("generated/handles.rs");
            let runs = between(&runs, "impl Run {", "\n}");
            let sessions = between(&handles, "impl Session {", "\n}");
            assert_handle(
                connection,
                "// Connection",
                sdk_method(&interface, "fn explain_settings(", ";"),
            );
            assert_handle(
                run,
                "// Run",
                sdk_method(runs, "pub fn explain_settings(", "{"),
            );
            assert_handle(
                session,
                "// Session",
                sdk_method(sessions, "pub fn explain_settings(", "{"),
            );
        }
    }
}

fn indexed_tab<'a>(root: &Path, page: &'a str, operation: &str, language: &str) -> &'a str {
    let index = fs::read_to_string(root.join(format!("api/{language}/index.md"))).unwrap();
    let slug = operation.replace(['.', '_'], "-");
    let header = format!("## [`{operation}`](../../reference/operations/{slug}.mdx)");
    let tab = tab_signature(page, language);
    assert_eq!(text_block(between(&index, &header, "\n## ")), tab);
    tab
}

fn assert_handle(tab: &str, class: &str, actual: &str) {
    let (owner, declaration) = tab.split_once('\n').unwrap();
    assert_eq!(owner, class);
    assert_eq!(compact(declaration), compact(actual));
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
        .replace("::goodfetch_protocol::settings::", "")
        .replace("crate::events::", "")
        .replace("crate::", "")
        .replace("settings::Settings", "Settings")
        .replace("std::time::Duration", "Duration")
        .replace(",)", ")")
        .replace(",>", ">")
        .replace(";}", "}")
}

fn write_json(path: &Path, value: &Value) {
    fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
}
