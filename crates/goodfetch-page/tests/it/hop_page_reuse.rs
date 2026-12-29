//! Kept hidden browser-fetch hop pages under `fetch.tier: auto` (ADR 0143;
//! #3266):
//! - Reused hop page opens 0 pages after the Session's first hop, sends 4 CDP
//!   commands per hop (`Page.navigate`, `Fetch.continueRequest`,
//!   `Fetch.continueResponse`, `Network.getResponseBody`), and answers 2
//!   `Fetch.requestPaused` events per hop; never mixed with program Spare pages.
//! - With `crawl.browser.page_reuse` off, every hop opens and closes a page.
//! - A failed, aborted, or dropped-unread hop closes its page and the next hop
//!   opens a fresh hidden target.
//! - Concurrent hops on the same Session keep one hop page per in-flight hop,
//!   and `crawl.browser.spare_page: blank` navigates to `about:blank` on release.
//! - Idle timeout (`crawl.browser.spare_page_idle` on injected `Clock`),
//!   Session retirement, and browser recycling close kept hop pages.

#![expect(
    clippy::disallowed_types,
    reason = "integration test harness tracks scripted browser commands across tasks (ADR 0071)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests write stand-in /proc files on the test thread"
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use goodfetch_counted_work::Row;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::governor::System;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, Network};
use goodfetch_page::Launcher;
use goodfetch_test_support::{CertifiedFakeCdp, TestEnv};
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::session_counts::session::{
    Client, Page, RUN, Wire, answered_with, dependencies, devtools_listener, engine,
};

const PAGES_RANGE: &str = "192.0.2.0/24";
const URL_A: &str = "http://192.0.2.1/hop-a";
const URL_B: &str = "http://192.0.2.1/hop-b";
const URL_C: &str = "http://192.0.2.1/hop-c";

type DurableConfig = (Option<i64>, Option<i64>);

/// Shared spy recording hidden vs visible targets, commands, and hooks for
/// browser-fetch hop tests.
#[derive(Clone, Default)]
struct HopSpy {
    hidden_created: Arc<AtomicU64>,
    visible_created: Arc<AtomicU64>,
    targets_closed: Arc<AtomicU64>,
    hidden_closed: Arc<AtomicU64>,
    visible_closed: Arc<AtomicU64>,
    browsers_launched: Arc<AtomicU64>,
    blank_navigations: Arc<AtomicU64>,
    /// When true, the next `Fetch.continueRequest` on a hidden hop page fails
    /// with `net::ERR_CONNECTION_RESET`.
    fail_next_hop: Arc<AtomicBool>,
    /// When true, hidden hop responses include a `Set-Cookie` header and
    /// `Storage.getCookies` returns that cookie (#1615).
    send_set_cookie_on_hop: Arc<AtomicBool>,
    /// When true, the next `Fetch.continueResponse` on a hidden hop page fails
    /// body loading with `Network.loadingFailed` (`net::ERR_CONNECTION_RESET`)
    /// so `EnginePendingBody::read` returns `Err` (#1615).
    fail_body_read_after_continue: Arc<AtomicBool>,
    /// When true, hold `Fetch.continueRequest` on hidden hop pages until
    /// `release_held` is called (used to test concurrent hops in flight).
    hold_hops: Arc<AtomicBool>,
    /// When true, hold `Page.navigate` to `about:blank` until `release_held`
    /// is called (used to test cancel-safety during kept hop reuse).
    hold_blank: Arc<AtomicBool>,
    held_count: Arc<AtomicU64>,
    held_arrived: Arc<Notify>,
    release_held: Arc<Notify>,
    close_notify: Arc<Notify>,
    blank_notify: Arc<Notify>,
    commands: Arc<Mutex<Vec<String>>>,
    durable_configs: Arc<Mutex<Vec<DurableConfig>>>,
}

impl HopSpy {
    fn hidden_created(&self) -> u64 {
        self.hidden_created.load(Ordering::SeqCst)
    }

    fn visible_created(&self) -> u64 {
        self.visible_created.load(Ordering::SeqCst)
    }

    fn closed(&self) -> u64 {
        self.targets_closed.load(Ordering::SeqCst)
    }

    fn hidden_closed(&self) -> u64 {
        self.hidden_closed.load(Ordering::SeqCst)
    }

    fn visible_closed(&self) -> u64 {
        self.visible_closed.load(Ordering::SeqCst)
    }

    async fn wait_for_hidden_closes(&self, min: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.hidden_closed() < min {
            let notified = self.close_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.hidden_closed() >= min {
                break;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {min} hidden closes (got {})",
                        self.hidden_closed()
                    )
                });
        }
    }

    async fn wait_for_visible_closes(&self, min: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.visible_closed() < min {
            let notified = self.close_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.visible_closed() >= min {
                break;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {min} visible closes (got {})",
                        self.visible_closed()
                    )
                });
        }
    }

    fn blank_navigations(&self) -> u64 {
        self.blank_navigations.load(Ordering::SeqCst)
    }

    async fn wait_for_blank_navigations(&self, min: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.blank_navigations() < min {
            let notified = self.blank_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.blank_navigations() >= min {
                break;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {min} about:blank navigations (got {})",
                        self.blank_navigations()
                    )
                });
        }
    }

    fn browsers_launched(&self) -> u64 {
        self.browsers_launched.load(Ordering::SeqCst)
    }

    async fn wait_for_closes(&self, min: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.closed() < min {
            let notified = self.close_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.closed() >= min {
                break;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {min} target closes (got {})",
                        self.closed()
                    )
                });
        }
    }

    async fn wait_for_held(&self, count: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.held_count.load(Ordering::SeqCst) < count {
            let notified = self.held_arrived.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.held_count.load(Ordering::SeqCst) >= count {
                break;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {count} held hops (got {})",
                        self.held_count.load(Ordering::SeqCst)
                    )
                });
        }
    }

    fn durable_configs(&self) -> Vec<DurableConfig> {
        self.durable_configs
            .lock()
            .expect("durable_configs lock")
            .clone()
    }

    fn release_all_held(&self) {
        self.hold_hops.store(false, Ordering::SeqCst);
        self.hold_blank.store(false, Ordering::SeqCst);
        self.release_held.notify_waiters();
    }
}

fn base_settings() -> Map<String, Value> {
    Map::from_iter([(
        "egress".to_owned(),
        json!({ "private_ranges": [PAGES_RANGE] }),
    )])
}

async fn wait_for_work_at_least(label: &str, min: u64, read: impl Fn() -> u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while read() < min {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {label} >= {min} (got {})",
            read()
        );
        tokio::task::yield_now().await;
    }
}

async fn alive_tasks_roundtrip(client: &mut Client) {
    for _ in 0..2 {
        let _ = tokio::time::timeout(
            Duration::from_secs(10),
            client.call("test.alive_tasks", &json!({})),
        )
        .await
        .expect("timed out waiting for test.alive_tasks round-trip");
    }
}

