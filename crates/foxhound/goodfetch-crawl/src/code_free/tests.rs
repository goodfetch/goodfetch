//! The code-free crawl's declarations as functions of its extraction: the
//! Dataset `pages` declared from the formats request, a Record of a page
//! checked against it, and the sitemap seeds `follow: sitemap` adds; and
//! the code-free crawl, extraction or declaration, a run file keeps; and
//! a declaration merged into its start.
#![expect(
    clippy::disallowed_methods,
    reason = "tests read run files and trace files on disk, on no Shared path (ADR 0140)"
)]

use goodfetch_protocol::point_in_time;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::sync::{AtomicU64, Ordering};

use goodfetch_counted_work::Row;
use goodfetch_dataset::Datasets;
use goodfetch_engine::CallError;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::settings::SettingsError;
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::crawl::{CrawlExtraction, CrawlStartParams, Seed};
use goodfetch_protocol::foxhound::dataset::RecordData;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::PageFormats;
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::{
    CodeFreeCrawl, Pages, TABLES, dataset, declare_into, declared, read, record, record_again,
    record_of, sitemap_seeds,
};
use crate::start::tests::{
    Reply, crawl_on, dependencies, engine_with, records, run_file, run_folder, work_items,
};

fn extraction(value: Value) -> CrawlExtraction {
    serde_json::from_value(value).unwrap()
}

fn formats(value: Value) -> PageFormats {
    serde_json::from_value(value).unwrap()
}

fn pushed(data: &Value) -> Vec<RecordData> {
    vec![RecordData::of(data).unwrap()]
}

/// The Dataset `pages` is keyed by `url`, its schema generated from the
/// formats request: a page's Record holding the formats asked for, its
/// status and when it was read checks against it, while one missing a
/// format asked for, or holding one not asked for, is refused.
///
/// Covers: `story:6-304`
#[test]
fn the_pages_schema_is_generated_from_the_formats_request_and_a_pages_record_holds_to_it() {
    let extraction = extraction(json!({ "formats": { "markdown": true, "links": true } }));
    let declared = dataset(&extraction, &goodfetch_counted_work::CountedWork::default()).unwrap();
    let datasets = Datasets::declare(std::slice::from_ref(&declared)).unwrap();
    let page = formats(json!({
        "url": "http://site.test/a",
        "base_url": "http://site.test/a",
        "main_content": "found",
        "markdown": "# A",
        "links": [{ "url": "http://site.test/b", "href": "/b", "text": "B", "rel": [] }],
    }));
    let at = point_in_time::from_rfc3339("2026-10-26T10:00:00Z").unwrap();
    let record = record_of(&page, Some(200), at, &[], &Map::new()).value();
    let mut without_links = record.clone();
    without_links.as_object_mut().unwrap().remove("links");
    let mut with_html = record.clone();
    with_html["html"] = json!("<p>A</p>");

    assert_eq!(
        (
            declared.name.as_str(),
            declared.key.clone(),
            record["status"].clone(),
            record["fetched_at"].clone(),
            datasets
                .check_pushed(
                    "pages",
                    pushed(&record),
                    &goodfetch_counted_work::CountedWork::default(),
                )
                .is_ok(),
            datasets
                .check_pushed(
                    "pages",
                    pushed(&without_links),
                    &goodfetch_counted_work::CountedWork::default(),
                )
                .is_ok(),
            datasets
                .check_pushed(
                    "pages",
                    pushed(&with_html),
                    &goodfetch_counted_work::CountedWork::default(),
                )
                .is_ok(),
        ),
        (
            "pages",
            vec!["url".to_owned()],
            json!(200),
            json!("2026-10-26T10:00:00Z"),
            true,
            false,
            false,
        )
    );
}

/// The start declares the Label `page` and the Dataset `pages`, and
/// refuses a Dataset of the program's own with `invalid_params`.
///
/// Covers: `story:6-304`
#[test]
fn the_start_declares_page_and_pages_and_refuses_a_dataset_of_its_own() {
    let extraction = extraction(json!({ "formats": { "markdown": true } }));
    let (mut labels, mut datasets) = (BTreeMap::new(), Vec::new());
    let (pages, work) = (
        Pages::default(),
        goodfetch_counted_work::CountedWork::default(),
    );
    let refused = goodfetch_test_support::runtime().block_on(async {
        declare_into(
            &extraction,
            &Map::new(),
            &mut labels,
            &mut datasets,
            &pages,
            &work,
        )
        .await
        .unwrap();
        declare_into(
            &extraction,
            &Map::new(),
            &mut BTreeMap::new(),
            &mut datasets.clone(),
            &pages,
            &work,
        )
        .await
        .map(drop)
    });
    assert_eq!(
        (
            labels.keys().cloned().collect::<Vec<_>>(),
            datasets
                .iter()
                .map(|declared| declared.name.clone())
                .collect::<Vec<_>>(),
            refused.map_err(|error| error.code()),
        ),
        (
            vec!["page".to_owned()],
            vec!["pages".to_owned()],
            Err("invalid_params"),
        )
    );
}

/// `follow: sitemap` adds one robots.txt sitemap seed per site of the
/// request seeds, every entry given the Label `page`; the other modes
/// add none.
///
/// Covers: `story:6-304`
#[test]
fn follow_sitemap_seeds_each_seed_sites_robots_txt_once() {
    let seeds: Vec<Seed> = serde_json::from_value(json!([
        { "url": "http://site.test:8080/a?x=1#f", "label": "page" },
        { "url": "http://site.test:8080/b", "label": "page" },
        { "url": "https://other.test/", "label": "page" },
    ]))
    .unwrap();
    let added = |follow: &str| {
        serde_json::to_value(sitemap_seeds(
            &extraction(json!({ "formats": { "markdown": true }, "follow": follow })),
            &seeds,
        ))
        .unwrap()
    };
    assert_eq!(
        (added("sitemap"), added("scope"), added("none")),
        (
            json!([
                { "sitemap": "http://site.test:8080/robots.txt", "rules": [{ "pattern": "**", "label": "page" }] },
                { "sitemap": "https://other.test/robots.txt", "rules": [{ "pattern": "**", "label": "page" }] },
            ]),
            json!([]),
            json!([]),
        )
    );
}

