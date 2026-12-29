//! A Session's page serves its next request (ADR 0143; #2182):
//! - Reused page sends zero set-up commands and registers the Consent prompt
//!   runner once per target; released Page ID raises `closed` immediately.
//! - Each unhealthy state (failed attempt, crash, hold, open dialog, open
//!   popup, download, retired Session, recycled browser) closes the page.
//! - Armed init scripts, routes, dialog handlers and route failures clear on
//!   release; failed init-script removal or `Runtime.disable` closes the page.
//! - Under `live`, self-started main-frame navigation is refused and closes
//!   the page; under `blank`, release navigates to `about:blank`.
//! - Idle close fires at 30 s on a paused `Clock` and never when unset.
//! - Release work runs off the attempt's return path; next open waits for it.
//! - Concurrent Sessions hold multiple Spare pages and reuse newest (LIFO).
//! - `page.on("console")` sends `Runtime.disable` on page + OOP iframes,
//!   counted in `C7.release_commands`, and real Chromium reads identically to
//!   a page where `Runtime` was never enabled.
//! - Governor multi-Run fair share, intra-Run `session_waited`, lowered count
//!   under CPU vs Memory pressure, and all 8 close reasons in Provenance.

#![expect(
    clippy::disallowed_types,
    reason = "integration test harness tracks scripted browser commands across tasks (ADR 0071)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests read Run trace files and stand-in /proc files on the test thread"
)]

use std::collections::{BTreeMap, BTreeSet};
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
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    CertifiedFakeCdp, ProvingGround, TestEnv, browser_cache, capturing, chrome_for_testing,
};
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, mpsc};

use crate::session_counts::session::{
    Client, Page, RUN, Wire, answered_with, dependencies, devtools_listener, engine,
};

const PAGES_RANGE: &str = "192.0.2.0/24";
const URL_A: &str = "http://192.0.2.1/a";
const URL_B: &str = "http://192.0.2.1/b";
const URL_C: &str = "http://192.0.2.1/c";

/// Recorded `(session_id, method, params)` CDP commands captured by [`BrowserSpy`].
type RecordedCommands = Arc<Mutex<Vec<(Option<String>, String, Value)>>>;

/// Shared hooks and recorded events for the scripted browser used by reuse tests.
#[derive(Clone, Default)]
struct BrowserSpy {
    targets_created: Arc<AtomicU64>,
    targets_closed: Arc<AtomicU64>,
    /// Target IDs created (foreground only), in creation order.
    created_targets: Arc<Mutex<Vec<String>>>,
    /// Browser context IDs of foreground targets, in creation order.
    created_contexts: Arc<Mutex<Vec<String>>>,
    /// Target IDs closed (foreground only), in close order.
    closed_targets: Arc<Mutex<Vec<String>>>,
    /// All CDP methods recorded on foreground sessions as `(session_id, method, params)`.
    commands: RecordedCommands,
    /// When set, `Page.removeScriptToEvaluateOnNewDocument` returns a CDP error.
    fail_remove_init_script: Arc<AtomicBool>,
    /// When set, `Runtime.disable` returns a CDP error.
    fail_runtime_disable: Arc<AtomicBool>,
    /// Optional method name whose answer is held until `gate_release` notifies.
    hold_method: Arc<Mutex<Option<String>>>,
    hold_arrived: Arc<Notify>,
    hold_seen: Arc<AtomicBool>,
    hold_release: Arc<Notify>,
    hold_released: Arc<AtomicBool>,
    /// Channel to inject unsolicited CDP events into the latest foreground session.
    inject: Arc<Mutex<Option<mpsc::UnboundedSender<Injected>>>>,
    /// Notified whenever a foreground target closes.
    close_notify: Arc<Notify>,
    /// Notified whenever a foreground CDP command is recorded.
    command_notify: Arc<Notify>,
}

enum Injected {
    /// Emit a raw CDP event on the session of the Nth created foreground target (0-based),
    /// or the latest one if `None`.
    Event {
        target_index: Option<usize>,
        method: String,
        params: Value,
    },
    /// Emit a browser-level CDP event without a `sessionId` (e.g. `Target.attachedToTarget`).
    BrowserEvent { method: String, params: Value },
}

impl BrowserSpy {
    fn created(&self) -> u64 {
        self.targets_created.load(Ordering::SeqCst)
    }

    fn closed(&self) -> u64 {
        self.targets_closed.load(Ordering::SeqCst)
    }

    fn target_id(&self, index: usize) -> String {
        self.created_targets
            .lock()
            .expect("invariant: spy lock")
            .get(index)
            .cloned()
            .expect("invariant: foreground target exists")
    }

    fn commands_of(&self, method: &str) -> Vec<(Option<String>, Value)> {
        self.commands
            .lock()
            .expect("invariant: spy lock")
            .iter()
            .filter(|(_, m, _)| m == method)
            .map(|(s, _, p)| (s.clone(), p.clone()))
            .collect()
    }

    fn context_of_target(&self, index: usize) -> String {
        self.created_contexts
            .lock()
            .expect("invariant: spy lock")
            .get(index)
            .cloned()
            .expect("invariant: foreground target context exists")
    }

    fn closed_target_ids(&self) -> Vec<String> {
        self.closed_targets
            .lock()
            .expect("invariant: spy lock")
            .clone()
    }

    fn inject_event(&self, target_index: Option<usize>, method: &str, params: Value) {
        if let Some(tx) = self.inject.lock().expect("invariant: spy lock").as_ref() {
            let _ = tx.send(Injected::Event {
                target_index,
                method: method.to_owned(),
                params,
            });
        }
    }

    fn inject_browser_event(&self, method: &str, params: Value) {
        if let Some(tx) = self.inject.lock().expect("invariant: spy lock").as_ref() {
            let _ = tx.send(Injected::BrowserEvent {
                method: method.to_owned(),
                params,
            });
        }
    }

    fn command_count(
        &self,
        method: &str,
        predicate: impl Fn(Option<&str>, &Value) -> bool,
    ) -> usize {
        self.commands
            .lock()
            .expect("invariant: spy lock")
            .iter()
            .filter(|(s, m, p)| m == method && predicate(s.as_deref(), p))
            .count()
    }