async fn wait_for_system_info(
    client: &mut Client,
    min_samples: usize,
    mut predicate: impl FnMut(&Value) -> bool,
) -> Value {
    let sub_id = client
        .start("events.subscribe", &json!({ "system_info": true }))
        .await;
    client
        .write(&json!({
            "jsonrpc": "2.0",
            "method": "$/credit",
            "params": { "id": sub_id, "credits": 1 },
        }))
        .await;
    let mut seen = 0_usize;
    let matched = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = client.wait_for_method("$/events").await;
            if msg["params"]["id"].as_u64() != Some(sub_id) {
                continue;
            }
            for event in msg["params"]["events"].as_array().into_iter().flatten() {
                if event["event"] == "engine.system_info" {
                    seen += 1;
                    let data = &event["data"];
                    if seen >= min_samples && predicate(data) {
                        return data.clone();
                    }
                }
            }
            client
                .write(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": sub_id, "credits": 1 },
                }))
                .await;
        }
    })
    .await
    .expect("timed out waiting for engine.system_info sample");
    client
        .write(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": { "id": sub_id },
        }))
        .await;
    let _ = tokio::time::timeout(Duration::from_secs(10), client.answer(sub_id))
        .await
        .expect("timed out waiting for events.subscribe cancel answer");
    matched
}

