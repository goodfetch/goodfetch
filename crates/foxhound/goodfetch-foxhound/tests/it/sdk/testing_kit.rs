//! Foxhound's testing kit (`TestEngine` and `run_handler`, issue #1501, ADR 0105).

use std::collections::BTreeMap;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_foxhound::settings::{Settings, egress, fetch, politeness, timeout};
use goodfetch_foxhound::testing::{
    AttemptEnd, HandlerInput, HookEnd, HookInput, SavedResponse, StagedKeyValueWrite, TestEngine,
    TestEngineOptions,
};
use goodfetch_foxhound::{
    AfterResponseContext, BeforeRecordCommitContext, BeforeRequestContext, ConnectOptions, Crawl,
    CrawlContext, DatasetDeclaration, ErrorCode, FetchTier, FieldLocator, FieldTransform, Foxhound,
    HookOn, LabelDeclaration, ListField, PageField, PageHookContext, RecordHookOn, Recording,
    RequestChange, ResponseChange, Schema, Seed, SkipReason, ValueField, blocking, error_code,
    schemars,
};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::dataset::DatasetUnknownDetails;
use goodfetch_protocol::foxhound::frontier::HttpMethod;
use goodfetch_protocol::foxhound::hook::{CrawlHookStage, HookUnknownDetails};
use goodfetch_protocol::foxhound::outcomes::{AttemptError, Ending};
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::result_document::OracleOutcome;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::SettingInvalidDetails;
use goodfetch_test_support::{
    ProvingGround, ReceivedRequests, TestEnv, ToolStatus, real_time_runtime,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::catalog::{SEED as CATALOG_SEED, TASK as CATALOG_TASK, catalog, judged, products_json};
use super::crawl::options as site_connect_options;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
struct Product {
    id: String,
    name: String,
    price: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
struct PagePayload {
    page: u32,
}

const CATALOG_HTML: &str = r#"<!doctype html>
<html>
  <body>
    <ul class="products">
      <li class="product" data-id="sku-1"><a href="/p/1">Alpha</a><span class="price">$12.50</span></li>
      <li class="product" data-id="sku-2"><a href="/p/2">Beta</a><span class="price">$19.95</span></li>
    </ul>
    <a rel="next" href="/catalog?page=2">Next</a>
  </body>
</html>"#;

fn test_options(env: &TestEnv) -> TestEngineOptions {
    let mut opts_env = env.env_os();
    if let Ok(cache) = goodfetch_test_support::browser_cache(env) {
        opts_env.insert(
            std::ffi::OsString::from("GOODFETCH_BROWSERS_PATH"),
            cache.into_os_string(),
        );
    }
    TestEngineOptions::new().env(opts_env)
}

/// Covers: `operation:crawl.run_handler`, `operation:page.lend`
#[test]
fn run_handler_lends_its_saved_browser_page_for_the_attempt() {
    let env = TestEnv::new();
    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        crawl
            .handle(&page, |ctx: CrawlContext<()>| async move {
                let _loan = ctx.page()?.lend().await?;
                Ok(())
            })
            .unwrap();
        let result = engine
            .run_handler(
                &crawl,
                &page,
                HandlerInput::new("https://shop.test/catalog")
                    .tier(FetchTier::Browser)
                    .response(SavedResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        content_type: Some("text/html".to_owned()),
                        body: Some(CATALOG_HTML.to_owned()),
                        body_base64: None,
                    }),
            )
            .await
            .unwrap();
        assert_eq!(result.ended(), &AttemptEnd::Returned);
        assert_eq!(result.usage().requests, 0);
        engine.close().await.unwrap();
    });
}

/// Covers: `operation:crawl.run_handler`, `operation:run.add_seed`, `operation:run.add_seeds`
#[test]
fn run_handler_keeps_staged_seed_answers_and_payloads_in_order() {
    use futures_util::TryStreamExt as _;
    use goodfetch_foxhound::{Enqueued, NotAddedReason};

    let env = TestEnv::new();
    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let listing = crawl
            .label(LabelDeclaration::<PagePayload>::new("listing").payload(&Schema::derived()))
            .unwrap();
        let pages = listing.clone();
        crawl
            .handle(&listing, move |ctx: CrawlContext<PagePayload>| {
                let pages = pages.clone();
                async move {
                    let next = "https://shop.test/next";
                    let last = "https://shop.test/last";
                    let first = ctx
                        .run()
                        .add_seed(Seed::new(next, &pages, PagePayload { page: 2 }))
                        .await?;
                    assert!(matches!(first, Enqueued::Added { .. }));
                    let batch = futures_util::stream::iter([
                        Seed::new(next, &pages, PagePayload { page: 3 }),
                        Seed::new(last, &pages, PagePayload { page: 4 }),
                    ]);
                    let answers = ctx.run().add_seeds(batch).try_collect::<Vec<_>>().await?;
                    assert!(matches!(
                        answers.as_slice(),
                        [
                            Enqueued::NotAdded {
                                reason: NotAddedReason::Duplicate,
                                ..
                            },
                            Enqueued::Added { .. }
                        ]
                    ));
                    Ok(())
                }
            })
            .unwrap();

        let result = engine
            .run_handler(
                &crawl,
                &listing,
                HandlerInput::new("https://shop.test/catalog")
                    .payload(&PagePayload { page: 1 })
                    .response(SavedResponse {
                        body: Some("<p>Catalog</p>".to_owned()),
                        content_type: Some("text/html".to_owned()),
                        ..SavedResponse::default()
                    }),
            )
            .await
            .unwrap();
        engine.close().await.unwrap();

        assert_eq!(result.ended(), &AttemptEnd::Returned);
        let [first, repeated, last] = result.seeds() else {
            panic!("expected three staged seeds, got {:?}", result.seeds());
        };
        assert!(matches!(
            &first.answer,
            Enqueued::Added { url, .. } if url == "https://shop.test/next"
        ));
        assert!(matches!(
            &repeated.answer,
            Enqueued::NotAdded { url, reason: NotAddedReason::Duplicate }
                if url == "https://shop.test/next"
        ));
        assert!(matches!(
            &last.answer,
            Enqueued::Added { url, .. } if url == "https://shop.test/last"
        ));
        assert!(
            result
                .seeds()
                .iter()
                .all(|seed| seed.label.as_deref() == Some("listing"))
        );
        assert_eq!(first.payload, Some(json!({ "page": 2 })));
        assert_eq!(repeated.payload, Some(json!({ "page": 3 })));
        assert_eq!(last.payload, Some(json!({ "page": 4 })));
    });
}

