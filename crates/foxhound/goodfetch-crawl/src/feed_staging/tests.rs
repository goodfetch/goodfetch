//! Unit and end-to-end tests for crawl feed Dataset staging (`#4857`).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::sync::{AtomicU64, Mutex, Ordering};

use goodfetch_dataset::Datasets;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::{CallError, Channel, Composition, Engine, Identity};
use goodfetch_memory_site::{MemorySite, Page};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_FEED_DATASET, CRAWL_FEED_NODE_SELECTOR, LabelDeclaration,
};
use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::PageId;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use serde_json::{Map, Value, json};

use super::{
    FeedRowInput, FeedRowSource, FeedStageRequest, FeedStagingConfig, FeedStagingTarget,
    build_feed_records, is_feed_content_type, referenced_feed_datasets, stage_feed_rows,
    strip_feed_settings,
};
use crate::start::CrawlRuntime;
use crate::start::tests::{Reply, crawl_on, dependencies, records, run_file};

fn resolved_with(raw: &Value) -> goodfetch_engine::settings::Resolved {
    let map = raw.as_object().cloned().unwrap_or_default();
    let run = goodfetch_engine::settings::Values::read(
        goodfetch_protocol::settings::SettingsLayer::Run,
        &map,
        Product::Foxhound,
    )
    .unwrap();
    goodfetch_engine::settings::resolve(
        &goodfetch_engine::settings::Layers {
            run,
            ..goodfetch_engine::settings::Layers::default()
        },
        Product::Foxhound,
        Product::Foxhound,
    )
    .unwrap()
}

fn label_decl(settings: &Value) -> LabelDeclaration {
    LabelDeclaration {
        payload: None,
        settings: settings.as_object().cloned().unwrap_or_default(),
    }
}

fn engine_with_feed_source(
    tiers: goodfetch_fetch_tier::FetchTiers,
    source: FeedRowSource,
) -> Engine {
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let runtime =
        CrawlRuntime::new(tiers, goodfetch_sink::Sinks::new()).with_feed_row_source(source);
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_frontier::contribution())
        .with(goodfetch_session_pool::contribution())
        .with(goodfetch_dataset::contribution(crate::url_of))
        .with(crate::start::contribution_with(&runtime));
    Engine::new(identity, &composition).unwrap()
}

async fn start_crawl(client: &mut crate::start::tests::Client, params: Value) -> Value {
    client
        .call("crawl.start", params, &mut |_| Reply::Silent)
        .await
}

fn feed_site_settings(hosts: &[&str], extra_crawl: &Value) -> Value {
    let (fetch, network) = goodfetch_memory_site::settings(hosts.iter().copied());
    let mut crawl = json!({
        "content_types": ["text/html", "text/csv", "application/xml"],
        "retry": { "max": 0 },
    });
    if let (Some(base), Some(extra)) = (crawl.as_object_mut(), extra_crawl.as_object()) {
        for (k, v) in extra {
            base.insert(k.clone(), v.clone());
        }
    }
    json!({ "fetch": fetch, "network": network, "crawl": crawl })
}

fn feed_row(
    occurrence_index: u64,
    source_order: u64,
    node_path: Option<&str>,
    fields: &[(&str, Value)],
) -> FeedRowInput {
    FeedRowInput {
        occurrence_index,
        source_order,
        node_path: node_path.map(str::to_owned),
        fields: fields
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect(),
    }
}

#[test]
fn strip_feed_settings_borrows_when_unset_and_strips_both_flat_and_nested() {
    let plain = BTreeMap::from([(
        "page".to_owned(),
        label_decl(&json!({ "fetch": { "tier": "http" } })),
    )]);
    assert!(matches!(strip_feed_settings(&plain), Cow::Borrowed(_)));

    let with_feed = BTreeMap::from([
        (
            "nested".to_owned(),
            label_decl(&json!({
                "crawl": {
                    "feed_dataset": "items",
                    "feed_node_selector": "/catalog/product",
                    "content_types": ["application/xml"]
                }
            })),
        ),
        (
            "flat_only".to_owned(),
            label_decl(&json!({
                "crawl.feed_dataset": "rows",
                "crawl.feed_node_selector": "item"
            })),
        ),
        (
            "nested_only".to_owned(),
            label_decl(&json!({
                "crawl": { "feed_dataset": "rows" }
            })),
        ),
    ]);
    let stripped = strip_feed_settings(&with_feed);
    assert!(matches!(stripped, Cow::Owned(_)));
    let map = stripped.as_ref();
    assert_eq!(
        map["nested"].settings,
        json!({ "crawl": { "content_types": ["application/xml"] } })
            .as_object()
            .cloned()
            .unwrap()
    );
    assert!(map["flat_only"].settings.is_empty());
    assert!(map["nested_only"].settings.is_empty());
}