async fn spy_browser(mut wire: Wire, spy: HopSpy) {
    spy.browsers_launched.fetch_add(1, Ordering::SeqCst);
    let mut fake = CertifiedFakeCdp::new();
    let mut page = Page::blank();
    let mut next_request = 0_u64;
    let mut target_bg: BTreeMap<String, bool> = BTreeMap::new();
    let mut hop_targets: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut session_to_target: BTreeMap<String, String> = BTreeMap::new();
    let mut session_hop: BTreeMap<String, bool> = BTreeMap::new();
    let mut session_bg: BTreeMap<String, bool> = BTreeMap::new();
    // requestId -> (frame_id, url, responded, hidden)
    let mut paused: BTreeMap<String, (String, String, bool, bool)> = BTreeMap::new();
    // Held (answer, events) for concurrent hop testing.
    let mut held_messages: Vec<(Value, Vec<Value>)> = Vec::new();

    loop {
        let text = tokio::select! {
            biased;
            () = spy.release_held.notified(), if !held_messages.is_empty() => {
                for (answer, events) in held_messages.drain(..) {
                    if !wire.send(answer.to_string()).await {
                        return;
                    }
                    for event in events {
                        if !wire.send(event.to_string()).await {
                            return;
                        }
                    }
                }
                continue;
            }
            msg = wire.next() => match msg {
                Some(text) => text,
                None => return,
            }
        };

        let command: Value = serde_json::from_str(&text).expect("invariant: CDP JSON");
        let id = command["id"].as_u64().expect("invariant: command id");
        let method = command["method"].as_str().unwrap_or_default();
        let params = &command["params"];
        let session_id = command["sessionId"].as_str();
        let is_bg = session_id.is_some_and(|s| session_bg.get(s).copied().unwrap_or(false));
        let mut is_hidden =
            session_id.is_some_and(|s| session_hop.get(s).copied().unwrap_or(false));

        if !is_bg {
            spy.commands
                .lock()
                .expect("invariant: lock")
                .push(method.to_owned());
            if method == "Network.configureDurableMessages" {
                spy.durable_configs.lock().expect("invariant: lock").push((
                    params["maxTotalBufferSize"].as_i64(),
                    params["maxResourceBufferSize"].as_i64(),
                ));
            }
        }

        let (result, mut events) = match method {
            "Target.createTarget" => {
                let bg = params["background"] == json!(true);
                let res = answered_with(&mut fake, &text, method, params, "page-target", &mut page)
                    .expect("invariant: createTarget")
                    .0;
                let tid = res["targetId"].as_str().unwrap_or_default().to_owned();
                if !bg {
                    // Pool pages also open with `hidden: true` when headless
                    // (#2100); browser-fetch hop targets are reclassified on
                    // `Emulation.setScriptExecutionDisabled { value: true }`.
                    spy.visible_created.fetch_add(1, Ordering::SeqCst);
                }
                target_bg.insert(tid, bg);
                (res, Vec::new())
            }
            "Target.attachToTarget" => {
                let tid = params["targetId"].as_str().unwrap_or("page-target");
                let res = answered_with(&mut fake, &text, method, params, "page-target", &mut page)
                    .expect("invariant: attachToTarget")
                    .0;
                let sid = res["sessionId"].as_str().unwrap_or_default().to_owned();
                let bg = target_bg.get(tid).copied().unwrap_or(false);
                session_to_target.insert(sid.clone(), tid.to_owned());
                session_bg.insert(sid, bg);
                (res, Vec::new())
            }
            "Emulation.setScriptExecutionDisabled" => {
                if params["value"] == json!(true)
                    && let Some(sid) = session_id
                    && !session_hop.get(sid).copied().unwrap_or(false)
                {
                    session_hop.insert(sid.to_owned(), true);
                    is_hidden = true;
                    if let Some(tid) = session_to_target.get(sid)
                        && hop_targets.insert(tid.clone())
                    {
                        spy.visible_created.fetch_sub(1, Ordering::SeqCst);
                        spy.hidden_created.fetch_add(1, Ordering::SeqCst);
                    }
                }
                (json!({}), Vec::new())
            }
            "Target.closeTarget" => {
                if let Some(tid) = params["targetId"].as_str()
                    && !target_bg.get(tid).copied().unwrap_or(false)
                {
                    if hop_targets.contains(tid) {
                        spy.hidden_closed.fetch_add(1, Ordering::SeqCst);
                    } else {
                        spy.visible_closed.fetch_add(1, Ordering::SeqCst);
                    }
                    spy.targets_closed.fetch_add(1, Ordering::SeqCst);
                    spy.close_notify.notify_waiters();
                }
                let res = answered_with(&mut fake, &text, method, params, "page-target", &mut page)
                    .map_or_else(|_| json!({ "success": true }), |(r, _)| r);
                (res, Vec::new())
            }
            "Page.navigate" => {
                let url = params["url"].as_str().unwrap_or_default();
                let frame_id = session_id
                    .and_then(|s| session_to_target.get(s))
                    .cloned()
                    .unwrap_or_else(|| "page-target".to_owned());
                if url == "about:blank" {
                    spy.blank_navigations.fetch_add(1, Ordering::SeqCst);
                    spy.blank_notify.notify_waiters();
                    let evs = vec![
                        json!({
                            "method": "Page.frameNavigated",
                            "sessionId": session_id.unwrap_or_default(),
                            "params": {
                                "frame": {
                                    "id": frame_id,
                                    "loaderId": "blank",
                                    "url": "about:blank",
                                    "domainAndRegistry": "",
                                    "securityOrigin": "://",
                                    "mimeType": "text/html",
                                    "secureContextType": "InsecureScheme",
                                    "crossOriginIsolatedContextType": "NotIsolated",
                                    "gatedAPIFeatures": [],
                                }
                            }
                        }),
                        json!({
                            "method": "Page.loadEventFired",
                            "sessionId": session_id.unwrap_or_default(),
                            "params": { "timestamp": 0.0 },
                        }),
                    ];
                    (json!({ "frameId": frame_id, "loaderId": "blank" }), evs)
                } else if is_bg {
                    match answered_with(&mut fake, &text, method, params, "page-target", &mut page)
                    {
                        Ok(pair) => pair,
                        Err(error) => {
                            let mut answer = json!({ "id": id, "error": error });
                            if let Some(s) = session_id {
                                answer["sessionId"] = json!(s);
                            }
                            if !wire.send(answer.to_string()).await {
                                return;
                            }
                            continue;
                        }
                    }
                } else {
                    (json!({ "frameId": frame_id, "loaderId": url }), Vec::new())
                }
            }
            "Storage.getCookies" if spy.send_set_cookie_on_hop.load(Ordering::SeqCst) => (
                json!({
                    "cookies": [{
                        "name": "aborted_tok",
                        "value": "from-aborted-hop",
                        "domain": "192.0.2.1",
                        "path": "/",
                        "expires": -1,
                        "size": 27,
                        "httpOnly": true,
                        "secure": false,
                        "session": true,
                    }]
                }),
                Vec::new(),
            ),
            "Network.getResponseBody" => (
                json!({ "body": "hello-hop-ok", "base64Encoded": false }),
                Vec::new(),
            ),
            _ => match answered_with(&mut fake, &text, method, params, "page-target", &mut page) {
                Ok(pair) => pair,
                Err(error) => {
                    let mut answer = json!({ "id": id, "error": error });
                    if let Some(s) = session_id {
                        answer["sessionId"] = json!(s);
                    }
                    if !wire.send(answer.to_string()).await {
                        return;
                    }
                    continue;
                }
            },
        };

        let mut answer = json!({ "id": id, "result": result });
        if let Some(s) = session_id {
            answer["sessionId"] = json!(s);
        }

        if method == "Page.navigate"
            && !is_bg
            && params["url"].as_str() == Some("about:blank")
            && spy.hold_blank.load(Ordering::SeqCst)
        {
            spy.held_count.fetch_add(1, Ordering::SeqCst);
            spy.held_arrived.notify_waiters();
            held_messages.push((answer, events));
            continue;
        }
        if method == "Page.navigate"
            && !is_bg
            && let Some(sid) = session_id
        {
            let url = params["url"].as_str().unwrap_or_default();
            let frame_id = session_to_target
                .get(sid)
                .cloned()
                .unwrap_or_else(|| "page-target".to_owned());
            if !url.starts_with("data:") && url != "about:blank" {
                next_request += 1;
                let req_id = format!("req-{next_request}");
                paused.insert(
                    req_id.clone(),
                    (frame_id.clone(), url.to_owned(), false, is_hidden),
                );
                events.push(json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "request": {
                            "url": url,
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "frameId": frame_id,
                        "resourceType": "Document",
                        "networkId": req_id,
                    },
                }));
            }
        } else if method == "Fetch.continueRequest"
            && let Some(sid) = session_id
            && let Some(req_id) = params["requestId"].as_str()
            && let Some((frame_id, url, responded, hidden)) = paused.get_mut(req_id)
            && !*responded
        {
            *responded = true;
            if *hidden && spy.fail_next_hop.swap(false, Ordering::SeqCst) {
                events.push(json!({
                    "method": "Network.loadingFailed",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "timestamp": 0.0,
                        "type": "Document",
                        "errorText": "net::ERR_CONNECTION_RESET",
                        "canceled": false,
                    },
                }));
            } else if *hidden {
                let mut headers = vec![
                    json!({ "name": "Content-Type", "value": "text/html" }),
                    json!({ "name": "Content-Length", "value": "12" }),
                ];
                if spy.send_set_cookie_on_hop.load(Ordering::SeqCst) {
                    headers.push(json!({
                        "name": "Set-Cookie",
                        "value": "aborted_tok=from-aborted-hop; Path=/; HttpOnly",
                    }));
                }
                events.push(json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "request": {
                            "url": url.clone(),
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "frameId": frame_id.clone(),
                        "resourceType": "Document",
                        "networkId": req_id,
                        "responseStatusCode": 200,
                        "responseHeaders": headers,
                    },
                }));
                if spy.hold_hops.load(Ordering::SeqCst) {
                    spy.held_count.fetch_add(1, Ordering::SeqCst);
                    spy.held_arrived.notify_waiters();
                    held_messages.push((answer, events));
                    continue;
                }
            } else {
                // Visible page navigation events (matching page_reuse::nav_events).
                let frame = json!({
                    "id": frame_id.clone(),
                    "loaderId": url.clone(),
                    "url": url.clone(),
                    "domainAndRegistry": "192.0.2.1",
                    "securityOrigin": "http://192.0.2.1",
                    "mimeType": "text/html",
                    "secureContextType": "InsecureScheme",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                });
                let lifecycle = |name: &str| {
                    json!({
                        "method": "Page.lifecycleEvent",
                        "sessionId": sid,
                        "params": {
                            "frameId": frame_id.clone(),
                            "loaderId": url.clone(),
                            "name": name,
                            "timestamp": 0.0,
                        },
                    })
                };
                events.extend([
                    json!({
                        "method": "Network.requestWillBeSent",
                        "sessionId": sid,
                        "params": {
                            "requestId": req_id,
                            "loaderId": url.clone(),
                            "documentURL": url.clone(),
                            "request": {
                                "url": url.clone(),
                                "method": "GET",
                                "headers": {},
                                "initialPriority": "VeryHigh",
                                "referrerPolicy": "strict-origin-when-cross-origin",
                            },
                            "timestamp": 0.0,
                            "wallTime": 0.0,
                            "initiator": { "type": "other" },
                            "redirectHasExtraInfo": false,
                            "type": "Document",
                            "frameId": frame_id.clone(),
                        },
                    }),
                    json!({
                        "method": "Network.responseReceived",
                        "sessionId": sid,
                        "params": {
                            "requestId": req_id,
                            "loaderId": url.clone(),
                            "timestamp": 0.0,
                            "type": "Document",
                            "response": {
                                "url": url.clone(),
                                "status": 200,
                                "statusText": "OK",
                                "headers": { "Content-Type": "text/html" },
                                "mimeType": "text/html",
                                "charset": "utf-8",
                                "connectionReused": false,
                                "connectionId": 1.0,
                                "encodedDataLength": 100.0,
                                "securityState": "neutral",
                            },
                            "hasExtraInfo": false,
                            "frameId": frame_id.clone(),
                        },
                    }),
                    json!({
                        "method": "Page.frameNavigated",
                        "sessionId": sid,
                        "params": { "frame": frame, "type": "Navigation" },
                    }),
                    lifecycle("commit"),
                    lifecycle("DOMContentLoaded"),
                    lifecycle("load"),
                    json!({
                        "method": "Page.loadEventFired",
                        "sessionId": sid,
                        "params": { "timestamp": 0.0 },
                    }),
                ]);
            }
        } else if method == "Fetch.continueResponse"
            && let Some(sid) = session_id
            && let Some(req_id) = params["requestId"].as_str()
            && let Some((frame_id, url, _, true)) = paused.remove(req_id)
        {
            if spy
                .fail_body_read_after_continue
                .swap(false, Ordering::SeqCst)
            {
                events.push(json!({
                    "method": "Network.loadingFailed",
                    "sessionId": sid,
                    "params": {
                        "requestId": req_id,
                        "timestamp": 0.0,
                        "type": "Document",
                        "errorText": "net::ERR_CONTENT_DECODING_FAILED",
                        "canceled": false,
                    },
                }));
            } else {
                events.extend([
                    json!({
                        "method": "Network.responseReceived",
                        "sessionId": sid,
                        "params": {
                            "requestId": req_id,
                            "loaderId": url,
                            "timestamp": 0.0,
                            "type": "Document",
                            "response": {
                                "url": url,
                                "status": 200,
                                "statusText": "OK",
                                "headers": { "Content-Type": "text/plain" },
                                "mimeType": "text/plain",
                                "charset": "utf-8",
                                "connectionReused": false,
                                "connectionId": 1,
                                "encodedDataLength": 12,
                                "securityState": "insecure",
                                "fromDiskCache": false,
                                "fromServiceWorker": false,
                            },
                            "frameId": frame_id,
                        },
                    }),
                    json!({
                        "method": "Network.loadingFinished",
                        "sessionId": sid,
                        "params": {
                            "requestId": req_id,
                            "timestamp": 0.0,
                            "encodedDataLength": 12.0,
                        },
                    }),
                ]);
            }
        } else if method == "Fetch.failRequest"
            && let Some(sid) = session_id
            && let Some(req_id) = params["requestId"].as_str()
        {
            paused.remove(req_id);
            events.push(json!({
                "method": "Network.loadingFailed",
                "sessionId": sid,
                "params": {
                    "requestId": req_id,
                    "timestamp": 0.0,
                    "type": "Document",
                    "errorText": "net::ERR_ABORTED",
                    "canceled": true,
                },
            }));
        }

        if !wire.send(answer.to_string()).await {
            return;
        }
        for mut event in events {
            if let Some(s) = session_id
                && event.get("sessionId").is_some()
            {
                event["sessionId"] = json!(s);
            }
            if !wire.send(event.to_string()).await {
                return;
            }
        }
        if method == "Browser.close" {
            return;
        }
    }
}