/// Covers: `story:11-1111`, `operation:crawl.run_handler`
#[test]
fn run_handler_unit_tests_tracer_crawl_on_inline_and_file_documents_and_keeps_staged_outputs() {
    let env = TestEnv::new();
    let fixture_dir = tempfile::tempdir().unwrap();
    let fixture_path = fixture_dir.path().join("catalog.html");
    #[expect(
        clippy::disallowed_methods,
        reason = "sync test fixture write before starting the Tokio runtime"
    )]
    std::fs::write(&fixture_path, CATALOG_HTML).unwrap();

    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();

        let mut crawl = Crawl::new();
        let listing = crawl.label::<()>("listing").unwrap();
        let products = crawl
            .dataset(DatasetDeclaration::<Product>::new("products").schema(&Schema::derived()))
            .unwrap();
        let listing_for_handler = listing.clone();
        let products_for_handler = products.clone();
        crawl
            .handle(&listing, move |ctx: CrawlContext<()>| {
                let listing = listing_for_handler.clone();
                let products = products_for_handler.clone();
                async move {
                    let css_value = |selector: &str, attribute: Option<&str>| ValueField {
                        locator: FieldLocator::Css {
                            selector: selector.to_owned(),
                        },
                        fallbacks: Vec::new(),
                        attribute: attribute.map(str::to_owned),
                        matched: None,
                        transform: FieldTransform::default(),
                    };
                    let fields = BTreeMap::from([
                        (
                            "ids".to_owned(),
                            PageField::List(ListField {
                                list: css_value("li.product", Some("data-id")),
                            }),
                        ),
                        (
                            "names".to_owned(),
                            PageField::List(ListField {
                                list: css_value("li.product a", None),
                            }),
                        ),
                        (
                            "prices".to_owned(),
                            PageField::List(ListField {
                                list: css_value("li.product span.price", None),
                            }),
                        ),
                        (
                            "next".to_owned(),
                            PageField::Value(css_value("a[rel=next]", Some("href"))),
                        ),
                    ]);
                    let read = ctx.page()?.read(fields).await?.into_inner();
                    let ids = read.values["ids"].as_array().unwrap();
                    let names = read.values["names"].as_array().unwrap();
                    let prices = read.values["prices"].as_array().unwrap();
                    for ((id, name), price) in ids.iter().zip(names).zip(prices) {
                        ctx.push(
                            &products,
                            &Product {
                                id: id.as_str().unwrap().to_owned(),
                                name: name.as_str().unwrap().to_owned(),
                                price: price.as_str().unwrap().trim_start_matches('$').to_owned(),
                            },
                        )
                        .await?;
                    }
                    if let Some(next) = read.values["next"].as_str() {
                        ctx.enqueue(next, &listing, ()).await?;
                    }
                    ctx.run()
                        .add_seed(Seed::new("https://shop.test/featured", &listing, ()))
                        .await?;
                    ctx.run()
                        .key_value_store()
                        .set("last_url", &json!(ctx.url()))
                        .await?;
                    Ok(())
                }
            })
            .unwrap();

        let inline_result = engine
            .run_handler(
                &crawl,
                &listing,
                HandlerInput::new("https://shop.test/catalog").response(SavedResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    content_type: Some("text/html; charset=utf-8".to_owned()),
                    body: Some(CATALOG_HTML.to_owned()),
                    body_base64: None,
                }),
            )
            .await
            .unwrap();

        assert_eq!(inline_result.ended(), &AttemptEnd::Returned);
        assert_eq!(inline_result.tier(), &FetchTier::Http);
        assert_eq!(
            inline_result.records(&products).unwrap(),
            vec![
                Product {
                    id: "sku-1".to_owned(),
                    name: "Alpha".to_owned(),
                    price: "12.50".to_owned(),
                },
                Product {
                    id: "sku-2".to_owned(),
                    name: "Beta".to_owned(),
                    price: "19.95".to_owned(),
                },
            ]
        );
        assert_eq!(inline_result.enqueued().len(), 1);
        assert_eq!(inline_result.usage().model.counts.calls, 0);
        assert_eq!(inline_result.seeds().len(), 1);
        assert_eq!(
            inline_result.key_value_writes(),
            &[StagedKeyValueWrite::Set {
                key: "last_url".to_owned(),
                value: json!("https://shop.test/catalog"),
            }]
        );

        let file_result = engine
            .run_handler(
                &crawl,
                &listing,
                HandlerInput::new("https://shop.test/catalog").response_file(&fixture_path),
            )
            .await
            .unwrap();
        assert_eq!(file_result.ended(), &AttemptEnd::Returned);
        assert_eq!(
            file_result.records(&products).unwrap(),
            inline_result.records(&products).unwrap()
        );

        // Staged Records and KV writes are kept even when the attempt ends early.
        let mut early_crawl = Crawl::new();
        let early_label = early_crawl.label::<()>("early").unwrap();
        let early_ds = early_crawl
            .dataset(
                DatasetDeclaration::<Product>::new("early_products").schema(&Schema::derived()),
            )
            .unwrap();
        let early_ds_h = early_ds.clone();
        let early_label_h = early_label.clone();
        early_crawl
            .handle(&early_label, move |ctx: CrawlContext<()>| {
                let ds = early_ds_h.clone();
                let label = early_label_h.clone();
                async move {
                    ctx.push(
                        &ds,
                        &Product {
                            id: "partial-1".to_owned(),
                            name: "Kept".to_owned(),
                            price: "1.00".to_owned(),
                        },
                    )
                    .await?;
                    ctx.enqueue("https://shop.test/early/next", &label, ())
                        .await?;
                    ctx.run()
                        .add_seed(Seed::new("https://shop.test/early/seed", &label, ()))
                        .await?;
                    ctx.run()
                        .key_value_store()
                        .set("early_key", &json!({ "ok": true }))
                        .await?;
                    Err(ctx.skip("ended early"))
                }
            })
            .unwrap();
        let early = engine
            .run_handler(
                &early_crawl,
                &early_label,
                HandlerInput::new("https://shop.test/early").response(SavedResponse {
                    body: Some("<p>hi</p>".to_owned()),
                    content_type: Some("text/html".to_owned()),
                    ..SavedResponse::default()
                }),
            )
            .await
            .unwrap();
        assert!(matches!(
            early.ended(),
            AttemptEnd::Skipped {
                reason: SkipReason::Handler,
                message: Some(msg),
            } if msg == "ended early"
        ));
        assert_eq!(early.records(&early_ds).unwrap().len(), 1);
        assert_eq!(early.enqueued().len(), 1);
        assert_eq!(early.seeds().len(), 1);
        assert_eq!(
            early.key_value_writes(),
            &[StagedKeyValueWrite::Set {
                key: "early_key".to_owned(),
                value: json!({ "ok": true }),
            }]
        );

        engine.close().await.unwrap();
    });
}

/// Covers: `story:11-1112`
#[test]
fn run_handler_produces_every_ended_kind_unknown_round_trip_and_throws_setup_errors() {
    let env = TestEnv::new();

    // Unknown AttemptEnd kind round-trips as received (ADR 0079).
    let raw_unknown = json!({ "kind": "future_ending", "extra": 42 });
    let decoded: AttemptEnd = serde_json::from_value(raw_unknown.clone()).unwrap();
    assert_eq!(decoded.kind(), "future_ending");
    let reencoded = serde_json::to_value(&decoded).unwrap();
    assert_eq!(reencoded, raw_unknown);

    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();
        let ok_html = SavedResponse {
            body: Some("<html><body>ok</body></html>".to_owned()),
            content_type: Some("text/html".to_owned()),
            ..SavedResponse::default()
        };

        let mut crawl = Crawl::new();
        let skipped = crawl.label::<()>("skipped").unwrap();
        let retried = crawl.label::<()>("retried").unwrap();
        let escalated = crawl.label::<()>("escalated").unwrap();
        let forced_http = crawl
            .label(
                LabelDeclaration::<()>::new("forced_http")
                    .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
            )
            .unwrap();
        let failing = crawl.label::<()>("failing").unwrap();
        let unhandled = crawl.label::<()>("unhandled").unwrap();
        let with_payload = crawl
            .label(LabelDeclaration::<PagePayload>::new("with_payload").payload(&Schema::derived()))
            .unwrap();

        crawl
            .handle(&skipped, |ctx: CrawlContext<()>| async move {
                Err(ctx.skip("duplicate item"))
            })
            .unwrap();
        crawl
            .handle(&retried, |ctx: CrawlContext<()>| async move {
                Err(ctx.retry("try later"))
            })
            .unwrap();
        crawl
            .handle(&escalated, |ctx: CrawlContext<()>| async move {
                let _ = ctx.page()?.evaluate("() => 1").await?;
                Ok(())
            })
            .unwrap();
        crawl
            .handle(&forced_http, |ctx: CrawlContext<()>| async move {
                let _ = ctx.page()?.evaluate("() => 1").await?;
                Ok(())
            })
            .unwrap();
        crawl
            .handle(&failing, |_ctx: CrawlContext<()>| async move {
                Err("boom from handler".into())
            })
            .unwrap();
        crawl
            .handle(&with_payload, |_ctx: CrawlContext<PagePayload>| async move {
                Ok(())
            })
            .unwrap();

        // skipped
        let res = engine
            .run_handler(
                &crawl,
                &skipped,
                HandlerInput::new("https://shop.test/s").response(ok_html.clone()),
            )
            .await
            .unwrap();
        assert!(matches!(
            res.ended(),
            AttemptEnd::Skipped {
                reason: SkipReason::Handler,
                message: Some(msg),
            } if msg == "duplicate item"
        ));

        // retry_requested
        let res = engine
            .run_handler(
                &crawl,
                &retried,
                HandlerInput::new("https://shop.test/r").response(ok_html.clone()),
            )
            .await
            .unwrap();
        assert!(matches!(
            res.ended(),
            AttemptEnd::RetryRequested { message: Some(msg) } if msg == "try later"
        ));

        // escalated naming evaluate (under default auto tier)
        let res = engine
            .run_handler(
                &crawl,
                &escalated,
                HandlerInput::new("https://shop.test/e").response(ok_html.clone()),
            )
            .await
            .unwrap();
        assert!(
            matches!(res.ended(), AttemptEnd::Escalated { call } if call == "evaluate"),
            "expected escalated evaluate, got {:?}",
            res.ended()
        );

        // forced http tier + browser-only call -> failed with browser_required
        let res = engine
            .run_handler(
                &crawl,
                &forced_http,
                HandlerInput::new("https://shop.test/fh").response(ok_html.clone()),
            )
            .await
            .unwrap();
        assert!(
            matches!(res.ended(), AttemptEnd::Failed { error } if error.code == error_code::BROWSER_REQUIRED.as_str()),
            "expected failed browser_required, got {:?}",
            res.ended()
        );

        // blocked (403 Cloudflare challenge)
        let res = engine
            .run_handler(
                &crawl,
                &failing,
                HandlerInput::new("https://shop.test/cf").response(SavedResponse {
                    status: 403,
                    headers: BTreeMap::from([("cf-mitigated".to_owned(), "challenge".to_owned())]),
                    content_type: Some("text/html".to_owned()),
                    body: Some("<title>Just a moment...</title>".to_owned()),
                    body_base64: None,
                }),
            )
            .await
            .unwrap();
        assert!(
            matches!(res.ended(), AttemptEnd::Blocked { .. }),
            "expected blocked, got {:?}",
            res.ended()
        );

        // failed (handler error)
        let res = engine
            .run_handler(
                &crawl,
                &failing,
                HandlerInput::new("https://shop.test/f").response(ok_html.clone()),
            )
            .await
            .unwrap();
        assert!(
            matches!(res.ended(), AttemptEnd::Failed { error } if error.code == error_code::HANDLER_FAILED.as_str() && error.message.contains("boom from handler")),
            "expected failed handler_failed, got {:?}",
            res.ended()
        );

        // failed (status rule 404 -> response_not_ok before handler)
        let res = engine
            .run_handler(
                &crawl,
                &skipped,
                HandlerInput::new("https://shop.test/missing").response(SavedResponse {
                    status: 404,
                    content_type: Some("text/html".to_owned()),
                    body: Some("not found".to_owned()),
                    ..SavedResponse::default()
                }),
            )
            .await
            .unwrap();
        assert!(
            matches!(res.ended(), AttemptEnd::Failed { error } if error.code == error_code::RESPONSE_NOT_OK.as_str()),
            "expected response_not_ok, got {:?}",
            res.ended()
        );

        // Setup error: tier other than forced tier -> setting_invalid naming fetch.tier
        let err = engine
            .run_handler(
                &crawl,
                &forced_http,
                HandlerInput::new("https://shop.test/fh")
                    .tier(FetchTier::Browser)
                    .response(ok_html.clone()),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::SETTING_INVALID);
        assert_eq!(
            err.details::<goodfetch_protocol::settings::SettingInvalidDetails>()
                .unwrap()
                .key,
            "fetch.tier"
        );

        // Setup error: invalid payload failing schema -> payload_invalid
        let mut bad_payload_crawl = Crawl::new();
        let strict_schema = Schema::json(json!({
            "type": "object",
            "properties": { "page": { "type": "integer" } },
            "required": ["page"],
            "additionalProperties": false
        }))
        .unwrap();
        let strict = bad_payload_crawl
            .label(LabelDeclaration::<serde_json::Value>::new("strict").payload(&strict_schema))
            .unwrap();
        bad_payload_crawl
            .handle(&strict, |_ctx: CrawlContext<serde_json::Value>| async {
                Ok(())
            })
            .unwrap();
        let err = engine
            .run_handler(
                &bad_payload_crawl,
                &strict,
                HandlerInput::new("https://shop.test/s")
                    .payload(&json!({ "unexpected": true }))
                    .response(ok_html.clone()),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), error_code::PAYLOAD_INVALID);

        // Setup error: missing response and empty recording -> response_not_recorded
        let err = engine
            .run_handler(
                &crawl,
                &skipped,
                HandlerInput::new("https://shop.test/unrecorded"),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::RESPONSE_NOT_RECORDED);

        // Setup error: unhandled Label -> label_unhandled
        let err = engine
            .run_handler(
                &crawl,
                &unhandled,
                HandlerInput::new("https://shop.test/u").response(ok_html.clone()),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), error_code::LABEL_UNHANDLED);

        // Setup error: Label from another crawl -> label_unknown
        let mut other = Crawl::new();
        let foreign = other.label::<()>("foreign").unwrap();
        let err = engine
            .run_handler(
                &crawl,
                &foreign,
                HandlerInput::new("https://shop.test/x").response(ok_html.clone()),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), error_code::LABEL_UNKNOWN);

        // Valid payload works
        let res = engine
            .run_handler(
                &crawl,
                &with_payload,
                HandlerInput::new("https://shop.test/p")
                    .payload(&PagePayload { page: 2 })
                    .response(ok_html),
            )
            .await
            .unwrap();
        assert_eq!(res.ended(), &AttemptEnd::Returned);

        engine.close().await.unwrap();
    });
}