    async fn wait_for_command_count(
        &self,
        method: &str,
        expected: usize,
        predicate: impl Fn(Option<&str>, &Value) -> bool,
    ) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let notified = self.command_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.command_count(method, &predicate) >= expected {
                return;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {expected} CDP `{method}` commands (got {})",
                        self.command_count(method, &predicate)
                    )
                });
        }
    }

    async fn wait_for_command(
        &self,
        method: &str,
        predicate: impl Fn(Option<&str>, &Value) -> bool,
    ) {
        self.wait_for_command_count(method, 1, predicate).await;
    }

    async fn wait_for_closes(&self, expected: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while self.closed() < expected {
            let notified = self.close_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.closed() >= expected {
                return;
            }
            tokio::time::timeout_at(deadline, notified)
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for {expected} target closes (got {})",
                        self.closed()
                    )
                });
        }
    }

    async fn wait_for_hold_arrived(&self) {
        loop {
            let notified = self.hold_arrived.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.hold_seen.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    fn release_hold(&self) {
        self.hold_released.store(true, Ordering::SeqCst);
        self.hold_release.notify_waiters();
    }

    async fn wait_until_hold_released(&self) {
        loop {
            let notified = self.hold_release.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.hold_released.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

fn security_origin(url: &str) -> &str {
    if let Some(after_scheme) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    {
        let scheme_len = url.len() - after_scheme.len();
        let authority_len = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        &url[..scheme_len + authority_len]
    } else {
        url
    }
}

fn nav_events(
    session_id: &str,
    frame_id: &str,
    url: &str,
    loader: &str,
    request_id: &str,
) -> Vec<Value> {
    let frame = json!({
        "id": frame_id,
        "loaderId": loader,
        "url": url,
        "domainAndRegistry": "",
        "securityOrigin": security_origin(url),
        "mimeType": "text/html",
        "adFrameStatus": { "adFrameType": "none" },
        "secureContextType": "InsecureScheme",
        "crossOriginIsolatedContextType": "NotIsolated",
        "gatedAPIFeatures": [],
    });
    let lifecycle = |name: &str| {
        json!({
            "method": "Page.lifecycleEvent",
            "sessionId": session_id,
            "params": { "frameId": frame_id, "loaderId": loader, "name": name, "timestamp": 0.0 },
        })
    };
    vec![
        lifecycle("init"),
        json!({
            "method": "Network.requestWillBeSent",
            "sessionId": session_id,
            "params": {
                "requestId": request_id,
                "loaderId": loader,
                "documentURL": url,
                "request": {
                    "url": url,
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
                "frameId": frame_id,
            },
        }),
        json!({
            "method": "Network.responseReceived",
            "sessionId": session_id,
            "params": {
                "requestId": request_id,
                "loaderId": loader,
                "timestamp": 0.0,
                "type": "Document",
                "response": {
                    "url": url,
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
                "frameId": frame_id,
            },
        }),
        json!({
            "method": "Page.frameNavigated",
            "sessionId": session_id,
            "params": { "frame": frame, "type": "Navigation" },
        }),
        lifecycle("commit"),
        lifecycle("DOMContentLoaded"),
        lifecycle("load"),
        json!({
            "method": "Page.loadEventFired",
            "sessionId": session_id,
            "params": { "timestamp": 0.0 },
        }),
    ]
}

async fn spy_browser(mut wire: Wire, spy: BrowserSpy) {
    let mut fake = CertifiedFakeCdp::new();
    let mut pages: BTreeMap<String, Page> = BTreeMap::new();
    let mut session_to_target: BTreeMap<String, String> = BTreeMap::new();
    let mut fg_sessions: Vec<String> = Vec::new();
    let mut background_targets: BTreeSet<String> = BTreeSet::new();
    let mut background_sessions: BTreeSet<String> = BTreeSet::new();
    let mut paused_urls: BTreeMap<String, (String, String, String)> = BTreeMap::new();
    let mut held_answers: Vec<Value> = Vec::new();
    let mut next_request = 0_u64;
    let mut next_script = 0_u64;

    let (inject_tx, mut inject_rx) = mpsc::unbounded_channel();
    *spy.inject.lock().expect("invariant: spy lock") = Some(inject_tx);

    loop {
        let next_action = tokio::select! {
            biased;
            () = spy.wait_until_hold_released(), if !held_answers.is_empty() => {
                for answer in held_answers.drain(..) {
                    if !wire.send(answer.to_string()).await {
                        return;
                    }
                }
                continue;
            }
            Some(injected) = inject_rx.recv() => {
                let event = match injected {
                    Injected::Event { target_index, method, params } => {
                        let sid = match target_index {
                            Some(idx) => fg_sessions.get(idx).cloned(),
                            None => fg_sessions.last().cloned(),
                        };
                        let mut event = json!({ "method": method, "params": params });
                        if let Some(sid) = sid {
                            event["sessionId"] = json!(sid);
                        }
                        event
                    }
                    Injected::BrowserEvent { method, params } => {
                        json!({ "method": method, "params": params })
                    }
                };
                if !wire.send(event.to_string()).await {
                    return;
                }
                continue;
            }
            line = wire.next() => line,
        };
        let Some(line) = next_action else {
            return;
        };
        let message: Value = serde_json::from_str(&line).expect("invariant: valid JSON");
        let id = message["id"].clone();
        let method = message["method"].as_str().unwrap_or_default();
        let params = &message["params"];
        let session_id = message.get("sessionId").and_then(Value::as_str);

        if method == "Target.createTarget" {
            let is_bg = params["background"] == json!(true);
            let res = answered_with(
                &mut fake,
                &line,
                method,
                params,
                "page-target",
                &mut Page::blank(),
            )
            .expect("invariant: createTarget")
            .0;
            let target_id = res["targetId"].as_str().unwrap_or_default().to_owned();
            if is_bg {
                background_targets.insert(target_id);
            } else {
                spy.targets_created.fetch_add(1, Ordering::SeqCst);
                spy.created_targets
                    .lock()
                    .expect("invariant: spy lock")
                    .push(target_id);
                let ctx = params["browserContextId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                spy.created_contexts
                    .lock()
                    .expect("invariant: spy lock")
                    .push(ctx);
            }
            let answer = json!({ "id": id, "result": res });
            if !wire.send(answer.to_string()).await {
                return;
            }
            continue;
        }

        if method == "Target.attachToTarget" {
            let tid = params["targetId"].as_str().unwrap_or_default().to_owned();
            let res = answered_with(
                &mut fake,
                &line,
                method,
                params,
                "page-target",
                &mut Page::blank(),
            )
            .expect("invariant: attachToTarget")
            .0;
            let sid = res["sessionId"].as_str().unwrap_or_default().to_owned();
            session_to_target.insert(sid.clone(), tid.clone());
            pages.insert(sid.clone(), Page::blank());
            if background_targets.contains(&tid) {
                background_sessions.insert(sid);
            } else {
                fg_sessions.push(sid);
            }
            let answer = json!({ "id": id, "result": res });
            if !wire.send(answer.to_string()).await {
                return;
            }
            continue;
        }

        if method == "Target.closeTarget" {
            let tid = params["targetId"].as_str().unwrap_or_default().to_owned();
            if !background_targets.contains(&tid) {
                spy.targets_closed.fetch_add(1, Ordering::SeqCst);
                spy.closed_targets
                    .lock()
                    .expect("invariant: spy lock")
                    .push(tid.clone());
                spy.close_notify.notify_waiters();
            }
            let answer = json!({ "id": id, "result": { "success": true } });
            if !wire.send(answer.to_string()).await {
                return;
            }
            continue;
        }

        let is_bg = session_id.is_some_and(|s| background_sessions.contains(s));
        if !is_bg {
            spy.commands.lock().expect("invariant: spy lock").push((
                session_id.map(str::to_owned),
                method.to_owned(),
                params.clone(),
            ));
            spy.command_notify.notify_waiters();
        }

        if method == "Page.removeScriptToEvaluateOnNewDocument"
            && spy.fail_remove_init_script.load(Ordering::SeqCst)
        {
            let mut answer = json!({
                "id": id,
                "error": { "code": -32000, "message": "injected init-script removal failure" }
            });
            if let Some(s) = session_id {
                answer["sessionId"] = json!(s);
            }
            if !wire.send(answer.to_string()).await {
                return;
            }
            continue;
        }

        if method == "Runtime.disable" && spy.fail_runtime_disable.load(Ordering::SeqCst) {
            let mut answer = json!({
                "id": id,
                "error": { "code": -32000, "message": "injected Runtime.disable failure" }
            });
            if let Some(s) = session_id {
                answer["sessionId"] = json!(s);
            }
            if !wire.send(answer.to_string()).await {
                return;
            }
            continue;
        }

        let page_state = pages
            .entry(session_id.unwrap_or("__default__").to_owned())
            .or_insert_with(Page::blank);

        let (result, mut events) = if method == "Page.addScriptToEvaluateOnNewDocument" {
            next_script += 1;
            (
                json!({ "identifier": format!("script-{next_script}") }),
                Vec::new(),
            )
        } else if method == "Runtime.evaluate"
            && params["expression"]
                .as_str()
                .is_some_and(|expr| expr.contains("async function walk("))
        {
            (
                json!({ "result": { "type": "object", "value": { "value": "main-ok" } } }),
                Vec::new(),
            )
        } else if session_id.is_some_and(|sid| !session_to_target.contains_key(sid)) {
            // Synthetic OOP iframe / popup sessions injected directly by a test
            // were not created through `Target.attachToTarget`; answer their
            // lifecycle commands (`Runtime.disable`, `Runtime.runIfWaitingForDebugger`,
            // etc.) with an empty result.
            (json!({}), Vec::new())
        } else {
            let frame_id = session_id
                .and_then(|sid| session_to_target.get(sid))
                .map_or("page-target", String::as_str);
            match answered_with(&mut fake, &line, method, params, frame_id, page_state) {
                Ok(ok) => ok,
                Err(err) => {
                    let mut answer = json!({ "id": id, "error": err });
                    if let Some(s) = session_id {
                        answer["sessionId"] = json!(s);
                    }
                    if !wire.send(answer.to_string()).await {
                        return;
                    }
                    continue;
                }
            }
        };

        let mut answer = json!({ "id": id, "result": result });
        if let Some(s) = session_id {
            answer["sessionId"] = json!(s);
        }

        let should_hold = !is_bg
            && spy
                .hold_method
                .lock()
                .expect("invariant: spy lock")
                .as_deref()
                == Some(method);
        if should_hold && !spy.hold_released.load(Ordering::SeqCst) {
            spy.hold_seen.store(true, Ordering::SeqCst);
            spy.hold_arrived.notify_waiters();
            held_answers.push(answer);
            continue;
        }

        if method == "Page.navigate"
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
                let loader = answer["result"]["loaderId"]
                    .as_str()
                    .unwrap_or(url)
                    .to_owned();
                paused_urls.insert(req_id.clone(), (frame_id.clone(), url.to_owned(), loader));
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
        } else if matches!(method, "Fetch.continueRequest" | "Fetch.fulfillRequest")
            && let Some(sid) = session_id
            && let Some(req_id) = params["requestId"].as_str()
            && let Some((frame_id, url, loader)) = paused_urls.remove(req_id)
        {
            events.extend(nav_events(sid, &frame_id, &url, &loader, req_id));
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

async fn serve_spy(listener: TcpListener, spy: BrowserSpy) {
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

async fn cdp_barrier(
    client: &mut Client,
    spy: &BrowserSpy,
    page_id: &str,
    target_index: usize,
    tag: &str,
) {
    let tid = spy.target_id(target_index);
    spy.inject_event(
        Some(target_index),
        "Page.navigatedWithinDocument",
        json!({
            "frameId": tid,
            "url": format!("{URL_A}#{tag}"),
            "navigationType": "fragment",
        }),
    );
    tokio::time::timeout(
        Duration::from_secs(10),
        client.call(
            "page.wait_for_url",
            &json!({
                "page_id": page_id,
                "url": { "kind": "glob", "pattern": format!("**/*#{tag}") },
            }),
        ),
    )
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for CDP barrier `{tag}`"));
    alive_tasks_roundtrip(client).await;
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

fn provenance_entries(home: &Path, run_id: &str) -> Vec<Value> {
    let file = HomeLayout::of(home).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(file) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn spare_close_reasons(home: &Path, run_id: &str) -> Vec<String> {
    provenance_entries(home, run_id)
        .into_iter()
        .filter(|entry| entry["action"] == "spare_page_closed")
        .filter_map(|entry| entry["reason"].as_str().map(str::to_owned))
        .collect()
}

/// Writes a stand-in `/proc` tree controlling host/engine memory and CPU time
/// so governor samples produce exact target/pressure transitions deterministically.
struct FakeProc {
    _dir: tempfile::TempDir,
    proc: PathBuf,
    cgroup: PathBuf,
    browser_pid: u32,
}

impl FakeProc {
    fn new(browser_pid: u32) -> Self {
        let dir = tempfile::tempdir().expect("invariant: tempdir");
        let proc = dir.path().join("proc");
        let cgroup = dir.path().join("cgroup");
        let fp = Self {
            _dir: dir,
            proc,
            cgroup,
            browser_pid,
        };
        fp.write_file("self/cgroup", "0::/pod.scope\n");
        fp.write_file(
            "self/mountinfo",
            &format!(
                "48 22 0:30 / {} rw,relatime - cgroup2 cgroup2 rw\n",
                fp.cgroup.display()
            ),
        );
        fp.write_cgroup("memory.max", "max\n");
        fp.write_cgroup("pod.scope/memory.max", &format!("{}\n", 2_u64 << 30));
        fp.set_normal_memory();
        fp.set_browser_pss_mib(40);
        fp.set_cpu_ticks(0);
        fp
    }

    fn write_file(&self, rel: &str, text: &str) {
        let path = self.proc.join(rel);
        std::fs::create_dir_all(path.parent().expect("invariant: parent")).expect("mkdir");
        std::fs::write(path, text).expect("write");
    }

    fn write_cgroup(&self, rel: &str, text: &str) {
        let path = self.cgroup.join(rel);
        std::fs::create_dir_all(path.parent().expect("invariant: parent")).expect("mkdir");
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

    fn set_memory_pressure(&self) {
        let mib = 1_u64 << 20;
        // 1.7 GiB of 2 GiB allowance = 85% (> default 75% pressure threshold).
        self.write_file(
            "self/smaps_rollup",
            &format!(
                "Rss: {} kB\nPss: {} kB\n",
                1750 * mib / 1024,
                1750 * mib / 1024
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

async fn run_engine_with_client<F, Fut>(
    home: &Path,
    metrics: Metrics,
    system: Option<System>,
    clock: Option<Clock>,
    browser_pid: Option<u32>,
    spy: BrowserSpy,
    drive: F,
) where
    F: FnOnce(Client, BrowserSpy) -> Fut,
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

/// Covers: `setting:crawl.browser.page_reuse`
#[test]
fn reused_page_sends_no_setup_commands_and_old_page_id_raises_closed() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        metrics,
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // First request opens one target and runs set-up.
            let first = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            let page1 = first["page_id"].as_str().expect("page1").to_owned();
            let opening_after_1 = work.read(Row::PageOpeningCommands);
            let runner_after_1 = work.read(Row::RunnerRegistrations);
            assert_eq!(spy.created(), 1);
            assert_eq!(runner_after_1, 1);

            // Release the page back to Session s1 as a Spare page.
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": page1, "reuse": true, "healthy": true, "spare_page": "live" }),
                )
                .await;

            // Calls on the released Page ID must immediately raise `closed`.
            let err_id = client
                .start("page.evaluate", &json!({ "page_id": page1, "function": "() => 1" }))
                .await;
            let err_msg = client.answer(err_id).await;
            assert_eq!(
                err_msg["error"]["data"]["code"].as_str(),
                Some("closed"),
                "released Page ID must immediately raise closed: {err_msg}"
            );

            // Second request in the same Session reuses the same target with 0 opening commands.
            let second = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1", "page_reuse": true }),
                )
                .await;
            let page2 = second["page_id"].as_str().expect("page2").to_owned();
            assert_ne!(page1, page2, "reused request gets its own Page ID");
            assert_eq!(spy.created(), 1, "no second target opened on reuse");
            assert_eq!(
                work.read(Row::PageOpeningCommands),
                opening_after_1,
                "reused page sends zero set-up commands"
            );
            assert_eq!(
                work.read(Row::RunnerRegistrations),
                1,
                "Consent prompt runner registers once per target"
            );
            assert_eq!(
                work.read(Row::PageReleaseCommands),
                0,
                "live release without armed scripts or Runtime sends 0 commands"
            );

            // With `page_reuse: false`, releasing closes the page and next open creates a new target.
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": page2, "reuse": false, "healthy": true }),
                )
                .await;
            spy.wait_for_closes(1).await;
            let third = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1", "page_reuse": false }),
                )
                .await;
            let _page3 = third["page_id"].as_str().expect("page3");
            assert_eq!(spy.created(), 2, "page_reuse: false opens a fresh target");
            assert_eq!(work.read(Row::RunnerRegistrations), 2);

            client.close().await;
        },
    ));
}

#[test]
fn unhealthy_states_close_page_instead_of_reusing() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        Metrics::none(),
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // 1. Failed attempt (`healthy: false`) closes instead of becoming Spare.
            let p = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p, "reuse": true, "healthy": false }),
                )
                .await;
            spy.wait_for_closes(1).await;

            // 2. Active hold (raw CDP session) closes instead of becoming Spare.
            let p = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            assert_eq!(spy.created(), 2);
            let _cdp = client
                .call("page.new_cdp_session", &json!({ "page_id": p }))
                .await;
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p, "reuse": true, "healthy": true }),
                )
                .await;
            spy.wait_for_closes(2).await;

            // 3. Download started closes instead of becoming Spare.
            let p = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            assert_eq!(spy.created(), 3);
            spy.inject_event(
                None,
                "Page.downloadWillBegin",
                json!({
                    "frameId": spy.target_id(2),
                    "guid": "dl-1",
                    "url": "http://192.0.2.1/file.bin",
                    "suggestedFilename": "file.bin",
                }),
            );
            cdp_barrier(&mut client, &spy, &p, 2, "dl-barrier").await;
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p, "reuse": true, "healthy": true }),
                )
                .await;
            spy.wait_for_closes(3).await;

            // 4. Open unanswered dialog closes instead of becoming Spare.
            let p = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            assert_eq!(spy.created(), 4);
            let _dlg_sub = client
                .start("page.on_dialog", &json!({ "page_id": p }))
                .await;
            let dlg_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut dismissed = spy.command_count("Page.handleJavaScriptDialog", |_, _| true);
            loop {
                spy.inject_event(
                    None,
                    "Page.javascriptDialogOpening",
                    json!({
                        "url": URL_A,
                        "frameId": spy.target_id(3),
                        "message": "confirm?",
                        "type": "confirm",
                        "hasBrowserHandler": false,
                        "defaultPrompt": "",
                    }),
                );
                let next_dismissed = dismissed + 1;
                let got_dialog = tokio::time::timeout_at(dlg_deadline, async {
                    tokio::select! {
                        _req = client.wait_for_method("dialog.handle") => true,
                        () = spy.wait_for_command_count(
                            "Page.handleJavaScriptDialog",
                            next_dismissed,
                            |_, _| true,
                        ) => false,
                    }
                })
                .await
                .expect("timed out waiting for dialog.handle");
                if got_dialog {
                    break;
                }
                dismissed = spy.command_count("Page.handleJavaScriptDialog", |_, _| true);
                tokio::task::yield_now().await;
            }
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p, "reuse": true, "healthy": true }),
                )
                .await;
            spy.wait_for_closes(4).await;

            // 5. Renderer crash closes instead of becoming Spare.
            let p = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            assert_eq!(spy.created(), 5);
            spy.inject_event(None, "Inspector.targetCrashed", json!({}));
            let crash_wait = client
                .start(
                    "page.wait_for_url",
                    &json!({
                        "page_id": p,
                        "url": { "kind": "glob", "pattern": "**/*#crash-barrier" },
                    }),
                )
                .await;
            let crash_ans =
                tokio::time::timeout(Duration::from_secs(10), client.answer(crash_wait))
                    .await
                    .expect("crashed page wait_for_url answered");
            assert!(
                crash_ans.get("error").is_some(),
                "expected page.wait_for_url to fail after Inspector.targetCrashed: {crash_ans}"
            );
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p, "reuse": true, "healthy": true }),
                )
                .await;
            // Opening next request must create a fresh target (6), never reusing the crashed one.
            let p6 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            assert_eq!(spy.created(), 6, "crashed page was not reused");

            // 6. Open popup attached to p6 closes p6 instead of becoming Spare (#2182 AC2).
            let p6_target = spy.target_id(5);
            let p6_context = spy.context_of_target(5);
            spy.inject_browser_event(
                "Target.attachedToTarget",
                json!({
                    "sessionId": "popup-session-1",
                    "targetInfo": {
                        "targetId": "popup-target-1",
                        "type": "page",
                        "title": "",
                        "url": "about:blank",
                        "attached": true,
                        "canAccessOpener": true,
                        "openerId": p6_target,
                        "browserContextId": p6_context,
                    },
                    "waitingForDebugger": true,
                }),
            );
            spy.wait_for_command("Runtime.runIfWaitingForDebugger", |sid, _| {
                sid == Some("popup-session-1")
            })
            .await;
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p6, "reuse": true, "healthy": true }),
                )
                .await;
            spy.wait_for_closes(5).await;
            assert!(
                spy.closed_target_ids().contains(&p6_target),
                "page with an open popup must close instead of becoming Spare"
            );
            let _p7 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1" }),
                )
                .await;
            assert_eq!(spy.created(), 7, "page with open popup was not reused");

            client.close().await;
        },
    ));
}