/// A field takes its transform's type, or null, in the schema of `pages`,
/// which requires it: a Record holding each field's value, or null, holds
/// to it, while one missing a field, or holding a text where a number is
/// typed, is refused.
///
/// Covers: `story:6-304`
#[test]
fn the_pages_schema_holds_each_fields_type() {
    let extraction = extraction(json!({
        "formats": { "markdown": true },
        "fields": {
            "name": { "locator": { "kind": "css", "selector": "h1" } },
            "price": {
                "locator": { "kind": "css", "selector": ".price" },
                "transform": { "kind": "number", "locale": "de-DE" },
            },
        },
    }));
    let declared = dataset(&extraction, &goodfetch_counted_work::CountedWork::default()).unwrap();
    let datasets = Datasets::declare(std::slice::from_ref(&declared)).unwrap();
    let page = formats(json!({
        "url": "http://site.test/a",
        "base_url": "http://site.test/a",
        "main_content": "found",
        "markdown": "# A",
    }));
    let at = point_in_time::from_rfc3339("2026-10-26T10:00:00Z").unwrap();
    let with = |name: Value, price: Value| {
        let mut fields = Map::new();
        fields.insert("name".to_owned(), name);
        fields.insert("price".to_owned(), price);
        record_of(&page, Some(200), at, extraction.fields.declared(), &fields).value()
    };
    let mut without_price = with(json!("Delta kite"), json!(1099.98));
    without_price.as_object_mut().unwrap().remove("price");

    assert_eq!(
        (
            declared.schema.as_ref().unwrap()["properties"]["price"].clone(),
            datasets
                .check_pushed(
                    "pages",
                    pushed(&with(json!("Delta kite"), json!(1099.98))),
                    &goodfetch_counted_work::CountedWork::default(),
                )
                .is_ok(),
            datasets
                .check_pushed(
                    "pages",
                    pushed(&with(Value::Null, Value::Null)),
                    &goodfetch_counted_work::CountedWork::default(),
                )
                .is_ok(),
            datasets
                .check_pushed(
                    "pages",
                    pushed(&without_price),
                    &goodfetch_counted_work::CountedWork::default(),
                )
                .is_ok(),
            datasets
                .check_pushed(
                    "pages",
                    pushed(&with(json!("Delta kite"), json!("1099.98"))),
                    &goodfetch_counted_work::CountedWork::default(),
                )
                .is_ok(),
        ),
        (
            json!({ "type": ["number", "null"] }),
            true,
            true,
            false,
            false
        )
    );
}

/// The start refuses with `invalid_params` a field whose name a format's
/// property, `status` or `fetched_at` takes, and a field the engine could
/// never read.
///
/// Covers: `story:6-304`
#[rstest::rstest]
#[case::a_formats_property(json!({ "url": { "locator": { "kind": "css", "selector": "a" } } }))]
#[case::status(json!({ "status": { "locator": { "kind": "css", "selector": "p" } } }))]
#[case::fetched_at(json!({ "fetched_at": { "locator": { "kind": "css", "selector": "p" } } }))]
#[case::an_unreadable_field(json!({ "name": { "locator": { "kind": "css", "selector": "h1[" } } }))]
#[case::an_xpath_the_engine_refuses(json!({ "name": { "locator": { "kind": "xpath", "selector": "//h1[" } } }))]
fn the_start_refuses_a_field_it_cannot_hold_or_read(#[case] fields: Value) {
    let extraction = extraction(json!({ "formats": { "markdown": true }, "fields": fields }));

    let refused = goodfetch_test_support::runtime().block_on(declare_into(
        &extraction,
        &Map::new(),
        &mut BTreeMap::new(),
        &mut Vec::new(),
        &Pages::default(),
        &goodfetch_counted_work::CountedWork::default(),
    ));

    assert_eq!(
        refused.map(drop).map_err(|error| error.code()),
        Err("invalid_params")
    );
}

/// Two starts in one engine reading the same extraction share the Dataset
/// `pages` built for the first, its schema generated and its validator
/// compiled once; a start reading another extraction builds its own
/// (issue 2204).
#[test]
fn two_starts_of_one_extraction_build_the_dataset_pages_once() {
    let (pages, work) = (
        Pages::default(),
        goodfetch_counted_work::CountedWork::default(),
    );
    let asked = extraction(json!({ "formats": { "markdown": true } }));
    let other = extraction(json!({ "formats": { "html": true } }));
    let (first, second, third) = goodfetch_test_support::runtime().block_on(async {
        (
            pages.of(&asked, &work).await.unwrap(),
            pages.of(&asked, &work).await.unwrap(),
            pages.of(&other, &work).await.unwrap(),
        )
    });
    assert_eq!(
        (Arc::ptr_eq(&first, &second), Arc::ptr_eq(&first, &third)),
        (true, false)
    );
}

/// A page's Record holds its formats, its status, when it was read, then
/// its fields' values in the order its extraction declared them, which
/// need not be alphabetical (issue 2394).
///
/// Covers: `story:6-304`
#[test]
fn a_pages_record_holds_its_formats_then_its_fields_in_the_order_declared() {
    let extraction: CrawlExtraction = serde_json::from_str(
        r#"{
            "formats": { "markdown": true, "html": true, "text": true, "links": true },
            "fields": {
                "price": { "locator": { "kind": "css", "selector": ".price" } },
                "name": { "locator": { "kind": "css", "selector": "h1" } }
            }
        }"#,
    )
    .unwrap();
    let page = formats(json!({
        "url": "http://site.test/a",
        "base_url": "http://site.test/",
        "main_content": "found",
        "markdown": "# A",
        "html": "<h1>A</h1>",
        "text": "A",
        "links": [{ "url": "http://site.test/b", "href": "/b", "text": "B", "rel": [] }],
    }));
    let at = point_in_time::from_rfc3339("2026-10-26T10:00:00Z").unwrap();
    let mut fields = Map::new();
    fields.insert("name".to_owned(), json!("Delta kite"));
    fields.insert("price".to_owned(), json!(1099.98));

    let record = record_of(&page, None, at, extraction.fields.declared(), &fields);

    assert_eq!(
        record.json(),
        concat!(
            r#"{"url":"http://site.test/a","base_url":"http://site.test/","main_content":"found","#,
            r##""markdown":"# A","html":"<h1>A</h1>","text":"A","##,
            r#""links":[{"url":"http://site.test/b","href":"/b","text":"B","rel":[]}],"#,
            r#""status":null,"fetched_at":"2026-10-26T10:00:00Z","price":1099.98,"name":"Delta kite"}"#,
        )
    );
}