/// Covers: `story:11-1113`
#[test]
fn test_engine_closes_connection_and_removes_temporary_home_on_close_and_drop() {
    let env = TestEnv::new();
    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();
        let home = engine.connection().engine().home.clone().unwrap();
        let kept = engine.connection().clone();
        assert!(home.exists());

        engine.close().await.unwrap();
        assert!(!home.exists(), "temporary home should be removed on close");
        let after = kept.start().await;
        assert!(matches!(&after, Err(err) if err.code() == ErrorCode::CLOSED));

        // Dropping at scope end also removes the temporary home.
        let dropped_home = {
            let scoped = TestEngine::start(test_options(&env)).await.unwrap();
            let path = scoped.connection().engine().home.clone().unwrap();
            assert!(path.exists());
            path
        };
        assert!(
            !dropped_home.exists(),
            "temporary home should be removed on drop"
        );
    });
}

/// Covers: `story:11-1115`, `story:11-1116`, `operation:crawl.start`
#[test]
fn test_engine_replays_recorded_catalog_crawl_offline_without_politeness_delay() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, CATALOG_SEED).unwrap();
    let start = site.start_url(CATALOG_TASK).unwrap();
    let recording_dir = tempfile::tempdir().unwrap();
    let warc_path = recording_dir.path().join("catalog.warc");
    let warc_str = warc_path.to_string_lossy().into_owned();

    let (live_records, live_requests) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(site_connect_options(&env, &site))
            .await
            .unwrap();
        let (crawl, listing) = catalog();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&start, &listing, ())])
            .recording(Recording::record(&warc_str))
            .settings(Settings::new().set(politeness::domain::DELAY, Duration::from_millis(300)))
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);

        let mut records = Vec::new();
        let mut read = run.records(&products_json());
        while let Some(record) = read.next().await {
            records.push(record.unwrap().value);
        }
        foxhound.close().await.unwrap();
        let observed = ReceivedRequests::of(&site.observations().unwrap())
            .every()
            .count();
        (records, observed)
    });
    assert!(live_requests > 0, "live recording must hit Proving Ground");
    assert_eq!(
        judged(&site, ToolStatus::Success, &live_records).outcome,
        OracleOutcome::Verified
    );

    // Replay the whole crawl offline on TestEngine with a large Politeness delay:
    // Proving Ground observes zero new requests, Records match identically,
    // recording.misses is empty, and Politeness delay is bypassed.
    let replay_politeness_delay = Duration::from_secs(30);
    let (replay_report, replay_records, replay_elapsed) = real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();
        let (crawl, listing) = catalog();
        let run = engine
            .connection()
            .start_crawl(&crawl, [Seed::new(&start, &listing, ())])
            .recording(Recording::replay(&warc_str))
            .settings(
                Settings::new()
                    .set(fetch::TIER, fetch::Tier::Http)
                    .set(politeness::domain::DELAY, replay_politeness_delay),
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        let elapsed = report
            .report
            .ended_at
            .duration_since(report.report.started_at)
            .unwrap_or_default();

        let mut records = Vec::new();
        let mut read = run.records(&products_json());
        while let Some(record) = read.next().await {
            records.push(record.unwrap().value);
        }
        engine.close().await.unwrap();
        (report, records, elapsed)
    });

    let after_requests = ReceivedRequests::of(&site.observations().unwrap())
        .every()
        .count();
    assert_eq!(
        after_requests, live_requests,
        "Proving Ground must observe zero requests during replay"
    );
    assert_eq!(replay_report.report.lifecycle, Lifecycle::Finished);
    assert_eq!(replay_records, live_records);
    let rec = replay_report
        .report
        .recording
        .as_ref()
        .expect("recording report");
    assert_eq!(rec.mode, "replay");
    assert!(rec.misses.is_empty(), "expected empty misses: {rec:?}");
    assert!(rec.responses_used >= 2, "{rec:?}");
    assert!(rec.recorded_from.is_some(), "{rec:?}");
    assert!(rec.recorded_to.is_some(), "{rec:?}");
    assert!(rec.written_by.is_some(), "{rec:?}");
    assert!(
        replay_elapsed < replay_politeness_delay,
        "replay ({replay_elapsed:?}) must bypass Politeness delay ({replay_politeness_delay:?})"
    );

    // Blocking StartCrawl::recording replays the same WARC completely offline.
    let blocking_foxhound = blocking::Foxhound::connect(
        ConnectOptions::default()
            .environment(env.env_os())
            .settings(
                Settings::new()
                    .set(egress::OFFLINE, true)
                    .set(fetch::TIER, fetch::Tier::Http),
            ),
    )
    .unwrap();
    let mut blocking_crawl = blocking::Crawl::new();
    let blocking_listing = blocking_crawl.label::<()>("listing").unwrap();
    let blocking_urls = blocking_crawl.dataset::<Value>("urls").unwrap();
    let blocking_urls_h = blocking_urls.clone();
    blocking_crawl
        .handle(&blocking_listing, move |ctx: blocking::CrawlContext<()>| {
            ctx.push(&blocking_urls_h, &json!({ "url": ctx.url() }))?;
            Ok(())
        })
        .unwrap();
    let blocking_run = blocking_foxhound
        .start_crawl(&blocking_crawl, [Seed::new(&start, &blocking_listing, ())])
        .recording(Recording::replay(&warc_str))
        .send()
        .unwrap();
    let blocking_report = blocking_crawl.serve(&blocking_run).unwrap();
    blocking_foxhound.close().unwrap();
    assert_eq!(blocking_report.report.lifecycle, Lifecycle::Finished);
    assert!(
        blocking_report
            .report
            .recording
            .as_ref()
            .is_some_and(|r| r.misses.is_empty() && r.responses_used >= 1)
    );
    let after_blocking = ReceivedRequests::of(&site.observations().unwrap())
        .every()
        .count();
    assert_eq!(after_blocking, live_requests);
}