#[test]
fn armed_init_script_and_failed_removal_and_route_dialog_cleanup() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        metrics,
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Request 1 arms an init script, a route, and a dialog handler.
            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            let _script_call = client
                .start(
                    "page.add_init_script",
                    &json!({ "page_id": p1, "function": "window.__armed = true;" }),
                )
                .await;
            let route_call = client
                .start(
                    "page.route",
                    &json!({
                        "page_id": p1,
                        "url": { "kind": "glob", "pattern": "**/api/**" },
                    }),
                )
                .await;
            let dlg_call = client
                .start("page.on_dialog", &json!({ "page_id": p1 }))
                .await;
            spy.wait_for_command_count("Page.addScriptToEvaluateOnNewDocument", 1, |_, _| true)
                .await;
            cdp_barrier(&mut client, &spy, &p1, 0, "init-1").await;

            // Release under live: removes the init script via CDP (counted in C7.release_commands)
            // and clears routes/dialogs.
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true, "spare_page": "live" }),
                )
                .await;
            spy.wait_for_command_count("Page.removeScriptToEvaluateOnNewDocument", 1, |_, _| true)
                .await;
            wait_for_work_at_least("PageReleaseCommands", 1, || {
                work.read(Row::PageReleaseCommands)
            })
            .await;
            assert!(
                !spy.commands_of("Page.removeScriptToEvaluateOnNewDocument")
                    .is_empty(),
                "release must remove armed init script via CDP"
            );
            assert!(
                work.read(Row::PageReleaseCommands) >= 1,
                "C7.release_commands must count init script removal"
            );

            // Request 2 reuses the same target (still 1 target created).
            let p2 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            assert_eq!(spy.created(), 1, "reused target after clean script removal");

            // Confirm p1's armed route and dialog subscriptions ended cleanly at release
            // and do NOT intercept a matching request or dialog on reused p2 (#2182 AC2).
            let route_end =
                tokio::time::timeout(Duration::from_secs(10), client.answer(route_call))
                    .await
                    .expect("p1 route subscription ended on release");
            assert!(
                route_end.get("error").is_none(),
                "p1 route subscription ended cleanly: {route_end}"
            );
            let dlg_end = tokio::time::timeout(Duration::from_secs(10), client.answer(dlg_call))
                .await
                .expect("p1 dialog subscription ended on release");
            assert!(
                dlg_end.get("error").is_none(),
                "p1 dialog subscription ended cleanly: {dlg_end}"
            );
            spy.inject_event(
                Some(0),
                "Fetch.requestPaused",
                json!({
                    "requestId": "p2-api-req",
                    "request": {
                        "url": "http://192.0.2.1/api/after-reuse",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "High",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "frameId": spy.target_id(0),
                    "resourceType": "Fetch",
                    "networkId": "p2-api-net",
                }),
            );
            spy.wait_for_command("Fetch.continueRequest", |_, params| {
                params["requestId"].as_str() == Some("p2-api-req")
            })
            .await;
            spy.inject_event(
                Some(0),
                "Page.javascriptDialogOpening",
                json!({
                    "url": URL_B,
                    "frameId": spy.target_id(0),
                    "message": "dialog on p2",
                    "type": "alert",
                    "hasBrowserHandler": false,
                    "defaultPrompt": "",
                }),
            );
            spy.wait_for_command("Page.handleJavaScriptDialog", |_, _| true)
                .await;

            // Now arm a script on p2 and inject a failure on `removeScriptToEvaluateOnNewDocument`.
            let _script2 = client
                .start(
                    "page.add_init_script",
                    &json!({ "page_id": p2, "function": "window.__fail = true;" }),
                )
                .await;
            spy.wait_for_command_count("Page.addScriptToEvaluateOnNewDocument", 2, |_, _| true)
                .await;
            cdp_barrier(&mut client, &spy, &p2, 0, "init-2").await;
            spy.fail_remove_init_script.store(true, Ordering::SeqCst);

            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p2, "reuse": true, "healthy": true, "spare_page": "live" }),
                )
                .await;
            spy.wait_for_closes(1).await;

            // Next request opens a fresh target because removal failed and closed the page.
            let _p3 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1" }),
                )
                .await;
            assert_eq!(spy.created(), 2, "failed init-script removal closed page");

            client.close().await;
        },
    ));
}

