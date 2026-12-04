//! Fetch backend retry policy per Label and detached Run refusal with
//! `detach_unsupported` (ADRs 0102 and 0104; spec #597, issue 1140).
#![expect(
    clippy::disallowed_methods,
    reason = "integration test spawns local handler tasks on real-time Tokio"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test records handler deliveries in std::sync::Mutex"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::Path;
use std::sync::{Arc, Mutex};

use goodfetch_foxhound::error_code;
use goodfetch_foxhound::settings::{
    self, Settings, crawl, egress, fetch, network, site_preferences,
};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, CrawlDeclaration, DatasetDeclaration, ErrorCode, Foxhound,
    LabelDeclaration, Seed,
};
use goodfetch_protocol::foxhound::sink::SinkPluginDeliverParams;
use goodfetch_protocol::plugin::net::NetFetchBody;
use goodfetch_test_support::{TestEnv, real_time_runtime};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

const HOST: &str = "own-site.test";
const FETCH_NAME: &str = "own-http";
const SINK_NAME: &str = "own-sink";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct Item {
    sku: String,
    title: String,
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

/// Proves Fetch backend retry policy per Label (`crawl.retry.handler_failed` for
/// `fetch_handler_failed` vs `crawl.retry.max` for dropped `fetch_backend_unavailable`)
/// and detached Run refusal with `detach_unsupported` (ADRs 0102 and 0104;
/// spec #597, issue 1140).
///
/// Covers: story:7-209, story:7-210, story:7-216, story:7-217, story:7-218
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end integration test covers fetch retry policy and detached refusal"
)]
fn fetch_backend_retry_rules_and_detach_refusal() {
    let env = TestEnv::new();
    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(foxhound_options(env.home()))
            .await
            .expect("Foxhound connects");

        // 1. Detached Run choosing registered Fetch backend fails with `detach_unsupported`.
        let mut resolve_hosts = BTreeMap::new();
        resolve_hosts.insert(HOST.to_owned(), vec!["127.0.0.1".to_owned()]);
        let declaration: CrawlDeclaration = serde_json::from_value(json!({
            "labels": [{ "name": "page" }],
        }))
        .unwrap();
        let detach_err = foxhound
            .start_crawl(
                declaration,
                [Seed::named(format!("http://{HOST}/d"), "page")],
            )
            .detached()
            .settings(
                Settings::new()
                    .set(fetch::TIER, fetch::Tier::Http)
                    .set(network::RESOLVE, resolve_hosts.clone())
                    .set(egress::PRIVATE_RANGES, vec![HOST.to_owned()])
                    .set(site_preferences::RESPECT_ROBOTS_TXT, false),
            )
            .await
            .expect_err("detached Run with registered Fetch backend must fail");
        assert_eq!(
            detach_err.code(),
            ErrorCode::DETACH_UNSUPPORTED,
            "{detach_err}"
        );

        // 2. Fetch backend retry rules + dropped `sink_requests` call (`sink_unavailable`):
        //    - `/fail-no-retry` (label `no_retry`, handler_failed=false): returns
        //      `fetch_handler_failed` -> NOT retried (1 call total).
        //    - `/fail-retry` (label `yes_retry`, handler_failed=true): fails once with
        //      `fetch_handler_failed`, succeeds on 2nd call (2 calls total).
        //    - `/drop-once` (label `no_retry`, handler_failed=false): dropped unanswered ->
        //      `fetch_backend_unavailable`, retried under `crawl.retry.max`, succeeds on 2nd call.
        //    - First `sink.deliver` call is dropped unanswered (`sink_unavailable`), retried
        //      on ADR 0008's schedule with the identical `delivery_id` and `run_epoch`.
        let mut fetch_stream = foxhound
            .fetch_requests(FETCH_NAME)
            .expect("fetch_requests stream opens");
        let mut sink_stream = foxhound
            .sink_requests(SINK_NAME)
            .expect("sink_requests stream opens");
        let sink_attempts: Arc<Mutex<Vec<(String, u64)>>> = Arc::default();
        let sink_retry_landed = Arc::new(tokio::sync::Notify::new());
        let sink_attempts_task = Arc::clone(&sink_attempts);
        let sink_retry_task = Arc::clone(&sink_retry_landed);
        let sink_task = tokio::spawn(async move {
            let mut dropped_once = false;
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
                            serde_json::from_value(call.params().clone()).unwrap();
                        sink_attempts_task
                            .lock()
                            .unwrap()
                            .push((params.delivery_id.clone(), params.run_epoch));
                        if dropped_once {
                            let _ = call.answer(json!({ "delivered": true, "rejected": [] }));
                            sink_retry_task.notify_waiters();
                        } else {
                            dropped_once = true;
                            drop(call);
                        }
                    }
                    "sink.finish" => {
                        let _ = call.answer(json!({ "delivered": true }));
                    }
                    other => panic!("unexpected sink method `{other}`"),
                }
            }
        });
        let calls_by_path: Arc<Mutex<BTreeMap<String, usize>>> = Arc::default();
        let calls_task = Arc::clone(&calls_by_path);
        let fetch_task = tokio::spawn(async move {
            while let Some(Ok(call)) = fetch_stream.next().await {
                let url = call
                    .params()
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let path = url.split(HOST).nth(1).unwrap_or_default().to_owned();
                let count = {
                    let mut map = calls_task.lock().unwrap();
                    let entry = map.entry(path.clone()).or_insert(0);
                    *entry += 1;
                    *entry
                };
                match path.as_str() {
                    "/fail-no-retry" => {
                        let _ = call.fail("handler error", error_code::FETCH_HANDLER_FAILED);
                    }
                    "/fail-retry" if count == 1 => {
                        let _ = call.fail(
                            "transient handler error",
                            error_code::FETCH_HANDLER_FAILED,
                        );
                    }
                    "/drop-once" if count == 1 => {
                        // Drop unanswered -> Client replies `fetch_backend_unavailable` (retryable).
                        drop(call);
                    }
                    _ => {
                        let html = format!("<html><body>ok {path}</body></html>");
                        let _ = call.answer(json!({
                            "status": 200,
                            "headers": [{ "name": "content-type", "value": "text/html" }],
                            "body": NetFetchBody::new(html.into_bytes()),
                        }));
                    }
                }
            }
        });

        let mut crawl_def = Crawl::new();
        let no_retry = crawl_def
            .label(
                LabelDeclaration::<()>::new("no_retry")
                    .settings(Settings::new().set(crawl::retry::HANDLER_FAILED, false)),
            )
            .unwrap();
        let yes_retry = crawl_def
            .label(
                LabelDeclaration::<()>::new("yes_retry")
                    .settings(Settings::new().set(crawl::retry::HANDLER_FAILED, true)),
            )
            .unwrap();
        let items = crawl_def
            .dataset(DatasetDeclaration::<Item>::new("items"))
            .unwrap();

        for label in [&no_retry, &yes_retry] {
            let items_h = items.clone();
            let sink_attempts_h = Arc::clone(&sink_attempts);
            let sink_retry_h = Arc::clone(&sink_retry_landed);
            crawl_def
                .handle(label, move |ctx: CrawlContext<()>| {
                    let items = items_h.clone();
                    let sink_attempts_h = Arc::clone(&sink_attempts_h);
                    let sink_retry_h = Arc::clone(&sink_retry_h);
                    async move {
                        let url = ctx.url().to_owned();
                        let sku = url.rsplit('/').next().unwrap_or("x").to_owned();
                        if sku == "drop-once" {
                            let wait = async {
                                loop {
                                    let notified = sink_retry_h.notified();
                                    if sink_attempts_h.lock().unwrap().len() >= 2 {
                                        break;
                                    }
                                    notified.await;
                                }
                            };
                            tokio::time::timeout(std::time::Duration::from_secs(20), wait)
                                .await
                                .expect("timed out waiting for sink_unavailable retry");
                        }
                        ctx.push(&items, &Item { sku, title: url }).await?;
                        Ok(())
                    }
                })
                .unwrap();
        }

        let mut sinks = BTreeMap::new();
        sinks.insert(
            SINK_NAME.to_owned(),
            serde_json::from_value(json!({ "datasets": ["items"] })).unwrap(),
        );
        let crawl_run = foxhound
            .start_crawl(
                &crawl_def,
                [
                    Seed::new(format!("http://{HOST}/fail-no-retry"), &no_retry, ()),
                    Seed::new(format!("http://{HOST}/fail-retry"), &yes_retry, ()),
                    Seed::new(format!("http://{HOST}/drop-once"), &no_retry, ()),
                ],
            )
            .settings(
                Settings::new()
                    .set(fetch::TIER, fetch::Tier::Http)
                    .set(network::RESOLVE, resolve_hosts)
                    .set(egress::PRIVATE_RANGES, vec![HOST.to_owned()])
                    .set(site_preferences::RESPECT_ROBOTS_TXT, false)
                    .set(crawl::retry::MAX, 2u64)
                    .set(settings::SINKS, sinks),
            )
            .await
            .expect("retry crawl starts");
        let _report = crawl_def
            .serve(&crawl_run)
            .await
            .expect("retry crawl completes");

        let mut records_stream = crawl_run.records(&items);
        let mut landed_skus = BTreeSet::new();
        while let Some(rec) = records_stream.next().await {
            landed_skus.insert(rec.expect("record reads").value.sku);
        }

        foxhound.close().await.expect("Foxhound closes");
        let _ = fetch_task.await;
        let _ = sink_task.await;

        let calls = calls_by_path.lock().unwrap();
        assert_eq!(
            calls.get("/fail-no-retry").copied(),
            Some(1),
            "fetch_handler_failed must not retry when crawl.retry.handler_failed is false: {calls:?}"
        );
        assert_eq!(
            calls.get("/fail-retry").copied(),
            Some(2),
            "fetch_handler_failed must retry when crawl.retry.handler_failed is true: {calls:?}"
        );
        assert_eq!(
            calls.get("/drop-once").copied(),
            Some(2),
            "fetch_backend_unavailable must retry under crawl.retry.max: {calls:?}"
        );
        assert_eq!(
            landed_skus,
            BTreeSet::from(["fail-retry".to_owned(), "drop-once".to_owned()]),
            "{landed_skus:?}"
        );
        let sink_log = sink_attempts.lock().unwrap();
        assert!(
            sink_log.len() >= 2,
            "dropped sink.deliver must retry with sink_unavailable: {sink_log:?}"
        );
        assert_eq!(
            sink_log[0], sink_log[1],
            "retried sink_unavailable delivery must keep identical delivery_id and run_epoch"
        );
    });
}