/// Covers: `story:11-1115`, `story:11-1116`, `operation:crawl.start`
#[test]
fn test_engine_empty_default_replay_missing_url_nearest_and_old_recording_report() {
    let env = TestEnv::new();
    let recording_dir = tempfile::tempdir().unwrap();
    let old_warc = recording_dir.path().join("old.warc");
    let warc_body = concat!(
        "WARC/1.1\r\n",
        "WARC-Type: warcinfo\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000101>\r\n",
        "WARC-Date: 2020-01-05T09:00:00Z\r\n",
        "Content-Type: application/warc-fields\r\n",
        "Content-Length: 23\r\n\r\n",
        "software: goodfetch/0.1\r\n\r\n",
        "WARC/1.1\r\n",
        "WARC-Type: response\r\n",
        "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000102>\r\n",
        "WARC-Date: 2020-01-05T09:00:01Z\r\n",
        "WARC-Target-URI: https://shop.test/items?id=1\r\n",
        "Content-Type: application/http; msgtype=response\r\n",
        "Content-Length: 53\r\n\r\n",
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<p>ok</p>\r\n\r\n",
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "sync test fixture write before starting the Tokio runtime"
    )]
    std::fs::write(&old_warc, warc_body).unwrap();
    let old_warc_str = old_warc.to_string_lossy().into_owned();

    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        let pages = crawl.dataset::<Value>("pages").unwrap();
        let pages_h = pages.clone();
        crawl
            .handle(&page, move |ctx: CrawlContext<()>| {
                let pages = pages_h.clone();
                async move {
                    ctx.push(&pages, &json!({ "url": ctx.url() })).await?;
                    Ok(())
                }
            })
            .unwrap();

        // 1. Default empty replay on TestEngine: no recording named fails any site with response_not_recorded.
        let empty_run = engine
            .connection()
            .start_crawl(
                &crawl,
                [Seed::new("https://unreachable.test/page", &page, ())],
            )
            .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http))
            .await
            .unwrap();
        let empty_report = crawl.serve(&empty_run).await.unwrap();
        assert!(
            empty_report.report.recording.as_ref().is_some_and(|r| r
                .misses
                .contains(&"GET https://unreachable.test/page".to_owned())),
            "{empty_report:?}"
        );
        let mut empty_outcomes = Vec::new();
        let mut stream = empty_run.outcomes();
        while let Some(item) = stream.next().await {
            empty_outcomes.push(item.unwrap());
        }
        assert_eq!(empty_outcomes.len(), 1);
        let Ending::Failed { error: empty_err } = &empty_outcomes[0].ending else {
            panic!("expected failed outcome, got {:?}", empty_outcomes[0]);
        };
        assert_eq!(empty_err.code, ErrorCode::RESPONSE_NOT_RECORDED.as_str());
        assert_eq!(empty_err.details["method"], json!("GET"));
        assert_eq!(
            empty_err.details["url"],
            json!("https://unreachable.test/page")
        );

        // 2. Old 2020 recording is reported (never failed), and missing URL with same host+path
        //    different query fails response_not_recorded naming method, url and nearest.
        let replay_run = engine
            .connection()
            .start_crawl(
                &crawl,
                [
                    Seed::new("https://shop.test/items?id=1", &page, ()),
                    Seed::new("https://shop.test/items?id=2", &page, ()),
                ],
            )
            .recording(Recording::replay(&old_warc_str))
            .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http))
            .await
            .unwrap();
        let replay_report = crawl.serve(&replay_run).await.unwrap();
        assert_eq!(replay_report.report.lifecycle, Lifecycle::Finished);
        let rec = replay_report
            .report
            .recording
            .as_ref()
            .expect("recording report");
        assert_eq!(rec.responses_used, 1);
        assert_eq!(rec.written_by.as_deref(), Some("goodfetch/0.1"));
        // 2020-01-05T09:00:01Z == 1_578_214_801s since UNIX_EPOCH (old recording reported, not failed).
        let expected_at = UNIX_EPOCH + Duration::from_secs(1_578_214_801);
        assert_eq!(rec.recorded_from, Some(expected_at));
        assert_eq!(rec.recorded_to, Some(expected_at));
        assert!(
            rec.misses
                .contains(&"GET https://shop.test/items?id=2".to_owned()),
            "{rec:?}"
        );

        let mut outcomes = Vec::new();
        let mut out_stream = replay_run.outcomes();
        while let Some(item) = out_stream.next().await {
            outcomes.push(item.unwrap());
        }
        let ok = outcomes
            .iter()
            .find(|o| o.request.url == "https://shop.test/items?id=1")
            .expect("recorded item outcome");
        assert!(matches!(ok.ending, Ending::Succeeded { .. }), "{ok:?}");
        let missing = outcomes
            .iter()
            .find(|o| o.request.url == "https://shop.test/items?id=2")
            .expect("missing item outcome");
        let Ending::Failed { error: err } = &missing.ending else {
            panic!("expected failed outcome, got {missing:?}");
        };
        assert_eq!(err.code, ErrorCode::RESPONSE_NOT_RECORDED.as_str());
        assert_eq!(err.details["method"], json!("GET"));
        assert_eq!(err.details["url"], json!("https://shop.test/items?id=2"));
        assert_eq!(
            err.details["nearest"],
            json!(["https://shop.test/items?id=1"])
        );

        // 3. HandlerInput with `recording` (omitting `response`), `attempt`, and `depth`.
        let mut meta_crawl = Crawl::new();
        let meta_label = meta_crawl.label::<()>("meta").unwrap();
        let meta_out = meta_crawl.dataset::<Value>("meta_out").unwrap();
        let meta_out_h = meta_out.clone();
        meta_crawl
            .handle(&meta_label, move |ctx: CrawlContext<()>| {
                let ds = meta_out_h.clone();
                async move {
                    let fields = BTreeMap::from([(
                        "text".to_owned(),
                        PageField::Value(ValueField {
                            locator: FieldLocator::Css {
                                selector: "p".to_owned(),
                            },
                            fallbacks: Vec::new(),
                            attribute: None,
                            matched: None,
                            transform: FieldTransform::default(),
                        }),
                    )]);
                    let read = ctx.page()?.read(fields).await?.into_inner();
                    ctx.push(
                        &ds,
                        &json!({
                            "attempt": ctx.attempt(),
                            "depth": ctx.depth(),
                            "text": read.values["text"],
                        }),
                    )
                    .await?;
                    Ok(())
                }
            })
            .unwrap();
        let meta_res = engine
            .run_handler(
                &meta_crawl,
                &meta_label,
                HandlerInput::new("https://shop.test/items?id=1")
                    .recording(&old_warc)
                    .attempt(3)
                    .depth(2),
            )
            .await
            .unwrap();
        assert_eq!(meta_res.ended(), &AttemptEnd::Returned);
        assert_eq!(
            meta_res.records(&meta_out).unwrap(),
            vec![json!({ "attempt": 3, "depth": 2, "text": "ok" })]
        );
        assert_eq!(meta_res.usage().model.counts.calls, 0);

        engine.close().await.unwrap();
    });
}