async fn serve_spy(listener: TcpListener, spy: HopSpy) {
    let mut browsers = FuturesUnordered::new();
    loop {
        tokio::select! {
            incoming = listener.accept() => match incoming {
                Ok((stream, _)) => {
                    let spy = spy.clone();
                    browsers.push(async move {
                        if let Some(wire) = Wire::handshake(stream).await {
                            spy_browser(wire, spy).await;
                        }
                    });
                }
                Err(_) => break,
            },
            Some(()) = browsers.next(), if !browsers.is_empty() => {}
        }
    }
    while browsers.next().await.is_some() {}
}

/// Stand-in Linux `/proc` and cgroup v2 files for deterministic governor tests.
struct FakeProc {
    _root: tempfile::TempDir,
    proc: PathBuf,
    cgroup: PathBuf,
    browser_pid: u32,
}

impl FakeProc {
    fn new(browser_pid: u32) -> Self {
        let root = tempfile::tempdir().expect("tempdir");
        let proc = root.path().join("proc");
        let cgroup = root.path().join("cgroup");
        std::fs::create_dir_all(&proc).expect("proc");
        std::fs::create_dir_all(&cgroup).expect("cgroup");
        let this = Self {
            _root: root,
            proc,
            cgroup,
            browser_pid,
        };
        this.write_file("self/cgroup", "0::/\n");
        this.write_file(
            "self/mountinfo",
            &format!(
                "1 0 0:1 / {} rw - cgroup2 cgroup2 rw\n",
                this.cgroup.display()
            ),
        );
        this.write_cgroup("memory.max", &format!("{}\n", 2_u64 << 30));
        this.write_cgroup("memory.current", &format!("{}\n", 64_u64 << 20));
        this.write_cgroup("cpu.max", "max 100000\n");
        this.write_file("stat", "cpu  0 0 0 0 0 0 0 0 0 0\n");
        this.write_file("self/stat", "1 (engine) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0\n");
        this.set_normal_memory();
        this.set_browser_pss_mib(20);
        this
    }

