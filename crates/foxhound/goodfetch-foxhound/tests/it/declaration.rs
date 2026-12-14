//! Crawls declared as data (spec #611's #1514; ADR 0103), on Foxhound's
//! executable over stdio against the Proving ground: a `crawl.start` with
//! no handler takes a `declaration`, its Labels, what each of their pages
//! follows and extracts, its Datasets and settings, and the engine handles
//! every request itself, the program never sent a `crawl_request.handle`.
//! A start naming both `extraction` and `declaration` is `setting_invalid`,
//! and a declaration holding a handler or a Hook does not parse.

use goodfetch_test_client::Attached;
use goodfetch_test_support::{ProvingGround, TestEnv, ToolStatus};
use rstest::rstest;
use serde_json::{Value, json};

use crate::attached;
use crate::fetch_tiers::settings;

/// The Proving ground's seed the catalog crawls read.
const SEED: u64 = 1467;

/// The task whose oracle judges the catalog's products.
const TASK: &str = "catalog/1";

/// How many products the catalog lists.
const PRODUCTS: usize = 100;

/// A CSS locator in its JSON form.
fn css(selector: &str) -> Value {
    json!({ "kind": "css", "selector": selector })
}

/// The catalog crawled as data: each listing page follows its Next link
/// as a listing and each product's link as a product, and each product
/// page extracts its ID, name and price into the Dataset `products`, keyed
/// by ID; the declaration's own settings send every request on the HTTP
/// tier, with no delay between them.
fn catalog() -> Value {
    json!({
        "labels": [
            {
                "name": "listing",
                "follow": [
                    { "links": "a[rel=next]", "label": "listing" },
                    { "links": "li.product a", "label": "product" },
                ],
            },
            {
                "name": "product",
                "extract": [{
                    "dataset": "products",
                    "fields": {
                        "id": { "locator": css(".id") },
                        "name": { "locator": css("h1.name") },
                        "price": { "locator": css(".price"), "attribute": "data-price" },
                    },
                }],
            },
        ],
        "datasets": [{
            "name": "products",
            "schema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string" },
                    "name": { "type": "string" },
                    "price": { "type": "string" },
                },
                "required": ["id", "name", "price"],
            },
            "key": ["id"],
        }],
        "settings": {
            "fetch": { "tier": "http" },
            "politeness": { "domain": { "delay": 0 } },
        },
    })
}

/// Starts the crawl `run_id` of `seeds` from `declaration` under the
/// Proving ground's settings, waits for its Run to end, and answers the
/// start's reply and the value of every Record of `dataset`; the engine
/// must never send the program a handler request.
fn crawl(
    engine: &mut Attached,
    proving_ground: &ProvingGround,
    (run_id, seeds): (&str, &[Value]),
    declaration: &Value,
    dataset: &str,
) -> (Value, Vec<Value>) {
    let started = engine.call(
        "start",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": seeds,
            "datasets": [],
            "declaration": declaration,
            "settings": settings(proving_ground, &json!({})),
        }),
        &mut |handle| panic!("a declared crawl sent its program {handle}"),
    );
    if started.get("error").is_some() {
        return (started, Vec::new());
    }
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "records", "method": "run.records",
        "params": { "run_id": run_id, "dataset": dataset },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "records", "credits": 1000 },
    }));
    let mut records = Vec::new();
    loop {
        let message = engine
            .next()
            .expect("the engine closed before the reader answered");
        assert_ne!(
            message["method"], "crawl_request.handle",
            "a declared crawl sent its program {message}"
        );
        if message["method"] == "$/record" {
            records.push(message["params"]["record"]["value"].clone());
        } else if message["id"] == "records" {
            assert!(message.get("result").is_some(), "{message}");
            return (started, records);
        }
    }
}

/// A crawl started from a declaration with `follow` and `extract` fills
/// the Dataset it declares on the `catalog` family with no code: its
/// listing pages follow their Next links and their products' links, each
/// product page pushes one Record of its fields into `products`, and the
/// oracle verifies the hundred products.
///
/// Covers: `story:11-1069`, `operation:crawl.start`, `operation:run.records`
#[test]
fn a_crawl_declared_as_data_fills_its_declared_dataset_on_the_catalog() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = crate::site::engine_on(&env, &proving_ground);
    let start = proving_ground.start_url(TASK).unwrap();

    let (started, records) = crawl(
        &mut engine,
        &proving_ground,
        ("catalog", &[json!({ "url": start, "label": "listing" })]),
        &catalog(),
        "products",
    );
    assert!(engine.finished());

    let verdict = proving_ground
        .judge_records(TASK, ToolStatus::Success, &records)
        .unwrap();
    assert_eq!(
        (
            started["result"]["run_id"].clone(),
            records.len(),
            &verdict["outcome"]
        ),
        (json!("catalog"), PRODUCTS, &json!("verified")),
        "{verdict}"
    );
}

