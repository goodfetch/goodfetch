//! The code-free crawl's declarations as functions of its extraction: the
//! Dataset `pages` declared from the formats request, a Record of a page
//! checked against it, and the sitemap seeds `follow: sitemap` adds; and
//! the code-free crawl, extraction or declaration, a run file keeps; and
//! a declaration merged into its start.

use goodfetch_protocol::point_in_time;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_dataset::Datasets;
use goodfetch_engine::CallError;
use goodfetch_engine::settings::SettingsError;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::foxhound::crawl::{CrawlExtraction, CrawlStartParams, Seed};
use goodfetch_protocol::foxhound::dataset::RecordData;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::PageFormats;
use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::{
    CodeFreeCrawl, Pages, TABLES, dataset, declare_into, declared, read, record, record_again,
    record_of, sitemap_seeds,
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
/// Covers: story:6-304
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
/// Covers: story:6-304
#[test]
fn the_start_declares_page_and_pages_and_refuses_a_dataset_of_its_own() {
    let extraction = extraction(json!({ "formats": { "markdown": true } }));
    let (mut labels, mut datasets) = (BTreeMap::new(), Vec::new());
    let (pages, work) = (
        Pages::default(),
        goodfetch_counted_work::CountedWork::default(),
    );
    let refused = goodfetch_test_support::runtime().block_on(async {
        declare_into(&extraction, &mut labels, &mut datasets, &pages, &work)
            .await
            .unwrap();
        declare_into(
            &extraction,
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
/// Covers: story:6-304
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
/// Covers: story:6-304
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
/// Covers: story:6-304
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
/// Covers: story:6-304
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
/// Covers: story:11-1069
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
/// Covers: story:11-1069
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
/// Covers: story:11-1069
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