/// A run file keeps a crawl's declaration as it keeps an extraction, and a
/// start under the Run's ID that brings an extraction in its place, or
/// neither, leaves only what it brought: the resumed Run reads what its
/// last start declared.
///
/// Covers: `story:11-1069`
#[test]
fn a_run_file_keeps_the_code_free_crawl_its_last_start_brought() {
    let connection = Connection::open_in_memory().unwrap();
    for statement in TABLES.statements {
        connection.execute_batch(statement).unwrap();
    }
    let declared = CodeFreeCrawl::Declaration(
        serde_json::from_value(json!({
            "labels": [{ "name": "listing", "follow": [{ "links": "a", "label": "listing" }] }],
        }))
        .unwrap(),
    );
    let extracted =
        CodeFreeCrawl::Extraction(extraction(json!({ "formats": { "markdown": true } })));

    record(&connection, Some(&declared)).unwrap();
    let first = read(&connection).unwrap();
    record_again(&connection, Some(&extracted)).unwrap();
    let second = read(&connection).unwrap();
    record_again(&connection, None).unwrap();

    assert_eq!(
        (first, second, read(&connection).unwrap()),
        (Some(declared), Some(extracted), None)
    );
}

/// `code_free::record` never writes raw `cookie_header` secrets in a
/// `CrawlDeclaration`'s Label settings in plaintext into
/// `code_free_declaration` (ADR 0015, ADR 0056; #1615).
///
/// Covers: `story:5-136`, `setting:session.source`
#[test]
fn code_free_record_redacts_cookie_header_in_declaration_table() {
    let connection = Connection::open_in_memory().unwrap();
    for statement in TABLES.statements {
        connection.execute_batch(statement).unwrap();
    }
    let secret = "sid=code-free-secret-cookie";
    let declared = CodeFreeCrawl::Declaration(
        serde_json::from_value(json!({
            "labels": [{
                "name": "member",
                "settings": {
                    "session": {
                        "source": {
                            "kind": "cookie_header",
                            "header": secret,
                            "domain": "example.com",
                        }
                    }
                },
                "follow": [{ "links": "a", "label": "member" }]
            }],
        }))
        .unwrap(),
    );

    record(&connection, Some(&declared)).unwrap();

    let raw: String = connection
        .query_row(
            "SELECT declaration FROM code_free_declaration WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        !raw.contains(secret),
        "code_free_declaration leaked raw cookie_header secret: {raw}"
    );
}

/// The start `start`, its `declaration` merged into it by a Foxhound
/// engine, or the code of its refusal: for a refused setting, the code
/// the settings gave.
fn merged(start: Value) -> Result<CrawlStartParams, &'static str> {
    let mut params: CrawlStartParams = serde_json::from_value(start).unwrap();
    let setting = Cell::new(None);
    let refused = |error: &SettingsError| {
        setting.set(Some(error.code()));
        CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
    };
    let work = goodfetch_counted_work::CountedWork::default();
    match declared::merge(&mut params, Product::Foxhound, &work, &refused) {
        Ok(()) => Ok(params),
        Err(error) => Err(setting.get().unwrap_or(error.code())),
    }
}

/// A declaration's settings lie beneath the start's: a key both set takes
/// the start's value whole, and a key only the declaration sets takes the
/// declaration's; its seeds follow the start's.
///
/// Covers: `story:11-1069`
#[test]
fn a_declaration_lies_beneath_its_start() {
    let params = merged(json!({
        "seeds": [{ "url": "http://site.test/", "label": "listing" }],
        "datasets": [],
        "settings": { "fetch": { "tier": "browser" } },
        "declaration": {
            "seeds": [{ "url": "http://site.test/more", "label": "listing" }],
            "labels": [{ "name": "listing" }],
            "settings": {
                "fetch": { "tier": "http" },
                "crawl": { "max_depth": 3 },
            },
        },
    }))
    .unwrap();

    assert_eq!(
        (
            Value::Object(params.settings),
            params
                .seeds
                .iter()
                .map(|seed| serde_json::to_value(seed).unwrap()["url"].clone())
                .collect::<Vec<_>>(),
        ),
        (
            json!({ "fetch.tier": "browser", "crawl.max_depth": 3 }),
            vec![json!("http://site.test/"), json!("http://site.test/more")],
        )
    );
}

/// A declaration is refused for a setting a Recipe never sets, and for
/// one field name read two ways across one Label's extracts; the same
/// field read alike in two extracts is one field.
///
/// Covers: `story:11-1069`
#[rstest::rstest]
#[case::a_setting_a_recipe_never_sets(
    json!({ "proxy": { "country": "US" } }),
    json!([]),
    Err("setting_locked")
)]
#[case::one_field_read_two_ways(
    json!({}),
    json!([
        { "dataset": "a", "fields": { "name": { "locator": { "kind": "css", "selector": "h1" } } } },
        { "dataset": "b", "fields": { "name": { "locator": { "kind": "css", "selector": "h2" } } } },
    ]),
    Err("invalid_params")
)]
#[case::one_field_read_alike(
    json!({}),
    json!([
        { "dataset": "a", "fields": { "name": { "locator": { "kind": "css", "selector": "h1" } } } },
        { "dataset": "b", "fields": { "name": { "locator": { "kind": "css", "selector": "h1" } } } },
    ]),
    Ok(())
)]
fn a_declaration_is_refused_for_what_it_may_not_declare(
    #[case] settings: Value,
    #[case] extract: Value,
    #[case] expected: Result<(), &str>,
) {
    let outcome = merged(json!({
        "seeds": [{ "url": "http://site.test/", "label": "listing" }],
        "datasets": [],
        "declaration": {
            "labels": [{ "name": "listing", "extract": extract }],
            "datasets": [{ "name": "a" }, { "name": "b" }],
            "settings": settings,
        },
    }));

    assert_eq!(outcome.map(|_| ()), expected);
}

