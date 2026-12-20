//! `xtask docs-samples extract`: every runnable block of each Product's
//! rendering of the docs pages and of the package READMEs, written to a file
//! for its tool under `target/docs-samples/` with `manifest.json` (ADR 0068,
//! as ADR 0097 amends it). A page both Products carry runs in Collie's
//! rendering and is checked statically in Foxhound's; no file holds the
//! online Proving ground's origin; a code block that carries the other
//! Product's names, or a page the rendering cannot read, fails and writes
//! nothing.

use rstest::rstest;
use serde_json::{Value, json};

use crate::common::workspace::{Finding, Workspace, finding};

const OUTPUT: &str = "target/docs-samples";

/// The manifest's entries for `page`'s `rendering`, each with the `fields`
/// named.
fn entries(workspace: &Workspace, page: &str, rendering: &str, fields: &[&str]) -> Vec<Value> {
    let manifest: Value =
        serde_json::from_str(&workspace.read_text(&format!("{OUTPUT}/manifest.json"))).unwrap();
    manifest["samples"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|sample| sample["page"] == page && sample["rendering"] == rendering)
        .map(|sample| {
            fields
                .iter()
                .map(|field| ((*field).to_owned(), sample[*field].clone()))
                .collect::<serde_json::Map<_, _>>()
                .into()
        })
        .collect()
}

fn sample(relative: &str) -> String {
    format!("{OUTPUT}/{relative}")
}

/// A workspace from the clean fixture with `case` copied to `page`, and
/// `xtask docs-samples extract` run in it.
fn extracted_with(case: &str, page: &str) -> (Workspace, crate::common::workspace::Outcome) {
    let workspace = Workspace::from_fixture("docs-samples");
    workspace.add_fixture_file(&format!("docs-samples-cases/{case}"), page);
    let outcome = workspace.xtask(&["docs-samples", "extract"]);
    (workspace, outcome)
}

#[test]
fn collie_rendering_of_a_page_both_products_carry_runs_every_sample() {
    let workspace = Workspace::from_fixture("docs-samples");

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    assert_eq!(outcome.findings(), vec![], "{}", outcome.stderr);
    assert_eq!(outcome.code, 0);
    let fields = [
        "line", "language", "markers", "runner", "product", "check", "file", "origin",
    ];
    assert_eq!(
        entries(&workspace, "docs/guide.mdx", "collie", &fields),
        vec![
            json!({"line": 7, "language": "ts", "markers": [], "runner": "vitest", "product": "collie", "check": "run", "file": "typescript/collie/docs/guide/line_7.ts", "origin": [11]}),
            json!({"line": 14, "language": "tsx", "markers": [], "runner": "vitest", "product": "collie", "check": "run", "file": "typescript/collie/docs/guide/line_14.tsx", "origin": [15]}),
            json!({"line": 18, "language": "python", "markers": [], "runner": "pytest", "product": "collie", "check": "run", "file": "python/collie/docs/guide/line_18.py", "origin": [22]}),
            json!({"line": 25, "language": "rust", "markers": [], "runner": "rustdoc", "product": "collie", "check": "run", "file": "rust/collie/docs/guide.md", "origin": [26]}),
            json!({"line": 30, "language": "console", "markers": [], "runner": "trycmd", "product": "collie", "check": "run", "file": "trycmd/collie/docs/guide/line_30.trycmd", "origin": [31]}),
            json!({"line": 35, "language": "json", "markers": ["mcp-request"], "runner": "rmcp", "product": "collie", "check": "run", "file": "mcp/collie/docs/guide/line_35.json", "origin": [40]}),
        ]
    );
}

#[test]
fn foxhound_rendering_of_a_page_both_products_carry_is_checked_statically() {
    let workspace = Workspace::from_fixture("docs-samples");

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    assert_eq!(
        entries(
            &workspace,
            "docs/guide.mdx",
            "foxhound",
            &["line", "product", "check", "file"]
        ),
        vec![
            json!({"line": 7, "product": "foxhound", "check": "static", "file": "typescript/foxhound/docs/guide/line_7.ts"}),
            json!({"line": 14, "product": "foxhound", "check": "static", "file": "typescript/foxhound/docs/guide/line_14.tsx"}),
            json!({"line": 18, "product": "foxhound", "check": "static", "file": "python/foxhound/docs/guide/line_18.py"}),
            json!({"line": 25, "product": "foxhound", "check": "static", "file": "rust/foxhound/docs/guide.md"}),
            json!({"line": 30, "product": "foxhound", "check": "listed", "file": null}),
            json!({"line": 35, "product": "foxhound", "check": "listed", "file": null}),
        ]
    );
}

/// Each file writes its rendering's names, holds the placeholder where the
/// page writes the online origin, and drops Twoslash's cut line; a `rust`
/// literal of the origin reads it from `GOODFETCH_DOCS_ORIGIN`.
#[rstest]
#[case::typescript_module(
    "typescript/collie/docs/guide/line_7.ts",
    "import { Collie } from \"@goodfetch/collie\";\nconst engine = await Collie.connect();\nawait engine.page.goto(\"__GOODFETCH_DOCS_ORIGIN__/catalog\");\n"
)]
#[case::foxhound_typescript_module(
    "typescript/foxhound/docs/guide/line_7.ts",
    "import { Foxhound } from \"@goodfetch/foxhound\";\nconst engine = await Foxhound.connect();\nawait engine.page.goto(\"__GOODFETCH_DOCS_ORIGIN__/catalog\");\n"
)]
#[case::python_module(
    "python/collie/docs/guide/line_18.py",
    "from goodfetch_collie import Collie\n\nengine = Collie.connect()\nengine.page.goto(\"__GOODFETCH_DOCS_ORIGIN__/catalog\")\n"
)]
#[case::rust_page_that_runs(
    "rust/collie/docs/guide.md",
    "```rust\n# macro_rules! goodfetch_docs_origin { ($path:literal) => { concat!(env!(\"GOODFETCH_DOCS_ORIGIN\"), $path) }; }\nlet catalog = goodfetch_docs_origin!(\"/catalog\");\nassert!(catalog.ends_with(\"/catalog\"));\n```\n"
)]
#[case::rust_page_checked_statically(
    "rust/foxhound/docs/guide.md",
    "```rust no_run\n# macro_rules! goodfetch_docs_origin { ($path:literal) => { concat!(env!(\"GOODFETCH_DOCS_ORIGIN\"), $path) }; }\nlet catalog = goodfetch_docs_origin!(\"/catalog\");\nassert!(catalog.ends_with(\"/catalog\"));\n```\n"
)]
#[case::console_session(
    "trycmd/collie/docs/guide/line_30.trycmd",
    "```console\n$ goodfetch-collie fetch __GOODFETCH_DOCS_ORIGIN__/catalog\n...\n```\n"
)]
fn extracted_file_holds_the_rendered_sample(#[case] file: &str, #[case] expected: &str) {
    let workspace = Workspace::from_fixture("docs-samples");

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    assert_eq!(workspace.read_text(&sample(file)), expected);
}