    fn write_file(&self, rel: &str, text: &str) {
        let path = self.proc.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    fn write_cgroup(&self, rel: &str, text: &str) {
        let path = self.cgroup.join(rel);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    fn set_normal_memory(&self) {
        let gib = 1_u64 << 30;
        let mib = 1_u64 << 20;
        self.write_file(
            "meminfo",
            &format!(
                "MemTotal: {} kB\nMemAvailable: {} kB\n",
                8 * gib / 1024,
                6 * gib / 1024
            ),
        );
        self.write_file(
            "pressure/memory",
            "some avg10=0.00 avg60=0.00 avg300=0.00 total=0\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n",
        );
        self.write_file(
            "self/smaps_rollup",
            &format!(
                "Rss: {} kB\nPss: {} kB\n",
                128 * mib / 1024,
                64 * mib / 1024
            ),
        );
    }

    fn set_browser_pss_mib(&self, mib_val: u64) {
        let mib = 1_u64 << 20;
        self.write_file(
            &format!("{}/smaps_rollup", self.browser_pid),
            &format!(
                "Rss: {} kB\nPss: {} kB\n",
                mib_val * 2 * mib / 1024,
                mib_val * mib / 1024
            ),
        );
    }

    fn set_memory_pressure(&self) {
        let mib = 1_u64 << 20;
        // 1.75 GiB of 2 GiB allowance = 85% (> default 75% pressure threshold).
        self.write_file(
            "self/smaps_rollup",
            &format!(
                "Rss: {} kB\nPss: {} kB\n",
                1750 * mib / 1024,
                1750 * mib / 1024
            ),
        );
    }

    fn set_cpu_ticks(&self, ticks: u64) {
        self.write_file(
            "self/stat",
            &format!("1 (engine) S 1 1 1 0 -1 0 0 0 0 0 {ticks} 0 0 0\n"),
        );
    }

    fn system(&self) -> System {
        System::linux_files(self.proc.clone())
    }
}

async fn run_engine_with<F, Fut>(
    home: &Path,
    metrics: Metrics,
    system: Option<System>,
    clock: Option<Clock>,
    browser_pid: Option<u32>,
    spy: HopSpy,
    drive: F,
) where
    F: FnOnce(Client, HopSpy) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let (listener, cdp_url) = devtools_listener().await;
    let launcher = Launcher::cdp_endpoint(&cdp_url, browser_pid.or(Some(std::process::id())));
    let mut eng = engine(metrics, launcher);
    if let Some(sys) = system {
        eng = eng.with_governor(sys);
    }
    let (network, dialer) = transport::in_memory();
    let served = serve_spy(listener, spy.clone());
    let client_fut = async {
        let client = Client::connected(&dialer).await;
        drive(client, spy).await;
    };
    let mut deps = dependencies(home);
    if let Some(clock) = clock {
        deps.clock = clock;
    }
    let ran = async {
        tokio::join!(
            eng.run_attached(Network::InMemory(network), deps),
            client_fut,
        )
    };
    tokio::pin!(ran);
    let (engine_ended, ()) = tokio::select! {
        ran = &mut ran => ran,
        () = served => ran.await,
    };
    engine_ended.expect("invariant: engine ran cleanly");
}

async fn run_engine<F, Fut>(
    home: &Path,
    metrics: Metrics,
    clock: Option<Clock>,
    spy: HopSpy,
    drive: F,
) where
    F: FnOnce(Client, HopSpy) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    run_engine_with(home, metrics, None, clock, None, spy, drive).await;
}

/// Asserts that browser-fetch configured durable messages and read the body
/// via `Network.getResponseBody` after `Fetch.continueResponse`, never draining
/// the paused `Fetch` body pipe with `Fetch.getResponseBody` (#4467).
fn assert_hop_reads_body_after_continue(spy: &HopSpy) {
    let commands = spy.commands.lock().expect("commands lock").clone();
    assert!(
        !commands
            .iter()
            .any(|method| method == "Fetch.getResponseBody"),
        "browser-fetch must not call Fetch.getResponseBody: {commands:?}"
    );
    assert!(
        commands
            .iter()
            .any(|method| method == "Network.configureDurableMessages"),
        "browser-fetch must configure durable messages on opening: {commands:?}"
    );
    let continue_pos = commands
        .iter()
        .position(|method| method == "Fetch.continueResponse")
        .expect("Fetch.continueResponse was sent");
    let body_pos = commands
        .iter()
        .position(|method| method == "Network.getResponseBody")
        .expect("Network.getResponseBody was sent");
    assert!(
        continue_pos < body_pos,
        "Fetch.continueResponse must precede Network.getResponseBody: {commands:?}"
    );
}

/// Covers: `setting:crawl.browser.page_reuse`, `setting:crawl.browser.spare_page`, `setting:crawl.browser.spare_page_idle`
#[test]
fn kept_hop_page_reuses_target_with_zero_opens_four_commands_and_two_pauses() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // First hop opens 1 hidden target and runs isolate_opening once.
            let r1 = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(r1["status"], json!(200));
            assert_eq!(r1["body_len"], json!(12));
            assert_eq!(spy.hidden_created(), 1);
            assert_eq!(work.read(Row::HopPagesOpened), 1);

            // Second and third hops reuse the kept hidden target: 0 pages opened,
            // 4 CDP commands, and 2 Fetch.requestPaused events per hop.
            let opens_before = work.read(Row::HopPagesOpened);
            let cmds_before = work.read(Row::HopCommands);
            let pauses_before = work.read(Row::HopPauses);
            for url in [URL_B, URL_C] {
                let res = client
                    .call(
                        "test.fetch_pool_hop",
                        &json!({ "run_id": RUN, "url": url, "pooled": "s1", "page_reuse": true }),
                    )
                    .await;
                assert_eq!(res["status"], json!(200));
                assert_eq!(res["body_len"], json!(12));
            }
            assert_eq!(
                spy.hidden_created(),
                1,
                "no new hidden target on reused hops"
            );
            assert_eq!(work.read(Row::HopPagesOpened) - opens_before, 0);
            assert_eq!(work.read(Row::HopCommands) - cmds_before, 8);
            assert_eq!(work.read(Row::HopPauses) - pauses_before, 4);
            assert_eq!(spy.closed(), 0);
            assert_hop_reads_body_after_continue(&spy);

            // A program page on the same Session NEVER takes the kept hop page,
            // and a hop NEVER takes a program's Spare page.
            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await["page_id"]
                .as_str()
                .expect("page_id")
                .to_owned();
            assert_eq!(
                spy.visible_created(),
                1,
                "program opened its own visible target"
            );
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true }),
                )
                .await;
            tokio::task::yield_now().await;
            let hop_after_spare = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(hop_after_spare["status"], json!(200));
            assert_eq!(
                spy.hidden_created(),
                1,
                "hop reused its own kept hidden target"
            );
            assert_eq!(spy.visible_created(), 1);

            client.close().await;
        },
    ));
}

#[test]
fn page_reuse_off_opens_and_closes_a_page_per_hop() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            for (idx, url) in [URL_A, URL_B, URL_C].into_iter().enumerate() {
                let expected = u64::try_from(idx + 1).expect("idx");
                let res = client
                    .call(
                        "test.fetch_pool_hop",
                        &json!({ "run_id": RUN, "url": url, "pooled": "s1", "page_reuse": false }),
                    )
                    .await;
                assert_eq!(res["status"], json!(200));
                spy.wait_for_closes(expected).await;
                assert_eq!(spy.hidden_created(), expected);
                assert_eq!(work.read(Row::HopPagesOpened), expected);
            }

            client.close().await;
        },
    ));
}

#[test]
fn failed_aborted_or_dropped_hop_closes_page_and_next_opens_new() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Hop 1 succeeds and keeps its page (hidden_created = 1).
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 1);

            // Hop 2 fails on network error -> closes kept page (closed = 1).
            spy.fail_next_hop.store(true, Ordering::SeqCst);
            let fail_id = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            let fail_msg = client.answer(fail_id).await;
            assert!(
                fail_msg.get("error").is_some(),
                "expected network failure: {fail_msg}"
            );
            spy.wait_for_closes(1).await;

            // Hop 3 opens a fresh hidden target (hidden_created = 2) and is kept.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 2);

            // Hop 4 aborts unread -> closes page (closed = 2); Hop 5 opens fresh (3).
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_A,
                        "pooled": "s1",
                        "page_reuse": true,
                        "abort": true
                    }),
                )
                .await;
            spy.wait_for_closes(2).await;
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 3);

            // Hop 6 drops unread -> closes page (closed = 3); Hop 7 opens fresh (4).
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_C,
                        "pooled": "s1",
                        "page_reuse": true,
                        "drop_unread": true
                    }),
                )
                .await;
            spy.wait_for_closes(3).await;
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 4);
            assert_eq!(work.read(Row::HopPagesOpened), 4);

            client.close().await;
        },
    ));
}