fn warning_codes(report: &Value) -> Vec<&str> {
    report["warnings"]
        .as_array()
        .map(|listed| {
            listed
                .iter()
                .filter_map(|warning| warning["code"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn weakened_keys(report: &Value) -> Vec<&str> {
    report["weakened"]
        .as_array()
        .map(|listed| {
            listed
                .iter()
                .filter_map(|setting| setting["key"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn verdict_reasons(report: &Value) -> Vec<&str> {
    report["verdict_reasons"]
        .as_array()
        .map(|given| {
            given
                .iter()
                .filter_map(|reason| reason["code"].as_str())
                .collect()
        })
        .unwrap_or_default()
}

fn record_provenances(connection: &Connection) -> Vec<Value> {
    let mut statement = connection
        .prepare("SELECT provenance FROM records ORDER BY dataset, number")
        .unwrap();
    statement
        .query_map([], |row| {
            Ok(serde_json::from_str(&row.get::<_, String>(0)?).unwrap())
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn provenance_lines(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let path = run_folder(env, run_id)
        .join("trace")
        .join("provenance.jsonl");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn article_page(title: &str, secret: &str, next: Option<&str>) -> Page {
    let link = next
        .map(|href| format!(r#"<p><a href="{href}">Next article</a></p>"#))
        .unwrap_or_default();
    Page::html(format!(
        "<!doctype html><html><head><title>{title}</title></head><body>\
        <article><h1>{title}</h1>\
        <p>First detailed paragraph explaining how the extraction path reads documents in full.</p>\
        <p>Second detailed paragraph with enough readable text so main content extraction stays non-empty.</p>\
        <aside data-only-record=\"{secret}\">{secret}</aside>\
        {link}</article></body></html>"
    ))
}

struct ExtractionRun {
    report: Value,
    audit_jsonl: String,
    records: Vec<(String, i64, String, Value)>,
    record_provenance: Vec<Value>,
    trace_provenance: Vec<Value>,
    parses: u64,
    readability_runs: u64,
    tree_copies: u64,
    analysis_handoffs: u64,
}

fn run_declared_crawl(
    run_id: &str,
    keeps_records: bool,
    logs_provenance: bool,
    block_classification: bool,
) -> ExtractionRun {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/" => article_page("Seed Article", "secret-0", Some("/p1")),
        "/p1" => article_page("Page One", "secret-1", Some("/p2")),
        "/p2" => article_page("Page Two", "secret-2", Some("/p3")),
        "/p3" => article_page("Page Three", "secret-3", None),
        _ => Page::not_found(),
    });
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = engine_with(site.tiers()).with_metrics(metrics);
    let (report, audit_jsonl) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                        "datasets": [],
                        "declaration": {
                            "datasets": [{ "name": "articles" }],
                            "labels": [{
                                "name": "page",
                                "follow": [{ "links": "a[href]", "label": "page" }],
                                "extract": [{
                                    "dataset": "articles",
                                    "fields": {
                                        "secret_note": {
                                            "locator": { "kind": "xpath", "selector": "//aside[@data-only-record]" }
                                        }
                                    }
                                }]
                            }]
                        },
                        "settings": {
                            "dataset": { "records": keeps_records },
                            "provenance": { "log": logs_provenance },
                            "frontier": { "learning": false },
                            "fetch": {
                                "tier": "http",
                                "block_classification": block_classification,
                            },
                            "crawl": { "handler": { "concurrency": 1 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let finished = client
                .call("run.finish", json!({ "run_id": run_id }), &mut |_| {
                    Reply::Silent
                })
                .await;
            let audit = client
                .call("audit.export", json!({}), &mut |_| Reply::Silent)
                .await;
            (
                finished["result"].clone(),
                serde_json::to_string(&audit["result"]["entries"]).unwrap(),
            )
        },
    )
    .0;
    let connection = run_file(&env, run_id);
    ExtractionRun {
        report,
        audit_jsonl,
        records: records(&connection),
        record_provenance: record_provenances(&connection),
        trace_provenance: provenance_lines(&env, run_id),
        parses: work.read(Row::PageParses),
        readability_runs: work.read(Row::PageReadabilityRuns),
        tree_copies: work.read(Row::PageTreeCopies),
        analysis_handoffs: work.read(Row::PageAnalysisHandoffs),
    }
}

/// When `dataset.records` is off, `CodeFree::untouched`, `CodeFree::formats`,
/// `CodeFree::reads_formats`, and `LabelHandling::demand` omit Record-only
/// fields and Markdown formats while preserving `follow` link selectors (#4887).
///
/// Covers: `setting:dataset.records`
#[test]
fn code_free_omits_fields_and_formats_when_records_are_off_while_preserving_follow_links() {
    use goodfetch_counted_work::CountedWork;
    use goodfetch_extractor::fields::Fields;
    use goodfetch_fetch_tier::FetchTiers;
    use goodfetch_protocol::foxhound::crawl::{CODE_FREE_LABEL, ExtractionFollow};
    use goodfetch_protocol::foxhound::declaration::{CrawlDeclaration, FollowRule};
    use goodfetch_protocol::page::FormatsRequest;

    let work = CountedWork::default();
    let make = |keeps_records: bool, crawl: CodeFreeCrawl| {
        let handles = match crawl {
            CodeFreeCrawl::Extraction(extraction) => {
                super::Handles::Extraction(Arc::new(super::ExtractionHandling {
                    reader: keeps_records.then(|| Fields::of(extraction.fields.by_name(), &work)),
                    scope: (extraction.follow == ExtractionFollow::Scope).then(|| FollowRule {
                        links: super::LINKS.to_owned(),
                        label: CODE_FREE_LABEL.to_owned(),
                        include: Vec::new(),
                        exclude: Vec::new(),
                        limit: None,
                    }),
                    extraction,
                }))
            }
            CodeFreeCrawl::Declaration(declaration) => super::Handles::Declaration(Arc::new(
                declared::handlings(declaration, keeps_records, &work),
            )),
        };
        super::CodeFree {
            handles,
            keeps_records,
            crawls: crate::serving::Crawls::default(),
            tiers: FetchTiers::new(),
        }
    };

    let extraction = CodeFreeCrawl::Extraction(extraction(json!({
        "formats": { "markdown": true },
        "fields": {
            "secret_note": { "locator": { "kind": "xpath", "selector": "//aside[@data-only-record]" } }
        },
        "follow": "scope",
    })));
    let ext_on = make(true, extraction.clone());
    let ext_off = make(false, extraction);

    assert!(ext_on.reads_formats());
    assert!(ext_on.formats().markdown.is_some());
    assert_eq!(ext_on.untouched().run.0, vec!["a[href]"]);
    assert_eq!(ext_on.untouched().run.1.len(), 1);

    assert!(!ext_off.reads_formats());
    assert_eq!(ext_off.formats(), FormatsRequest::default());
    assert_eq!(ext_off.untouched().run.0, vec!["a[href]"]);
    assert!(
        ext_off.untouched().run.1.is_empty(),
        "records=false must omit extraction field locators"
    );

    let declaration: CrawlDeclaration = serde_json::from_value(json!({
        "datasets": [{ "name": "items" }],
        "labels": [{
            "name": "listing",
            "follow": [{ "links": "a.item", "label": "listing" }],
            "extract": [{
                "dataset": "items",
                "fields": {
                    "secret_note": { "locator": { "kind": "xpath", "selector": "//aside[@data-only-record]" } }
                }
            }]
        }]
    }))
    .unwrap();
    let decl_on = make(true, CodeFreeCrawl::Declaration(declaration.clone()));
    let decl_off = make(false, CodeFreeCrawl::Declaration(declaration));

    assert_eq!(decl_on.untouched().labels["listing"].0, vec!["a.item"]);
    assert_eq!(decl_on.untouched().labels["listing"].1.len(), 1);

    assert_eq!(decl_off.untouched().labels["listing"].0, vec!["a.item"]);
    assert!(
        decl_off.untouched().labels["listing"].1.is_empty(),
        "records=false must omit declaration field locators while keeping follow selectors"
    );
}

/// Turning off `dataset.records` skips discarded Markdown formatting and
/// Record-only field reads on a code-free crawl while preserving `follow`,
/// warnings, Audit events, Verdict, and independent `provenance.log` and
/// `fetch.block_classification` behavior (#4887).
///
/// Covers: `setting:dataset.records`, `setting:provenance.log`, `setting:fetch.block_classification`
#[test]
fn records_and_provenance_controls_skip_discarded_work_independently() {
    let both_on = run_declared_crawl("both-on", true, true, true);
    let records_off = run_declared_crawl("records-off", false, true, true);
    let provenance_off = run_declared_crawl("provenance-off", true, false, true);
    let both_off = run_declared_crawl("both-off", false, false, true);
    let block_off = run_declared_crawl("block-off", true, true, false);

    assert_eq!(both_on.report["requests"]["succeeded"], json!(4));
    assert_eq!(both_on.report["verdict"], json!("verified"));
    assert_eq!(both_on.records.len(), 4);
    assert_eq!(both_on.record_provenance.len(), 4);
    assert_ne!(both_on.trace_provenance.len(), 0);
    assert!(both_on.parses >= 4 && both_on.analysis_handoffs >= 4);
    for (_, _, _, data) in &both_on.records {
        assert!(
            data["secret_note"]
                .as_str()
                .is_some_and(|val| val.starts_with("secret-")),
            "expected unique field in record: {data}"
        );
    }

    assert_eq!(records_off.report["requests"]["succeeded"], json!(4));
    assert_eq!(records_off.report["verdict"], json!("verified"));
    assert_eq!(records_off.records.len(), 0);
    assert_ne!(records_off.trace_provenance.len(), 0);
    assert!(warning_codes(&records_off.report).contains(&"records_off"));
    assert!(!warning_codes(&records_off.report).contains(&"provenance_off"));
    assert!(weakened_keys(&records_off.report).contains(&"dataset.records"));
    assert!(records_off.audit_jsonl.contains("dataset.records"));
    assert_eq!(
        (
            records_off.parses,
            records_off.readability_runs,
            records_off.tree_copies,
            records_off.analysis_handoffs,
        ),
        (0, 0, 0, 0),
        "records=false must skip discarded Record-only field reads"
    );

    assert_eq!(provenance_off.report["requests"]["succeeded"], json!(4));
    assert_eq!(provenance_off.report["verdict"], json!("verified"));
    assert_eq!(provenance_off.records.len(), 4);
    assert_eq!(provenance_off.record_provenance.len(), 4);
    assert_eq!(provenance_off.trace_provenance.len(), 0);
    assert!(warning_codes(&provenance_off.report).contains(&"provenance_off"));
    assert!(!warning_codes(&provenance_off.report).contains(&"records_off"));
    assert!(weakened_keys(&provenance_off.report).contains(&"provenance.log"));

    assert_eq!(both_off.report["requests"]["succeeded"], json!(4));
    assert_eq!(both_off.report["verdict"], json!("verified"));
    assert_eq!(both_off.records.len(), 0);
    assert_eq!(both_off.trace_provenance.len(), 0);
    assert!(warning_codes(&both_off.report).contains(&"records_off"));
    assert!(warning_codes(&both_off.report).contains(&"provenance_off"));
    assert!(weakened_keys(&both_off.report).contains(&"dataset.records"));
    assert!(weakened_keys(&both_off.report).contains(&"provenance.log"));
    assert!(both_off.audit_jsonl.contains("dataset.records"));
    assert!(both_off.audit_jsonl.contains("provenance.log"));
    assert_eq!(
        (
            both_off.parses,
            both_off.readability_runs,
            both_off.tree_copies,
            both_off.analysis_handoffs,
        ),
        (0, 0, 0, 0),
        "records=false + provenance.log=false must skip discarded field reads"
    );

    assert_eq!(block_off.report["verdict"], json!("needs_review"));
    assert!(verdict_reasons(&block_off.report).contains(&"fetch.block_classification"));
    assert!(warning_codes(&block_off.report).contains(&"block_classification_off"));

    assert_extraction_records_off_streams_without_formats_or_fields();
}

fn assert_extraction_records_off_streams_without_formats_or_fields() {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/" => article_page("Seed Article", "secret-0", Some("/p1")),
        "/p1" => article_page("Page One", "secret-1", Some("/p2")),
        "/p2" => article_page("Page Two", "secret-2", Some("/p3")),
        "/p3" => article_page("Page Three", "secret-3", None),
        _ => Page::not_found(),
    });
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = engine_with(site.tiers()).with_metrics(metrics);
    let ext_report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "ext-records-off",
                        "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                        "datasets": [],
                        "extraction": {
                            "formats": { "markdown": true },
                            "fields": {
                                "secret_note": {
                                    "locator": { "kind": "xpath", "selector": "//aside[@data-only-record]" }
                                }
                            },
                            "follow": "scope",
                        },
                        "settings": {
                            "dataset": { "records": false },
                            "provenance": { "log": false },
                            "frontier": { "learning": false },
                            "fetch": { "tier": "http" },
                            "crawl": { "handler": { "concurrency": 1 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            client
                .call("run.finish", json!({ "run_id": "ext-records-off" }), &mut |_| {
                    Reply::Silent
                })
                .await["result"]
                .clone()
        },
    )
    .0;
    assert_eq!(
        ext_report["requests"]["succeeded"],
        json!(4),
        "{ext_report}"
    );
    assert_eq!(ext_report["verdict"], json!("verified"));
    assert_eq!(records(&run_file(&env, "ext-records-off")).len(), 0);
    assert_eq!(provenance_lines(&env, "ext-records-off").len(), 0);
    assert_eq!(
        (
            work.read(Row::PageParses),
            work.read(Row::PageReadabilityRuns),
            work.read(Row::PageTreeCopies),
            work.read(Row::PageAnalysisHandoffs),
        ),
        (0, 0, 0, 0),
        "extraction with records=false must omit Markdown formats and XPath fields"
    );
}

fn declared_page_check_start_params() -> Value {
    json!({
        "run_id": "declared-off",
        "seeds": [{ "url": "https://shop.test/", "label": "listing" }],
        "datasets": [],
        "declaration": {
            "datasets": [{ "name": "items" }],
            "labels": [
                {
                    "name": "listing",
                    "follow": [{ "links": "a.item", "label": "detail" }],
                    "extract": [{
                        "dataset": "items",
                        "fields": {
                            "unique_xpath": {
                                "locator": { "kind": "xpath", "selector": "//aside[@data-only-record]" }
                            }
                        }
                    }],
                },
                {
                    "name": "detail",
                    "extract": [{
                        "dataset": "items",
                        "fields": {
                            "unique_xpath": {
                                "locator": { "kind": "xpath", "selector": "//aside[@data-only-record]" }
                            }
                        }
                    }],
                    "settings": {
                        "session": {
                            "page_check": {
                                "expected_page": { "kind": "css", "selector": ".ready" }
                            }
                        }
                    }
                }
            ]
        },
        "settings": {
            "dataset": { "records": false },
            "provenance": { "log": false },
            "frontier": { "learning": false },
            "fetch": { "tier": "http" },
            "crawl": {
                "handler": { "concurrency": 1 },
                "retry": { "max": 0 },
            },
        },
    })
}

async fn check_undeclared_datasets_refused(
    client: &mut crate::start::tests::Client,
) -> (Value, Value) {
    let bad_declared = client
        .call(
            "crawl.start",
            json!({
                "run_id": "declared-bad-ds",
                "seeds": [{ "url": "https://shop.test/", "label": "listing" }],
                "datasets": [],
                "declaration": {
                    "datasets": [],
                    "labels": [{
                        "name": "listing",
                        "extract": [{
                            "dataset": "missing_dataset",
                            "fields": { "name": { "locator": { "kind": "css", "selector": "a" } } }
                        }]
                    }]
                },
                "settings": { "dataset": { "records": false } },
            }),
            &mut |_| Reply::Silent,
        )
        .await;
    client
        .call(
            "crawl.start",
            json!({
                "run_id": "handler-bad-ds",
                "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                "labels": { "page": {} },
                "datasets": [{ "name": "known" }],
                "settings": {
                    "dataset": { "records": false },
                    "fetch": { "tier": "http" },
                    "crawl": { "handler": { "concurrency": 1 } },
                },
            }),
            &mut |_| Reply::Silent,
        )
        .await;
    let mut push_unknown = |params: &Value| {
        Reply::Calls(
            vec![(
                "crawl_request.push",
                json!({
                    "run_id": params["run_id"],
                    "crawl_request_id": params["crawl_request"]["id"],
                    "lease_epoch": params["lease_epoch"],
                    "dataset": "undeclared",
                    "records": [{ "ok": true }],
                }),
            )],
            Box::new(Reply::Records(Vec::new())),
        )
    };
    let _ = client
        .call(
            "run.finish",
            json!({ "run_id": "handler-bad-ds" }),
            &mut push_unknown,
        )
        .await;
    let bad_handler_push = client.replies.last().cloned().unwrap_or(Value::Null);
    (bad_declared, bad_handler_push)
}

/// A declared crawl with `dataset.records: false` omits extract field locators
/// from its untouched-page demand while preserving `follow` selectors, Page
/// checks, and Dataset name validation (#4887).
///
/// Covers: `setting:dataset.records`, `setting:session.page_check`
#[test]
fn declared_crawl_with_records_off_skips_fields_while_preserving_follow_page_check_and_dataset_checks()
 {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/" => Page::html(
            "<!doctype html><html><head></head><body>\
            <a class=\"item\" href=\"/ok-1\">One</a>\
            <a class=\"item\" href=\"/ok-2\">Two</a>\
            <a class=\"item\" href=\"/missing-check\">Three</a>\
            <aside data-only-record=\"seed\">seed</aside>\
            </body></html>",
        ),
        "/ok-1" => Page::html(
            "<!doctype html><html><head></head><body><main class=\"ready\">\
            <aside data-only-record=\"one\">one</aside></main></body></html>",
        ),
        "/ok-2" => Page::html(
            "<!doctype html><html><head></head><body><main class=\"ready\">\
            <aside data-only-record=\"two\">two</aside></main></body></html>",
        ),
        "/missing-check" => Page::html(
            "<!doctype html><html><head></head><body><main class=\"wrong\">\
            <aside data-only-record=\"three\">three</aside></main></body></html>",
        ),
        _ => Page::not_found(),
    });
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = engine_with(site.tiers()).with_metrics(metrics);
    let (report, declared_counts, bad_declared, bad_handler_push) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    declared_page_check_start_params(),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "declared-off" }),
                    &mut |_| Reply::Silent,
                )
                .await["result"]
                .clone();
            let declared_counts = (
                work.read(Row::PageParses),
                work.read(Row::PageTreeCopies),
                work.read(Row::PageAnalysisHandoffs),
            );
            let (bad_declared, bad_handler_push) = check_undeclared_datasets_refused(client).await;
            (report, declared_counts, bad_declared, bad_handler_push)
        },
    )
    .0;

    let connection = run_file(&env, "declared-off");
    let items = work_items(&connection);
    assert_eq!(
        items.len(),
        4,
        "listing + 3 followed detail links: {items:?}"
    );
    assert_eq!(report["requests"]["succeeded"], json!(3), "{report}");
    assert_eq!(report["requests"]["failed"], json!(1), "{report}");
    assert_eq!(records(&connection).len(), 0);
    assert_eq!(
        declared_counts,
        (0, 0, 0),
        "declared crawl with records=false must omit extract XPath fields and stream"
    );
    assert_eq!(
        bad_declared["error"]["data"]["code"],
        json!("invalid_params"),
        "{bad_declared}"
    );
    assert_eq!(
        bad_handler_push["error"]["data"]["code"],
        json!("dataset_unknown"),
        "{bad_handler_push}"
    );
}

async fn wait_for_progress(
    client: &mut crate::start::tests::Client,
    run_id: &str,
    ready: impl Fn(&Value) -> bool,
) -> bool {
    for _ in 0..20 {
        let progress = client
            .call("run.progress", json!({ "run_id": run_id }), &mut |_| {
                Reply::Silent
            })
            .await;
        if ready(&progress["result"]) {
            return true;
        }
        tokio::time::advance(Duration::from_millis(200)).await;
        tokio::task::yield_now().await;
    }
    false
}

fn continuous_revisit_start_params() -> Value {
    json!({
        "run_id": "revisit-records-off",
        "seeds": [{ "url": "https://shop.test/", "label": "page" }],
        "datasets": [],
        "extraction": {
            "formats": { "markdown": true },
            "fields": {
                "secret_note": {
                    "locator": { "kind": "xpath", "selector": "//aside[@data-only-record]" }
                }
            },
            "follow": "none",
        },
        "labels": {
            "page": {
                "settings": {
                    "revisit": {
                        "policy": { "kind": "every", "interval": 5_000 },
                        "change_check": "signature",
                        "on_unchanged": "skip",
                    }
                }
            }
        },
        "settings": {
            "crawl": { "continuous": { "enabled": true }, "handler": { "concurrency": 1 } },
            "dataset": { "records": false },
            "provenance": { "log": false },
            "frontier": { "learning": false },
            "fetch": { "tier": "http" },
        },
    })
}

/// A continuous code-free crawl with `dataset.records: false` and
/// `frontier.learning: false` skips discarded Markdown/fields while preserving
/// Revisit signature checks (`revisit.change_check: "signature"`) (#4887).
///
/// Covers: `setting:dataset.records`, `setting:revisit.change_check`
#[test]
fn continuous_code_free_crawl_with_records_off_and_learning_off_preserves_revisit_signatures() {
    let env = TestEnv::new();
    let version = Arc::new(AtomicU64::new(1));
    let fetches = Arc::new(AtomicU64::new(0));
    let site_version = Arc::clone(&version);
    let site_fetches = Arc::clone(&fetches);
    let site = MemorySite::new(move |url| match url.path() {
        "/" => {
            site_fetches.fetch_add(1, Ordering::SeqCst);
            match site_version.load(Ordering::SeqCst) {
                1 => article_page("Version One", "v1", None),
                _ => Page::html(
                    "<!doctype html><html><head><title>Oceanic Climate Bulletin</title></head><body>\
                    <article><h1>Oceanic Climate Bulletin</h1>\
                    <p>Satellite buoys across the southern basin measured cooler surface anomalies throughout autumn.</p>\
                    <p>Currents near the archipelago shifted eastward while salinity readings climbed sharply offshore.</p>\
                    <aside data-only-record=\"v2\">v2</aside></article></body></html>",
                ),
            }
        }
        _ => Page::not_found(),
    });
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = engine_with(site.tiers()).with_metrics(metrics);
    let (report, outcomes) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    continuous_revisit_start_params(),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            assert!(
                wait_for_progress(client, "revisit-records-off", |p| {
                    p["idle"] == json!(true) && fetches.load(Ordering::SeqCst) == 1
                })
                .await,
                "initial visit should settle"
            );
            tokio::time::advance(Duration::from_secs(6)).await;
            assert!(
                wait_for_progress(client, "revisit-records-off", |p| {
                    p["idle"] == json!(true) && p["requests"]["unchanged"] == json!(1)
                })
                .await,
                "unchanged revisit should be detected by signature"
            );
            version.store(2, Ordering::SeqCst);
            tokio::time::advance(Duration::from_secs(6)).await;
            assert!(
                wait_for_progress(client, "revisit-records-off", |p| {
                    p["idle"] == json!(true) && fetches.load(Ordering::SeqCst) == 3
                })
                .await,
                "changed revisit should be fetched and evaluated by signature"
            );
            let outcomes = client
                .call(
                    "run.outcomes",
                    json!({ "run_id": "revisit-records-off" }),
                    &mut |_| Reply::Silent,
                )
                .await["result"]
                .clone();
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "revisit-records-off" }),
                    &mut |_| Reply::Silent,
                )
                .await["result"]
                .clone();
            (report, outcomes)
        },
    )
    .0;

    let connection = run_file(&env, "revisit-records-off");
    assert_eq!(records(&connection).len(), 0);
    assert_eq!(report["requests"]["succeeded"], json!(1), "{report}");
    assert_eq!(report["freshness"]["unchanged"], json!(1), "{report}");
    assert_eq!(report["freshness"]["changed"], json!(1), "{report}");
    assert_eq!(
        outcomes["outcomes"].as_array().map(Vec::len),
        Some(1),
        "{outcomes}"
    );
    assert_eq!(work.read(Row::PageTreeCopies), 0);
    assert_eq!(work.read(Row::PageReadabilityRuns), 3);
}

/// A generated top-level user field starting with `#` is refused before any
/// visit, while embedded `#` (`a#b`) and nested row fields starting with `#`
/// remain allowed, and invalid or non-node XPath expressions are refused
/// before dispatch (#4816).
#[test]
fn reserved_hash_top_level_field_and_invalid_xpath_are_refused_before_visit() {
    let work = goodfetch_counted_work::CountedWork::default();
    let hash_top = extraction(json!({
        "formats": { "markdown": true },
        "fields": {
            "#secret": { "locator": { "kind": "css", "selector": "h1" } }
        }
    }));
    let err = dataset(&hash_top, &work).unwrap_err();
    assert_eq!(err.code(), "invalid_params");
    assert!(err.message().contains("#secret"), "{}", err.message());

    let embedded_and_nested = extraction(json!({
        "formats": { "markdown": true },
        "fields": {
            "a#b": { "locator": { "kind": "css", "selector": "h1" } },
            "items": {
                "rows": { "kind": "css", "selector": "li" },
                "fields": {
                    "#nested": { "locator": { "kind": "css", "selector": "span" } }
                }
            }
        }
    }));
    dataset(&embedded_and_nested, &work).expect("embedded and nested `#` fields stay allowed");

    let bad_xpath = extraction(json!({
        "formats": { "markdown": true },
        "fields": {
            "broken": { "locator": { "kind": "xpath", "selector": "//div[" } }
        }
    }));
    assert_eq!(
        dataset(&bad_xpath, &work).unwrap_err().code(),
        "invalid_params"
    );

    let non_node_xpath = extraction(json!({
        "formats": { "markdown": true },
        "fields": {
            "count": { "locator": { "kind": "xpath", "selector": "count(//a)" } }
        }
    }));
    assert_eq!(
        dataset(&non_node_xpath, &work).unwrap_err().code(),
        "invalid_params"
    );

    let mut declared_params: CrawlStartParams = serde_json::from_value(json!({
        "seeds": [{ "url": "http://site.test/", "label": "article" }],
        "declaration": {
            "datasets": [{ "name": "articles", "key": ["url"] }],
            "labels": [{
                "name": "article",
                "extract": [{
                    "dataset": "articles",
                    "fields": {
                        "#reserved": { "locator": { "kind": "css", "selector": "h1" } }
                    }
                }]
            }]
        }
    }))
    .unwrap();
    let refused = |error: &SettingsError| {
        CallError::protocol(ProtocolFailure::InvalidParams, error.to_string())
    };
    let declared_err =
        declared::merge(&mut declared_params, Product::Foxhound, &work, &refused).unwrap_err();
    assert_eq!(declared_err.code(), "invalid_params");
    assert!(
        declared_err.message().contains("#reserved"),
        "{}",
        declared_err.message()
    );
}

/// A code-free `extraction` crawl allows a user-declared Dataset named by
/// `crawl.feed_dataset` alongside the auto-declared `pages` Dataset, while
/// still refusing unrelated Datasets and `"pages"` with `invalid_params` (#4857).
#[test]
fn extraction_allows_declared_feed_dataset_and_refuses_unrelated_or_pages() {
    use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;

    let extraction = extraction(json!({ "formats": { "markdown": true } }));
    let (pages, work) = (
        Pages::default(),
        goodfetch_counted_work::CountedWork::default(),
    );
    let feed_settings: Map<String, Value> = json!({ "crawl": { "feed_dataset": "feed_items" } })
        .as_object()
        .cloned()
        .unwrap();

    goodfetch_test_support::runtime().block_on(async {
        // Allowed: user declares `feed_items` matching `crawl.feed_dataset`.
        let mut labels = BTreeMap::new();
        let mut datasets = vec![DatasetDeclaration {
            name: "feed_items".to_owned(),
            schema: None,
            key: Vec::new(),
        }];
        let cached = declare_into(
            &extraction,
            &feed_settings,
            &mut labels,
            &mut datasets,
            &pages,
            &work,
        )
        .await
        .unwrap();
        assert!(
            cached.is_none(),
            "extra feed Datasets must be compiled together with `pages` in validate_crawl_config"
        );
        let names: Vec<&str> = datasets.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, vec!["feed_items", "pages"]);

        // Refused: unrelated user-declared Dataset.
        let mut unrelated = vec![DatasetDeclaration {
            name: "other".to_owned(),
            schema: None,
            key: Vec::new(),
        }];
        let err = declare_into(
            &extraction,
            &feed_settings,
            &mut BTreeMap::new(),
            &mut unrelated,
            &pages,
            &work,
        )
        .await
        .map(drop)
        .unwrap_err();
        assert_eq!(err.code(), "invalid_params");

        // Refused: user explicitly declares `"pages"` even if `crawl.feed_dataset` is set.
        let mut pages_ds = vec![DatasetDeclaration {
            name: "pages".to_owned(),
            schema: None,
            key: Vec::new(),
        }];
        let err = declare_into(
            &extraction,
            &feed_settings,
            &mut BTreeMap::new(),
            &mut pages_ds,
            &pages,
            &work,
        )
        .await
        .map(drop)
        .unwrap_err();
        assert_eq!(err.code(), "invalid_params");
    });
}