/// A start that cannot run as declared is refused before its Run begins:
/// one naming both `extraction` and `declaration` with `setting_invalid`, a
/// declaration holding a handler or a Hook, which none of its types
/// expresses, with `invalid_params`, a follow rule naming a Label the
/// declaration does not declare with `label_unknown`, and an extract
/// naming a Dataset it does not declare, or a start declaring a Dataset or
/// a Label beside the declaration, with `invalid_params`.
///
/// Covers: `story:11-1069`, `operation:crawl.start`
#[rstest]
#[case::extraction_and_declaration(
    json!({ "extraction": { "formats": { "markdown": true } }, "declaration": catalog() }),
    "setting_invalid"
)]
#[case::a_handler_in_the_declaration(
    json!({ "declaration": { "labels": [{ "name": "listing", "handler": "listing" }] } }),
    "invalid_params"
)]
#[case::a_hook_in_the_declaration(
    json!({ "declaration": { "labels": [{ "name": "listing" }], "hooks": [] } }),
    "invalid_params"
)]
#[case::a_follow_of_an_undeclared_label(
    json!({ "declaration": { "labels": [{
        "name": "listing",
        "follow": [{ "links": "a", "label": "product" }],
    }] } }),
    "label_unknown"
)]
#[case::an_extract_into_an_undeclared_dataset(
    json!({ "declaration": { "labels": [{
        "name": "listing",
        "extract": [{ "dataset": "products", "fields": { "id": { "locator": css(".id") } } }],
    }] } }),
    "invalid_params"
)]
#[case::a_dataset_beside_the_declaration(
    json!({ "declaration": catalog(), "datasets": [{ "name": "pages" }] }),
    "invalid_params"
)]
#[case::a_label_beside_the_declaration(
    json!({ "declaration": catalog(), "labels": { "page": {} } }),
    "invalid_params"
)]
fn a_start_that_cannot_run_as_declared_is_refused(#[case] start: Value, #[case] code: &str) {
    let env = TestEnv::new();
    let mut engine = attached(&env);
    let mut params = json!({
        "run_id": "declared",
        "seeds": [{ "url": "http://example.test/", "label": "listing" }],
        "datasets": [],
    });
    if let (Some(params), Some(start)) = (params.as_object_mut(), start.as_object()) {
        params.extend(start.clone());
    }
    let refused = engine.call("start", "crawl.start", &params, &mut |handle| {
        panic!("a refused crawl sent its program {handle}")
    });
    assert!(engine.finished());
    assert_eq!(refused["error"]["data"]["code"], json!(code), "{refused}");
}

/// Returns the repository root containing `recipes/`.
fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Checks that a settings map declares positive finite bounds for
/// `crawl.max_requests`, `crawl.max_depth`, `timeout.navigation`,
/// `timeout.first_byte`, and (when `require_run_timeout` is set, i.e. on
/// `goodfetch-recipe.toml`) `timeout.run`.
fn assert_explicit_recipe_bounds(
    source: &str,
    settings: &Value,
    require_run_timeout: bool,
) -> (u64, u64) {
    let max_requests = settings
        .pointer("/crawl/max_requests")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{source} must set numeric crawl.max_requests: {settings}"));
    assert!(max_requests > 0, "{source} crawl.max_requests must be > 0");
    let max_depth = settings
        .pointer("/crawl/max_depth")
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("{source} must set numeric crawl.max_depth: {settings}"));
    for pointer in ["/timeout/navigation", "/timeout/first_byte"] {
        let millis = settings
            .pointer(pointer)
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("{source} must set numeric {pointer}: {settings}"));
        assert!(millis > 0, "{source} {pointer} must be > 0");
    }
    if require_run_timeout {
        let run_ms = settings
            .pointer("/timeout/run")
            .and_then(Value::as_u64)
            .unwrap_or_else(|| panic!("{source} must set numeric /timeout/run: {settings}"));
        assert!(run_ms > 0, "{source} /timeout/run must be > 0");
    }
    (max_requests, max_depth)
}