#[test]
fn concurrent_hops_keep_one_page_per_in_flight_hop_and_blank_navigates_to_about_blank() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Launch 2 concurrent hops on the same Session -> 2 hidden pages open.
            spy.hold_hops.store(true, Ordering::SeqCst);
            let h1 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            let h2 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            spy.wait_for_held(2).await;
            assert_eq!(
                spy.hidden_created(),
                2,
                "two concurrent hops opened 2 hidden pages"
            );
            spy.release_all_held();
            let a1 = client.answer(h1).await;
            let a2 = client.answer(h2).await;
            assert!(a1.get("error").is_none());
            assert!(a2.get("error").is_none());

            // Both hop pages are now kept: a second pair of concurrent hops reuses both (0 new pages).
            spy.held_count.store(0, Ordering::SeqCst);
            spy.hold_hops.store(true, Ordering::SeqCst);
            let h3 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_C,
                        "pooled": "s1",
                        "page_reuse": true,
                        "spare_page": "blank"
                    }),
                )
                .await;
            let h4 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_A,
                        "pooled": "s1",
                        "page_reuse": true,
                        "spare_page": "blank"
                    }),
                )
                .await;
            spy.wait_for_held(2).await;
            assert_eq!(
                spy.hidden_created(),
                2,
                "both kept hop pages reused concurrently"
            );
            let release_before = work.read(Row::PageReleaseCommands);
            spy.release_all_held();
            let _ = client.answer(h3).await;
            let _ = client.answer(h4).await;
            spy.wait_for_blank_navigations(2).await;
            wait_for_work_at_least("PageReleaseCommands", release_before + 2, || {
                work.read(Row::PageReleaseCommands)
            })
            .await;
            assert_eq!(
                spy.blank_navigations(),
                2,
                "spare_page: blank navigates both kept hop pages to about:blank on release"
            );
            assert_eq!(
                work.read(Row::PageReleaseCommands) - release_before,
                2,
                "about:blank navigations on hop release count in C7.release_commands"
            );

            client.close().await;
        },
    ));
}

#[test]
fn idle_timeout_and_session_retirement_close_kept_hop_pages() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        run_engine(
            home.path(),
            Metrics::none(),
            Some(clock),
            spy,
            |mut client, spy| async move {
                client.start_run(base_settings()).await;

                // 1. Default 30s idle closes the kept hop page at 30s, not at 29s.
                client
                    .call(
                        "test.fetch_pool_hop",
                        &json!({
                            "run_id": RUN,
                            "url": URL_A,
                            "pooled": "s-idle",
                            "page_reuse": true,
                            "idle_ms": 30_000
                        }),
                    )
                    .await;
                assert_eq!(spy.hidden_created(), 1);
                tokio::time::advance(Duration::from_secs(29)).await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(spy.closed(), 0, "kept hop page must stay open at 29s");
                tokio::time::advance(Duration::from_secs(2)).await;
                spy.wait_for_closes(1).await;

                // 2. Unset idle_ms (null) never closes on idle, and retiring the
                // Session closes the kept hop page cleanly with no leaked tasks.
                client
                    .call(
                        "test.fetch_pool_hop",
                        &json!({
                            "run_id": RUN,
                            "url": URL_B,
                            "pooled": "s-retire",
                            "page_reuse": true,
                            "idle_ms": null
                        }),
                    )
                    .await;
                assert_eq!(spy.hidden_created(), 2);
                tokio::time::advance(Duration::from_secs(3_600)).await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(spy.closed(), 1, "unset idle_ms never closes on idle");

                client
                    .call(
                        "test.retire_pool_session",
                        &json!({ "run_id": RUN, "pooled": "s-retire" }),
                    )
                    .await;
                spy.wait_for_closes(2).await;

                client.close().await;
            },
        )
        .await;
    });
}

#[test]
fn browser_recycle_closes_kept_hop_page_and_next_hop_opens_in_fresh_browser() {
    let env = TestEnv::new();
    env.user_configuration("governor.sample_interval = 25\n");
    let fake_proc = FakeProc::new(999_981);
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_981),
        spy,
        |mut client, spy| async move {
            let mut settings = base_settings();
            settings.insert(
                "governor".to_owned(),
                json!({ "browser": { "memory_cap": 100 * (1_u64 << 20) } }),
            );
            client.start_run(settings).await;

            // Hop 1 opens browser 1 + kept hop page 1.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.browsers_launched(), 1);
            assert_eq!(spy.hidden_created(), 1);

            // Push browser 1's PSS above memory_cap so the governor marks it recycled.
            fake_proc.set_browser_pss_mib(250);
            wait_for_system_info(&mut client, 1, |data| {
                data["memory"]["browsers"]
                    .as_u64()
                    .is_some_and(|bytes| bytes >= 200 << 20)
            })
            .await;
            // Hop 2 triggers pool recycle check / watch_spares closes kept hop page on browser 1.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            spy.wait_for_closes(1).await;

            // Next hop moves to fresh browser 2 and opens a fresh kept hop page.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert!(
                spy.browsers_launched() >= 2,
                "recycled browser launched fresh replacement"
            );
            assert!(
                spy.hidden_created() >= 2,
                "fresh hop page opened on replacement browser"
            );

            client.close().await;
        },
    ));
}

async fn hello_and_start_runs(client: &mut Client, run_ids: &[&str]) {
    client
        .call(
            "hello",
            &json!({
                "protocol_version": "0.1",
                "surface": "rust",
                "needs": "collie",
                "product_version": "0.0.0",
            }),
        )
        .await;
    for run_id in run_ids {
        client
            .call(
                "run.start",
                &json!({ "run_id": run_id, "settings": base_settings() }),
            )
            .await;
    }
}