/// Regression tests for review/disprove findings on `crawl.run_handler`:
/// concurrent identical `(label, url)` routing, explicit `egress.allowed_domains`
/// during replay, non-UTF-8 `facts.escalated` under `auto`, cancel/drop cleanup,
/// browser sequential replay (`Replay::peek`), and browser 403 challenge `Blocked`.
/// Covers: `story:11-1111`, `story:11-1112`, `operation:crawl.run_handler`
#[test]
fn run_handler_regression_checks_concurrency_egress_encoding_cancel_and_browser_replay() {
    use std::sync::Arc;

    let env = TestEnv::new();
    let warc_dir = tempfile::tempdir().unwrap();
    let two_resp_warc = warc_dir.path().join("two-responses.warc");
    let resp1 =
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<html><body><p>first</p></body></html>";
    let resp2 =
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<html><body><p>second</p></body></html>";
    let two_resp_bytes = format!(
        "WARC/1.1\r\n\
         WARC-Type: response\r\n\
         WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000401>\r\n\
         WARC-Date: 2026-01-01T00:00:00Z\r\n\
         WARC-Target-URI: https://shop.test/seq\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n\
         {resp1}\r\n\r\n\
         WARC/1.1\r\n\
         WARC-Type: response\r\n\
         WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000402>\r\n\
         WARC-Date: 2026-01-01T00:00:01Z\r\n\
         WARC-Target-URI: https://shop.test/seq\r\n\
         Content-Type: application/http; msgtype=response\r\n\
         Content-Length: {}\r\n\r\n\
         {resp2}\r\n\r\n",
        resp1.len(),
        resp2.len(),
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "sync test fixture write before starting the Tokio runtime"
    )]
    std::fs::write(&two_resp_warc, two_resp_bytes).unwrap();

    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();

        // 1. Concurrent run_handler calls with identical (label, url) are routed by request_id.
        let mut conc_crawl = Crawl::new();
        let same_label = conc_crawl.label::<()>("same").unwrap();
        let same_out = conc_crawl.dataset::<Value>("same_out").unwrap();
        let same_out_h = same_out.clone();
        conc_crawl
            .handle(&same_label, move |ctx: CrawlContext<()>| {
                let ds = same_out_h.clone();
                async move {
                    let fields = BTreeMap::from([(
                        "tag".to_owned(),
                        PageField::Value(ValueField {
                            locator: FieldLocator::Css {
                                selector: "p".to_owned(),
                            },
                            fallbacks: Vec::new(),
                            attribute: None,
                            matched: None,
                            transform: FieldTransform::default(),
                        }),
                    )]);
                    let read = ctx.page()?.read(fields).await?.into_inner();
                    ctx.push(&ds, &json!({ "tag": read.values["tag"] })).await?;
                    Ok(())
                }
            })
            .unwrap();

        let (r1, r2) = tokio::join!(
            engine.run_handler(
                &conc_crawl,
                &same_label,
                HandlerInput::new("https://shop.test/same").response(SavedResponse {
                    body: Some("<p>alpha</p>".to_owned()),
                    content_type: Some("text/html".to_owned()),
                    ..SavedResponse::default()
                }),
            ),
            engine.run_handler(
                &conc_crawl,
                &same_label,
                HandlerInput::new("https://shop.test/same").response(SavedResponse {
                    body: Some("<p>beta</p>".to_owned()),
                    content_type: Some("text/html".to_owned()),
                    ..SavedResponse::default()
                }),
            ),
        );
        let r1 = r1.unwrap();
        let r2 = r2.unwrap();
        assert_eq!(r1.ended(), &AttemptEnd::Returned);
        assert_eq!(r2.ended(), &AttemptEnd::Returned);
        assert_eq!(
            r1.records(&same_out).unwrap(),
            vec![json!({ "tag": "alpha" })]
        );
        assert_eq!(
            r2.records(&same_out).unwrap(),
            vec![json!({ "tag": "beta" })]
        );

        // 2. Explicit egress.allowed_domains is respected during replay (both in start_crawl
        //    and when enqueueing inside run_handler).
        let egress_run = engine
            .connection()
            .start_crawl(
                &conc_crawl,
                [Seed::new("https://blocked.example/item", &same_label, ())],
            )
            .settings(
                Settings::new()
                    .set(fetch::TIER, fetch::Tier::Http)
                    .set(egress::ALLOWED_DOMAINS, vec!["allowed.example".to_owned()]),
            )
            .await
            .unwrap();
        let egress_seeds = egress_run.seeds();
        assert_eq!(egress_seeds.len(), 1);
        assert!(
            matches!(
                &egress_seeds[0],
                goodfetch_protocol::foxhound::frontier::Enqueued::NotAdded {
                    reason: goodfetch_protocol::foxhound::frontier::NotAddedReason::DomainPolicy,
                    ..
                }
            ),
            "expected DomainPolicy refusal during replay, got {:?}",
            egress_seeds[0]
        );
        let _ = conc_crawl.serve(&egress_run).await.unwrap();

        // 3. Non-UTF-8 SavedResponse under fetch.tier: auto escalates with `encoding` before handler.
        let (called_tx, called_rx) = tokio::sync::watch::channel(false);
        let mut enc_crawl = Crawl::new();
        let enc_label = enc_crawl.label::<()>("enc").unwrap();
        enc_crawl
            .handle(&enc_label, move |_ctx: CrawlContext<()>| {
                let tx = called_tx.clone();
                async move {
                    let _ = tx.send(true);
                    Ok(())
                }
            })
            .unwrap();
        // Non-UTF-8 bytes with no declared charset require guessing and escalate with `encoding`.
        let enc_res = engine
            .run_handler(
                &enc_crawl,
                &enc_label,
                HandlerInput::new("https://shop.test/sjis").response(SavedResponse {
                    status: 200,
                    headers: BTreeMap::new(),
                    content_type: Some("text/html".to_owned()),
                    body: None,
                    body_base64: Some("g2WDWINn".to_owned()),
                }),
            )
            .await
            .unwrap();
        assert_eq!(
            enc_res.ended(),
            &AttemptEnd::Escalated {
                call: "encoding".to_owned(),
            }
        );
        assert!(
            !*called_rx.borrow(),
            "handler must not run when document already escalated on encoding"
        );

        // 4. Cancelling / dropping a run_handler future mid-flight cleans up cleanly.
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_h = Arc::clone(&entered);
        let mut slow_crawl = Crawl::new();
        let slow_label = slow_crawl.label::<()>("slow").unwrap();
        slow_crawl
            .handle(&slow_label, move |_ctx: CrawlContext<()>| {
                let entered = Arc::clone(&entered_h);
                async move {
                    entered.notify_one();
                    std::future::pending::<()>().await;
                    Ok(())
                }
            })
            .unwrap();
        {
            let fut = engine.run_handler(
                &slow_crawl,
                &slow_label,
                HandlerInput::new("https://shop.test/slow").response(SavedResponse {
                    body: Some("<p>slow</p>".to_owned()),
                    content_type: Some("text/html".to_owned()),
                    ..SavedResponse::default()
                }),
            );
            tokio::pin!(fut);
            tokio::select! {
                _ = &mut fut => panic!("slow handler should not finish"),
                () = entered.notified() => {}
            }
            // Dropping `fut` cancels the in-flight crawl.run_handler.
        }
        // Engine remains healthy after cancellation.
        let after_cancel = engine
            .run_handler(
                &conc_crawl,
                &same_label,
                HandlerInput::new("https://shop.test/after").response(SavedResponse {
                    body: Some("<p>ok</p>".to_owned()),
                    content_type: Some("text/html".to_owned()),
                    ..SavedResponse::default()
                }),
            )
            .await
            .unwrap();
        assert_eq!(after_cancel.ended(), &AttemptEnd::Returned);
        assert_eq!(
            after_cancel.records(&same_out).unwrap(),
            vec![json!({ "tag": "ok" })]
        );

        // 5. Browser sequential replay uses Replay::peek (does not pre-consume response #0).
        let browser_seq = engine
            .run_handler(
                &conc_crawl,
                &same_label,
                HandlerInput::new("https://shop.test/seq")
                    .tier(FetchTier::Browser)
                    .recording(&two_resp_warc),
            )
            .await
            .unwrap();
        assert_eq!(browser_seq.ended(), &AttemptEnd::Returned);
        assert_eq!(browser_seq.tier(), &FetchTier::Browser);
        assert_eq!(
            browser_seq.records(&same_out).unwrap(),
            vec![json!({ "tag": "first" })]
        );

        // 6. Browser tier 403 challenge is classified as AttemptEnd::Blocked.
        let browser_blocked = engine
            .run_handler(
                &conc_crawl,
                &same_label,
                HandlerInput::new("https://shop.test/cf-browser")
                    .tier(FetchTier::Browser)
                    .response(SavedResponse {
                        status: 403,
                        headers: BTreeMap::from([(
                            "cf-mitigated".to_owned(),
                            "challenge".to_owned(),
                        )]),
                        content_type: Some("text/html".to_owned()),
                        body: Some("<title>Just a moment...</title>".to_owned()),
                        body_base64: None,
                    }),
            )
            .await
            .unwrap();
        assert!(
            matches!(browser_blocked.ended(), AttemptEnd::Blocked { .. }),
            "expected browser 403 challenge to be Blocked, got {:?}",
            browser_blocked.ended()
        );

        engine.close().await.unwrap();
    });
}