/// Covers: `setting:crawl.browser.spare_page`
#[test]
fn live_spare_refuses_self_navigation_and_blank_navigates_to_about_blank() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        metrics,
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // 1. Live mode: self-started main-frame Fetch.requestPaused is refused and closes page.
            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true, "spare_page": "live" }),
                )
                .await;

            // Simulate the idle live document starting a main-frame navigation on its own.
            spy.inject_event(
                Some(0),
                "Fetch.requestPaused",
                json!({
                    "requestId": "self-nav-1",
                    "request": {
                        "url": "http://192.0.2.1/self-redirect",
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "frameId": spy.target_id(0),
                    "resourceType": "Document",
                    "networkId": "self-nav-1",
                }),
            );
            spy.wait_for_closes(1).await;
            assert!(
                spy.commands_of("Fetch.failRequest")
                    .iter()
                    .any(|(_, p)| p["requestId"] == "self-nav-1"),
                "live Spare gate must refuse self-started main-frame navigation"
            );

            // 2. Blank mode: release navigates to `about:blank` and counts 1 in C7.release_commands.
            let p2 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();
            assert_eq!(spy.created(), 2);
            let before_release = work.read(Row::PageReleaseCommands);
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p2, "reuse": true, "healthy": true, "spare_page": "blank" }),
                )
                .await;
            spy.wait_for_command("Page.navigate", |_, p| p["url"] == "about:blank")
                .await;
            wait_for_work_at_least("PageReleaseCommands", before_release + 1, || {
                work.read(Row::PageReleaseCommands)
            })
            .await;
            assert_eq!(
                work.read(Row::PageReleaseCommands) - before_release,
                1,
                "blank release sends 1 command (Page.navigate about:blank)"
            );
            assert!(
                spy.commands_of("Page.navigate")
                    .iter()
                    .any(|(_, p)| p["url"] == "about:blank"),
                "blank release navigated to about:blank"
            );

            // Next request reuses p2's target cleanly.
            let _p3 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1" }),
                )
                .await;
            assert_eq!(spy.created(), 2, "blank Spare page reused");

            client.close().await;
        },
    ));
    let reasons = spare_close_reasons(home.path(), RUN);
    assert!(
        reasons.iter().any(|r| r == "self_navigation"),
        "expected self_navigation reason in trace: {reasons:?}"
    );
}

/// Covers: `setting:crawl.browser.spare_page_idle`
#[test]
fn idle_timeout_closes_at_30s_on_paused_clock_and_never_when_unset() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .expect("runtime");
    rt.block_on(async {
        let clock = Clock::paused(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000));
        run_engine_with_client(
            home.path(),
            Metrics::none(),
            None,
            Some(clock),
            None,
            spy,
            |mut client, spy| async move {
                let mut clock_hold = goodfetch_test_support::HeldClock::acquire();
                client.start_run(base_settings()).await;

                // Release with 30 s idle timeout on paused clock.
                let p1 = client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                    )
                    .await["page_id"]
                    .as_str()
                    .expect("id")
                    .to_owned();
                client
                    .call(
                        "test.release_pool_page",
                        &json!({ "page_id": p1, "reuse": true, "healthy": true, "idle_ms": 30_000 }),
                    )
                    .await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                // Advance 29 s: Spare page must still be open.
                clock_hold.advance(Duration::from_secs(29)).await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(spy.closed(), 0, "must not close before idle_ms");

                // Advance past 30 s: Spare page closes with `idle_timeout`.
                clock_hold.advance(Duration::from_secs(2)).await;
                spy.wait_for_closes(1).await;

                // Release with idle timeout unset (`null`): must stay open.
                let p2 = client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1" }),
                    )
                    .await["page_id"]
                    .as_str()
                    .expect("id")
                    .to_owned();
                assert_eq!(spy.created(), 2);
                client
                    .call(
                        "test.release_pool_page",
                        &json!({ "page_id": p2, "reuse": true, "healthy": true, "idle_ms": Value::Null }),
                    )
                    .await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                clock_hold.advance(Duration::from_secs(3_600)).await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                assert_eq!(spy.closed(), 1, "unset idle timeout never closes Spare page");

                let _p3 = client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1" }),
                    )
                    .await;
                assert_eq!(spy.created(), 2, "unset-idle Spare page was reused");

                client.close().await;
                clock_hold.finish().await;
            },
        )
        .await;
    });
    let reasons = spare_close_reasons(home.path(), RUN);
    assert!(
        reasons.iter().any(|r| r == "idle_timeout"),
        "expected idle_timeout in trace: {reasons:?}"
    );
}

#[test]
fn release_work_runs_off_attempt_return_path_and_next_request_waits_for_it() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        Metrics::none(),
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("id")
                .to_owned();

            // Hold the `Page.navigate` answer for `about:blank` during release.
            *spy.hold_method.lock().expect("lock") = Some("Page.navigate".to_owned());

            // `release` must return immediately without waiting for `Page.navigate`.
            tokio::time::timeout(
                Duration::from_secs(10),
                client.call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true, "spare_page": "blank" }),
                ),
            )
            .await
            .expect("release must return off the request path");

            tokio::time::timeout(Duration::from_secs(10), spy.wait_for_hold_arrived())
                .await
                .expect("background release task sent Page.navigate");

            // Next request on the same Session starts and waits for release work to finish.
            let next_id = client
                .start(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1" }),
                )
                .await;
            let early =
                tokio::time::timeout(Duration::from_millis(80), client.answer(next_id)).await;
            assert!(
                early.is_err(),
                "next request must wait for in-flight release work"
            );

            // Clear hold so `about:blank` and next navigation answer cleanly.
            *spy.hold_method.lock().expect("lock") = None;
            spy.release_hold();
            let answered = tokio::time::timeout(Duration::from_secs(10), client.answer(next_id))
                .await
                .expect("next request completes once release finishes");
            assert!(answered.get("error").is_none(), "next open failed: {answered}");
            assert_eq!(spy.created(), 1, "reused the same target after waiting");

            client.close().await;
        },
    ));
}

#[test]
fn concurrent_session_holds_two_spare_pages_and_reuses_newest_lifo() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        Metrics::none(),
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Open two pages concurrently in the same Session.
            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p1")
                .to_owned();
            let p2 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p2")
                .to_owned();
            assert_eq!(spy.created(), 2);

            // Release p1 first, then p2 -> p2 is newest (LIFO top).
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true }),
                )
                .await;
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p2, "reuse": true, "healthy": true }),
                )
                .await;
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            assert_eq!(spy.closed(), 0, "both Spare pages stay open");

            // Next request in s1 must navigate on p2's session (`page-session-2`, LIFO).
            let before_navs = spy.commands_of("Page.navigate").len();
            let _p3 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1" }),
                )
                .await;
            assert_eq!(spy.created(), 2, "reused without creating target 3");
            let navs = spy.commands_of("Page.navigate");
            let last_nav_session = navs[before_navs].0.as_deref();
            // Target 1 had session-2 (after bg identity target's session-1) or session-1;
            // verify the session used for URL_C matches the session used for URL_B (p2), not URL_A (p1).
            let session_a = navs
                .iter()
                .find(|(_, p)| p["url"] == URL_A)
                .and_then(|(s, _)| s.as_deref());
            let session_b = navs
                .iter()
                .find(|(_, p)| p["url"] == URL_B)
                .and_then(|(s, _)| s.as_deref());
            assert_ne!(session_a, session_b);
            assert_eq!(
                last_nav_session, session_b,
                "next request must reuse the most recently released Spare page (LIFO)"
            );

            // Retire the Session: the remaining Spare page closes with `session_retired`.
            client
                .call(
                    "test.retire_pool_session",
                    &json!({ "run_id": RUN, "pooled": "s1" }),
                )
                .await;
            client.close().await;
        },
    ));
    let reasons = spare_close_reasons(home.path(), RUN);
    assert!(
        reasons.iter().any(|r| r == "session_retired"),
        "expected session_retired in trace: {reasons:?}"
    );
}