#[test]
fn feed_content_type_matching_accepts_feeds_and_rejects_html() {
    for accepted in [
        "text/csv",
        "text/csv; charset=utf-8",
        "APPLICATION/CSV",
        "text/tab-separated-values",
        "text/tsv; charset=utf-8",
        "application/rss+xml",
        "text/rss+xml",
        "application/atom+xml; charset=utf-8",
        "application/xml",
        "text/xml",
        "application/rdf+xml",
        "application/opml+xml",
    ] {
        assert!(
            is_feed_content_type(accepted),
            "expected `{accepted}` to be recognized as a feed content type"
        );
    }
    for rejected in [
        "",
        "text/html",
        "text/html; charset=utf-8",
        "application/xhtml+xml",
        "application/mathml+xml",
        "application/json",
        "application/pdf",
        "application/vnd.custom+xml",
        "text/vnd.custom+xml",
    ] {
        assert!(
            !is_feed_content_type(rejected),
            "expected `{rejected}` NOT to be recognized as a feed content type"
        );
    }
}

#[test]
fn build_feed_records_preserves_distinct_identical_rows_and_optional_node_path() {
    let rows = vec![
        feed_row(1, 0, None, &[("sku", json!("A1")), ("price", json!("10"))]),
        feed_row(2, 1, None, &[("sku", json!("A1")), ("price", json!("10"))]),
        feed_row(
            3,
            2,
            Some("catalog/products/product"),
            &[("sku", json!("B2"))],
        ),
    ];
    let built = build_feed_records("https://feeds.test/data", &rows).unwrap();
    assert_eq!(built.len(), 3);
    let values: Vec<Value> = built.into_iter().map(|r| r.value()).collect();
    let expected = [
        json!({ "parent_url": "https://feeds.test/data", "occurrence_index": 1, "source_order": 0, "fields": { "price": "10", "sku": "A1" } }),
        json!({ "parent_url": "https://feeds.test/data", "occurrence_index": 2, "source_order": 1, "fields": { "price": "10", "sku": "A1" } }),
        json!({ "parent_url": "https://feeds.test/data", "occurrence_index": 3, "source_order": 2, "node_path": "catalog/products/product", "fields": { "sku": "B2" } }),
    ];
    assert_eq!(values, expected);
}