/// `#3267` AC 1: a kept hop page holds NO `browser_page` admission. With the
/// governor's browser-page count at 1 and one program page open, a hop still
/// runs without waiting, its hop page is kept and reused, and a second Run
/// waiting for a browser-page place closes none of Run A's kept hop pages.
#[test]
fn kept_hop_page_holds_no_browser_page_admission_and_survives_waiting_run() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 1\ngovernor.browser_page.ceiling = 1\ngovernor.sample_interval = 25\n",
    );
    let fake_proc = FakeProc::new(999_982);
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_982),
        spy,
        |mut client, spy| async move {
            let run_a = "run-a";
            let run_b = "run-b";
            hello_and_start_runs(&mut client, &[run_a, run_b]).await;

            // Run A takes the governor's single browser-page admission with a program page.
            let _prog = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": run_a, "url": URL_A, "pooled": "a-prog" }),
                )
                .await;
            assert_eq!(spy.visible_created(), 1);

            // With all 1/1 browser_page places occupied, a hop still runs immediately
            // and its hidden page is kept and reused by a second hop.
            let h1 = tokio::time::timeout(
                Duration::from_secs(10),
                client.call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": run_a, "url": URL_A, "pooled": "a-hop", "page_reuse": true }),
                ),
            )
            .await
            .expect("hop 1 must not wait on browser_page admission");
            assert_eq!(h1["status"], json!(200));
            assert_eq!(spy.hidden_created(), 1);

            let h2 = tokio::time::timeout(
                Duration::from_secs(10),
                client.call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": run_a, "url": URL_B, "pooled": "a-hop", "page_reuse": true }),
                ),
            )
            .await
            .expect("hop 2 reuses kept hop page with no admission wait");
            assert_eq!(h2["status"], json!(200));
            assert_eq!(spy.hidden_created(), 1, "kept hop page was kept and reused");
            assert_eq!(spy.hidden_closed(), 0);

            // Run B waits for a browser_page place: Run A's kept hop page holds no
            // place to give back, so Run B's wait closes ZERO kept hop pages.
            let b_wait = client
                .start(
                    "test.open_pool_page",
                    &json!({ "run_id": run_b, "url": URL_C, "pooled": "b-0" }),
                )
                .await;
            wait_for_system_info(&mut client, 2, |_| true).await;
            let b_early =
                tokio::time::timeout(Duration::from_millis(250), client.answer(b_wait)).await;
            assert!(
                b_early.is_err(),
                "Run B must wait while Run A holds the 1 browser_page place"
            );
            assert_eq!(
                spy.hidden_closed(),
                0,
                "a waiting Run must close zero kept hop pages"
            );

            client.call("run.stop", &json!({ "run_id": run_b })).await;
            let _ = client.answer(b_wait).await;
            client.call("run.stop", &json!({ "run_id": run_a })).await;
            client.close().await;
        },
    ));
}

/// `#3267` AC 2: a governor sample that finds memory at `pressure` (or
/// `critical`) closes all kept hop pages of the Run, and hops releasing while
/// memory stays under pressure close instead of being kept.
#[test]
fn memory_pressure_closes_kept_hop_pages_and_prevents_keeping_while_pressured() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 1\ngovernor.browser_page.ceiling = 4\ngovernor.sample_interval = 25\n",
    );
    let fake_proc = FakeProc::new(999_983);
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_983),
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Run 2 concurrent hops so the Session holds 2 kept hop pages.
            spy.hold_hops.store(true, Ordering::SeqCst);
            let h1 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            let h2 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            spy.wait_for_held(2).await;
            spy.release_all_held();
            let _ = client.answer(h1).await;
            let _ = client.answer(h2).await;
            assert_eq!(spy.hidden_created(), 2);
            assert_eq!(spy.hidden_closed(), 0);

            // Memory pressure sample closes BOTH kept hop pages.
            fake_proc.set_memory_pressure();
            spy.wait_for_hidden_closes(2).await;

            // A hop sent while memory remains at pressure closes on release instead of keeping.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(spy.hidden_created(), 3);
            spy.wait_for_hidden_closes(3).await;

            // Once memory returns to normal, subsequent hops keep and reuse again.
            fake_proc.set_normal_memory();
            wait_for_system_info(&mut client, 1, |data| data["level"] == "normal").await;
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            assert_eq!(
                spy.hidden_created(),
                4,
                "normal memory allows keeping hop pages again"
            );
            assert_eq!(spy.hidden_closed(), 3);

            client.close().await;
        },
    ));
}

/// `#3267` AC 3: a governor sample at pressure from CPU lowers the
/// `browser_page` target (closing excess program Spare pages as a positive
/// control), but closes ZERO kept hop pages.
#[test]
fn cpu_pressure_closes_no_kept_hop_pages() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 1\ngovernor.browser_page.ceiling = 4\ngovernor.sample_interval = 200\n",
    );
    let fake_proc = FakeProc::new(999_984);
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_984),
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Open and release 4 program Spare pages (positive control for CPU pressure).
            let mut spares = Vec::new();
            for i in 0..4 {
                let p = client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": RUN, "url": URL_A, "pooled": format!("sp-{i}") }),
                    )
                    .await["page_id"]
                    .as_str()
                    .expect("page")
                    .to_owned();
                spares.push(p);
            }
            for p in &spares {
                client
                    .call(
                        "test.release_pool_page",
                        &json!({ "page_id": p, "reuse": true, "healthy": true }),
                    )
                    .await;
            }
            wait_for_system_info(&mut client, 1, |_| true).await;

            // Run 2 concurrent hops so 2 kept hop pages are held beside the 4 Spares.
            spy.hold_hops.store(true, Ordering::SeqCst);
            let h1 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "hop-s", "page_reuse": true }),
                )
                .await;
            let h2 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "hop-s", "page_reuse": true }),
                )
                .await;
            spy.wait_for_held(2).await;
            spy.release_all_held();
            let _ = client.answer(h1).await;
            let _ = client.answer(h2).await;
            assert_eq!(spy.hidden_created(), 2);
            assert_eq!(spy.hidden_closed(), 0);
            assert_eq!(spy.visible_closed(), 0);

            // Spike CPU ticks across governor samples -> CPU pressure halves browser_page
            // target (4 -> 2), closing 2 program Spare pages (positive control!),
            // while closing ZERO kept hop pages!
            fake_proc.set_cpu_ticks(10_000);
            wait_for_system_info(&mut client, 1, |_| true).await;
            fake_proc.set_cpu_ticks(30_000);
            spy.wait_for_visible_closes(2).await;
            wait_for_system_info(&mut client, 1, |_| true).await;
            assert_eq!(
                spy.hidden_closed(),
                0,
                "CPU pressure must close ZERO kept hop pages (visible Spares closed={})",
                spy.visible_closed()
            );

            // Both kept hop pages are still alive and serve 2 concurrent hops with 0 new opens.
            spy.held_count.store(0, Ordering::SeqCst);
            spy.hold_hops.store(true, Ordering::SeqCst);
            let h3 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "hop-s", "page_reuse": true }),
                )
                .await;
            let h4 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "hop-s", "page_reuse": true }),
                )
                .await;
            spy.wait_for_held(2).await;
            spy.release_all_held();
            let _ = client.answer(h3).await;
            let _ = client.answer(h4).await;
            assert_eq!(
                spy.hidden_created(),
                2,
                "both kept hop pages survived CPU pressure and were reused"
            );

            client.close().await;
        },
    ));
}

