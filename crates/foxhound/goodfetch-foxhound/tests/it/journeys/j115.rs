//! J-115, "Crawl through my program's own Fetch backend and deliver to my
//! program's own Sink, each Record delivered once under a retried delivery",
//! on the `sdk-rust` surface (ADRs 0008, 0026, 0103 and 0104; spec #597,
//! issue 1140).
#![expect(
    clippy::disallowed_methods,
    reason = "Journey test spawns local handler tasks on real-time Tokio"
)]
#![expect(
    clippy::disallowed_types,
    reason = "Journey test records handler deliveries in std::sync::Mutex"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use goodfetch_foxhound::error_code;
use goodfetch_foxhound::settings::{self, Settings, egress, fetch, network, site_preferences};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, DatasetDeclaration, ErrorCode, Foxhound, Seed,
    SinkSettings,
};
use goodfetch_protocol::foxhound::sink::SinkPluginDeliverParams;
use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_protocol::plugin::net::NetFetchBody;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::{RunOrigin, SettingsLayer};
use goodfetch_test_support::{JourneyRun, real_time_runtime};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const HOST: &str = "own-site.test";
const FETCH_NAME: &str = "own-http";
const SINK_NAME: &str = "own-sink";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct Item {
    sku: String,
    title: String,
}

#[derive(Clone, Debug)]
struct RecordedDelivery {
    delivery_id: String,
    run_epoch: u64,
    dataset: String,
}

fn foxhound_options(home: &Path) -> ConnectOptions {
    let mut environment: BTreeMap<OsString, OsString> = BTreeMap::new();
    environment.insert(
        OsString::from("GOODFETCH_HOME"),
        home.as_os_str().to_owned(),
    );
    ConnectOptions::default()
        .no_project()
        .environment(environment)
        .fetch_backend(FETCH_NAME)
        .sink(SINK_NAME)
}

fn base_crawl_settings(sink_entry: SinkSettings) -> Settings {
    let mut resolve_hosts = BTreeMap::new();
    resolve_hosts.insert(HOST.to_owned(), vec!["127.0.0.1".to_owned()]);
    let mut sinks = BTreeMap::new();
    sinks.insert(SINK_NAME.to_owned(), sink_entry);
    Settings::new()
        .set(fetch::TIER, fetch::Tier::Http)
        .set(network::RESOLVE, resolve_hosts)
        .set(egress::PRIVATE_RANGES, vec![HOST.to_owned()])
        .set(site_preferences::RESPECT_ROBOTS_TXT, false)
        .set(settings::SINKS, sinks)
}