#[test]
fn extract_writes_rust_doctest_include_files_for_both_products() {
    let workspace = Workspace::from_fixture("docs-samples");

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    let collie = workspace.read_text(&sample("rust/collie/include.rs"));
    let foxhound = workspace.read_text(&sample("rust/foxhound/include.rs"));
    assert!(collie.contains("rust/collie/docs/guide.md"), "{collie}");
    assert!(
        foxhound.contains("rust/foxhound/docs/guide.md"),
        "{foxhound}"
    );
}

#[test]
fn mcp_pair_is_one_json_document() {
    let workspace = Workspace::from_fixture("docs-samples");

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    let pair: Value =
        serde_json::from_str(&workspace.read_text(&sample("mcp/collie/docs/guide/line_35.json")))
            .unwrap();
    assert_eq!(
        pair,
        json!({
            "request": {"method": "tools/call", "params": {"name": "fetch", "arguments": {"url": "__GOODFETCH_DOCS_ORIGIN__/catalog"}}},
            "answer": {"result": {"content": []}},
        })
    );
}

#[test]
fn no_extracted_file_holds_the_online_origin() {
    let workspace = Workspace::from_fixture("docs-samples");

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    let mut holding = Vec::new();
    let mut folders = vec![workspace.path().join(OUTPUT)];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
            } else if std::fs::read_to_string(&path)
                .unwrap()
                .contains("proving-ground.goodfetch.dev")
            {
                holding.push(path);
            }
        }
    }
    assert_eq!(holding, Vec::<std::path::PathBuf>::new());
}

/// The macro's hidden line follows the crate's attributes, its inner doc
/// comments among them, which a doctest takes only first.
#[test]
fn rust_origin_macro_follows_the_crate_attributes() {
    let (workspace, outcome) = extracted_with("rust-attributes.md", "docs/rust-attributes.md");

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    assert_eq!(
        workspace.read_text(&sample("rust/collie/docs/rust-attributes.md")),
        "```rust\n#![deny(warnings)]\n//! The sample's crate documentation, an attribute of the crate too.\n# macro_rules! goodfetch_docs_origin { ($path:literal) => { concat!(env!(\"GOODFETCH_DOCS_ORIGIN\"), $path) }; }\nlet catalog = goodfetch_docs_origin!(\"/catalog\");\n```\n"
    );
}

/// A `no_run` block is checked statically where it would run; a `console`
/// block or an MCP pair, which nothing checks statically, is only listed,
/// the pair whichever of its blocks is marked.
#[test]
fn no_run_block_does_not_run() {
    let (workspace, outcome) = extracted_with("no-run.md", "docs/no-run.md");

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    assert_eq!(
        entries(
            &workspace,
            "docs/no-run.md",
            "collie",
            &["line", "check", "file"]
        ),
        vec![
            json!({"line": 3, "check": "static", "file": "rust/collie/docs/no-run.md"}),
            json!({"line": 7, "check": "listed", "file": null}),
            json!({"line": 11, "check": "listed", "file": null}),
        ]
    );
    assert_eq!(
        workspace.read_text(&sample("rust/collie/docs/no-run.md")),
        "```rust no_run\nlet answer = 42;\n```\n"
    );
}

#[test]
fn page_foxhound_alone_carries_runs_on_foxhound() {
    let (workspace, outcome) = extracted_with("foxhound-only.md", "docs/foxhound-only.md");

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    assert_eq!(
        entries(
            &workspace,
            "docs/foxhound-only.md",
            "foxhound",
            &["line", "product", "check", "file"]
        ),
        vec![
            json!({"line": 5, "product": "foxhound", "check": "run", "file": "python/foxhound/docs/foxhound-only/line_5.py"}),
        ]
    );
    assert_eq!(
        entries(&workspace, "docs/foxhound-only.md", "collie", &["line"]),
        Vec::<Value>::new()
    );
    assert_eq!(
        workspace.read_text(&sample("python/foxhound/docs/foxhound-only/line_5.py")),
        "from goodfetch_foxhound import Foxhound\n"
    );
}

#[rstest]
#[case::python_package(
    "sdks/python/collie-client/README.md",
    json!({"rendering": "collie", "product": "collie", "check": "run", "file": "python/collie/sdks/python/collie-client/README/line_3.py"})
)]
#[case::npm_package(
    "sdks/typescript/foxhound/README.md",
    json!({"rendering": "foxhound", "product": "foxhound", "check": "run", "file": "typescript/foxhound/sdks/typescript/foxhound/README/line_3.ts"})
)]
fn readme_runs_on_its_package_product(#[case] readme: &str, #[case] expected: Value) {
    let workspace = Workspace::from_fixture("docs-samples");

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    let rendering = expected["rendering"].as_str().unwrap();
    assert_eq!(
        entries(
            &workspace,
            readme,
            rendering,
            &["rendering", "product", "check", "file"]
        ),
        vec![expected]
    );
}