/// Raw JSON-RPC regression tests for `open_handler_replay` validation,
/// `AttemptResult.effects` (seeded vs performed, unused omitted, early-end retention),
/// and `send_noted` error page cleanup.
/// Covers: `operation:crawl.run_handler`, `operation:effect.open`, `operation:effect.close`
#[test]
fn run_handler_raw_rpc_effects_and_open_handler_replay_validation() {
    let env = TestEnv::new();
    let mut engine = crate::attached(&env);

    let next_handle = |engine: &mut goodfetch_test_client::Attached| -> Value {
        loop {
            let msg = engine.next().expect("expected crawl_request.handle");
            if msg["method"] == "crawl_request.handle" {
                return msg;
            }
        }
    };
    let read_response = |engine: &mut goodfetch_test_client::Attached, id: i64| -> Value {
        loop {
            let msg = engine.next().expect("expected JSON-RPC response");
            if msg["id"] == id {
                return msg;
            }
        }
    };

    // 1. RecordingMode::Record is rejected with recording_invalid.
    let resp = engine.ask(
        1,
        "crawl.run_handler",
        &json!({
            "labels": { "item": {} },
            "label": "item",
            "url": "https://shop.test/rec",
            "recording": { "mode": "record", "path": "out.warc" },
        }),
    );
    assert_eq!(resp["error"]["data"]["code"], "recording_invalid", "{resp}");

    // 2. Invalid Base64 in recording_bytes is rejected with recording_invalid.
    let resp = engine.ask(
        2,
        "crawl.run_handler",
        &json!({
            "labels": { "item": {} },
            "label": "item",
            "url": "https://shop.test/b64",
            "recording": { "mode": "replay", "path": "bad.warc" },
            "recording_bytes": "!!!not-valid-base64!!!",
        }),
    );
    assert_eq!(resp["error"]["data"]["code"], "recording_invalid", "{resp}");

    // 3. 0-byte replay preserves recording.path in response_not_recorded details.
    let resp = engine.ask(
        3,
        "crawl.run_handler",
        &json!({
            "labels": { "item": {} },
            "label": "item",
            "url": "https://shop.test/empty",
            "recording": { "mode": "replay", "path": "custom-empty.warc" },
            "recording_bytes": "",
        }),
    );
    assert_eq!(
        resp["error"]["data"]["code"], "response_not_recorded",
        "{resp}"
    );
    assert_eq!(
        resp["error"]["data"]["recording"], "custom-empty.warc",
        "{resp}"
    );

    // 4. AttemptResult.effects: seeded vs newly performed, uninvoked pre-seeded omitted.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "crawl.run_handler",
        "params": {
            "labels": { "item": {} },
            "label": "item",
            "url": "https://shop.test/effects",
            "request_id": "req-effects-1",
            "response": {
                "status": 200,
                "content_type": "text/html",
                "body": "<p>effects</p>"
            },
            "effects": {
                "seeded_used": { "kind": "journal", "output": { "v": 1 } },
                "seeded_unused": { "kind": "journal", "output": { "v": 2 } }
            }
        }
    }));
    let handle_msg = next_handle(&mut engine);
    let handle_id = handle_msg["id"].clone();
    let run_id = handle_msg["params"]["run_id"].as_str().unwrap().to_owned();
    let crawl_request_id = handle_msg["params"]["crawl_request"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let lease_epoch = handle_msg["params"]["lease_epoch"].as_u64().unwrap();
    let attempt = json!({
        "crawl_request_id": crawl_request_id,
        "lease_epoch": lease_epoch,
    });

    let open_seeded = engine.ask(
        11,
        "effect.open",
        &json!({ "run_id": run_id, "key": "seeded_used", "attempt": attempt }),
    );
    assert_eq!(open_seeded["result"]["answer"], "journal", "{open_seeded}");

    let open_fresh = engine.ask(
        12,
        "effect.open",
        &json!({ "run_id": run_id, "key": "fresh", "attempt": attempt }),
    );
    assert_eq!(open_fresh["result"]["answer"], "perform", "{open_fresh}");
    let close_fresh = engine.ask(
        13,
        "effect.close",
        &json!({
            "run_id": run_id,
            "entry": open_fresh["result"]["entry"],
            "outcome": { "ended": "returned", "output": { "done": true } }
        }),
    );
    assert!(close_fresh.get("error").is_none(), "{close_fresh}");

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": handle_id,
        "result": {}
    }));
    let res = read_response(&mut engine, 10)["result"].clone();
    assert_eq!(res["ended"]["kind"], "returned", "{res}");
    let effects = res["effects"].as_array().expect("effects array");
    assert_eq!(effects.len(), 2, "{effects:?}");
    assert!(
        effects.iter().any(|e| {
            e["key"] == "seeded_used"
                && e["state"] == "journal"
                && e["sent"] == false
                && e["output"] == json!({ "v": 1 })
        }),
        "expected seeded_used as journal, got {effects:?}"
    );
    assert!(
        effects.iter().any(|e| {
            e["key"] == "fresh"
                && e["state"] == "performed"
                && e["sent"] == false
                && e["output"] == json!({ "done": true })
        }),
        "expected fresh as performed, got {effects:?}"
    );
    assert!(
        !effects.iter().any(|e| e["key"] == "seeded_unused"),
        "uninvoked pre-seeded effect must be omitted, got {effects:?}"
    );

    // 5. Early-end retention: effect performed before handler answers skipped is kept.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "crawl.run_handler",
        "params": {
            "labels": { "item": {} },
            "label": "item",
            "url": "https://shop.test/effects-early",
            "request_id": "req-effects-2",
            "response": {
                "status": 200,
                "content_type": "text/html",
                "body": "<p>early</p>"
            }
        }
    }));
    let handle_msg = next_handle(&mut engine);
    let handle_id = handle_msg["id"].clone();
    let run_id = handle_msg["params"]["run_id"].as_str().unwrap().to_owned();
    let attempt = json!({
        "crawl_request_id": handle_msg["params"]["crawl_request"]["id"],
        "lease_epoch": handle_msg["params"]["lease_epoch"],
    });
    let open_early = engine.ask(
        21,
        "effect.open",
        &json!({ "run_id": run_id, "key": "before_skip", "attempt": attempt }),
    );
    assert_eq!(open_early["result"]["answer"], "perform", "{open_early}");
    let close_early = engine.ask(
        22,
        "effect.close",
        &json!({
            "run_id": run_id,
            "entry": open_early["result"]["entry"],
            "outcome": { "ended": "returned", "output": { "kept": 1 } }
        }),
    );
    assert!(close_early.get("error").is_none(), "{close_early}");
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": handle_id,
        "result": { "skipped": { "message": "early stop" } }
    }));
    let res = read_response(&mut engine, 20)["result"].clone();
    assert_eq!(res["ended"]["kind"], "skipped", "{res}");
    let effects = res["effects"].as_array().expect("effects array");
    assert_eq!(effects.len(), 1, "{effects:?}");
    assert_eq!(effects[0]["key"], "before_skip");
    assert_eq!(effects[0]["state"], "performed");

    // 6. Handler RPC error (send_noted error path) closes page and keeps engine healthy.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 30,
        "method": "crawl.run_handler",
        "params": {
            "labels": { "item": {} },
            "label": "item",
            "url": "https://shop.test/err-close",
            "request_id": "req-err-1",
            "response": {
                "status": 200,
                "content_type": "text/html",
                "body": "<p>err</p>"
            }
        }
    }));
    let handle_msg = next_handle(&mut engine);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": handle_msg["id"],
        "error": { "code": -32000, "message": "client handler crashed" }
    }));
    let res = read_response(&mut engine, 30)["result"].clone();
    assert_eq!(res["ended"]["kind"], "failed", "{res}");

    // Follow-up run_handler succeeds cleanly.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 31,
        "method": "crawl.run_handler",
        "params": {
            "labels": { "item": {} },
            "label": "item",
            "url": "https://shop.test/after-err",
            "request_id": "req-after-err",
            "response": {
                "status": 200,
                "content_type": "text/html",
                "body": "<p>clean</p>"
            }
        }
    }));
    let handle_msg = next_handle(&mut engine);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": handle_msg["id"],
        "result": {}
    }));
    let res = read_response(&mut engine, 31)["result"].clone();
    assert_eq!(res["ended"]["kind"], "returned", "{res}");
}