/// Covers: story:7-209, story:7-216
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "Journey J-115 drives all three sequential steps in one run"
)]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-115",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-115's sdk-rust variant starts");

    let rt = real_time_runtime();
    let mut explained_value: Option<Value> = None;
    let mut explained_origin: Option<RunOrigin> = None;
    let mut explained_layer: Option<SettingsLayer> = None;
    let mut typed_start_code: Option<ErrorCode> = None;
    let mut fetched_urls: Vec<String> = Vec::new();
    let mut delivery_attempts: Vec<RecordedDelivery> = Vec::new();
    let mut deduped: BTreeMap<String, Value> = BTreeMap::new();
    let mut finished_run_id: Option<String> = None;

    let foxhound = rt
        .block_on(Foxhound::connect(foxhound_options(run.env().home())))
        .expect("Foxhound connects with Fetch backend and Sink");

    run.step(
        "Connect to Foxhound registering one Fetch backend and one Sink by name, and call `explainSettings()`",
        |_| {
            let explained = rt
                .block_on(async { foxhound.explain_settings().keys(["fetch.backend"]).await })
                .expect("explain_settings succeeds");
            if let Some(entry) = explained
                .settings
                .iter()
                .find(|entry| entry.key == "fetch.backend")
            {
                explained_value = Some(entry.value.clone());
                explained_origin = entry.origin;
                explained_layer = Some(entry.layer);
            }
        },
    );

    let mut typed_crawl = Crawl::new();
    let typed_page = typed_crawl.label::<()>("page").unwrap();
    let typed_items = typed_crawl
        .dataset(DatasetDeclaration::<Item>::new("items"))
        .unwrap();
    let typed_items_h = typed_items.clone();
    typed_crawl
        .handle(&typed_page, move |ctx: CrawlContext<()>| {
            let items = typed_items_h.clone();
            async move {
                ctx.push(
                    &items,
                    &Item {
                        sku: "S-0".to_owned(),
                        title: "Never".to_owned(),
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();

    run.step(
        "Attempt to start a crawl with `sinks.<name>.type` set beside the registered Sink",
        |_| {
            let err = rt
                .block_on(async {
                    foxhound
                        .start_crawl(
                            &typed_crawl,
                            [Seed::new(format!("http://{HOST}/item/0"), &typed_page, ())],
                        )
                        .settings(base_crawl_settings(
                            serde_json::from_value(json!({
                                "type": "sqlite",
                                "datasets": ["items"],
                            }))
                            .unwrap(),
                        ))
                        .await
                })
                .expect_err("setting sinks.<name>.type beside registered Sink must fail");
            typed_start_code = Some(err.code());
        },
    );

    run.step(
        "Run a crawl through the program's own Fetch backend delivering Records to its own Sink, failing the first delivery attempt so the engine retries with the same delivery ID and run epoch",
        |_| {
            let step_out = rt.block_on(async {
                let mut fetch_stream = foxhound
                    .fetch_requests(FETCH_NAME)
                    .expect("fetch_requests stream opens");
                let mut sink_stream = foxhound
                    .sink_requests(SINK_NAME)
                    .expect("sink_requests stream opens");

                let fetched_log: Arc<Mutex<Vec<String>>> = Arc::default();
                let fetched_log_task = Arc::clone(&fetched_log);
                let fetch_task = tokio::spawn(async move {
                    while let Some(Ok(call)) = fetch_stream.next().await {
                        let url = call
                            .params()
                            .get("url")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        fetched_log_task.lock().unwrap().push(url.clone());
                        let html = format!("<html><body><h1>Title for {url}</h1></body></html>");
                        let _ = call.answer(json!({
                            "status": 200,
                            "headers": [{ "name": "content-type", "value": "text/html; charset=utf-8" }],
                            "body": NetFetchBody::new(html.into_bytes()),
                        }));
                    }
                });

                let attempts_log: Arc<Mutex<Vec<RecordedDelivery>>> = Arc::default();
                let deduped_store: Arc<Mutex<BTreeMap<String, Value>>> = Arc::default();
                let attempt_counter = Arc::new(AtomicUsize::new(0));
                let retry_landed = Arc::new(tokio::sync::Notify::new());
                let attempts_log_task = Arc::clone(&attempts_log);
                let deduped_store_task = Arc::clone(&deduped_store);
                let attempt_counter_task = Arc::clone(&attempt_counter);
                let retry_landed_task = Arc::clone(&retry_landed);
                let sink_task = tokio::spawn(async move {
                    while let Some(Ok(call)) = sink_stream.next().await {
                        match call.method() {
                            "sink.probe" => {
                                let _ = call.answer(json!({
                                    "guarantee_class": "at_least_once",
                                    "delivered": {},
                                }));
                            }
                            "sink.deliver" => {
                                let params: SinkPluginDeliverParams =
                                    serde_json::from_value(call.params().clone())
                                        .expect("valid SinkPluginDeliverParams");
                                attempts_log_task.lock().unwrap().push(RecordedDelivery {
                                    delivery_id: params.delivery_id.clone(),
                                    run_epoch: params.run_epoch,
                                    dataset: params.dataset.clone(),
                                });
                                let n = attempt_counter_task.fetch_add(1, Ordering::Relaxed);
                                if n == 0 {
                                    let _ = call.fail(
                                        "simulated first delivery failure",
                                        error_code::SINK_HANDLER_FAILED,
                                    );
                                } else {
                                    let mut store = deduped_store_task.lock().unwrap();
                                    for rec in &params.records {
                                        store
                                            .entry(rec.delivery_id.clone())
                                            .or_insert_with(|| rec.value.clone());
                                    }
                                    drop(store);
                                    let _ = call.answer(json!({
                                        "delivered": true,
                                        "rejected": [],
                                    }));
                                    retry_landed_task.notify_waiters();
                                }
                            }
                            "sink.finish" => {
                                let _ = call.answer(json!({ "delivered": true }));
                            }
                            other => panic!("unexpected sink method `{other}`"),
                        }
                    }
                });

                let mut crawl_def = Crawl::new();
                let page = crawl_def.label::<()>("page").unwrap();
                let items = crawl_def
                    .dataset(DatasetDeclaration::<Item>::new("items"))
                    .unwrap();
                let items_h = items.clone();
                let deduped_for_crawl = Arc::clone(&deduped_store);
                let retry_notify_crawl = Arc::clone(&retry_landed);
                crawl_def
                    .handle(&page, move |ctx: CrawlContext<()>| {
                        let items = items_h.clone();
                        let deduped_for_crawl = Arc::clone(&deduped_for_crawl);
                        let retry_notify_crawl = Arc::clone(&retry_notify_crawl);
                        async move {
                            let url = ctx.url().to_owned();
                            let sku = url.rsplit('/').next().unwrap_or("unknown").to_owned();
                            if sku == "2" {
                                // Keep the Run open until the first delivery's retries land
                                // on ADR 0008's schedule, then push the second Record.
                                let wait = async {
                                    loop {
                                        let notified = retry_notify_crawl.notified();
                                        if !deduped_for_crawl.lock().unwrap().is_empty() {
                                            break;
                                        }
                                        notified.await;
                                    }
                                };
                                tokio::time::timeout(std::time::Duration::from_secs(20), wait)
                                    .await
                                    .expect("timed out waiting for retried Sink delivery");
                            }
                            ctx.push(
                                &items,
                                &Item {
                                    sku,
                                    title: format!("Item from {url}"),
                                },
                            )
                            .await?;
                            Ok(())
                        }
                    })
                    .unwrap();

                let crawl_run = foxhound
                    .start_crawl(
                        &crawl_def,
                        [
                            Seed::new(format!("http://{HOST}/item/1"), &page, ()),
                            Seed::new(format!("http://{HOST}/item/2"), &page, ()),
                        ],
                    )
                    .settings(base_crawl_settings(
                        serde_json::from_value(json!({
                            "datasets": ["items"],
                        }))
                        .unwrap(),
                    ))
                    .await
                    .expect("crawl starts with program Fetch backend and Sink");
                let report = crawl_def
                    .serve(&crawl_run)
                    .await
                    .expect("crawl finishes cleanly");
                assert_eq!(report.report.lifecycle, Lifecycle::Finished);
                let run_id = report.report.run_id.clone();

                foxhound.close().await.expect("Foxhound closes cleanly");
                let _ = fetch_task.await;
                let _ = sink_task.await;

                (
                    run_id,
                    fetched_log.lock().unwrap().clone(),
                    attempts_log.lock().unwrap().clone(),
                    deduped_store.lock().unwrap().clone(),
                )
            });
            let (run_id, urls, attempts, store) = step_out;
            finished_run_id = Some(run_id.to_string());
            fetched_urls = urls;
            delivery_attempts = attempts;
            deduped = store;
        },
    );

    run.check(
        "`explainSettings()` reports `fetch.backend` set to the lone registered Fetch backend with origin `registered`",
        |_| {
            assert_eq!(explained_value, Some(json!(FETCH_NAME)));
            assert_eq!(explained_origin, Some(RunOrigin::Registered));
            assert_eq!(explained_layer, Some(SettingsLayer::Run));
        },
    );
    run.check(
        "Setting `sinks.<name>.type` beside the registered Sink fails the Run's start with `setting_invalid`",
        |_| {
            assert_eq!(typed_start_code, Some(ErrorCode::SETTING_INVALID));
        },
    );
    run.check(
        "The retried delivery carries the identical delivery ID and run epoch, and deduplicating by delivery ID lands each Record exactly once",
        |env| {
            assert_eq!(
                fetched_urls.len(),
                2,
                "expected 2 URLs via own Fetch backend: {fetched_urls:?}"
            );
            assert!(
                delivery_attempts.len() >= 2,
                "expected initial failure and retried delivery: {delivery_attempts:?}"
            );
            assert_eq!(
                delivery_attempts[0].delivery_id,
                delivery_attempts[1].delivery_id
            );
            assert_eq!(
                delivery_attempts[0].run_epoch,
                delivery_attempts[1].run_epoch
            );
            assert!(delivery_attempts[0].run_epoch >= 1);
            assert_eq!(delivery_attempts[0].dataset, "items");

            let run_id = finished_run_id.as_deref().expect("crawl returned run_id");
            let trace_path = goodfetch_test_client::HomeLayout::of(env.env().home())
                .run_trace(run_id, RUN_TRACE_PLUGIN_CALLS);
            let trace_content = std::fs::read_to_string(&trace_path).unwrap_or_default();
            let finish_calls: Vec<Value> = trace_content
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|entry| entry.get("method").and_then(Value::as_str) == Some("sink.finish"))
                .collect();
            assert!(
                !finish_calls.is_empty(),
                "expected sink.finish in trace/plugin-calls.jsonl: {trace_content}"
            );
            assert!(
                finish_calls
                    .iter()
                    .all(|entry| entry.get("failed").is_none_or(Value::is_null)),
                "sink.finish must succeed without sink_handler_failed: {finish_calls:?}"
            );

            let skus: BTreeSet<String> = deduped
                .values()
                .filter_map(|v| v.get("sku").and_then(Value::as_str).map(str::to_owned))
                .collect();
            assert_eq!(
                skus,
                BTreeSet::from(["1".to_owned(), "2".to_owned()]),
                "each Record must land exactly once: {deduped:?}"
            );
            assert_eq!(
                deduped.len(),
                2,
                "deduplicated store must hold 2 Records: {deduped:?}"
            );
        },
    );

    run.finish()
        .expect("J-115's document is written")
        .assert_proved();
}