/// The README of a folder with no package manifest, or of a package whose
/// path names no Product, is not read.
#[rstest]
#[case::no_package_manifest("sdks/typescript/collie/README.md", None)]
#[case::no_product_named(
    "sdks/typescript/shared/README.md",
    Some("sdks/typescript/shared/package.json")
)]
fn readme_not_published_with_a_product_is_not_read(
    #[case] readme: &str,
    #[case] manifest: Option<&str>,
) {
    let workspace = Workspace::from_fixture("docs-samples");
    workspace.add_fixture_file("docs-samples/sdks/typescript/foxhound/README.md", readme);
    if let Some(manifest) = manifest {
        workspace.write(manifest, b"{ \"name\": \"@goodfetch/shared\" }\n");
    }

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    assert_eq!(outcome.code, 0, "{}", outcome.stdout);
    for rendering in ["collie", "foxhound"] {
        assert_eq!(
            entries(&workspace, readme, rendering, &["line"]),
            Vec::<Value>::new()
        );
    }
}

/// The case page fails the names check wherever it is read.
#[rstest]
#[case::decisions("docs/adr/0001-install.md")]
#[case::agents_configuration("docs/agents/install.md")]
fn unpublished_docs_folder_is_not_read(#[case] page: &str) {
    let (_workspace, outcome) = extracted_with("foxhound-package.md", page);

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[rstest]
#[case::collie_executable_in_foxhound_rendering(
    "collie-executable.md",
    "foxhound:docs/collie-executable.md:4"
)]
#[case::foxhound_package_in_collie_rendering(
    "foxhound-package.md",
    "collie:docs/foxhound-package.md:4"
)]
fn code_block_carrying_the_other_product_name_fails(#[case] case: &str, #[case] subject: &str) {
    let (workspace, outcome) = extracted_with(case, &format!("docs/{case}"));

    assert_eq!(outcome.findings(), vec![finding("docs-names", subject)]);
    assert_eq!(outcome.code, 1);
    assert_eq!(workspace.read(&format!("{OUTPUT}/manifest.json")), None);
}