#[test]
fn console_listener_sends_runtime_disable_on_page_and_oop_iframe_and_failed_disable_closes_page() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        metrics,
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Open p1 and arm `page.on("console")` (which sends `Runtime.enable`).
            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p1")
                .to_owned();
            let _console_sub = client
                .start("page.on", &json!({ "page_id": p1, "event": "console" }))
                .await;
            spy.wait_for_command_count("Runtime.enable", 1, |_, _| true)
                .await;
            cdp_barrier(&mut client, &spy, &p1, 0, "console-1").await;

            // Attach an out-of-process iframe target so `Runtime` is enabled on both page & iframe.
            spy.inject_event(
                Some(0),
                "Target.attachedToTarget",
                json!({
                    "sessionId": "oop-iframe-session-1",
                    "targetInfo": {
                        "targetId": "oop-iframe-target-1",
                        "type": "iframe",
                        "title": "",
                        "url": "http://192.0.2.1/frame",
                        "attached": true,
                        "canAccessOpener": false,
                    },
                    "waitingForDebugger": true,
                }),
            );
            spy.wait_for_command("Runtime.enable", |sid, _| {
                sid == Some("oop-iframe-session-1")
            })
            .await;
            spy.wait_for_command("Runtime.runIfWaitingForDebugger", |sid, _| {
                sid == Some("oop-iframe-session-1")
            })
            .await;
            cdp_barrier(&mut client, &spy, &p1, 0, "oop-iframe-1").await;

            let before_release = work.read(Row::PageReleaseCommands);
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true, "spare_page": "live" }),
                )
                .await;
            spy.wait_for_command_count("Runtime.disable", 2, |_, _| true)
                .await;
            spy.wait_for_command("Runtime.disable", |sid, _| {
                sid == Some("oop-iframe-session-1")
            })
            .await;
            wait_for_work_at_least("PageReleaseCommands", before_release + 2, || {
                work.read(Row::PageReleaseCommands)
            })
            .await;

            let disables = spy.commands_of("Runtime.disable");
            assert!(
                disables.len() >= 2,
                "expected Runtime.disable on both page and OOP iframe, got {disables:?}"
            );
            assert!(
                disables
                    .iter()
                    .any(|(s, _)| s.as_deref() == Some("oop-iframe-session-1")),
                "expected Runtime.disable on OOP iframe session: {disables:?}"
            );
            assert_eq!(
                work.read(Row::PageReleaseCommands) - before_release,
                disables.len() as u64,
                "C7.release_commands counts Runtime.disable commands"
            );

            // Request 2 reuses the same target.
            let p2 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p2")
                .to_owned();
            assert_eq!(spy.created(), 1, "page reused after Runtime.disable");

            // Now arm `page.on("page_error")` on p2 and inject `Runtime.disable` failure.
            let enables_before = spy.command_count("Runtime.enable", |_, _| true);
            let _err_sub = client
                .start("page.on", &json!({ "page_id": p2, "event": "page_error" }))
                .await;
            spy.wait_for_command_count("Runtime.enable", enables_before + 1, |_, _| true)
                .await;
            cdp_barrier(&mut client, &spy, &p2, 0, "page-error-2").await;
            spy.fail_runtime_disable.store(true, Ordering::SeqCst);
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p2, "reuse": true, "healthy": true, "spare_page": "live" }),
                )
                .await;
            spy.wait_for_closes(1).await;

            let _p3 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "s1" }),
                )
                .await;
            assert_eq!(spy.created(), 2, "failed Runtime.disable closed the page");

            client.close().await;
        },
    ));
}

#[test]
fn recycled_browser_holding_spare_page_closes_it_and_drains() {
    let env = TestEnv::new();
    env.user_configuration("governor.sample_interval = 25\n");
    let fake_proc = FakeProc::new(999_991);
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_991),
        spy,
        |mut client, spy| async move {
            let mut settings = base_settings();
            settings.insert(
                "governor".to_owned(),
                json!({ "browser": { "memory_cap": 100 * (1_u64 << 20) } }),
            );
            client.start_run(settings).await;

            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s1" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p1")
                .to_owned();
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true }),
                )
                .await;
            wait_for_system_info(&mut client, 1, |_| true).await;
            assert_eq!(spy.closed(), 0);

            // Grow browser PSS above 100 MiB memory_cap -> pool marks browser Retiring ->
            // watch_spares immediately closes the Spare page with `browser_recycled` so the browser drains.
            fake_proc.set_browser_pss_mib(200);
            spy.wait_for_closes(1).await;

            client.close().await;
        },
    ));
    let reasons = spare_close_reasons(env.home(), RUN);
    assert!(
        reasons.iter().any(|r| r == "browser_recycled"),
        "expected browser_recycled in trace: {reasons:?}"
    );
}

#[test]
fn governor_intra_run_waiting_session_evicts_oldest_spare_page() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 1\ngovernor.browser_page.ceiling = 1\ngovernor.sample_interval = 25\n",
    );
    let fake_proc = FakeProc::new(999_992);
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_992),
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Session A opens and releases its page into Spare (holding the Run's 1 permit).
            let p_a = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "session-a" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p_a")
                .to_owned();
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p_a, "reuse": true, "healthy": true }),
                )
                .await;
            wait_for_system_info(&mut client, 1, |_| true).await;
            assert_eq!(spy.closed(), 0);

            // Session B asks to open a page -> evicts Session A's Spare page and gets its place.
            let p_b = tokio::time::timeout(
                Duration::from_secs(10),
                client.call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "session-b" }),
                ),
            )
            .await
            .expect("Session B gets place after evicting Session A's Spare page");
            assert!(p_b["page_id"].as_str().is_some());
            assert_eq!(spy.closed(), 1, "Session A's Spare page closed");

            client.close().await;
        },
    ));
    let reasons = spare_close_reasons(env.home(), RUN);
    assert!(
        reasons.iter().any(|r| r == "session_waited"),
        "expected session_waited in trace: {reasons:?}"
    );
}

#[test]
fn a_popup_over_the_share_evicts_a_spare_page_and_frees_its_place_on_close() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 2\ngovernor.browser_page.ceiling = 2\ngovernor.sample_interval = 25\n",
    );
    let fake_proc = FakeProc::new(999_993);
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_993),
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Session A's page goes Spare, Session B's stays open: both places held.
            let p_a = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "session-a" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p_a")
                .to_owned();
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p_a, "reuse": true, "healthy": true }),
                )
                .await;
            let _p_b = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "session-b" }),
                )
                .await;
            assert_eq!(spy.created(), 2);
            wait_for_system_info(&mut client, 1, |_| true).await;
            assert_eq!(spy.closed(), 0);

            // Session B's page opens a popup over the share: the Spare page gives its place.
            spy.inject_browser_event(
                "Target.attachedToTarget",
                json!({
                    "sessionId": "popup-session-1",
                    "targetInfo": {
                        "targetId": "popup-target-1",
                        "type": "page",
                        "title": "",
                        "url": "about:blank",
                        "attached": true,
                        "canAccessOpener": true,
                        "openerId": spy.target_id(1),
                        "browserContextId": spy.context_of_target(1),
                    },
                    "waitingForDebugger": true,
                }),
            );
            spy.wait_for_command("Runtime.runIfWaitingForDebugger", |sid, _| {
                sid == Some("popup-session-1")
            })
            .await;
            spy.wait_for_closes(1).await;
            assert_eq!(spy.closed_target_ids(), vec![spy.target_id(0)]);

            // The popup closing frees its place: Session C opens with no Spare left to evict.
            // Its end is known only after the 2 s window that tells a lone
            // target's close from a browser quit, so the wait leaves room past it.
            spy.inject_browser_event(
                "Target.detachedFromTarget",
                json!({ "sessionId": "popup-session-1", "targetId": "popup-target-1" }),
            );
            let p_c = tokio::time::timeout(
                Duration::from_secs(15),
                client.call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_C, "pooled": "session-c" }),
                ),
            )
            .await
            .expect("Session C gets the place the closed popup freed");
            assert!(p_c["page_id"].as_str().is_some());
            // Closing the popup's own target as it goes is the engine's to do.
            let closed_pages: Vec<String> = spy
                .closed_target_ids()
                .into_iter()
                .filter(|target| target != "popup-target-1")
                .collect();
            assert_eq!(
                (spy.created(), closed_pages),
                (3, vec![spy.target_id(0)]),
                "only the Spare page closed"
            );

            client.close().await;
        },
    ));
    let reasons = spare_close_reasons(env.home(), RUN);
    assert_eq!(reasons, vec!["session_waited".to_owned()]);
}