/// Covers: `story:11-1114`, `operation:crawl.run_hook`, `error:hook_unknown`
#[test]
fn run_hook_covers_all_six_stages_endings_failures_and_hook_unknown() {
    let env = TestEnv::new();
    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();

        let mut crawl = Crawl::new();
        let item = crawl
            .label::<PagePayload>(
                LabelDeclaration::<PagePayload>::new("item").payload(&Schema::derived()),
            )
            .unwrap();
        let forced_http = crawl
            .label::<()>(
                LabelDeclaration::<()>::new("forced_http")
                    .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
            )
            .unwrap();
        let products = crawl
            .dataset(DatasetDeclaration::<Product>::new("products").schema(&Schema::derived()))
            .unwrap();

        // 1. before_request: answered with URL + header change + reading previous_error & payload
        crawl
            .before_request(
                HookOn::from(&item).named("addToken"),
                |ctx: BeforeRequestContext<PagePayload>| async move {
                    assert_eq!(ctx.payload().page, 3);
                    assert_eq!(ctx.attempt(), 2);
                    assert_eq!(
                        ctx.previous_error().map(|e| e.code.as_str()),
                        Some("response_unavailable")
                    );
                    Ok(RequestChange::none()
                        .url("https://shop.test/items?page=3&signed=1")
                        .header("x-token", "ok")
                        .remove_header("x-drop"))
                },
            )
            .unwrap();

        // 2. before_request: skip ending
        crawl
            .before_request(
                HookOn::from(&item).named("skipOld"),
                |ctx: BeforeRequestContext<PagePayload>| async move { Err(ctx.skip("too old")) },
            )
            .unwrap();

        // 3. before_request: forbidden header -> failed with hook_failed wrapping header_forbidden
        crawl
            .before_request(
                HookOn::from(&item).named("badHeader"),
                |_ctx: BeforeRequestContext<PagePayload>| async move {
                    Ok(RequestChange::none().header("host", "evil.test"))
                },
            )
            .unwrap();

        // 4. after_response: answered with body replacement
        crawl
            .after_response(
                HookOn::from(&item).named("rewriteBody"),
                |ctx: AfterResponseContext<PagePayload>| async move {
                    let text = ctx.response().text().await?;
                    Ok(ResponseChange::none().body(text.replace("raw", "clean").into_bytes()))
                },
            )
            .unwrap();

        // 5. after_response: block ending
        crawl
            .after_response(
                HookOn::from(&item).named("detectBlock"),
                |ctx: AfterResponseContext<PagePayload>| async move {
                    Err(ctx.block(BlockCause::Captcha, Some("captcha detected")))
                },
            )
            .unwrap();

        // 6. after_response: retry ending
        crawl
            .after_response(
                HookOn::from(&item).named("askRetry"),
                |ctx: AfterResponseContext<PagePayload>| async move {
                    Err(ctx.retry("stale cache"))
                },
            )
            .unwrap();

        // 7. page stages: before_navigation, after_navigation, page_ready
        crawl
            .before_navigation(
                HookOn::from(&item).named("beforeNav"),
                |ctx: PageHookContext<PagePayload>| async move {
                    assert_eq!(ctx.stage(), &CrawlHookStage::BeforeNavigation);
                    Ok(())
                },
            )
            .unwrap();
        crawl
            .after_navigation(
                HookOn::from(&item).named("afterNav"),
                |ctx: PageHookContext<PagePayload>| async move {
                    assert_eq!(ctx.stage(), &CrawlHookStage::AfterNavigation);
                    Ok(())
                },
            )
            .unwrap();
        crawl
            .page_ready(
                HookOn::from(&item).named("readPage"),
                |ctx: PageHookContext<PagePayload>| async move {
                    assert_eq!(ctx.stage(), &CrawlHookStage::PageReady);
                    let mut fields = BTreeMap::new();
                    fields.insert(
                        "title".to_owned(),
                        PageField::Value(ValueField {
                            locator: FieldLocator::Css {
                                selector: "h1".to_owned(),
                            },
                            fallbacks: Vec::new(),
                            attribute: None,
                            matched: None,
                            transform: FieldTransform::default(),
                        }),
                    );
                    let read = ctx.page().read(fields).await?;
                    assert_eq!(
                        read.values.get("title"),
                        Some(&Value::String("Shop".to_owned()))
                    );
                    Ok(())
                },
            )
            .unwrap();
        crawl
            .page_ready(
                HookOn::from(&forced_http).named("forcedReady"),
                |ctx: PageHookContext<()>| async move {
                    let _ = ctx.page().evaluate("() => 1").await?;
                    Ok(())
                },
            )
            .unwrap();

        // 8. before_record_commit: answered (mutated), dropped, rejected, and failed (BoxError)
        crawl
            .before_record_commit(
                RecordHookOn::from(&products)
                    .only(&item)
                    .named("normalizePrice"),
                |ctx: BeforeRecordCommitContext<Product>| async move {
                    let mut rec = ctx.into_record();
                    rec.price = rec.price.trim().to_owned();
                    Ok(rec)
                },
            )
            .unwrap();
        crawl
            .before_record_commit(
                RecordHookOn::from(&products).only(&item).named("dropEmpty"),
                |ctx: BeforeRecordCommitContext<Product>| async move {
                    Err(ctx.drop_record("empty"))
                },
            )
            .unwrap();
        crawl
            .before_record_commit(
                RecordHookOn::from(&products).only(&item).named("rejectBad"),
                |ctx: BeforeRecordCommitContext<Product>| async move {
                    Err(ctx.reject("bad price"))
                },
            )
            .unwrap();
        crawl
            .before_record_commit(
                RecordHookOn::from(&products).only(&item).named("boomHook"),
                |ctx: BeforeRecordCommitContext<Product>| async move {
                    let _: i32 = "nope".parse()?;
                    Ok(ctx.into_record())
                },
            )
            .unwrap();

        let prev_err = AttemptError {
            attempt: 1,
            code: "response_unavailable".to_owned(),
            message: "503".to_owned(),
            details: serde_json::Map::new(),
        };
        let res = engine
            .run_hook(
                &crawl,
                "addToken",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 3 })
                    .attempt(2)
                    .header("x-drop", "old")
                    .previous_error(prev_err),
            )
            .await
            .unwrap();
        assert_eq!(res.stage(), &CrawlHookStage::BeforeRequest);
        match res.ended() {
            HookEnd::Answered { url, headers, .. } => {
                assert_eq!(
                    url.as_deref(),
                    Some("https://shop.test/items?page=3&signed=1")
                );
                let map = headers.as_ref().expect("headers present");
                assert_eq!(map.get("x-token"), Some(&Some("ok".to_owned())));
                assert_eq!(map.get("x-drop"), Some(&None));
            }
            other => panic!("expected Answered, got {other:?}"),
        }

        let res = engine
            .run_hook(
                &crawl,
                "skipOld",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 }),
            )
            .await
            .unwrap();
        assert_eq!(
            res.ended(),
            &HookEnd::Skipped {
                reason: SkipReason::Hook,
                message: Some("too old".to_owned()),
            }
        );

        let res = engine
            .run_hook(
                &crawl,
                "badHeader",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 }),
            )
            .await
            .unwrap();
        match res.ended() {
            HookEnd::Failed { error } => {
                assert_eq!(error.code, ErrorCode::HOOK_FAILED.as_str());
                assert_eq!(
                    error.details.get("wrapped_code").and_then(Value::as_str),
                    Some("header_forbidden")
                );
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        let html_doc = SavedResponse {
            status: 200,
            content_type: Some("text/html; charset=utf-8".to_owned()),
            body: Some("<html><body><h1>Shop</h1><p>raw</p></body></html>".to_owned()),
            ..SavedResponse::default()
        };

        let res = engine
            .run_hook(
                &crawl,
                "rewriteBody",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 })
                    .response(html_doc.clone()),
            )
            .await
            .unwrap();
        assert_eq!(res.stage(), &CrawlHookStage::AfterResponse);
        match res.ended() {
            HookEnd::Answered {
                body: Some(body), ..
            } => {
                assert!(String::from_utf8_lossy(body.bytes()).contains("clean"));
            }
            other => panic!("expected Answered with body, got {other:?}"),
        }

        let res = engine
            .run_hook(
                &crawl,
                "detectBlock",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 })
                    .response(html_doc.clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            res.ended(),
            &HookEnd::Blocked {
                cause: BlockCause::Captcha,
                message: Some("captcha detected".to_owned()),
            }
        );

        let res = engine
            .run_hook(
                &crawl,
                "askRetry",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 })
                    .response(html_doc.clone()),
            )
            .await
            .unwrap();
        assert_eq!(
            res.ended(),
            &HookEnd::RetryRequested {
                message: Some("stale cache".to_owned()),
            }
        );

        for (hook_name, expected_stage) in [
            ("beforeNav", CrawlHookStage::BeforeNavigation),
            ("afterNav", CrawlHookStage::AfterNavigation),
            ("readPage", CrawlHookStage::PageReady),
        ] {
            let res = engine
                .run_hook(
                    &crawl,
                    hook_name,
                    HookInput::new("https://shop.test/items")
                        .label(&item)
                        .payload(&PagePayload { page: 1 })
                        .response(html_doc.clone()),
                )
                .await
                .unwrap();
            assert_eq!(res.stage(), &expected_stage);
            assert_eq!(res.ended().kind(), "answered");
        }

        // Forced-tier browser call fails with hook_failed wrapping browser_required.
        let res = engine
            .run_hook(
                &crawl,
                "forcedReady",
                HookInput::new("https://shop.test/items")
                    .label(&forced_http)
                    .response(html_doc.clone()),
            )
            .await
            .unwrap();
        match res.ended() {
            HookEnd::Failed { error } => {
                assert_eq!(error.code, ErrorCode::HOOK_FAILED.as_str());
                assert_eq!(
                    error.details.get("wrapped_code").and_then(Value::as_str),
                    Some("browser_required")
                );
            }
            other => panic!("expected Failed wrapping browser_required, got {other:?}"),
        }

        // Tier disagreeing with forced fetch.tier fails with setting_invalid naming fetch.tier.
        let tier_err = engine
            .run_hook(
                &crawl,
                "forcedReady",
                HookInput::new("https://shop.test/items")
                    .label(&forced_http)
                    .tier(FetchTier::Browser)
                    .response(html_doc),
            )
            .await
            .unwrap_err();
        assert_eq!(tier_err.code(), ErrorCode::SETTING_INVALID);
        assert_eq!(
            tier_err.details::<SettingInvalidDetails>().unwrap().key,
            "fetch.tier"
        );

        let sample = Product {
            id: "sku-1".to_owned(),
            name: "Alpha".to_owned(),
            price: "  $12.50  ".to_owned(),
        };
        let res = engine
            .run_hook(
                &crawl,
                "normalizePrice",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 })
                    .dataset(&products)
                    .record(&sample),
            )
            .await
            .unwrap();
        assert_eq!(res.stage(), &CrawlHookStage::BeforeRecordCommit);
        assert_eq!(res.ended().kind(), "answered");
        let updated = res.record(&products).unwrap().expect("replacement record");
        assert_eq!(updated.price, "$12.50");
        // Foreign Dataset reports declared Datasets in DatasetUnknownDetails.
        let mut foreign_crawl = Crawl::new();
        let foreign_ds = foreign_crawl.dataset::<Product>("other").unwrap();
        let ds_err = res.record(&foreign_ds).unwrap_err();
        assert_eq!(ds_err.code(), error_code::DATASET_UNKNOWN);
        let ds_details = ds_err.details::<DatasetUnknownDetails>().unwrap();
        assert_eq!(ds_details.dataset, "other");
        assert_eq!(ds_details.declared, vec!["products".to_owned()]);

        let res = engine
            .run_hook(
                &crawl,
                "dropEmpty",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 })
                    .dataset(&products)
                    .record(&sample),
            )
            .await
            .unwrap();
        assert_eq!(
            res.ended(),
            &HookEnd::Dropped {
                reason: "empty".to_owned()
            }
        );

        let res = engine
            .run_hook(
                &crawl,
                "rejectBad",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 })
                    .dataset(&products)
                    .record(&sample),
            )
            .await
            .unwrap();
        assert_eq!(
            res.ended(),
            &HookEnd::Rejected {
                reason: "bad price".to_owned()
            }
        );

        let res = engine
            .run_hook(
                &crawl,
                "boomHook",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .payload(&PagePayload { page: 1 })
                    .dataset(&products)
                    .record(&sample),
            )
            .await
            .unwrap();
        match res.ended() {
            HookEnd::Failed { error } => {
                assert_eq!(error.code, ErrorCode::HOOK_FAILED.as_str());
                assert_eq!(error.details["hook"], "boomHook");
                assert_eq!(error.details["stage"], "before_record_commit");
                assert_eq!(error.details["exception_type"], "BoxError");
                assert!(error.details["wrapped_code"].is_null());
            }
            other => panic!("expected Failed, got {other:?}"),
        }

        // Unknown Hook name throws hook_unknown naming the closest registered Hook.
        let err = engine
            .run_hook(&crawl, "addTokn", HookInput::new("https://shop.test/items"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), error_code::HOOK_UNKNOWN);
        let details = err.details::<HookUnknownDetails>().unwrap();
        assert_eq!(details.hook, "addTokn");
        assert_eq!(details.closest.as_deref(), Some("addToken"));

        // Unknown Hook name on a crawl with no Hooks reports closest: null.
        let empty_crawl = Crawl::new();
        let err = engine
            .run_hook(
                &empty_crawl,
                "addTokn",
                HookInput::new("https://shop.test/items"),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), error_code::HOOK_UNKNOWN);
        let details = err.details::<HookUnknownDetails>().unwrap();
        assert_eq!(details.hook, "addTokn");
        assert_eq!(details.closest, None);

        // Engine-side `crawl.run_hook` RPC also rejects an unknown Hook name with `hook_unknown`.
        let rpc_err = engine
            .connection()
            .call("crawl.run_hook")
            .params(json!({
                "labels": { "item": {} },
                "hooks": [{ "name": "addToken", "stage": "before_request" }],
                "hook": "addTokn",
                "label": "item",
                "url": "https://shop.test/items",
            }))
            .await
            .unwrap_err();
        assert_eq!(rpc_err.code(), error_code::HOOK_UNKNOWN);
        let rpc_details = rpc_err.details::<HookUnknownDetails>().unwrap();
        assert_eq!(rpc_details.hook, "addTokn");
        assert_eq!(rpc_details.closest.as_deref(), Some("addToken"));

        engine.close().await.unwrap();
    });
}