/// All three shipped Recipes (`archive`, `monitoring`, `news`) validate as
/// Foxhound Recipe packages, parse cleanly against `CrawlDeclaration`, declare
/// multi-field Extraction with Dataset schemas, and set explicit
/// `crawl.max_requests`, `crawl.max_depth`, and timeout bounds (`#4682`).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test reads shipped recipe files from repository checkout"
)]
fn shipped_recipes_validate_schema_with_multi_field_extraction_and_explicit_bounds() {
    use goodfetch_engine::recipe;
    use goodfetch_engine::settings::Recipe;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::foxhound::declaration::CrawlDeclaration;

    let recipes_dir = repo_root().join("recipes");
    for (name, expected_dataset) in [
        ("archive", "archive"),
        ("monitoring", "snapshots"),
        ("news", "articles"),
    ] {
        let dir = recipes_dir.join(name);
        let pkg = recipe::package(&dir)
            .unwrap_or_else(|err| panic!("recipe `{name}` package invalid: {err:?}"));
        assert_eq!(pkg.manifest.name, name);
        assert_eq!(pkg.manifest.product, Product::Foxhound);
        Recipe::read(&pkg.manifest, Product::Foxhound)
            .unwrap_or_else(|err| panic!("recipe `{name}` manifest settings invalid: {err:?}"));

        let manifest_settings = Value::Object(pkg.manifest.settings.clone());
        let manifest_bounds = assert_explicit_recipe_bounds(
            &format!("recipes/{name}/goodfetch-recipe.toml"),
            &manifest_settings,
            true,
        );

        let decl_text = std::fs::read_to_string(dir.join(pkg.manifest.entry.path())).unwrap();
        let decl_value: Value = serde_json::from_str(&decl_text).unwrap();
        let decl: CrawlDeclaration = serde_json::from_value(decl_value.clone())
            .unwrap_or_else(|err| panic!("recipe `{name}` CrawlDeclaration invalid: {err}"));

        let decl_bounds = assert_explicit_recipe_bounds(
            &format!("recipes/{name}/crawl.json"),
            &Value::Object(decl.settings.clone()),
            false,
        );
        assert_eq!(
            manifest_bounds, decl_bounds,
            "recipe `{name}` manifest and crawl.json bounds must match"
        );

        assert!(
            !decl.labels.is_empty(),
            "recipe `{name}` must declare at least one Label"
        );
        let primary = &decl.labels[0];
        assert!(
            !primary.follow.is_empty(),
            "recipe `{name}` primary Label must define follow rules so depth/page bounds apply"
        );
        assert!(
            !primary.extract.is_empty(),
            "recipe `{name}` primary Label must define Extraction"
        );
        let extraction = &primary.extract[0];
        assert_eq!(extraction.dataset, expected_dataset);
        assert!(
            extraction.fields.declared().len() >= 4,
            "recipe `{name}` must define realistic multi-field Extraction (>= 4 fields), found {:?}",
            extraction.fields.declared()
        );
        let dataset = decl
            .datasets
            .iter()
            .find(|ds| ds.name == expected_dataset)
            .unwrap_or_else(|| panic!("recipe `{name}` missing dataset `{expected_dataset}`"));
        assert!(
            dataset.schema.is_some(),
            "recipe `{name}` dataset `{expected_dataset}` must declare a JSON Schema"
        );
    }
}