#[test]
fn governor_two_runs_four_places_fair_share_and_remaining_spares_reused() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 4\ngovernor.browser_page.ceiling = 4\ngovernor.sample_interval = 25\n",
    );
    let fake_proc = FakeProc::new(999_993);
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        env.home(),
        metrics,
        Some(fake_proc.system()),
        None,
        Some(999_993),
        spy,
        |mut client, spy| async move {
            let run_a = "run-a";
            let run_b = "run-b";
            hello_and_start_runs(&mut client, &[run_a, run_b]).await;

            // Run A opens 4 pages and releases all 4 as Spare pages.
            let mut a_pages = Vec::new();
            for i in 0..4 {
                let p = client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": run_a, "url": URL_A, "pooled": format!("a-{i}") }),
                    )
                    .await["page_id"]
                    .as_str()
                    .expect("page")
                    .to_owned();
                a_pages.push(p);
            }
            for p in &a_pages {
                client
                    .call(
                        "test.release_pool_page",
                        &json!({ "page_id": p, "reuse": true, "healthy": true }),
                    )
                    .await;
            }
            wait_for_system_info(&mut client, 1, |_| true).await;
            assert_eq!(spy.created(), 4);
            assert_eq!(spy.closed(), 0);

            // Run B opens 2 pages one after the other -> takes 2 places from Run A's oldest Spares.
            let _b1 = tokio::time::timeout(
                Duration::from_secs(10),
                client.call(
                    "test.open_pool_page",
                    &json!({ "run_id": run_b, "url": URL_B, "pooled": "b-0" }),
                ),
            )
            .await
            .expect("B1 admitted");
            let _b2 = tokio::time::timeout(
                Duration::from_secs(10),
                client.call(
                    "test.open_pool_page",
                    &json!({ "run_id": run_b, "url": URL_B, "pooled": "b-1" }),
                ),
            )
            .await
            .expect("B2 admitted");
            assert_eq!(spy.closed(), 2, "exactly 2 of Run A's Spare pages closed");

            // A third page of B must wait (Run A holds its 2 remaining Spare pages as its fair share).
            let b3_id = client
                .start(
                    "test.open_pool_page",
                    &json!({ "run_id": run_b, "url": URL_B, "pooled": "b-2" }),
                )
                .await;
            wait_for_system_info(&mut client, 2, |_| true).await;
            let b3_early =
                tokio::time::timeout(Duration::from_millis(120), client.answer(b3_id)).await;
            assert!(b3_early.is_err(), "B's third page must wait");
            assert_eq!(spy.closed(), 2, "Run A's remaining 2 Spare pages stay open");

            // Run A's two remaining Spare pages (a-2, a-3) serve Run A's next 2 requests with 0 opening commands.
            let opening_before = work.read(Row::PageOpeningCommands);
            let mut reused_a = Vec::new();
            for i in [2, 3] {
                let p =
                    tokio::time::timeout(
                        Duration::from_secs(10),
                        client.call(
                            "test.open_pool_page",
                            &json!({ "run_id": run_a, "url": URL_C, "pooled": format!("a-{i}") }),
                        ),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("a-{i} reuse timed out (closed={})", spy.closed()))
                        ["page_id"]
                        .as_str()
                        .expect("reused page_id")
                        .to_owned();
                reused_a.push(p);
            }
            assert_eq!(
                work.read(Row::PageOpeningCommands),
                opening_before,
                "Run A's remaining 2 Spare pages served with zero set-up commands"
            );

            // Now close a-2 (so B's waiting 3rd page gets that place) and release a-3 as 1 Spare.
            // Run B now holds 3 in-use and asks for a 4th: Run A's 1 Spare (below fair share 2) stays open.
            client
                .call("test.close_pool_page", &json!({ "page_id": reused_a[0] }))
                .await;
            let b3_res = tokio::time::timeout(Duration::from_secs(10), client.answer(b3_id))
                .await
                .expect("B3 admitted once a-2 closed");
            assert!(b3_res.get("error").is_none(), "B3 opened: {b3_res}");
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": reused_a[1], "reuse": true, "healthy": true }),
                )
                .await;
            wait_for_system_info(&mut client, 1, |_| true).await;
            let closed_before_b4 = spy.closed();
            let b4_id = client
                .start(
                    "test.open_pool_page",
                    &json!({ "run_id": run_b, "url": URL_B, "pooled": "b-3" }),
                )
                .await;
            wait_for_system_info(&mut client, 2, |_| true).await;
            let b4_early =
                tokio::time::timeout(Duration::from_millis(120), client.answer(b4_id)).await;
            assert!(
                b4_early.is_err(),
                "B's 4th page must wait while A holds 1 Spare"
            );
            assert_eq!(
                spy.closed(),
                closed_before_b4,
                "Run A's 1 Spare stays open when Run B holds 3 and waits for a 4th"
            );

            // Run A's next request on `a-3` is served by that kept Spare page (#2182 AC5 bullet 3).
            let created_before_a3_reuse = spy.created();
            let opening_before_a3_reuse = work.read(Row::PageOpeningCommands);
            let a3_reused = tokio::time::timeout(
                Duration::from_secs(10),
                client.call(
                    "test.open_pool_page",
                    &json!({ "run_id": run_a, "url": URL_A, "pooled": "a-3" }),
                ),
            )
            .await
            .expect("Run A's kept Spare serves its next request");
            assert!(
                a3_reused["page_id"].is_string(),
                "expected reused page_id: {a3_reused}"
            );
            assert_eq!(
                spy.created(),
                created_before_a3_reuse,
                "Run A's 1 Spare served its next request without creating a target"
            );
            assert_eq!(
                work.read(Row::PageOpeningCommands),
                opening_before_a3_reuse,
                "Run A's 1 Spare served with zero opening commands"
            );

            tokio::time::timeout(
                Duration::from_secs(10),
                client.call("run.stop", &json!({ "run_id": run_b })),
            )
            .await
            .expect("run_b stop timed out");
            let _ = tokio::time::timeout(Duration::from_secs(10), client.answer(b4_id))
                .await
                .expect("b4 answer after run_b stop timed out");
            tokio::time::timeout(
                Duration::from_secs(10),
                client.call("run.stop", &json!({ "run_id": run_a })),
            )
            .await
            .expect("run_a stop timed out");
            tokio::time::timeout(Duration::from_secs(10), client.close())
                .await
                .expect("client.close timed out");
        },
    ));
    let reasons = spare_close_reasons(env.home(), "run-a");
    assert_eq!(
        reasons.iter().filter(|r| r.as_str() == "other_run").count(),
        2,
        "expected 2 other_run closes for run-a: {reasons:?}"
    );
}

#[test]
fn governor_two_runs_in_use_protected_and_one_place_alternates() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 1\ngovernor.browser_page.ceiling = 1\ngovernor.sample_interval = 25\n",
    );
    let fake_proc = FakeProc::new(999_994);
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_994),
        spy,
        |mut client, spy| async move {
            hello_and_start_runs(&mut client, &["run-a", "run-b"]).await;

            // Run A holds the 1 page IN USE while Run B asks for a page.
            let p_a1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": "run-a", "url": URL_A, "pooled": "a" }),
                )
                .await["page_id"]
                .as_str()
                .expect("a1")
                .to_owned();
            let b_req = client
                .start(
                    "test.open_pool_page",
                    &json!({ "run_id": "run-b", "url": URL_B, "pooled": "b" }),
                )
                .await;
            wait_for_system_info(&mut client, 2, |_| true).await;
            assert_eq!(
                spy.closed(),
                0,
                "an in-use page of Run A must never close while its handler runs"
            );

            // When Run A releases its page, it closes immediately instead of becoming Spare,
            // and Run B gets the place!
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p_a1, "reuse": true, "healthy": true }),
                )
                .await;
            let run_b_page = tokio::time::timeout(Duration::from_secs(10), client.answer(b_req))
                .await
                .expect("Run B admitted once Run A released")["result"]["page_id"]
                .as_str()
                .expect("b1")
                .to_owned();
            assert_eq!(spy.closed(), 1);

            // Now Run A asks for its next request while Run B holds the place;
            // releasing B gives the place back to A!
            let a_req = client
                .start(
                    "test.open_pool_page",
                    &json!({ "run_id": "run-a", "url": URL_C, "pooled": "a" }),
                )
                .await;
            wait_for_system_info(&mut client, 2, |_| true).await;
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": run_b_page, "reuse": true, "healthy": true }),
                )
                .await;
            let a2 = tokio::time::timeout(Duration::from_secs(10), client.answer(a_req))
                .await
                .expect("Run A admitted once Run B released");
            assert!(a2.get("error").is_none());

            client.close().await;
        },
    ));
}

#[test]
fn governor_three_runs_six_places_and_fair_share_with_one_spare() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 6\ngovernor.browser_page.ceiling = 6\ngovernor.sample_interval = 25\n",
    );
    let fake_proc = FakeProc::new(999_995);
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_995),
        spy,
        |mut client, spy| async move {
            hello_and_start_runs(&mut client, &["run-x", "run-y", "run-z"]).await;
            // X holds 3 pages in use; Y holds 3 Spare pages.
            for i in 0..3 {
                client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": "run-x", "url": URL_A, "pooled": format!("x-{i}") }),
                    )
                    .await;
            }
            let mut y_pages = Vec::new();
            for i in 0..3 {
                let p = client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": "run-y", "url": URL_A, "pooled": format!("y-{i}") }),
                    )
                    .await["page_id"]
                    .as_str()
                    .expect("y")
                    .to_owned();
                y_pages.push(p);
            }
            for p in &y_pages {
                client
                    .call(
                        "test.release_pool_page",
                        &json!({ "page_id": p, "reuse": true, "healthy": true }),
                    )
                    .await;
            }
            wait_for_system_info(&mut client, 1, |_| true).await;

            // X waits for a 4th page: X already has 3 (>= fair share 3), so Y keeps its 3 Spares.
            let x4 = client
                .start(
                    "test.open_pool_page",
                    &json!({ "run_id": "run-x", "url": URL_B, "pooled": "x-3" }),
                )
                .await;
            wait_for_system_info(&mut client, 2, |_| true).await;
            assert_eq!(
                spy.closed(),
                0,
                "Y keeps its 3 Spares while X already holds 3"
            );

            // Z opens a page: Y owes 1 (3 > fair share 2), so exactly 1 of Y closes, Z opens, X still waits.
            let z1 = tokio::time::timeout(
                Duration::from_secs(10),
                client.call(
                    "test.open_pool_page",
                    &json!({ "run_id": "run-z", "url": URL_C, "pooled": "z-0" }),
                ),
            )
            .await
            .expect("Z opens after 1 Spare of Y closes");
            assert!(z1["page_id"].as_str().is_some());
            assert_eq!(spy.closed(), 1, "exactly 1 page of Y closed for Z");
            let x4_still_waiting =
                tokio::time::timeout(Duration::from_millis(100), client.answer(x4)).await;
            assert!(
                x4_still_waiting.is_err(),
                "X must still wait for its 4th page"
            );

            client.close().await;
        },
    ));
}

