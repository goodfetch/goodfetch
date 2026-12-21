//! Closing a crawl's browser page leaves the request's path (ADR 0143; #2181):
//! `BrowserPages::close` returns before `Target.closeTarget` is answered, while
//! the Session's retirement and the Run's end wait for the close to finish, and
//! teardown clears Consent walls alongside events, dialogs and routes.

#![expect(
    clippy::disallowed_types,
    reason = "integration test harness coordinates a scripted close gate across tasks (ADR 0071)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::StreamExt as _;
use futures_util::stream::FuturesUnordered;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, Network};
use goodfetch_page::Launcher;
use goodfetch_test_support::CertifiedFakeCdp;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use crate::session_counts::session::{
    Client, Page, RUN, Wire, answered_with, dependencies, devtools_listener, engine,
};

const PAGES_RANGE: &str = "192.0.2.0/24";
const FIRST_PAGE: &str = "http://pages.test/a";
const FRAME: &str = "page-target";

/// Gate holding the scripted browser's answer to `Target.closeTarget` for a
/// non-background target until the test lets it answer.
#[derive(Clone, Default)]
struct CloseGate {
    arrived: Arc<Notify>,
    seen: Arc<AtomicBool>,
    release: Arc<Notify>,
    released: Arc<AtomicBool>,
}

impl CloseGate {
    async fn wait_for_close_request(&self) {
        while !self.seen.load(Ordering::SeqCst) {
            self.arrived.notified().await;
        }
    }

    fn release(&self) {
        self.released.store(true, Ordering::SeqCst);
        self.release.notify_waiters();
    }

    async fn wait_until_released(&self) {
        while !self.released.load(Ordering::SeqCst) {
            self.release.notified().await;
        }
    }
}