#[test]
fn stage_feed_rows_skips_stage_callback_when_source_returns_zero_rows() {
    let source: FeedRowSource = Arc::new(|_| Ok(Vec::new()));
    let run_id = RunId::parse("run_feed_empty").unwrap();
    let page_id = PageId("page_1".to_owned());
    let target = FeedStagingTarget {
        dataset: "feed_items".to_owned(),
        node_selector: None,
    };
    let request = FeedStageRequest {
        run_id: &run_id,
        crawl_request_id: "req_1",
        lease_epoch: 1,
        label: "feed",
        page_id: &page_id,
        parent_url: "https://feeds.test/empty.csv",
        content_type: "text/csv",
        encoding: Some("utf-8"),
        target: &target,
    };
    let stage_calls = Arc::new(AtomicU64::new(0));
    let calls_ref = Arc::clone(&stage_calls);
    let staged = goodfetch_test_support::runtime()
        .block_on(stage_feed_rows(
            &source,
            &request,
            move |_dataset, _rows| {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                async { Ok(()) }
            },
        ))
        .unwrap();
    assert_eq!(staged, 0);
    assert_eq!(stage_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn config_validates_pages_refusal_unknown_dataset_bad_selector_and_label_clear() {
    // 1. Refuses "pages" at Run level and Label level.
    let run_pages = resolved_with(&json!({ "crawl": { "feed_dataset": "pages" } }));
    let err = FeedStagingConfig::of(&BTreeMap::new(), &run_pages).unwrap_err();
    assert_eq!(err.code(), "setting_invalid");
    assert_eq!(err.details().unwrap()["key"], CRAWL_FEED_DATASET.name);

    let default_resolved = resolved_with(&json!({}));
    let label_pages = BTreeMap::from([(
        "feed".to_owned(),
        label_decl(&json!({ "crawl": { "feed_dataset": "pages" } })),
    )]);
    let err = FeedStagingConfig::of(&label_pages, &default_resolved).unwrap_err();
    assert_eq!(err.code(), "setting_invalid");

    // 2. Refuses bad XML node selectors.
    for bad in [
        "",
        "   ",
        "/",
        "/catalog//product",
        "bad name",
        ":item",
        "a:b:c",
    ] {
        let labels = BTreeMap::from([(
            "feed".to_owned(),
            label_decl(&json!({
                "crawl": { "feed_dataset": "items", "feed_node_selector": bad }
            })),
        )]);
        let err = FeedStagingConfig::of(&labels, &default_resolved).unwrap_err();
        assert_eq!(
            err.code(),
            "setting_invalid",
            "expected selector `{bad}` to be refused"
        );
        assert_eq!(err.details().unwrap()["key"], CRAWL_FEED_NODE_SELECTOR.name);
    }

    // 3. Refuses undeclared Dataset with dataset_unknown.
    let valid_labels = BTreeMap::from([(
        "feed".to_owned(),
        label_decl(&json!({
            "crawl": { "feed_dataset": "missing_ds", "feed_node_selector": "/catalog/product" }
        })),
    )]);
    let config = FeedStagingConfig::of(&valid_labels, &default_resolved).unwrap();
    let declared = Datasets::declare(&[DatasetDeclaration {
        name: "other_ds".to_owned(),
        schema: None,
        key: Vec::new(),
    }])
    .unwrap();
    let err = config.validate_datasets(&declared).unwrap_err();
    assert_eq!(err.code(), "dataset_unknown");
    assert_eq!(err.details().unwrap()["dataset"], "missing_ds");

    // 4. Label setting crawl.feed_dataset: null clears inherited Run target.
    let run_set = resolved_with(&json!({
        "crawl": { "feed_dataset": "items", "feed_node_selector": "item" }
    }));
    let labels = BTreeMap::from([
        (
            "cleared".to_owned(),
            label_decl(&json!({ "crawl": { "feed_dataset": null } })),
        ),
        (
            "overridden".to_owned(),
            label_decl(&json!({ "crawl": { "feed_node_selector": "/a/b" } })),
        ),
    ]);
    let config = FeedStagingConfig::of(&labels, &run_set).unwrap();
    assert!(config.target_for("cleared").is_none());
    assert_eq!(
        config.target_for("overridden"),
        Some(&FeedStagingTarget {
            dataset: "items".to_owned(),
            node_selector: Some("/a/b".to_owned()),
        })
    );
    assert_eq!(
        config.target_for("other"),
        Some(&FeedStagingTarget {
            dataset: "items".to_owned(),
            node_selector: Some("item".to_owned()),
        })
    );

    // 5. referenced_feed_datasets excludes empty and "pages".
    let raw_settings: Map<String, Value> = json!({ "crawl": { "feed_dataset": "run_feed" } })
        .as_object()
        .cloned()
        .unwrap();
    let raw_labels = BTreeMap::from([
        (
            "a".to_owned(),
            label_decl(&json!({ "crawl.feed_dataset": "label_feed" })),
        ),
        (
            "b".to_owned(),
            label_decl(&json!({ "crawl.feed_dataset": "pages" })),
        ),
    ]);
    let refs = referenced_feed_datasets(&raw_settings, &raw_labels);
    assert!(refs.contains("run_feed"));
    assert!(refs.contains("label_feed"));
    assert!(!refs.contains("pages"));
}

/// End-to-end: CSV identical adjacent rows + XML nested nodes with selector stage
/// 1 Record per item with `parent_url`, `source_order`, `occurrence_index` (and
/// `node_path` for XML) while keeping the ordinary URL-keyed `pages` Dataset intact.
#[test]
fn csv_identical_rows_and_xml_selected_nodes_stage_distinct_records_keeping_pages_intact() {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/items.csv" => Page::new(200, "text/csv; charset=utf-8", "sku,price\nA1,10\nA1,10\n"),
        "/catalog.xml" => Page::new(
            200,
            "application/xml; charset=utf-8",
            "<catalog><products><product><sku>X1</sku></product><product><sku>X1</sku></product></products></catalog>",
        ),
        _ => Page::not_found(),
    });
    let seen_selectors = Arc::new(Mutex::new(Vec::<(String, Option<String>)>::new()));
    let seen_ref = Arc::clone(&seen_selectors);
    let source: FeedRowSource = Arc::new(move |req: &FeedStageRequest<'_>| {
        seen_ref
            .lock()
            .push((req.parent_url.to_owned(), req.target.node_selector.clone()));
        if req.content_type.starts_with("text/csv") {
            Ok(vec![
                feed_row(1, 0, None, &[("sku", json!("A1")), ("price", json!("10"))]),
                feed_row(2, 1, None, &[("sku", json!("A1")), ("price", json!("10"))]),
            ])
        } else {
            Ok(vec![
                feed_row(
                    1,
                    0,
                    Some("catalog/products/product"),
                    &[("sku", json!("X1"))],
                ),
                feed_row(
                    2,
                    1,
                    Some("catalog/products/product"),
                    &[("sku", json!("X1"))],
                ),
            ])
        }
    });
    let engine = engine_with_feed_source(site.tiers(), source);
    let settings = feed_site_settings(&["feeds.test"], &json!({}));

    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = start_crawl(
                client,
                json!({
                    "run_id": "run_feed_e2e",
                    "seeds": [
                        { "url": "https://feeds.test/items.csv", "label": "csv_feed" },
                        { "url": "https://feeds.test/catalog.xml", "label": "xml_feed" }
                    ],
                    "labels": {
                        "csv_feed": { "settings": { "crawl": { "feed_dataset": "csv_rows" } } },
                        "xml_feed": {
                            "settings": {
                                "crawl": {
                                    "feed_dataset": "xml_products",
                                    "feed_node_selector": "/catalog/products/product"
                                }
                            }
                        }
                    },
                    "datasets": [
                        { "name": "pages", "key": ["url"] },
                        { "name": "csv_rows" },
                        { "name": "xml_products" }
                    ],
                    "settings": settings,
                }),
            )
            .await;
            assert!(
                started.get("result").is_some(),
                "crawl.start failed: {started}"
            );
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "run_feed_e2e" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap().to_owned();
                        Reply::Records(vec![json!({ "url": url, "role": "parent" })])
                    },
                )
                .await
        },
    )
    .0;
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");

    let rows = records(&run_file(&env, "run_feed_e2e"));
    let by_ds = |name: &str| -> Vec<Value> {
        rows.iter()
            .filter(|(ds, _, _, _)| ds == name)
            .map(|(_, _, _, v)| v.clone())
            .collect()
    };
    assert_eq!(
        by_ds("pages").len(),
        2,
        "ordinary `pages` Dataset stays intact"
    );
    assert_eq!(
        by_ds("csv_rows"),
        vec![
            json!({ "parent_url": "https://feeds.test/items.csv", "occurrence_index": 1, "source_order": 0, "fields": { "price": "10", "sku": "A1" } }),
            json!({ "parent_url": "https://feeds.test/items.csv", "occurrence_index": 2, "source_order": 1, "fields": { "price": "10", "sku": "A1" } }),
        ],
        "adjacent identical CSV rows never collapse"
    );
    assert_eq!(
        by_ds("xml_products"),
        vec![
            json!({ "parent_url": "https://feeds.test/catalog.xml", "occurrence_index": 1, "source_order": 0, "node_path": "catalog/products/product", "fields": { "sku": "X1" } }),
            json!({ "parent_url": "https://feeds.test/catalog.xml", "occurrence_index": 2, "source_order": 1, "node_path": "catalog/products/product", "fields": { "sku": "X1" } }),
        ],
        "selected XML nodes stage 1 Record per node"
    );

    let seen = seen_selectors.lock();
    assert!(seen.iter().any(|(url, sel)| {
        url == "https://feeds.test/catalog.xml"
            && sel.as_deref() == Some("/catalog/products/product")
    }));
}