#[test]
fn governor_memory_pressure_closes_all_spares_while_cpu_lowered_count_closes_excess() {
    let env = TestEnv::new();
    env.user_configuration(
        "governor.browser_page.floor = 1\ngovernor.browser_page.ceiling = 4\ngovernor.sample_interval = 200\n",
    );
    let fake_proc = FakeProc::new(999_996);
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        env.home(),
        Metrics::none(),
        Some(fake_proc.system()),
        None,
        Some(999_996),
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Open and release 4 Spare pages.
            let mut pages = Vec::new();
            for i in 0..4 {
                let p = client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": RUN, "url": URL_A, "pooled": format!("s-{i}") }),
                    )
                    .await["page_id"]
                    .as_str()
                    .expect("p")
                    .to_owned();
                pages.push(p);
            }
            for p in &pages {
                client
                    .call(
                        "test.release_pool_page",
                        &json!({ "page_id": p, "reuse": true, "healthy": true }),
                    )
                    .await;
            }
            wait_for_system_info(&mut client, 1, |_| true).await;
            assert_eq!(spy.closed(), 0);

            // Trigger CPU pressure by raising engine CPU ticks sharply (target drops from 4 -> 2
            // without memory pressure): Spare pages close oldest-first down to the lowered target,
            // NOT all 4.
            fake_proc.set_cpu_ticks(50_000);
            spy.wait_for_closes(2).await;
            wait_for_system_info(&mut client, 1, |_| true).await;
            let closed_under_cpu = spy.closed();
            assert_eq!(
                closed_under_cpu, 2,
                "CPU pressure lowered target 4->2 and closed exactly 2 oldest Spares (closed={closed_under_cpu})"
            );

            // Now trigger memory pressure: EVERY remaining Spare page closes (`memory_pressure`)!
            fake_proc.set_memory_pressure();
            spy.wait_for_closes(4).await;

            client.close().await;
        },
    ));
    let reasons = spare_close_reasons(env.home(), RUN);
    assert!(
        reasons.iter().any(|r| r == "lowered_count"),
        "expected lowered_count in trace: {reasons:?}"
    );
    assert!(
        reasons.iter().any(|r| r == "memory_pressure"),
        "expected memory_pressure in trace: {reasons:?}"
    );
}

/// Real Chromium Proving-ground verification for the owner's 2026-11-10
/// decision on `#2182`: after a handler listens to `page.on("console")` (which
/// sends `Runtime.enable`) and releases the page under `live` (which sends
/// `Runtime.disable`), a subsequent request reusing that SAME Chromium target
/// sees `Error.prepareStackTrace` NOT invoked by `console.debug(new Error())`,
/// reading identically to a page where `Runtime` was never enabled.
#[test]
fn real_chromium_runtime_disable_at_release_reads_like_never_enabled() {
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async move {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("browser cache with Chrome for Testing");
        let chrome = chrome_for_testing(&cache);
        let proving_ground = ProvingGround::start(&env, 720).expect("the Proving ground starts");
        let layout = HomeLayout::of(env.home());
        std::fs::create_dir_all(layout.per_major()).expect("per_major");
        std::fs::write(
            layout.operator_policy(),
            "version = \"0.1\"\n\n[settings.security]\nbrowser_sandbox = false\n",
        )
        .expect("operator_policy");
        env.user_configuration(&format!(
            "browser.executable_path = {:?}\n",
            chrome.display().to_string()
        ));
        let metrics = Metrics::none();
        let work = metrics.counted_work().clone();
        let eng = engine(metrics, Launcher::Executable);
        let (network, dialer) = transport::in_memory();
        let resolve: Map<String, Value> = proving_ground
            .description()
            .resolve
            .iter()
            .map(|(host, address)| (host.clone(), json!([address])))
            .collect();
        let probe_url = proving_ground.url("2.navigation.test", "/");
        let probe_fn = r"() => {
            let detected = false;
            const err = new Error('probe');
            const orig = Error.prepareStackTrace;
            Error.prepareStackTrace = () => { detected = true; return 'x'; };
            console.debug(err);
            Error.prepareStackTrace = orig;
            return detected ? 'DETECTED' : 'CLEAN';
        }";

        let client_fut = async {
            let mut client = Client::connected(&dialer).await;
            let mut settings = Map::new();
            settings.insert(
                "egress".to_owned(),
                json!({ "private_ranges": resolve.keys().collect::<Vec<_>>() }),
            );
            settings.insert("network".to_owned(), json!({ "resolve": resolve }));
            client.start_run(settings).await;

            // Request 1: fresh page with Runtime never enabled reads "CLEAN".
            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": probe_url, "pooled": "real-s1", "page_reuse": true }),
                )
                .await["page_id"]
                .as_str()
                .expect("p1")
                .to_owned();
            let before_enable = client
                .call(
                    "page.evaluate",
                    &json!({ "page_id": p1, "function": probe_fn }),
                )
                .await;
            assert_eq!(
                before_enable["value"].as_str(),
                Some("CLEAN"),
                "baseline: when Runtime was never enabled, Error.prepareStackTrace is not invoked"
            );

            // Arm `page.on("console")` (enables Runtime): probe now reads "DETECTED".
            let _console_sub = client
                .start("page.on", &json!({ "page_id": p1, "event": "console" }))
                .await;
            let detect_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            loop {
                let while_enabled = client
                    .call(
                        "page.evaluate",
                        &json!({ "page_id": p1, "function": probe_fn }),
                    )
                    .await;
                if while_enabled["value"].as_str() == Some("DETECTED") {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < detect_deadline,
                    "sanity check: while Runtime is enabled, Error.prepareStackTrace probe fires (last={while_enabled})"
                );
                tokio::task::yield_now().await;
            }

            // Release under `live`: sends `Runtime.disable` (counted in C7.release_commands).
            let opening_before = work.read(Row::PageOpeningCommands);
            let release_before = work.read(Row::PageReleaseCommands);
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true, "spare_page": "live" }),
                )
                .await;

            // Request 2 reuses the SAME Chromium target (0 opening commands!) and reloads the probe URL.
            let p2 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": probe_url, "pooled": "real-s1", "page_reuse": true }),
                )
                .await["page_id"]
                .as_str()
                .expect("p2")
                .to_owned();
            assert_eq!(
                work.read(Row::PageOpeningCommands),
                opening_before,
                "Request 2 reused the exact same Chromium target"
            );
            assert!(
                work.read(Row::PageReleaseCommands) > release_before,
                "Runtime.disable counted in C7.release_commands"
            );
            let after_disable = client
                .call(
                    "page.evaluate",
                    &json!({ "page_id": p2, "function": probe_fn }),
                )
                .await;
            assert_eq!(
                after_disable["value"].as_str(),
                Some("CLEAN"),
                "after Runtime.disable at release, reused page must read identically to Runtime never enabled"
            );

            client.close().await;
        };

        let deps = dependencies(env.home());
        let (engine_ended, ()) = tokio::join!(
            eng.run_attached(Network::InMemory(network), deps),
            client_fut,
        );
        engine_ended.expect("real Chromium engine run cleanly");
        drop(proving_ground);
    });
}

#[test]
fn route_failure_from_earlier_handler_clears_before_reused_page_first_call() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        Metrics::none(),
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            // Handler A opens p1 and arms a route handler.
            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s-route-fail" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p1")
                .to_owned();
            let route_call = client
                .start(
                    "page.route",
                    &json!({
                        "page_id": p1,
                        "url": { "kind": "glob", "pattern": "**/api/**" },
                    }),
                )
                .await;

            // Trigger a matching request on p1 and fail the route handler so a
            // `page_handler_failed` failure stays queued on p1's interception.
            let route_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            let mut attempt = 0_u64;
            let handle_req = loop {
                attempt += 1;
                let req_id = format!("a-fail-req-{attempt}");
                let net_id = format!("a-fail-net-{attempt}");
                spy.inject_event(
                    Some(0),
                    "Fetch.requestPaused",
                    json!({
                        "requestId": req_id,
                        "request": {
                            "url": "http://192.0.2.1/api/boom",
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "High",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "frameId": spy.target_id(0),
                        "resourceType": "Fetch",
                        "networkId": net_id,
                    }),
                );
                let maybe_handle = tokio::time::timeout_at(route_deadline, async {
                    tokio::select! {
                        req = client.wait_for_method("route.handle") => Some(req),
                        () = spy.wait_for_command("Fetch.continueRequest", |_, params| {
                            params["requestId"].as_str() == Some(req_id.as_str())
                        }) => None,
                    }
                })
                .await
                .expect("engine invoked route.handle for handler A");
                if let Some(req) = maybe_handle {
                    break req;
                }
                tokio::task::yield_now().await;
            };
            client
                .write(&json!({
                    "jsonrpc": "2.0",
                    "id": handle_req["id"],
                    "error": { "code": -32000, "message": "handler A failed" },
                }))
                .await;
            let route_ans =
                tokio::time::timeout(Duration::from_secs(10), client.answer(route_call))
                    .await
                    .expect("page.route ends with handler A failure");
            assert_eq!(
                route_ans["error"]["data"]["code"].as_str(),
                Some("page_handler_failed"),
                "handler A route failure recorded: {route_ans}"
            );

            // Release p1 without making another call on p1 (failure was left pending).
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true, "spare_page": "live" }),
                )
                .await;

            // Handler B reuses the same target; its FIRST call must succeed (#2182 AC2).
            let p2 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s-route-fail" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p2")
                .to_owned();
            assert_eq!(spy.created(), 1, "handler B reused handler A's target");
            let formats_id = client
                .start(
                    "page.formats",
                    &json!({ "page_id": p2, "formats": { "links": true } }),
                )
                .await;
            let formats_ans =
                tokio::time::timeout(Duration::from_secs(10), client.answer(formats_id))
                    .await
                    .expect("handler B first call answered");
            assert!(
                formats_ans.get("error").is_none(),
                "handler A's route failure must not leak to handler B's first call: {formats_ans}"
            );

            client.close().await;
        },
    ));
}