#[test]
fn cancelling_hop_reuse_while_awaiting_release_closes_target() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with(
        home.path(),
        Metrics::none(),
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Hold `about:blank` navigation during hop 1's `blank` release so hop 2
            // pops the kept hop page and awaits `ready`.
            spy.hold_blank.store(true, Ordering::SeqCst);
            let r1 = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_A,
                        "pooled": "cancel-hop",
                        "page_reuse": true,
                        "spare_page": "blank",
                    }),
                )
                .await;
            assert_eq!(r1["status"], json!(200));
            assert_eq!(spy.hidden_created(), 1);
            spy.wait_for_held(1).await;

            // Start hop 2 (pops kept hop page, awaits `ready`), then cancel it.
            let h2 = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_B,
                        "pooled": "cancel-hop",
                        "page_reuse": true,
                        "spare_page": "blank",
                    }),
                )
                .await;
            alive_tasks_roundtrip(&mut client).await;
            client
                .write(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancel",
                    "params": { "id": h2 },
                }))
                .await;
            let ans = tokio::time::timeout(Duration::from_secs(10), client.answer(h2))
                .await
                .expect("cancelled hop answers");
            assert!(
                ans.get("error").is_some(),
                "cancelled hop must return an error: {ans}"
            );

            // Release the held `about:blank` and verify the cancelled kept hop
            // page's Chromium target closes immediately instead of leaking.
            spy.release_all_held();
            spy.wait_for_hidden_closes(1).await;

            client.close().await;
        },
    ));
}

#[test]
fn hop_page_closes_past_cumulative_retained_body_ceiling_and_caps_durable_buffer() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        Metrics::none(),
        None,
        spy,
        |mut client, spy| async move {
            let mut settings = base_settings();
            // 30 bytes allows two 12-byte hops (24 < 30) to reuse the kept hop
            // page; the third hop brings cumulative retained bytes to 36 >= 30,
            // closing the page on release so Chromium drops its durable buffer.
            settings.insert("network".to_owned(), json!({ "max_body_size": 30 }));
            client.start_run(settings).await;

            let r1 = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s-cap", "page_reuse": true }),
                )
                .await;
            assert_eq!(r1["status"], json!(200));
            assert_eq!(r1["body_len"], json!(12));
            assert_eq!(spy.hidden_created(), 1);
            assert_eq!(spy.hidden_closed(), 0);
            assert_eq!(
                spy.durable_configs(),
                vec![(Some(30), Some(30))],
                "durable buffer cap must respect network.max_body_size"
            );

            // Second hop: cumulative retained = 24 < 30, reuses the kept page.
            let r2 = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s-cap", "page_reuse": true }),
                )
                .await;
            assert_eq!(r2["status"], json!(200));
            assert_eq!(r2["body_len"], json!(12));
            assert_eq!(spy.hidden_created(), 1);
            assert_eq!(spy.hidden_closed(), 0);

            // Third hop: cumulative retained = 36 >= 30, page closes on release.
            let r3 = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s-cap", "page_reuse": true }),
                )
                .await;
            assert_eq!(r3["status"], json!(200));
            assert_eq!(r3["body_len"], json!(12));
            assert_eq!(spy.hidden_created(), 1);
            spy.wait_for_hidden_closes(1).await;

            // Fourth hop opens a fresh hidden target with a clean durable buffer.
            let r4 = client
                .call(
                    "test.fetch_pool_hop",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s-cap", "page_reuse": true }),
                )
                .await;
            assert_eq!(r4["status"], json!(200));
            assert_eq!(r4["body_len"], json!(12));
            assert_eq!(spy.hidden_created(), 2);
            assert_eq!(spy.hidden_closed(), 1);
            assert_eq!(
                spy.durable_configs(),
                vec![(Some(30), Some(30)), (Some(30), Some(30))],
            );

            client.close().await;
        },
    ));
}

/// Aborting an unread paused `browser_fetch` response carrying `Set-Cookie`
/// still persists the Session's updated cookies to `pool_session_state`,
/// while an unread abort without `Set-Cookie` sends zero `Storage.getCookies`
/// commands (#1615).
///
/// Covers: `story:6-255`
#[test]
fn aborted_unread_hop_with_set_cookie_persists_pool_session_cookies() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Unread abort WITHOUT `Set-Cookie` must not query `Storage.getCookies`.
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_A,
                        "pooled": "s-abort-cookie",
                        "page_reuse": true,
                        "abort": true,
                    }),
                )
                .await;
            spy.wait_for_closes(1).await;
            assert_eq!(
                spy.commands
                    .lock()
                    .expect("spy lock")
                    .iter()
                    .filter(|m| m.as_str() == "Storage.getCookies")
                    .count(),
                0,
                "unread abort without Set-Cookie must send 0 Storage.getCookies commands"
            );

            // Unread abort WITH `Set-Cookie` must capture cookies for persistence.
            spy.send_set_cookie_on_hop.store(true, Ordering::SeqCst);
            client
                .call(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_B,
                        "pooled": "s-abort-cookie",
                        "page_reuse": true,
                        "abort": true,
                    }),
                )
                .await;
            spy.wait_for_closes(2).await;
            assert_eq!(
                spy.commands
                    .lock()
                    .expect("spy lock")
                    .iter()
                    .filter(|m| m.as_str() == "Storage.getCookies")
                    .count(),
                1,
                "unread abort with Set-Cookie must persist cookies via Storage.getCookies"
            );

            client.close().await;
        },
    ));
}

/// When `EnginePendingBody::read` fails with a network error after a response
/// header carried `Set-Cookie`, the engine still closes the hop page and
/// persists the Session's updated cookies to `pool_session_state` (#1615).
///
/// Covers: `story:6-255`
#[test]
fn failed_body_read_after_set_cookie_still_persists_pool_session_cookies() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let spy = HopSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine(
        home.path(),
        metrics,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            spy.send_set_cookie_on_hop.store(true, Ordering::SeqCst);
            spy.fail_body_read_after_continue
                .store(true, Ordering::SeqCst);

            let call_id = client
                .start(
                    "test.fetch_pool_hop",
                    &json!({
                        "run_id": RUN,
                        "url": URL_A,
                        "pooled": "s-read-err-cookie",
                        "page_reuse": true,
                    }),
                )
                .await;
            let reply = client.answer(call_id).await;
            assert!(
                reply.get("error").is_some(),
                "expected body read error after Network.loadingFailed: {reply}"
            );
            spy.wait_for_closes(1).await;

            assert_eq!(
                spy.commands
                    .lock()
                    .expect("spy lock")
                    .iter()
                    .filter(|m| m.as_str() == "Storage.getCookies")
                    .count(),
                1,
                "failed EnginePendingBody::read after Set-Cookie must still persist cookies via Storage.getCookies"
            );

            client.close().await;
        },
    ));
}