/// Covers: `story:11-1114`, `operation:crawl.run_hook`
#[test]
fn run_hook_drains_asks_honors_label_timeout_strips_secret_headers_and_post_recording() {
    let env = TestEnv::new();
    let recording_dir = tempfile::tempdir().unwrap();
    let post_warc = recording_dir.path().join("post.warc");
    let req_bytes = b"POST /submit HTTP/1.1\r\nHost: shop.test\r\n\r\n";
    let resp_bytes = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n\r\npost-ok";
    let warc_body = format!(
        concat!(
            "WARC/1.1\r\n",
            "WARC-Type: warcinfo\r\n",
            "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000201>\r\n",
            "WARC-Date: 2026-01-05T09:00:00Z\r\n",
            "Content-Type: application/warc-fields\r\n",
            "Content-Length: 23\r\n\r\n",
            "software: goodfetch/0.1\r\n\r\n",
            "WARC/1.1\r\n",
            "WARC-Type: request\r\n",
            "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000202>\r\n",
            "WARC-Concurrent-To: <urn:uuid:00000000-0000-0000-0000-000000000203>\r\n",
            "WARC-Date: 2026-01-05T09:00:01Z\r\n",
            "WARC-Target-URI: https://shop.test/submit\r\n",
            "Content-Type: application/http; msgtype=request\r\n",
            "Content-Length: {}\r\n\r\n",
            "{}\r\n\r\n",
            "WARC/1.1\r\n",
            "WARC-Type: response\r\n",
            "WARC-Record-ID: <urn:uuid:00000000-0000-0000-0000-000000000203>\r\n",
            "WARC-Date: 2026-01-05T09:00:01Z\r\n",
            "WARC-Target-URI: https://shop.test/submit\r\n",
            "Content-Type: application/http; msgtype=response\r\n",
            "Content-Length: {}\r\n\r\n",
            "{}\r\n\r\n",
        ),
        req_bytes.len(),
        std::str::from_utf8(req_bytes).unwrap(),
        resp_bytes.len(),
        std::str::from_utf8(resp_bytes).unwrap(),
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "sync test fixture write before starting the Tokio runtime"
    )]
    std::fs::write(&post_warc, warc_body).unwrap();

    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();

        let mut crawl = Crawl::new();
        let item = crawl.label::<()>("item").unwrap();
        let tight = crawl
            .label::<()>(
                LabelDeclaration::<()>::new("tight")
                    .settings(Settings::new().set(timeout::HOOK, Duration::from_millis(100))),
            )
            .unwrap();

        // 1. Finding #1: ctx.run().add_seed inside a Hook must not deadlock waiting on opened.asked.
        let item_for_seed = item.clone();
        crawl
            .before_request(
                HookOn::from(&item).named("seedFromHook"),
                move |ctx: BeforeRequestContext<()>| {
                    let target = item_for_seed.clone();
                    async move {
                        ctx.run()
                            .add_seed(Seed::new("https://shop.test/next", &target, ()))
                            .await?;
                        Ok(RequestChange::none().header("x-seeded", "yes"))
                    }
                },
            )
            .unwrap();

        // 2. Finding #2: Label-level nested timeout.hook override must fire deadline_exceeded.
        crawl
            .before_request(
                HookOn::from(&tight).named("slowHook"),
                |_ctx: BeforeRequestContext<()>| async move {
                    tokio::time::sleep(Duration::from_millis(600)).await;
                    Ok(RequestChange::none())
                },
            )
            .unwrap();

        // 3. Finding #6: Protected initial secret_headers must be stripped from HookEnd::Answered.
        crawl
            .before_request(
                HookOn::from(&item).named("touchSecret"),
                |_ctx: BeforeRequestContext<()>| async move {
                    Ok(RequestChange::none()
                        .header("x-api-key", "plain-overwrite")
                        .header("x-ok", "1")
                        .secret_header(
                            "X-API-KEY",
                            SecretHeader::Value {
                                placeholder: "{{other_secret}}".to_owned(),
                                prefix: None,
                            },
                        ))
                },
            )
            .unwrap();

        // 4. Finding #9 (Rust): POST recording lookup uses params.method, not hardcoded GET.
        crawl
            .after_response(
                HookOn::from(&item).named("readPost"),
                |ctx: AfterResponseContext<()>| async move {
                    let body = ctx.response().text().await?;
                    Ok(ResponseChange::none().body(format!("{body}!").into_bytes()))
                },
            )
            .unwrap();

        // Assert Finding #1: add_seed completes cleanly without hitting timeout.hook.
        let seeded = engine
            .run_hook(
                &crawl,
                "seedFromHook",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .settings(Settings::new().set(timeout::HOOK, Duration::from_millis(2_000))),
            )
            .await
            .unwrap();
        match seeded.ended() {
            HookEnd::Answered { headers, .. } => {
                assert_eq!(
                    headers.as_ref().and_then(|h| h.get("x-seeded")),
                    Some(&Some("yes".to_owned()))
                );
            }
            other => panic!("expected Answered from seedFromHook, got {other:?}"),
        }

        // Assert Finding #2: label timeout.hook=100ms fires deadline_exceeded.
        let timed_out = engine
            .run_hook(
                &crawl,
                "slowHook",
                HookInput::new("https://shop.test/items").label(&tight),
            )
            .await
            .unwrap();
        match timed_out.ended() {
            HookEnd::Failed { error } => {
                assert_eq!(error.code, "deadline_exceeded", "{error:?}");
            }
            other => panic!("expected Failed(deadline_exceeded) from slowHook, got {other:?}"),
        }

        // Assert Finding #6: protected secret header edits are stripped (case-insensitively).
        let stripped = engine
            .run_hook(
                &crawl,
                "touchSecret",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .secret_header(
                        "X-Api-Key",
                        SecretHeader::Value {
                            placeholder: "{{api_token}}".to_owned(),
                            prefix: None,
                        },
                    ),
            )
            .await
            .unwrap();
        match stripped.ended() {
            HookEnd::Answered {
                headers,
                secret_headers,
                ..
            } => {
                let plain = headers.as_ref().expect("x-ok must remain");
                assert_eq!(plain.get("x-ok"), Some(&Some("1".to_owned())));
                assert!(
                    !plain.keys().any(|k| k.eq_ignore_ascii_case("x-api-key")),
                    "protected secret header must be stripped from headers: {plain:?}"
                );
                assert!(
                    secret_headers.is_none(),
                    "protected secret header must be stripped from secret_headers: {secret_headers:?}"
                );
            }
            other => panic!("expected Answered from touchSecret, got {other:?}"),
        }

        // Assert Finding #9 (Rust): POST recording replay succeeds.
        let replayed = engine
            .run_hook(
                &crawl,
                "readPost",
                HookInput::new("https://shop.test/submit")
                    .label(&item)
                    .method(HttpMethod::parse("POST").unwrap())
                    .recording(&post_warc),
            )
            .await
            .unwrap();
        match replayed.ended() {
            HookEnd::Answered { body, .. } => {
                assert_eq!(
                    body.as_ref().map(goodfetch_foxhound::HttpBody::bytes),
                    Some(b"post-ok!".as_slice())
                );
            }
            other => panic!("expected Answered from readPost, got {other:?}"),
        }

        engine.close().await.unwrap();
    });
}

/// Covers: `story:11-1114`, `operation:crawl.run_hook`
#[test]
fn run_hook_before_navigation_browser_runs_before_page_goto() {
    let env = TestEnv::new();
    real_time_runtime().block_on(async {
        let engine = TestEngine::start(test_options(&env)).await.unwrap();
        let mut crawl = Crawl::new();
        let item = crawl.label::<()>("item").unwrap();
        crawl
            .before_navigation(
                HookOn::from(&item).named("checkPreNav"),
                |ctx: PageHookContext<()>| async move {
                    let href = ctx.page().evaluate("() => window.location.href").await?;
                    assert_eq!(
                        href,
                        Some(Value::String("about:blank".to_owned())),
                        "before_navigation on browser tier must run before page.goto"
                    );
                    let _loan = ctx.page().lend().await?;
                    Ok(())
                },
            )
            .unwrap();

        let res = engine
            .run_hook(
                &crawl,
                "checkPreNav",
                HookInput::new("https://shop.test/items")
                    .label(&item)
                    .tier(FetchTier::Browser)
                    .response(SavedResponse {
                        status: 200,
                        headers: BTreeMap::new(),
                        content_type: Some("text/html; charset=utf-8".to_owned()),
                        body: Some("<html><body><h1>Navigated</h1></body></html>".to_owned()),
                        body_base64: None,
                    }),
            )
            .await
            .unwrap();
        assert_eq!(res.stage(), &CrawlHookStage::BeforeNavigation);
        assert_eq!(res.tier(), &FetchTier::Browser);
        assert!(
            matches!(res.ended(), HookEnd::Answered { .. }),
            "expected Answered, got {:?}",
            res.ended()
        );
        engine.close().await.unwrap();
    });
}