#[test]
fn cancelling_spare_reuse_while_awaiting_release_closes_target() {
    let home = tempfile::tempdir().expect("tempdir");
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        Metrics::none(),
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            let p1 = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s-cancel" }),
                )
                .await["page_id"]
                .as_str()
                .expect("p1")
                .to_owned();
            assert_eq!(spy.created(), 1);

            // Hold `Page.navigate` (to `about:blank`) during release so p2 pops the
            // Spare page and blocks awaiting `ready`.
            *spy.hold_method.lock().expect("invariant: spy lock") =
                Some("Page.navigate".to_owned());
            client
                .call(
                    "test.release_pool_page",
                    &json!({ "page_id": p1, "reuse": true, "healthy": true, "spare_page": "blank" }),
                )
                .await;
            tokio::time::timeout(Duration::from_secs(10), spy.wait_for_hold_arrived())
                .await
                .expect("release task reached held Page.navigate");

            // Start p2 (pops Spare and awaits `ready`), then cancel it.
            let p2_call = client
                .start(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s-cancel" }),
                )
                .await;
            alive_tasks_roundtrip(&mut client).await;
            client
                .write(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancel",
                    "params": { "id": p2_call },
                }))
                .await;
            let ans = tokio::time::timeout(Duration::from_secs(10), client.answer(p2_call))
                .await
                .expect("cancelled open_pool_page answered");
            assert!(
                ans.get("error").is_some(),
                "cancelled open_pool_page returned error: {ans}"
            );

            // Release the held `Page.navigate` and verify the Spare page's target
            // closed cleanly instead of leaking.
            spy.release_hold();
            spy.wait_for_closes(1).await;

            client.close().await;
        },
    ));
}

#[test]
fn spare_close_emits_debug_log_with_reason_and_ids() {
    let (subscriber, captured) =
        capturing(&[("goodfetch_page::sessions::spare", tracing::Level::DEBUG)]);
    tracing::subscriber::with_default(subscriber, || {
        let home = tempfile::tempdir().expect("tempdir");
        let spy = BrowserSpy::default();
        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(run_engine_with_client(
            home.path(),
            Metrics::none(),
            None,
            None,
            None,
            spy,
            |mut client, _spy| async move {
                client.start_run(base_settings()).await;
                let p1 = client
                    .call(
                        "test.open_pool_page",
                        &json!({ "run_id": RUN, "url": URL_A, "pooled": "s-debug-log" }),
                    )
                    .await["page_id"]
                    .as_str()
                    .expect("p1")
                    .to_owned();
                client
                    .call(
                        "test.release_pool_page",
                        &json!({ "page_id": p1, "reuse": true, "healthy": true }),
                    )
                    .await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }
                tracing::callsite::rebuild_interest_cache();
                client
                    .call(
                        "test.retire_pool_session",
                        &json!({ "run_id": RUN, "pooled": "s-debug-log" }),
                    )
                    .await;
                client.close().await;
            },
        ));
    });

    let logged = String::from_utf8(captured.written()).expect("invariant: utf8 tracing output");
    assert!(
        logged.lines().any(|line| {
            line.contains("closing a Spare page")
                && line.contains("reason=\"session_retired\"")
                && line.contains("session_id=")
                && line.contains("page_id=")
        }),
        "expected tracing::debug! line for Spare page close with reason, session_id, page_id:\n{logged}"
    );
}

/// Releasing or closing a clean anonymous pool page under `live` mode sends
/// zero `Storage.getCookies` and zero `Runtime.callFunctionOn` commands,
/// preserving ADR 0140 / ADR 0143 `C7.release_commands == 0` without
/// bypassing `counted_as_releasing` (#1615).
///
/// Covers: `setting:crawl.browser.page_reuse`, `setting:crawl.browser.spare_page`
#[test]
fn anonymous_live_pool_page_release_and_close_send_zero_cookie_or_storage_commands() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        metrics,
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            let first = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s-c7-clean", "page_reuse": true }),
                )
                .await;
            let page1 = first["page_id"].as_str().expect("page1").to_owned();

            let cookies_before_release = spy.commands_of("Storage.getCookies").len();
            let eval_before_release = spy.commands_of("Runtime.callFunctionOn").len();

            client
                .call(
                    "test.release_pool_page",
                    &json!({
                        "page_id": page1,
                        "reuse": true,
                        "healthy": true,
                        "spare_page": "live",
                    }),
                )
                .await;
            alive_tasks_roundtrip(&mut client).await;

            assert_eq!(
                work.read(Row::PageReleaseCommands),
                0,
                "clean live pool page release must count 0 release commands"
            );
            assert_eq!(
                spy.commands_of("Storage.getCookies").len(),
                cookies_before_release,
                "clean live pool page release must send 0 Storage.getCookies commands"
            );
            assert_eq!(
                spy.commands_of("Runtime.callFunctionOn").len(),
                eval_before_release,
                "clean live pool page release must send 0 Runtime.callFunctionOn commands"
            );

            // Reopen from Spare, then close explicitly via BrowserPages::close.
            let second = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_B, "pooled": "s-c7-clean", "page_reuse": true }),
                )
                .await;
            let page2 = second["page_id"].as_str().expect("page2").to_owned();

            let cookies_before_close = spy.commands_of("Storage.getCookies").len();
            let eval_before_close = spy.commands_of("Runtime.callFunctionOn").len();

            client
                .call("test.close_pool_page", &json!({ "page_id": page2 }))
                .await;
            spy.wait_for_closes(1).await;

            assert_eq!(
                spy.commands_of("Storage.getCookies").len(),
                cookies_before_close,
                "clean pool page close must send 0 Storage.getCookies commands"
            );
            assert_eq!(
                spy.commands_of("Runtime.callFunctionOn").len(),
                eval_before_close,
                "clean pool page close must send 0 Runtime.callFunctionOn commands"
            );

            client.close().await;
        },
    ));
}

/// Read-only `page.evaluate` calls in both `World::Main` and `World::Isolated`
/// on a pooled page detect no cookie/storage mutation inline in `walk.js` and
/// send zero `Storage.getCookies` and zero `READ_PAGE_STORAGE` commands (#1615).
///
/// Covers: `story:6-255`
#[test]
fn read_only_main_and_isolated_evaluate_on_pooled_page_send_zero_cookie_or_storage_commands() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        metrics,
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            let opened = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s-ro-eval", "page_reuse": true }),
                )
                .await;
            let page_id = opened["page_id"].as_str().expect("page_id").to_owned();

            let count_storage_reads = |spy: &BrowserSpy| {
                spy.command_count("Runtime.callFunctionOn", |_, params| {
                    params["functionDeclaration"]
                        .as_str()
                        .is_some_and(|decl| decl.contains("Object.entries(localStorage)"))
                })
            };

            let cookies_before = spy.commands_of("Storage.getCookies").len();
            let storage_before = count_storage_reads(&spy);

            let main_res = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => 1 + 1",
                        "world": "main",
                    }),
                )
                .await;
            assert_eq!(main_res["value"], json!("main-ok"));

            let iso_res = client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => 2 + 2",
                        "world": "isolated",
                    }),
                )
                .await;
            assert_eq!(iso_res["value"], json!("ok"));

            assert_eq!(
                spy.commands_of("Storage.getCookies").len(),
                cookies_before,
                "read-only Main and Isolated page.evaluate must send 0 Storage.getCookies commands"
            );
            assert_eq!(
                count_storage_reads(&spy),
                storage_before,
                "read-only Main and Isolated page.evaluate must send 0 READ_PAGE_STORAGE commands"
            );

            client.close().await;
        },
    ));
}

/// Post-load `Network.responseReceivedExtraInfo` carrying `Set-Cookie` flushes
/// cookies on live `Opener::release` inside `counted_as_releasing`: it sends
/// exactly 1 `Storage.getCookies` command, 0 `READ_PAGE_STORAGE` commands, and
/// increments `Row::PageReleaseCommands` by 1 (never bypassing the C7 counter)
/// (#1615).
///
/// Covers: `story:6-255`, `setting:crawl.browser.spare_page`
#[test]
fn post_load_set_cookie_flushes_on_live_release_inside_counted_as_releasing() {
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let spy = BrowserSpy::default();
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(run_engine_with_client(
        home.path(),
        metrics,
        None,
        None,
        None,
        spy,
        |mut client, spy| async move {
            client.start_run(base_settings()).await;

            let opened = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": URL_A, "pooled": "s-c7-dirty", "page_reuse": true }),
                )
                .await;
            let page_id = opened["page_id"].as_str().expect("page_id").to_owned();

            // Simulate an async post-load fetch response delivering `Set-Cookie`.
            spy.inject_event(
                Some(0),
                "Network.responseReceivedExtraInfo",
                json!({
                    "requestId": "async-fetch-1",
                    "blockedCookies": [],
                    "headers": { "Set-Cookie": "late=1; Path=/; HttpOnly" },
                    "resourceIPAddressSpace": "Public",
                    "statusCode": 200,
                }),
            );
            cdp_barrier(&mut client, &spy, &page_id, 0, "after-late-set-cookie").await;

            let cookies_before = spy.commands_of("Storage.getCookies").len();
            let storage_before = spy.command_count("Runtime.callFunctionOn", |_, params| {
                params["functionDeclaration"]
                    .as_str()
                    .is_some_and(|decl| decl.contains("Object.entries(localStorage)"))
            });
            let release_cmds_before = work.read(Row::PageReleaseCommands);

            client
                .call(
                    "test.release_pool_page",
                    &json!({
                        "page_id": page_id,
                        "reuse": true,
                        "healthy": true,
                        "spare_page": "live",
                    }),
                )
                .await;
            alive_tasks_roundtrip(&mut client).await;

            assert_eq!(
                spy.commands_of("Storage.getCookies").len() - cookies_before,
                1,
                "post-load Set-Cookie must flush via 1 Storage.getCookies on release"
            );
            assert_eq!(
                spy.command_count("Runtime.callFunctionOn", |_, params| {
                    params["functionDeclaration"]
                        .as_str()
                        .is_some_and(|decl| decl.contains("Object.entries(localStorage)"))
                }) - storage_before,
                0,
                "post-load Set-Cookie flush on release must send 0 READ_PAGE_STORAGE commands"
            );
            assert_eq!(
                work.read(Row::PageReleaseCommands) - release_cmds_before,
                1,
                "release cookie flush must run inside counted_as_releasing and count 1 release command"
            );

            client.close().await;
        },
    ));
}