/// End-to-end: failed, skipped, and aborted/interrupted attempts commit 0 feed rows,
/// and a `FeedRowSource` error rolls back the entire attempt atomically.
#[test]
fn failed_skipped_interrupted_and_source_error_attempts_commit_zero_feed_rows() {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/fail.csv" | "/skip.csv" | "/abort.csv" | "/source_err.csv" => {
            Page::new(200, "text/csv; charset=utf-8", "k\n1\n")
        }
        _ => Page::not_found(),
    });
    let invocations = Arc::new(AtomicU64::new(0));
    let inv_ref = Arc::clone(&invocations);
    let source: FeedRowSource = Arc::new(move |req: &FeedStageRequest<'_>| {
        inv_ref.fetch_add(1, Ordering::SeqCst);
        if req.parent_url.ends_with("/source_err.csv") {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "simulated feed parser failure",
            ));
        }
        Ok(vec![feed_row(1, 0, None, &[("k", json!("1"))])])
    });
    let engine = engine_with_feed_source(site.tiers(), source);
    let settings = feed_site_settings(&["feeds.test"], &json!({ "feed_dataset": "feed_items" }));

    // 1. Failed handler, skipped handler, and source-error attempt.
    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = start_crawl(
                client,
                json!({
                    "run_id": "run_feed_failures",
                    "seeds": [
                        { "url": "https://feeds.test/fail.csv", "label": "feed" },
                        { "url": "https://feeds.test/skip.csv", "label": "feed" },
                        { "url": "https://feeds.test/source_err.csv", "label": "feed" }
                    ],
                    "labels": { "feed": {} },
                    "datasets": [{ "name": "pages", "key": ["url"] }, { "name": "feed_items" }],
                    "settings": settings,
                }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "run_feed_failures" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap();
                        if url.ends_with("/fail.csv") {
                            Reply::Fails("handler_failed", false)
                        } else if url.ends_with("/skip.csv") {
                            Reply::Skips("skipped by handler")
                        } else {
                            Reply::Records(vec![json!({ "url": url })])
                        }
                    },
                )
                .await
        },
    )
    .0;
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    // Source only ran for /source_err.csv (0 times for failed or skipped attempts).
    assert_eq!(invocations.load(Ordering::SeqCst), 1);
    let committed = records(&run_file(&env, "run_feed_failures"));
    assert!(
        committed.is_empty(),
        "failed, skipped, and source-error attempts must commit 0 rows (pages + feed_items): {committed:?}"
    );

    // 2. Interrupted / aborted attempt commits 0 feed rows.
    invocations.store(0, Ordering::SeqCst);
    let abort_report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = start_crawl(
                client,
                json!({
                    "run_id": "run_feed_abort",
                    "seeds": [{ "url": "https://feeds.test/abort.csv", "label": "feed" }],
                    "labels": { "feed": {} },
                    "datasets": [{ "name": "feed_items" }],
                    "settings": settings,
                }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");
            tokio::time::sleep(Duration::from_millis(50)).await;
            client
                .call(
                    "run.abort",
                    json!({ "run_id": "run_feed_abort" }),
                    &mut |_| Reply::Silent,
                )
                .await
        },
    )
    .0;
    assert_eq!(
        abort_report["result"]["lifecycle"], "stopped",
        "{abort_report}"
    );
    assert_eq!(
        abort_report["result"]["stop_reason"]["kind"], "abort",
        "{abort_report}"
    );
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
    assert_eq!(records(&run_file(&env, "run_feed_abort")).len(), 0);
}