/// `goodfetch_collie_client` is not Collie's `goodfetch_collie`.
#[test]
fn longer_name_holding_a_product_name_passes() {
    let (_workspace, outcome) = extracted_with("longer-name.md", "docs/longer-name.md");

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

/// A part marked as naming Collie keeps Collie's names in both renderings,
/// and is checked statically on Collie in each.
#[test]
fn part_naming_a_product_is_checked_statically_on_it() {
    let (workspace, outcome) = extracted_with("names-part.mdx", "docs/names-part.mdx");

    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    for rendering in ["collie", "foxhound"] {
        assert_eq!(
            entries(
                &workspace,
                "docs/names-part.mdx",
                rendering,
                &["line", "product", "check"]
            ),
            vec![json!({"line": 5, "product": "collie", "check": "static"})]
        );
        assert_eq!(
            workspace.read_text(&sample(&format!(
                "typescript/{rendering}/docs/names-part/line_5.ts"
            ))),
            "import { Collie } from \"@goodfetch/collie\";\n"
        );
    }
}

/// A page the rendering cannot read fails once, at the line a writer
/// fixes, and leaves no sample behind, not even an earlier run's.
#[rstest]
#[case::unclosed_part("unclosed-part.md", "docs/unclosed-part.md:3")]
#[case::unknown_product("unknown-product.md", "docs/unknown-product.md:3")]
#[case::unclosed_front_matter("unclosed-front-matter.md", "docs/unclosed-front-matter.md:1")]
#[case::request_without_answer("request-without-answer.md", "docs/request-without-answer.md:3")]
fn page_the_rendering_cannot_read_fails(#[case] case: &str, #[case] subject: &str) {
    let workspace = Workspace::from_fixture("docs-samples");
    workspace.add_fixture_file(
        &format!("docs-samples-cases/{case}"),
        &format!("docs/{case}"),
    );
    workspace.write(&format!("{OUTPUT}/manifest.json"), b"{\"samples\": []}\n");

    let outcome = workspace.xtask(&["docs-samples", "extract"]);

    let expected: Vec<Finding> = vec![finding("docs-samples", subject)];
    assert_eq!(outcome.findings(), expected);
    assert_eq!(outcome.code, 1);
    assert_eq!(workspace.read(&format!("{OUTPUT}/manifest.json")), None);
}

#[test]
fn check_passes_when_language_check_and_runner_counts_match_manifest() {
    let workspace = Workspace::from_fixture("docs-samples");
    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stdout);

    // Unified language-check list from the docs build (docs pages + published package READMEs).
    let language_check = workspace.path().join("target/language-check.json");
    std::fs::write(
        &language_check,
        serde_json::to_string_pretty(&json!({
            "samples": [
                {"page": "docs/guide.mdx", "rendering": "collie", "line": 7, "language": "ts"},
                {"page": "docs/guide.mdx", "rendering": "collie", "line": 14, "language": "tsx"},
                {"page": "docs/guide.mdx", "rendering": "collie", "line": 18, "language": "python"},
                {"page": "docs/guide.mdx", "rendering": "collie", "line": 25, "language": "rust"},
                {"page": "docs/guide.mdx", "rendering": "collie", "line": 30, "language": "console"},
                {"page": "docs/guide.mdx", "rendering": "collie", "line": 35, "language": "json"},
                {"page": "docs/guide.mdx", "rendering": "foxhound", "line": 13, "language": "ts"},
                {"page": "docs/guide.mdx", "rendering": "foxhound", "line": 20, "language": "tsx"},
                {"page": "docs/guide.mdx", "rendering": "foxhound", "line": 24, "language": "python"},
                {"page": "docs/guide.mdx", "rendering": "foxhound", "line": 31, "language": "rust"},
                {"page": "docs/guide.mdx", "rendering": "foxhound", "line": 36, "language": "console"},
                {"page": "docs/guide.mdx", "rendering": "foxhound", "line": 41, "language": "json"},
                {"page": "sdks/python/collie-client/README.md", "rendering": "collie", "line": 3, "language": "python"},
                {"page": "sdks/typescript/foxhound/README.md", "rendering": "foxhound", "line": 3, "language": "ts"},
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let runner_counts = workspace.path().join("target/runner-counts.json");
    std::fs::write(
        &runner_counts,
        serde_json::to_string_pretty(&json!({
            "counts": [
                {"runner": "vitest", "product": "collie", "count": 2},
                {"runner": "vitest", "product": "foxhound", "count": 3},
                {"runner": "pytest", "product": "collie", "count": 2},
                {"runner": "pytest", "product": "foxhound", "count": 1},
                {"runner": "rustdoc", "product": "collie", "count": 1},
                {"runner": "rustdoc", "product": "foxhound", "count": 1},
                {"runner": "trycmd", "product": "collie", "count": 1},
                {"runner": "rmcp", "product": "collie", "count": 1},
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let outcome = workspace.xtask(&[
        "docs-samples",
        "check",
        "--language-check",
        language_check.to_str().unwrap(),
        "--runner-counts",
        runner_counts.to_str().unwrap(),
    ]);
    assert_eq!(outcome.findings(), vec![]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
}

#[test]
fn check_fails_when_manifest_misses_a_block_language_check_saw() {
    let workspace = Workspace::from_fixture("docs-samples");
    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stdout);

    let language_check = workspace.path().join("target/language-check.json");
    std::fs::write(
        &language_check,
        serde_json::to_string_pretty(&json!({
            "samples": [
                {"page": "docs/guide.mdx", "rendering": "collie", "line": 7, "language": "ts"},
                {"page": "docs/guide.mdx", "rendering": "collie", "line": 99, "language": "ts"},
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let outcome = workspace.xtask(&[
        "docs-samples",
        "check",
        "--language-check",
        language_check.to_str().unwrap(),
    ]);
    assert_eq!(outcome.code, 1);
    assert!(
        outcome
            .findings()
            .contains(&finding("docs-samples-count", "docs/guide.mdx:collie")),
        "expected docs-samples-count finding, got {:?}",
        outcome.findings()
    );
}

#[test]
fn check_fails_when_a_runner_count_differs_from_manifest() {
    let workspace = Workspace::from_fixture("docs-samples");
    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stdout);

    let runner_counts = workspace.path().join("target/runner-counts.json");
    std::fs::write(
        &runner_counts,
        serde_json::to_string_pretty(&json!({
            "counts": [
                {"runner": "vitest", "product": "collie", "count": 99},
                {"runner": "vitest", "product": "foxhound", "count": 3},
                {"runner": "pytest", "product": "collie", "count": 2},
                {"runner": "pytest", "product": "foxhound", "count": 1},
                {"runner": "rustdoc", "product": "collie", "count": 1},
                {"runner": "rustdoc", "product": "foxhound", "count": 1},
                {"runner": "trycmd", "product": "collie", "count": 1},
                {"runner": "rmcp", "product": "collie", "count": 1},
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let outcome = workspace.xtask(&[
        "docs-samples",
        "check",
        "--runner-counts",
        runner_counts.to_str().unwrap(),
    ]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.findings(),
        vec![finding("docs-samples-runner-count", "vitest:collie")]
    );
}

#[test]
fn check_fails_when_a_runner_with_samples_is_missing_from_runner_counts() {
    let workspace = Workspace::from_fixture("docs-samples");
    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stdout);

    let runner_counts = workspace.path().join("target/runner-counts.json");
    std::fs::write(
        &runner_counts,
        serde_json::to_string_pretty(&json!({
            "counts": [
                {"runner": "vitest", "product": "collie", "count": 2},
                {"runner": "vitest", "product": "foxhound", "count": 3},
                {"runner": "pytest", "product": "collie", "count": 2},
                {"runner": "pytest", "product": "foxhound", "count": 1},
                {"runner": "rustdoc", "product": "collie", "count": 1},
                {"runner": "rustdoc", "product": "foxhound", "count": 1},
                {"runner": "trycmd", "product": "collie", "count": 1},
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    let outcome = workspace.xtask(&[
        "docs-samples",
        "check",
        "--runner-counts",
        runner_counts.to_str().unwrap(),
    ]);
    assert_eq!(outcome.code, 1);
    assert_eq!(
        outcome.findings(),
        vec![finding("docs-samples-runner-count", "rmcp:collie")]
    );
}

/// A migration guide's "before" program lives in a file included by the page
/// rather than a fenced block, so `xtask docs-samples extract` skips it while
/// still extracting the "after" fenced block (ADR 0097, issue 150).
#[test]
fn migration_guide_included_before_program_is_not_extracted_as_sample() {
    let workspace = Workspace::from_fixture("docs-samples");
    workspace.write(
        "docs/migrate/before.ts",
        b"import { chromium } from \"playwright\";\nconst browser = await chromium.launch();\n",
    );
    workspace.write(
        "docs/migrate/from-playwright.mdx",
        b"---\nproducts: [collie]\n---\n\nimport CodeBlock from \"@theme/CodeBlock\";\nimport beforeCode from \"!!raw-loader!./before.ts\";\n\n## Before\n\n<CodeBlock language=\"ts\">{beforeCode}</CodeBlock>\n\n## After\n\n```ts\nimport { {{connection}} } from \"{{npm}}\";\nconst engine = await {{connection}}.connect();\n```\n",
    );

    let outcome = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(
        entries(
            &workspace,
            "docs/migrate/from-playwright.mdx",
            "collie",
            &["line", "language", "check", "file"]
        ),
        vec![json!({
            "line": 14,
            "language": "ts",
            "check": "run",
            "file": "typescript/collie/docs/migrate/from-playwright/line_14.ts"
        })]
    );
    assert_eq!(
        entries(&workspace, "docs/migrate/before.ts", "collie", &["line"]),
        Vec::<Value>::new()
    );
}

fn init_git_docs_repo() -> (Workspace, String) {
    let workspace = Workspace::from_fixture("docs-samples");
    workspace.git(&["init", "--quiet", "--initial-branch=main"]);
    workspace.git(&["config", "user.name", "Test User"]);
    workspace.git(&["config", "user.email", "test@example.test"]);
    workspace.git(&["add", "-A"]);
    workspace.git(&["commit", "--quiet", "-m", "Base docs"]);
    let base = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();
    (workspace, base)
}

fn output_val<'a>(stdout: &'a str, key: &str) -> &'a str {
    let prefix = format!("{key}=");
    stdout
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or_else(|| panic!("missing `{key}=` in stdout:\n{stdout}"))
}

/// Prose-only edits (even when inserting lines above existing runnable blocks
/// and shifting their line numbers) and edits to non-runnable (`text` /
/// `no_run`) blocks must yield zero changed runnable samples so zero language
/// sample runners are invoked (`N5`, #4344).
#[test]
fn changed_invokes_zero_runners_for_prose_and_non_runnable_edits() {
    let (workspace, base) = init_git_docs_repo();
    let original = workspace.read_text("docs/guide.mdx");
    let updated = original.replacen(
        "# Guide\n",
        "# Guide\n\nExtra prose line 1.\nExtra prose line 2.\n\n```text\nplain output\n```\n\n```console no_run\n$ collie --help\n```\n",
        1,
    );
    assert_ne!(updated, original);
    workspace.write("docs/guide.mdx", updated.as_bytes());
    workspace.write("README.md", b"# Top-level README prose edit\n");
    workspace.git(&["add", "-A"]);
    workspace.git(&["commit", "--quiet", "-m", "Prose and non-runnable edits"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let filter_path = workspace.path().join("target/changed-filter.json");
    let outcome = workspace.xtask(&[
        "docs-samples",
        "changed",
        "--base",
        &base,
        "--head",
        &head,
        "--write-filter",
        filter_path.to_str().unwrap(),
    ]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(output_val(&outcome.stdout, "count"), "0");
    assert_eq!(output_val(&outcome.stdout, "runners"), "");
    let files: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&filter_path).unwrap()).unwrap();
    assert!(files.is_empty(), "expected empty filter, got {files:?}");
}

/// Modifying a single runnable code sample triggers only that changed sample's
/// language runner and lists only its extracted file in the filter (`N5`, #4344).
#[rstest]
#[case::typescript(
    "await {{connection}}.connect();\nawait engine.page.goto(\"https://proving-ground.goodfetch.dev/catalog\");",
    "await {{connection}}.connect();\nawait engine.page.goto(\"https://proving-ground.goodfetch.dev/changed-ts\");",
    "vitest",
    "typescript/collie/docs/guide/line_7.ts"
)]
#[case::python(
    "engine = {{connection}}.connect()\nengine.page.goto(\"https://proving-ground.goodfetch.dev/catalog\")",
    "engine = {{connection}}.connect()\nengine.page.goto(\"https://proving-ground.goodfetch.dev/changed-py\")",
    "pytest",
    "python/collie/docs/guide/line_18.py"
)]
#[case::rust(
    "let catalog = \"https://proving-ground.goodfetch.dev/catalog\";",
    "let catalog = \"https://proving-ground.goodfetch.dev/changed-rs\";",
    "rustdoc",
    "rust/collie/docs/guide.md"
)]
#[case::console(
    "$ {{executable}} fetch https://proving-ground.goodfetch.dev/catalog",
    "$ {{executable}} fetch https://proving-ground.goodfetch.dev/changed-cli",
    "trycmd",
    "trycmd/collie/docs/guide/line_30.trycmd"
)]
#[case::mcp(
    "\"https://proving-ground.goodfetch.dev/catalog\"",
    "\"https://proving-ground.goodfetch.dev/changed-mcp\"",
    "rmcp",
    "mcp/collie/docs/guide/line_35.json"
)]
fn changed_selects_only_modified_runnable_samples_language_runner(
    #[case] find: &str,
    #[case] replace: &str,
    #[case] expected_runner: &str,
    #[case] expected_file: &str,
) {
    let (workspace, base) = init_git_docs_repo();
    let original = workspace.read_text("docs/guide.mdx");
    // For MCP the catalog URL appears in multiple blocks; replace only the last occurrence (MCP block).
    let updated = if expected_runner == "rmcp" {
        let idx = original.rfind(find).expect("find MCP block URL");
        let mut s = original.clone();
        s.replace_range(idx..idx + find.len(), replace);
        s
    } else {
        original.replacen(find, replace, 1)
    };
    assert_ne!(updated, original, "replacement did not match");
    workspace.write("docs/guide.mdx", updated.as_bytes());
    workspace.git(&["add", "-A"]);
    workspace.git(&["commit", "--quiet", "-m", "Edit single runnable sample"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stderr);

    let filter_path = workspace.path().join("target/changed-filter.json");
    let outcome = workspace.xtask(&[
        "docs-samples",
        "changed",
        "--base",
        &base,
        "--head",
        &head,
        "--write-filter",
        filter_path.to_str().unwrap(),
    ]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(output_val(&outcome.stdout, "runners"), expected_runner);
    let files: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&filter_path).unwrap()).unwrap();
    if expected_runner == "pytest" {
        // Editing a shared-page Python sample triggers both Collie's runnable
        // sample and Foxhound's static Python sample (BG-15).
        assert_eq!(output_val(&outcome.stdout, "count"), "2");
        assert_eq!(
            files,
            vec![
                expected_file.to_owned(),
                "python/foxhound/docs/guide/line_18.py".to_owned(),
            ]
        );
    } else if expected_runner == "vitest" {
        // Editing a shared-page TypeScript sample triggers both Collie's runnable
        // sample and Foxhound's static TypeScript sample (BUG-09).
        assert_eq!(output_val(&outcome.stdout, "count"), "2");
        assert_eq!(
            files,
            vec![
                expected_file.to_owned(),
                "typescript/foxhound/docs/guide/line_7.ts".to_owned(),
            ]
        );
    } else {
        assert_eq!(output_val(&outcome.stdout, "count"), "1");
        assert_eq!(files, vec![expected_file.to_owned()]);
    }
    if expected_runner == "rustdoc" {
        let rustdoc_collie = output_val(&outcome.stdout, "rustdoc_collie");
        assert!(
            !rustdoc_collie.is_empty(),
            "expected rustdoc module ident:\n{}",
            outcome.stdout
        );
        let include_rs = workspace.read_text("target/docs-samples/rust/collie/include.rs");
        assert!(
            include_rs.contains(&format!("pub mod {rustdoc_collie} {{}}")),
            "expected {rustdoc_collie} in include.rs:\n{include_rs}"
        );
    }
}

/// Adding a brand-new docs page with a runnable sample selects it cleanly even
/// though the file did not exist at the base commit (`N5`, #4344).
#[test]
fn changed_selects_runnable_sample_in_newly_added_page() {
    let (workspace, base) = init_git_docs_repo();
    workspace.write(
        "docs/new-page.md",
        b"---\nproducts: [collie]\n---\n\n# New Page\n\n```python\nfrom goodfetch_collie import Collie\nprint(Collie)\n```\n",
    );
    workspace.git(&["add", "-A"]);
    workspace.git(&["commit", "--quiet", "-m", "Add new docs page"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let outcome = workspace.xtask(&["docs-samples", "changed", "--base", &base, "--head", &head]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(output_val(&outcome.stdout, "count"), "1");
    assert_eq!(output_val(&outcome.stdout, "runners"), "pytest");
    assert_eq!(output_val(&outcome.stdout, "pytest_collie"), "1");
    assert_eq!(output_val(&outcome.stdout, "vitest_collie"), "0");
}

/// `compute_rustdoc_idents` reads from `head_commit` rather than the working
/// tree, so uncommitted edits on disk cannot skew the reported rustdoc module
/// identifiers (`K8`).
#[test]
fn changed_rustdoc_idents_read_head_commit_not_working_tree() {
    let (workspace, base) = init_git_docs_repo();
    workspace.write(
        "docs/collie/guide.md",
        b"---\nproducts: [collie]\n---\n\n# Guide\n\n```rust\nlet _ = 1 + 1;\n```\n",
    );
    workspace.git(&["add", "-A"]);
    workspace.git(&["commit", "--quiet", "-m", "Add rust sample"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    // Dirty the working tree with an extra rust sample before the committed one.
    workspace.write(
        "docs/collie/guide.md",
        b"---\nproducts: [collie]\n---\n\n# Guide\n\n```rust\nlet _ = 999;\n```\n\n```rust\nlet _ = 1 + 1;\n```\n",
    );

    let outcome = workspace.xtask(&["docs-samples", "changed", "--base", &base, "--head", &head]);
    assert_eq!(outcome.code, 0, "{}", outcome.stderr);
    assert_eq!(output_val(&outcome.stdout, "count"), "1");
    let rustdoc_collie = output_val(&outcome.stdout, "rustdoc_collie");
    assert_eq!(
        rustdoc_collie.split_whitespace().count(),
        1,
        "expected exactly 1 rustdoc ident from head commit:\n{}",
        outcome.stdout
    );
}

/// Proves `#4344` AC 4 (`K10`): a broken runnable docs sample in a changed docs
/// page is selected into the `GOODFETCH_DOCS_SAMPLES_FILTER` file, extracted,
/// and fails execution when run.
#[test]
fn broken_changed_runnable_sample_selected_and_fails_execution() {
    let (workspace, base) = init_git_docs_repo();
    workspace.write(
        "docs/collie/guide.md",
        b"---\nproducts: [collie]\n---\n\n# Guide\n\n```rust\nassert_eq!(1, 2, \"planted broken docs sample\");\n```\n",
    );
    workspace.git(&["add", "-A"]);
    workspace.git(&["commit", "--quiet", "-m", "Plant broken runnable sample"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let filter_path = workspace.path().join("changed-filter.json");
    let changed = workspace.xtask(&[
        "docs-samples",
        "changed",
        "--base",
        &base,
        "--head",
        &head,
        "--write-filter",
        filter_path.to_str().unwrap(),
    ]);
    assert_eq!(changed.code, 0, "{}", changed.stderr);
    assert_eq!(output_val(&changed.stdout, "count"), "1");
    assert_eq!(output_val(&changed.stdout, "runners"), "rustdoc");

    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stderr);

    let files: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&filter_path).unwrap()).unwrap();
    assert_eq!(files.len(), 1);
    let sample_file = workspace.path().join("target/docs-samples").join(&files[0]);
    assert!(sample_file.is_file(), "missing {}", sample_file.display());

    // Execute the extracted broken runnable sample via `rustdoc --test` and
    // assert non-zero exit status (failing the gate).
    let markdown = format!(
        "```rust\n{}\n```\n",
        std::fs::read_to_string(&sample_file).unwrap()
    );
    let md_path = workspace
        .path()
        .join("target/docs-samples/broken-sample.md");
    std::fs::write(&md_path, markdown).unwrap();
    let run = std::process::Command::new("rustdoc")
        .args(["--test", "--edition=2024"])
        .arg(&md_path)
        .output()
        .unwrap();
    assert!(
        !run.status.success(),
        "planted broken runnable docs sample unexpectedly passed:\n{}",
        String::from_utf8_lossy(&run.stdout)
    );
}

fn collect_mtimes(
    root: &std::path::Path,
) -> std::collections::BTreeMap<String, std::time::SystemTime> {
    fn walk(
        base: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, std::time::SystemTime>,
    ) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let mtime = std::fs::metadata(&path).unwrap().modified().unwrap();
                out.insert(rel, mtime);
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(root, root, &mut out);
    out
}

#[test]
fn extract_second_run_preserves_all_mtimes_when_inputs_unchanged() {
    let workspace = Workspace::from_fixture("docs-samples");
    let first = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(first.code, 0, "{}", first.stderr);

    let out_dir = workspace.path().join(OUTPUT);
    let before = collect_mtimes(&out_dir);
    assert!(before.contains_key("manifest.json"));
    assert!(before.contains_key("rust/collie/include.rs"));
    assert!(before.contains_key("rust/foxhound/include.rs"));

    let old = std::time::SystemTime::now() - std::time::Duration::from_hours(1);
    for rel in before.keys() {
        std::fs::OpenOptions::new()
            .write(true)
            .open(out_dir.join(rel))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
    }
    let aged = collect_mtimes(&out_dir);

    let second = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(second.code, 0, "{}", second.stderr);
    assert!(
        second.stdout.contains("(0 written, ") && second.stdout.contains(" unchanged, 0 pruned)"),
        "second extract with unchanged inputs should report 0 written and unchanged files, got: {}",
        second.stdout
    );

    let after = collect_mtimes(&out_dir);
    assert_eq!(
        aged, after,
        "second extract with unchanged inputs modified mtimes"
    );
}

#[test]
fn extract_selectively_updates_and_prunes_while_preserving_untouched_mtimes() {
    let workspace = Workspace::from_fixture("docs-samples");
    workspace.write(
        "docs/extra.mdx",
        b"---\nproducts: [collie]\n---\n\n```ts\nconsole.log(\"v1\");\n```\n",
    );
    assert_eq!(workspace.xtask(&["docs-samples", "extract"]).code, 0);

    let out_dir = workspace.path().join(OUTPUT);
    let old = std::time::SystemTime::now() - std::time::Duration::from_hours(1);
    let initial = collect_mtimes(&out_dir);
    let extra_rel = initial
        .keys()
        .find(|k| k.contains("extra"))
        .expect("extra sample extracted")
        .clone();
    let untouched_rel = initial
        .keys()
        .find(|k| !k.contains("extra") && *k != "manifest.json" && !k.ends_with("include.rs"))
        .expect("untouched sample extracted")
        .clone();

    for rel in initial.keys() {
        std::fs::OpenOptions::new()
            .write(true)
            .open(out_dir.join(rel))
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(old))
            .unwrap();
    }
    let aged_untouched = std::fs::metadata(out_dir.join(&untouched_rel))
        .unwrap()
        .modified()
        .unwrap();

    workspace.write(
        "docs/extra.mdx",
        b"---\nproducts: [collie]\n---\n\n```ts\nconsole.log(\"v2\");\n```\n",
    );
    assert_eq!(workspace.xtask(&["docs-samples", "extract"]).code, 0);
    assert!(
        std::fs::metadata(out_dir.join(&extra_rel))
            .unwrap()
            .modified()
            .unwrap()
            > aged_untouched,
        "edited sample should have updated mtime"
    );
    assert_eq!(
        std::fs::metadata(out_dir.join(&untouched_rel))
            .unwrap()
            .modified()
            .unwrap(),
        aged_untouched,
        "untouched sample mtime must be preserved on edit"
    );

    std::fs::remove_file(workspace.path().join("docs/extra.mdx")).unwrap();
    assert_eq!(workspace.xtask(&["docs-samples", "extract"]).code, 0);
    assert!(
        !out_dir.join(&extra_rel).exists(),
        "removed sample file must be pruned"
    );
    assert_eq!(
        std::fs::metadata(out_dir.join(&untouched_rel))
            .unwrap()
            .modified()
            .unwrap(),
        aged_untouched,
        "untouched sample mtime must be preserved on delete"
    );
}

#[test]
fn check_fails_closed_on_zero_count_files_and_run_id_mismatches() {
    let workspace = Workspace::from_fixture("docs-samples");
    assert_eq!(workspace.xtask(&["docs-samples", "extract"]).code, 0);

    let counts_dir = workspace.path().join("target/docs-samples-counts");
    std::fs::create_dir_all(&counts_dir).unwrap();

    let empty_outcome = workspace.xtask(&[
        "docs-samples",
        "check",
        "--runner-counts-dir",
        counts_dir.to_str().unwrap(),
        "--require-runner-counts",
        "--expected-run-id",
        "run-2",
    ]);
    assert_eq!(empty_outcome.code, 1, "zero count files must fail closed");

    std::fs::write(
        counts_dir.join("all.json"),
        serde_json::to_string_pretty(&json!({
            "counts": [
                {"runner": "vitest", "product": "collie", "count": 2, "run_id": "run-1"},
                {"runner": "vitest", "product": "foxhound", "count": 3, "run_id": "run-2"},
                {"runner": "pytest", "product": "collie", "count": 2, "run_id": "run-2"},
                {"runner": "pytest", "product": "foxhound", "count": 1, "run_id": "run-2"},
                {"runner": "rustdoc", "product": "collie", "count": 1, "run_id": "run-2"},
                {"runner": "rustdoc", "product": "foxhound", "count": 1, "run_id": "run-2"},
                {"runner": "trycmd", "product": "collie", "count": 1, "run_id": "run-2"},
                {"runner": "rmcp", "product": "collie", "count": 1},
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let stale_outcome = workspace.xtask(&[
        "docs-samples",
        "check",
        "--runner-counts-dir",
        counts_dir.to_str().unwrap(),
        "--expected-run-id",
        "run-2",
    ]);
    assert_eq!(
        stale_outcome.code, 1,
        "stale/missing run_id must fail closed"
    );
    let findings = stale_outcome.findings();
    assert!(
        findings.contains(&finding("docs-samples-runner-run-id", "vitest:collie")),
        "expected mismatched run_id finding, got {findings:?}"
    );
    assert!(
        findings.contains(&finding("docs-samples-runner-run-id", "rmcp:collie")),
        "expected missing run_id finding, got {findings:?}"
    );

    std::fs::write(
        counts_dir.join("all.json"),
        serde_json::to_string_pretty(&json!({
            "counts": [
                {"runner": "vitest", "product": "collie", "count": 2, "run_id": "run-2"},
                {"runner": "vitest", "product": "foxhound", "count": 3, "run_id": "run-2"},
                {"runner": "pytest", "product": "collie", "count": 2, "run_id": "run-2"},
                {"runner": "pytest", "product": "foxhound", "count": 1, "run_id": "run-2"},
                {"runner": "rustdoc", "product": "collie", "count": 1, "run_id": "run-2"},
                {"runner": "rustdoc", "product": "foxhound", "count": 1, "run_id": "run-2"},
                {"runner": "trycmd", "product": "collie", "count": 1, "run_id": "run-2"},
                {"runner": "rmcp", "product": "collie", "count": 1, "run_id": "run-2"},
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let ok_outcome = workspace.xtask(&[
        "docs-samples",
        "check",
        "--runner-counts-dir",
        counts_dir.to_str().unwrap(),
        "--require-runner-counts",
        "--expected-run-id",
        "run-2",
    ]);
    assert_eq!(
        ok_outcome.code, 0,
        "{}\n{}",
        ok_outcome.stdout, ok_outcome.stderr
    );
}

/// Editing or adding a `python no_run` static sample selects `pytest` in
/// `xtask docs-samples changed` and counts toward `pytest`'s expected sample
/// count in `xtask docs-samples check` (BG-15).
#[test]
fn changed_and_check_include_python_no_run_static_samples() {
    let (workspace, base) = init_git_docs_repo();
    let original = workspace.read_text("docs/guide.mdx");
    let updated = format!(
        "{original}\n```python no_run\nasync def check_only() -> None:\n    return None\n```\n"
    );
    workspace.write("docs/guide.mdx", updated.as_bytes());
    workspace.git(&["add", "-A"]);
    workspace.git(&["commit", "--quiet", "-m", "Add python no_run sample"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let filter_path = workspace.path().join("target/changed-filter.json");
    let changed = workspace.xtask(&[
        "docs-samples",
        "changed",
        "--base",
        &base,
        "--head",
        &head,
        "--write-filter",
        filter_path.to_str().unwrap(),
    ]);
    assert_eq!(changed.code, 0, "{}", changed.stderr);
    assert_eq!(output_val(&changed.stdout, "runners"), "pytest");
    assert_eq!(output_val(&changed.stdout, "pytest_collie"), "1");
    assert_eq!(output_val(&changed.stdout, "pytest_foxhound"), "1");
    let files: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&filter_path).unwrap()).unwrap();
    assert_eq!(
        files.len(),
        2,
        "expected collie + foxhound static sample files: {files:?}"
    );

    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stdout);
    let runner_counts = workspace.path().join("target/runner-counts.json");
    std::fs::write(
        &runner_counts,
        serde_json::to_string_pretty(&json!({
            "counts": [
                {"runner": "vitest", "product": "collie", "count": 2},
                {"runner": "vitest", "product": "foxhound", "count": 3},
                {"runner": "pytest", "product": "collie", "count": 3},
                {"runner": "pytest", "product": "foxhound", "count": 2},
                {"runner": "rustdoc", "product": "collie", "count": 1},
                {"runner": "rustdoc", "product": "foxhound", "count": 1},
                {"runner": "trycmd", "product": "collie", "count": 1},
                {"runner": "rmcp", "product": "collie", "count": 1},
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let checked = workspace.xtask(&[
        "docs-samples",
        "check",
        "--runner-counts",
        runner_counts.to_str().unwrap(),
    ]);
    assert_eq!(checked.code, 0, "{}\n{}", checked.stdout, checked.stderr);
}

/// Editing or adding a `ts no_run` static sample (including inside a package
/// README) selects `vitest` in `xtask docs-samples changed` and counts toward
/// `vitest`'s expected sample count in `xtask docs-samples check` (BUG-09).
#[test]
fn changed_and_check_include_typescript_no_run_static_samples() {
    let (workspace, base) = init_git_docs_repo();
    let original_readme = workspace.read_text("sdks/typescript/foxhound/README.md");
    let updated_readme =
        format!("{original_readme}\n```ts no_run\nexport const staticOnly = 1;\n```\n");
    workspace.write(
        "sdks/typescript/foxhound/README.md",
        updated_readme.as_bytes(),
    );
    workspace.git(&["add", "-A"]);
    workspace.git(&["commit", "--quiet", "-m", "Add ts no_run sample to README"]);
    let head = workspace.git(&["rev-parse", "HEAD"]).trim().to_owned();

    let filter_path = workspace.path().join("target/changed-filter.json");
    let changed = workspace.xtask(&[
        "docs-samples",
        "changed",
        "--base",
        &base,
        "--head",
        &head,
        "--write-filter",
        filter_path.to_str().unwrap(),
    ]);
    assert_eq!(changed.code, 0, "{}", changed.stderr);
    assert_eq!(output_val(&changed.stdout, "runners"), "vitest");
    assert_eq!(output_val(&changed.stdout, "vitest_foxhound"), "1");
    assert_eq!(output_val(&changed.stdout, "vitest_collie"), "0");
    let files: Vec<String> =
        serde_json::from_str(&std::fs::read_to_string(&filter_path).unwrap()).unwrap();
    assert_eq!(
        files.len(),
        1,
        "expected foxhound README static TS sample file: {files:?}"
    );

    let extract = workspace.xtask(&["docs-samples", "extract"]);
    assert_eq!(extract.code, 0, "{}", extract.stdout);
    let runner_counts = workspace.path().join("target/runner-counts.json");
    std::fs::write(
        &runner_counts,
        serde_json::to_string_pretty(&json!({
            "counts": [
                {"runner": "vitest", "product": "collie", "count": 2},
                {"runner": "vitest", "product": "foxhound", "count": 4},
                {"runner": "pytest", "product": "collie", "count": 2},
                {"runner": "pytest", "product": "foxhound", "count": 1},
                {"runner": "rustdoc", "product": "collie", "count": 1},
                {"runner": "rustdoc", "product": "foxhound", "count": 1},
                {"runner": "trycmd", "product": "collie", "count": 1},
                {"runner": "rmcp", "product": "collie", "count": 1},
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let checked = workspace.xtask(&[
        "docs-samples",
        "check",
        "--runner-counts",
        runner_counts.to_str().unwrap(),
    ]);
    assert_eq!(checked.code, 0, "{}\n{}", checked.stdout, checked.stderr);
}