/// All three shipped Recipes (`archive`, `monitoring`, `news`) execute against
/// the local Proving ground (`article.localhost`), enforce their explicit
/// `crawl.max_requests` and `crawl.max_depth` bounds, and extract non-empty
/// multi-field structured Records (`#4682`).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "integration test reads shipped recipe declarations from repository checkout"
)]
fn shipped_recipes_enforce_bounds_and_extract_structured_records_on_proving_ground() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let recipes_dir = repo_root().join("recipes");

    // 200-page depth-3 tree on article.localhost (depth 0 = 1, depth 1 = 10, depth 2 = 100, depth 3 = 89).
    let root_url = proving_ground.url("article.localhost", "/sites/200/1");

    for (name, label, dataset, expected_fields) in [
        (
            "archive",
            "page",
            "archive",
            &["title", "document_id", "lead", "paragraphs", "outlinks"][..],
        ),
        (
            "monitoring",
            "page",
            "snapshots",
            &["title", "subject_id", "headline", "excerpt", "footer"][..],
        ),
        (
            "news",
            "article",
            "articles",
            &[
                "headline",
                "article_id",
                "standfirst",
                "body_paragraphs",
                "section_links",
            ][..],
        ),
    ] {
        let decl_text = std::fs::read_to_string(recipes_dir.join(name).join("crawl.json")).unwrap();
        let decl: Value = serde_json::from_str(&decl_text).unwrap();
        run_and_verify_shipped_recipe(
            &env,
            &proving_ground,
            &root_url,
            name,
            label,
            dataset,
            expected_fields,
            &decl,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "integration helper groups per-recipe expectations for readability"
)]
fn run_and_verify_shipped_recipe(
    env: &TestEnv,
    proving_ground: &ProvingGround,
    root_url: &str,
    name: &str,
    label: &str,
    dataset: &str,
    expected_fields: &[&str],
    decl: &Value,
) {
    let max_requests = decl
        .pointer("/settings/crawl/max_requests")
        .and_then(Value::as_u64)
        .unwrap();
    let max_depth = decl
        .pointer("/settings/crawl/max_depth")
        .and_then(Value::as_u64)
        .unwrap();

    let mut engine = crate::site::engine_on(env, proving_ground);
    let run_id = format!("recipe-{name}");
    let started = engine.call(
        "start",
        "crawl.start",
        &json!({
            "run_id": run_id,
            "seeds": [{ "url": root_url, "label": label }],
            "datasets": [],
            "declaration": decl,
            "settings": settings(proving_ground, &json!({
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "delay": 0, "concurrency": 8 } },
                "site_preferences": { "respect_robots_txt": false },
            })),
        }),
        &mut |handle| panic!("shipped recipe `{name}` sent handler call {handle}"),
    );
    assert!(
        started.get("error").is_none(),
        "recipe `{name}` failed to start: {started}"
    );

    let report = engine.call(
        "finish",
        "run.finish",
        &json!({ "run_id": run_id }),
        &mut |handle| panic!("shipped recipe `{name}` sent handler call {handle}"),
    );
    assert_eq!(
        report["result"]["lifecycle"],
        json!("finished"),
        "recipe `{name}` did not finish: {report}"
    );
    let requests = report["result"]["usage"]["requests"].as_u64().unwrap_or(0);
    // Fan-out-10 tree upper bound at depth `d` is `1 + 10 + 100 + ...`.
    let max_pages_at_depth: u64 = (0..=max_depth)
        .map(|d| 10_u64.pow(u32::try_from(d).unwrap()))
        .sum();
    let expected_cap = max_requests.min(max_pages_at_depth);
    assert!(
        requests > 0 && requests <= expected_cap,
        "recipe `{name}` exceeded bound (requests={requests}, max_requests={max_requests}, max_depth={max_depth}, cap={expected_cap}): {report}"
    );
    assert!(
        requests < 200,
        "recipe `{name}` failed to cap crawl below 200-page site (requests={requests})"
    );

    let records = read_all_records(&mut engine, &run_id, dataset);
    assert!(engine.finished());
    assert!(
        !records.is_empty(),
        "recipe `{name}` extracted zero records into `{dataset}`"
    );
    assert_eq!(
        u64::try_from(records.len()).unwrap(),
        requests,
        "recipe `{name}` should extract one Record per crawled page"
    );
    assert_non_empty_fields(name, &records, expected_fields);
}

fn assert_non_empty_fields(name: &str, records: &[Value], expected_fields: &[&str]) {
    for record in records {
        for field in expected_fields {
            let value = record
                .get(*field)
                .unwrap_or_else(|| panic!("recipe `{name}` record missing `{field}`: {record}"));
            match value {
                Value::String(s) => assert!(
                    !s.trim().is_empty(),
                    "recipe `{name}` field `{field}` was empty: {record}"
                ),
                Value::Array(items) => assert!(
                    !items.is_empty(),
                    "recipe `{name}` list field `{field}` was empty: {record}"
                ),
                other => {
                    panic!("recipe `{name}` field `{field}` had unexpected value {other}: {record}")
                }
            }
        }
    }
}

fn read_all_records(engine: &mut Attached, run_id: &str, dataset: &str) -> Vec<Value> {
    engine.send(&json!({
        "jsonrpc": "2.0", "id": "records", "method": "run.records",
        "params": { "run_id": run_id, "dataset": dataset },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0", "method": "$/credit", "params": { "id": "records", "credits": 1000 },
    }));
    let mut records = Vec::new();
    loop {
        let message = engine
            .next()
            .expect("the engine closed before run.records answered");
        if message["method"] == "$/record" {
            records.push(message["params"]["record"]["value"].clone());
        } else if message["id"] == "records" {
            assert!(message.get("result").is_some(), "{message}");
            return records;
        }
    }
}
