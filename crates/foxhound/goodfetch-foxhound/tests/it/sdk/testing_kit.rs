//! Foxhound's testing kit (`TestEngine` and `run_handler`, issue #1501, ADR 0105).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "integration tests cover related acceptance cases in one shared TestEngine"
)]

use std::collections::BTreeMap;
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_foxhound::settings::{Settings, egress, fetch, politeness};
use goodfetch_foxhound::testing::{
    AttemptEnd, HandlerInput, SavedResponse, StagedKeyValueWrite, TestEngine, TestEngineOptions,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, DatasetDeclaration, ErrorCode, FetchTier, FieldLocator,
    FieldTransform, Foxhound, LabelDeclaration, ListField, PageField, Recording, Schema, Seed,
    SkipReason, ValueField, blocking, error_code, schemars,
};
use goodfetch_protocol::foxhound::outcomes::Ending;
use goodfetch_protocol::result_document::OracleOutcome;
use goodfetch_protocol::run::Lifecycle;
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
    TestEngineOptions::new().env(env.env_os())
}

/// Covers: story:11-1111, operation:crawl.run_handler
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
        early_crawl
            .handle(&early_label, move |ctx: CrawlContext<()>| {
                let ds = early_ds_h.clone();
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

        engine.close().await.unwrap();
    });
}

/// Covers: story:11-1112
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

        // Setup error: tier other than forced tier -> setting_invalid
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

        // Setup error: payload for a Label with none -> payload_invalid
        let err = engine
            .run_handler(
                &crawl,
                &skipped,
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

/// Covers: story:11-1113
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

/// Covers: story:11-1115, story:11-1116, operation:crawl.start
#[test]
fn test_engine_replays_recorded_catalog_crawl_offline_without_politeness_delay() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, CATALOG_SEED).unwrap();
    let start = site.start_url(CATALOG_TASK).unwrap();
    let recording_dir = tempfile::tempdir().unwrap();
    let warc_path = recording_dir.path().join("catalog.warc");
    let warc_str = warc_path.to_string_lossy().into_owned();

    let (live_records, live_elapsed, live_requests) = real_time_runtime().block_on(async {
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
        let elapsed = report
            .report
            .ended_at
            .duration_since(report.report.started_at)
            .unwrap_or_default();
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
        (records, elapsed, observed)
    });
    assert!(live_requests > 0, "live recording must hit Proving Ground");
    assert_eq!(
        judged(&site, ToolStatus::Success, &live_records).outcome,
        OracleOutcome::Verified
    );

    // Replay the whole crawl offline on TestEngine with a large Politeness delay:
    // Proving Ground observes zero new requests, Records match identically,
    // recording.misses is empty, and Politeness delay is bypassed.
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
                    .set(politeness::domain::DELAY, Duration::from_secs(2)),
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
    assert!(rec.responses_used >= 1, "{rec:?}");
    assert!(rec.recorded_from.is_some(), "{rec:?}");
    assert!(rec.recorded_to.is_some(), "{rec:?}");
    assert!(rec.written_by.is_some(), "{rec:?}");
    assert!(
        replay_elapsed < live_elapsed && replay_elapsed < Duration::from_secs(2),
        "replay ({replay_elapsed:?}) must bypass Politeness delay and beat live ({live_elapsed:?})"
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

/// Covers: story:11-1115, story:11-1116, operation:crawl.start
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

        engine.close().await.unwrap();
    });
}