/// End-to-end: unset `crawl.feed_dataset` or `text/html` response invokes the
/// `FeedRowSource` 0 times and stages 0 feed rows.
#[test]
fn unset_feed_dataset_and_html_responses_invoke_source_zero_times() {
    let env = TestEnv::new();
    let site = MemorySite::new(|url| match url.path() {
        "/unset.csv" => Page::new(200, "text/csv; charset=utf-8", "a\n1\n"),
        "/page.html" => Page::html("<html><body><h1>Hello</h1></body></html>"),
        _ => Page::not_found(),
    });
    let invocations = Arc::new(AtomicU64::new(0));
    let inv_ref = Arc::clone(&invocations);
    let source: FeedRowSource = Arc::new(move |_| {
        inv_ref.fetch_add(1, Ordering::SeqCst);
        Ok(vec![feed_row(1, 0, None, &[("a", json!("1"))])])
    });
    let engine = engine_with_feed_source(site.tiers(), source);
    let settings = feed_site_settings(&["feeds.test"], &json!({}));

    let report = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "run_feed_noop",
                        "seeds": [
                            { "url": "https://feeds.test/unset.csv", "label": "plain" },
                            { "url": "https://feeds.test/page.html", "label": "with_feed" }
                        ],
                        "labels": {
                            "plain": {},
                            "with_feed": { "settings": { "crawl": { "feed_dataset": "feed_items" } } }
                        },
                        "datasets": [
                            { "name": "pages", "key": ["url"] },
                            { "name": "feed_items" }
                        ],
                        "settings": settings,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "run_feed_noop" }),
                    &mut |req| {
                        let url = req["crawl_request"]["url"].as_str().unwrap().to_owned();
                        Reply::Records(vec![json!({ "url": url })])
                    },
                )
                .await
        },
    )
    .0;
    assert_eq!(report["result"]["lifecycle"], "finished", "{report}");
    assert_eq!(invocations.load(Ordering::SeqCst), 0);
    let committed = records(&run_file(&env, "run_feed_noop"));
    assert_eq!(committed.len(), 2);
    assert!(committed.iter().all(|(ds, _, _, _)| ds == "pages"));
}