fn navigation_events(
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
        "securityOrigin": url,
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

/// Runs the scripted browser on `wire`, holding `Target.closeTarget` for
/// foreground pages behind `gate` (background targets used for headless
/// identity reads answer immediately).
async fn gated_browser(mut wire: Wire, gate: CloseGate) {
    let mut fake = CertifiedFakeCdp::new();
    let mut page = Page::blank();
    let mut attached: BTreeMap<u64, String> = BTreeMap::new();
    let mut background_next = false;
    let mut background_targets: BTreeSet<String> = BTreeSet::new();
    let mut held_closes: Vec<(Value, Value)> = Vec::new();
    let mut paused_urls: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut next_request = 0_u64;

    loop {
        let maybe_line = tokio::select! {
            biased;
            () = gate.wait_until_released(), if !held_closes.is_empty() => {
                for (id, result) in held_closes.drain(..) {
                    let answer = json!({ "id": id, "result": result });
                    if !wire.send(answer.to_string()).await {
                        return;
                    }
                }
                continue;
            }
            line = wire.next() => line,
        };
        let Some(line) = maybe_line else {
            return;
        };
        let message: Value = serde_json::from_str(&line).expect("invariant: valid JSON");
        let id = message["id"].clone();
        let method = message["method"].as_str().unwrap_or_default();
        let params = &message["params"];

        if method == "Target.createTarget" {
            let is_bg = params["background"] == json!(true);
            background_next = is_bg;
            let res = answered_with(&mut fake, &line, method, params, FRAME, &mut page)
                .expect("invariant: createTarget")
                .0;
            let target_id = res["targetId"].as_str().unwrap_or_default().to_owned();
            if is_bg {
                background_targets.insert(target_id);
            } else {
                page = Page::blank();
            }
            let answer = json!({ "id": id, "result": res });
            if !wire.send(answer.to_string()).await {
                return;
            }
            continue;
        }

        if method == "Target.attachToTarget" {
            let res = answered_with(&mut fake, &line, method, params, FRAME, &mut page)
                .expect("invariant: attachToTarget")
                .0;
            let sid = res["sessionId"].as_str().unwrap_or_default().to_owned();
            let id_num = id.as_u64().unwrap_or(attached.len() as u64 + 1);
            attached.insert(id_num, sid);
            let _ = background_next;
            let answer = json!({ "id": id, "result": res });
            if !wire.send(answer.to_string()).await {
                return;
            }
            continue;
        }

        if method == "Target.closeTarget" {
            let target_id = params["targetId"].as_str().unwrap_or_default();
            let res = answered_with(&mut fake, &line, method, params, FRAME, &mut page)
                .map_or_else(|_| json!({ "success": true }), |(r, _)| r);
            if !background_targets.contains(target_id) {
                gate.seen.store(true, Ordering::SeqCst);
                gate.arrived.notify_waiters();
                if !gate.released.load(Ordering::SeqCst) {
                    held_closes.push((id, res));
                    continue;
                }
            }
            let answer = json!({ "id": id, "result": res });
            if !wire.send(answer.to_string()).await {
                return;
            }
            continue;
        }

        let session_id = message.get("sessionId").and_then(Value::as_str);
        let frame_id = session_id
            .and_then(|sid| fake.frame_id_for_session(sid))
            .unwrap_or(FRAME)
            .to_owned();
        let (result, mut events) =
            match answered_with(&mut fake, &line, method, params, &frame_id, &mut page) {
                Ok(ok) => ok,
                Err(err) => {
                    let mut answer = json!({ "id": id, "error": err });
                    if let Some(session) = message.get("sessionId") {
                        answer["sessionId"] = session.clone();
                    }
                    if !wire.send(answer.to_string()).await {
                        return;
                    }
                    continue;
                }
            };
        let mut answer = json!({ "id": id, "result": result });
        if let Some(session) = session_id {
            answer["sessionId"] = json!(session);
        }
        if method == "Page.navigate"
            && let Some(session) = session_id
        {
            let url = params["url"].as_str().unwrap_or_default();
            if !url.starts_with("data:") {
                next_request += 1;
                let req_id = format!("req-{next_request}");
                let loader = answer["result"]["loaderId"]
                    .as_str()
                    .unwrap_or(url)
                    .to_owned();
                paused_urls.insert(req_id.clone(), (url.to_owned(), loader));
                events.push(json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": session,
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
            && let Some(session) = session_id
            && let Some(req_id) = params["requestId"].as_str()
            && let Some((url, loader)) = paused_urls.remove(req_id)
        {
            events.extend(navigation_events(session, &frame_id, &url, &loader, req_id));
        }

        if !wire.send(answer.to_string()).await {
            return;
        }
        for mut event in events {
            if let Some(session) = session_id
                && event.get("sessionId").is_some()
            {
                event["sessionId"] = json!(session);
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

async fn serve_launched(listener: TcpListener, gate: CloseGate) {
    let mut browsers = FuturesUnordered::new();
    loop {
        tokio::select! {
            incoming = listener.accept() => match incoming {
                Ok((stream, _)) => {
                    let gate = gate.clone();
                    browsers.push(async move {
                        if let Some(wire) = Wire::handshake(stream).await {
                            gated_browser(wire, gate).await;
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

#[test]
fn closing_a_crawl_page_returns_before_close_target_is_answered_and_retirement_waits_for_it() {
    let home = tempfile::tempdir().expect("invariant: temporary directory");
    let settings = Map::from_iter([(
        "egress".to_owned(),
        json!({ "private_ranges": [PAGES_RANGE] }),
    )]);
    let gate = CloseGate::default();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    runtime.block_on(async {
        let (listener, cdp_url) = devtools_listener().await;
        let launcher = Launcher::cdp_endpoint(&cdp_url, Some(std::process::id()));
        let engine = engine(Metrics::none(), launcher);
        let (network, dialer) = transport::in_memory();
        let served = serve_launched(listener, gate.clone());
        let client_gate = gate.clone();
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let opened = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": FIRST_PAGE, "pooled": "p1" }),
                )
                .await;
            let page_id = opened["page_id"]
                .as_str()
                .expect("invariant: page_id returned")
                .to_owned();

            // Closing through BrowserPages must return before Target.closeTarget is answered.
            tokio::time::timeout(
                Duration::from_secs(2),
                client.call("test.close_pool_page", &json!({ "page_id": page_id })),
            )
            .await
            .expect("BrowserPages::close must return before Target.closeTarget is answered");

            // Confirm the close command actually reached the browser while still unanswered.
            tokio::time::timeout(Duration::from_secs(2), client_gate.wait_for_close_request())
                .await
                .expect("Target.closeTarget must be sent in the background");
            assert!(
                !client_gate.released.load(Ordering::SeqCst),
                "close returned while Target.closeTarget was still held"
            );

            // Start retiring the Session while Target.closeTarget is still held.
            let retire_id = client
                .start(
                    "test.retire_pool_session",
                    &json!({ "run_id": RUN, "pooled": "p1" }),
                )
                .await;
            // Retirement must wait for the pending page close.
            let early =
                tokio::time::timeout(Duration::from_millis(100), client.answer(retire_id)).await;
            assert!(
                early.is_err(),
                "Session retirement must wait for detached page close to finish"
            );

            // Let Target.closeTarget finish; retirement now completes.
            client_gate.release();
            tokio::time::timeout(Duration::from_secs(2), client.answer(retire_id))
                .await
                .expect("Session retirement finishes once Target.closeTarget answers");

            client.close().await;
        };
        let deps = dependencies(home.path());
        let ran = async {
            tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                client,
            )
        };
        tokio::pin!(ran);
        let (engine_ended, ()) = tokio::select! {
            ran = &mut ran => ran,
            () = served => ran.await,
        };
        engine_ended.expect("invariant: engine got its Connection");
    });
}

#[test]
fn run_end_waits_for_detached_page_close() {
    let home = tempfile::tempdir().expect("invariant: temporary directory");
    let settings = Map::from_iter([(
        "egress".to_owned(),
        json!({ "private_ranges": [PAGES_RANGE] }),
    )]);
    let gate = CloseGate::default();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    runtime.block_on(async {
        let (listener, cdp_url) = devtools_listener().await;
        let launcher = Launcher::cdp_endpoint(&cdp_url, Some(std::process::id()));
        let engine = engine(Metrics::none(), launcher);
        let (network, dialer) = transport::in_memory();
        let served = serve_launched(listener, gate.clone());
        let client_gate = gate.clone();
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let opened = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": FIRST_PAGE, "pooled": "p1" }),
                )
                .await;
            let page_id = opened["page_id"]
                .as_str()
                .expect("invariant: page_id returned")
                .to_owned();

            tokio::time::timeout(
                Duration::from_secs(2),
                client.call("test.close_pool_page", &json!({ "page_id": page_id })),
            )
            .await
            .expect("BrowserPages::close must return before Target.closeTarget is answered");

            tokio::time::timeout(Duration::from_secs(2), client_gate.wait_for_close_request())
                .await
                .expect("Target.closeTarget must be sent in the background");

            // Close the client to trigger Run end while Target.closeTarget is still held.
            client.close().await;
        };
        let deps = dependencies(home.path());
        let engine_fut = engine.run_attached(Network::InMemory(network), deps);
        tokio::pin!(engine_fut);
        tokio::pin!(served);

        let client_done = async {
            client.await;
        };
        tokio::pin!(client_done);
        let mut client_finished = false;
        while !client_finished {
            tokio::select! {
                () = &mut client_done => { client_finished = true; }
                () = &mut served => {}
                res = &mut engine_fut => {
                    panic!("engine ended before Target.closeTarget was answered: {res:?}");
                }
            }
        }

        // Engine must still be waiting for the held Target.closeTarget during Run shutdown.
        let still_running = tokio::select! {
            () = tokio::time::sleep(Duration::from_millis(100)) => true,
            () = &mut served => true,
            _ = &mut engine_fut => false,
        };
        assert!(
            still_running,
            "Run end must wait for detached page close before shutting down"
        );

        // Release Target.closeTarget; engine shutdown must now finish cleanly.
        gate.release();
        let engine_ended = tokio::select! {
            res = &mut engine_fut => res,
            () = &mut served => engine_fut.await,
        };
        engine_ended.expect("invariant: engine shuts down cleanly once close answers");
    });
}

#[test]
fn detached_close_rejects_on_route_and_dialog_before_close_target_answers() {
    let home = tempfile::tempdir().expect("invariant: temporary directory");
    let settings = Map::from_iter([(
        "egress".to_owned(),
        json!({ "private_ranges": [PAGES_RANGE] }),
    )]);
    let gate = CloseGate::default();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    runtime.block_on(async {
        let (listener, cdp_url) = devtools_listener().await;
        let launcher = Launcher::cdp_endpoint(&cdp_url, Some(std::process::id()));
        let engine = engine(Metrics::none(), launcher);
        let (network, dialer) = transport::in_memory();
        let served = serve_launched(listener, gate.clone());
        let client_gate = gate.clone();
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let opened = client
                .call(
                    "test.open_pool_page",
                    &json!({ "run_id": RUN, "url": FIRST_PAGE, "pooled": "p1" }),
                )
                .await;
            let page_id = opened["page_id"]
                .as_str()
                .expect("invariant: page_id returned")
                .to_owned();

            // Close detached while Target.closeTarget stays held unanswered.
            client
                .call("test.close_pool_page", &json!({ "page_id": page_id }))
                .await;
            tokio::time::timeout(Duration::from_secs(2), client_gate.wait_for_close_request())
                .await
                .expect("Target.closeTarget must be sent in the background");
            assert!(
                !client_gate.released.load(Ordering::SeqCst),
                "Target.closeTarget must still be held"
            );

            // page.on, page.route, and page.on_dialog must immediately raise `closed`
            // before Target.closeTarget answers.
            let on_id = client
                .start(
                    "page.on",
                    &json!({ "page_id": page_id, "event": "console" }),
                )
                .await;
            let on_ans = tokio::time::timeout(Duration::from_secs(2), client.answer(on_id))
                .await
                .expect("page.on must fail immediately after detached close");
            assert_eq!(
                on_ans["error"]["data"]["code"].as_str(),
                Some("closed"),
                "page.on must raise closed: {on_ans}"
            );

            let route_id = client
                .start(
                    "page.route",
                    &json!({
                        "page_id": page_id,
                        "url": { "kind": "glob", "pattern": "**/api/**" },
                    }),
                )
                .await;
            let route_ans = tokio::time::timeout(Duration::from_secs(2), client.answer(route_id))
                .await
                .expect("page.route must fail immediately after detached close");
            assert_eq!(
                route_ans["error"]["data"]["code"].as_str(),
                Some("closed"),
                "page.route must raise closed: {route_ans}"
            );

            let dlg_id = client
                .start("page.on_dialog", &json!({ "page_id": page_id }))
                .await;
            let dlg_ans = tokio::time::timeout(Duration::from_secs(2), client.answer(dlg_id))
                .await
                .expect("page.on_dialog must fail immediately after detached close");
            assert_eq!(
                dlg_ans["error"]["data"]["code"].as_str(),
                Some("closed"),
                "page.on_dialog must raise closed: {dlg_ans}"
            );

            client_gate.release();
            client.close().await;
        };
        let deps = dependencies(home.path());
        let ran = async {
            tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                client,
            )
        };
        tokio::pin!(ran);
        let (engine_ended, ()) = tokio::select! {
            ran = &mut ran => ran,
            () = served => ran.await,
        };
        engine_ended.expect("invariant: engine got its Connection");
    });
}