/// End-to-end: code-free `extraction` crawl accepts a user-declared
/// `crawl.feed_dataset` alongside auto-declared `pages` (refusing unrelated
/// Datasets and `"pages"`), and a code-free `declaration` crawl with
/// `crawl.feed_dataset` keeps its extracted Dataset intact while staging 0 feed
/// rows for `text/html`.
#[test]
fn extraction_crawl_with_declared_feed_dataset_keeps_pages_and_stages_zero_rows_for_html() {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/" => article_page("Feed Ready HTML", "secret-html", None),
        _ => Page::not_found(),
    });
    let (fetch, network) = goodfetch_memory_site::settings(["shop.test"]);
    let engine = engine_with(site.tiers());

    let (ext_report, decl_report, unrelated_err) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            // 1. `extraction` with user-declared `feed_items` matching `crawl.feed_dataset` starts cleanly.
            let ext_started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "run_code_free_ext_feed",
                        "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                        "datasets": [{ "name": "feed_items" }],
                        "extraction": { "formats": { "markdown": true }, "follow": "none" },
                        "settings": {
                            "fetch": fetch,
                            "network": network,
                            "dataset": { "records": false },
                            "crawl": { "feed_dataset": "feed_items" }
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(ext_started.get("result").is_some(), "{ext_started}");
            let ext_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "run_code_free_ext_feed" }),
                    &mut |_| Reply::Silent,
                )
                .await;

            // 2. `extraction` with an unrelated user-declared Dataset is still refused with `invalid_params`.
            let unrelated_err = client
                .call(
                    "crawl.start",
                    json!({
                        "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                        "datasets": [{ "name": "unrelated" }],
                        "extraction": { "formats": { "markdown": true }, "follow": "none" },
                        "settings": {
                            "fetch": fetch,
                            "network": network,
                            "crawl": { "feed_dataset": "feed_items" }
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;

            // 3. `declaration` crawl with `crawl.feed_dataset` commits its HTML page Record and 0 feed rows.
            let decl_started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "run_code_free_decl_feed",
                        "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                        "datasets": [],
                        "declaration": {
                            "datasets": [{ "name": "articles" }, { "name": "feed_items" }],
                            "labels": [{
                                "name": "page",
                                "extract": [{
                                    "dataset": "articles",
                                    "fields": {
                                        "secret_note": {
                                            "locator": { "kind": "xpath", "selector": "//aside[@data-only-record]" }
                                        }
                                    }
                                }]
                            }]
                        },
                        "settings": {
                            "fetch": fetch,
                            "network": network,
                            "crawl": { "feed_dataset": "feed_items" }
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(decl_started.get("result").is_some(), "{decl_started}");
            let decl_report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "run_code_free_decl_feed" }),
                    &mut |_| Reply::Silent,
                )
                .await;

            (ext_report, decl_report, unrelated_err)
        },
    )
    .0;

    assert_eq!(
        ext_report["result"]["lifecycle"], "finished",
        "{ext_report}"
    );
    assert_eq!(unrelated_err["error"]["code"], -32602, "{unrelated_err}");
    assert_eq!(
        decl_report["result"]["lifecycle"], "finished",
        "{decl_report}"
    );
    let committed = records(&run_file(&env, "run_code_free_decl_feed"));
    assert_eq!(committed.len(), 1);
    assert_eq!(committed[0].0, "articles");
}