/// End-to-end: `crawl.start` refuses `crawl.feed_dataset: "pages"`, an undeclared
/// Dataset, and an invalid `crawl.feed_node_selector`.
#[test]
fn crawl_start_refuses_pages_unknown_dataset_and_invalid_selector() {
    let env = TestEnv::new();
    let site = MemorySite::new(|_| Page::html("<html></html>"));
    let engine = engine_with_feed_source(site.tiers(), super::default_feed_row_source());
    let base_settings = feed_site_settings(&["feeds.test"], &json!({}));

    let (pages_err, unknown_err, selector_err) = crawl_on(
        &engine,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let pages_err = start_crawl(
                client,
                json!({
                    "seeds": [{ "url": "https://feeds.test/", "label": "feed" }],
                    "labels": { "feed": { "settings": { "crawl": { "feed_dataset": "pages" } } } },
                    "datasets": [{ "name": "pages" }],
                    "settings": base_settings,
                }),
            )
            .await;
            let unknown_err = start_crawl(
                client,
                json!({
                    "seeds": [{ "url": "https://feeds.test/", "label": "feed" }],
                    "labels": { "feed": { "settings": { "crawl": { "feed_dataset": "ghost_ds" } } } },
                    "datasets": [{ "name": "pages" }],
                    "settings": base_settings,
                }),
            )
            .await;
            let selector_err = start_crawl(
                client,
                json!({
                    "seeds": [{ "url": "https://feeds.test/", "label": "feed" }],
                    "labels": {
                        "feed": {
                            "settings": {
                                "crawl": {
                                    "feed_dataset": "items",
                                    "feed_node_selector": "/catalog//bad"
                                }
                            }
                        }
                    },
                    "datasets": [{ "name": "items" }],
                    "settings": base_settings,
                }),
            )
            .await;
            (pages_err, unknown_err, selector_err)
        },
    )
    .0;

    assert_eq!(
        pages_err["error"]["data"]["code"], "setting_invalid",
        "{pages_err}"
    );
    assert_eq!(
        unknown_err["error"]["data"]["code"], "dataset_unknown",
        "{unknown_err}"
    );
    assert_eq!(
        selector_err["error"]["data"]["code"], "setting_invalid",
        "{selector_err}"
    );
}
