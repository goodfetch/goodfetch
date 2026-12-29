//! End-to-end post-navigation settlement parity integration tests over
//! [`CertifiedFakeCdp`] (ADRs 0006, 0046, 0047, 0048, 0052, 0092, 0140;
//! `#5213`).
//!
//! Proves through the real Engine + RPC + CDP + SQLite + Provenance seam:
//! - unjudged (`opened`) and `wait_for_*` navigations run
//!   `reclassify_replaced_navigation` (reclassifying an initial replaced block
//!   via `Network.getResponseBody`, or advancing to a clean replacement);
//! - unjudged and `wait_for_*` navigations run `unless_blocking_broke_it` when
//!   a Page check fails with Filter lists on;
//! - unjudged and `wait_for_*` navigations compute accurate `blocked_requests`
//!   deltas and real `touched: true` from `PageInterception`'s lock-free
//!   `lists_blocked_watermark` (activating Challenge ladder Step 1 Filter-list
//!   retry and persisting post-recovery Session state);
//! - unjudged and `wait_for_*` navigations run `ConsentCheck::On` and
//!   `consent_verdict`;
//! - all four armed wait handlers (`page.wait_for_request`,
//!   `page.wait_for_response`, `page.wait_for_url`, `page.wait_for_load_state`)
//!   run `wall_ask_verdict`;
//! - unjudged lost-login recovery (`session.on_login`) persists post-recovery
//!   Session state into SQLite `page_sessions.state`;
//! - `Pages::opened` deduplicates `consent_verdict`/`wall_ask_verdict` when an
//!   unjudged document was pending while keeping its fallback when none was;
//! - `Pages::judge_after_pause` runs `PostPauseNoLadders`: returns Block or
//!   Page check failures directly without Challenge ladder, lost-login
//!   recovery, `unless_blocking_broke_it`, `ConsentCheck::On`, or recursive
//!   `wall_ask_verdict`, while still recording navigation Provenance and
//!   persisting human-edited Session state on passing pages.
#![expect(
    clippy::disallowed_types,
    reason = "test harness shares scripted browser telemetry across tasks"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "test reads written Run trace and SQLite files"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use goodfetch_counted_work::Row;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_engine::{Channel, Composition, Engine, Identity};
use goodfetch_page::blocks::{Block, BlockClassifier};
use goodfetch_page::{Launcher, Party};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
use goodfetch_protocol::home::{RUN_TRACE_PAUSES, RUN_TRACE_PROVENANCE};
use goodfetch_protocol::page::PageResponse;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::{Hello, HomeLayout};
use goodfetch_test_support::CertifiedFakeCdp;
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

use crate::session_counts::session::{
    Page, RUN, Wire, answered_with, dependencies, devtools_listener,
};

const CONSENT_BINDING: &str = "__goodfetch_consent__";
const WAF_MARKER: &str = "waf-blocked";
const CHALLENGE_MARKER: &str = "captcha-delivery";
const TRACKER_URL: &str = "http://192.0.2.1/js/adobe-analytics.js";

const URL_START: &str = "http://192.0.2.1/start";
const URL_REPLACED_BLOCK: &str = "http://192.0.2.1/replaced-block";
const URL_AFTER_BLOCK: &str = "http://192.0.2.1/after-block";
const URL_REPLACED_CLEAN: &str = "http://192.0.2.1/replaced-clean";
const URL_REPLACEMENT_OK: &str = "http://192.0.2.1/replacement-ok";
const URL_BROKEN_BY_LISTS: &str = "http://192.0.2.1/broken-by-lists";
const URL_WATERMARK_FIRST: &str = "http://192.0.2.1/wm-first";
const URL_WATERMARK_SECOND: &str = "http://192.0.2.1/wm-second";
const URL_WATERMARK_CHALLENGE: &str = "http://192.0.2.1/wm-challenge";
const URL_CONSENT_WALL: &str = "http://consent-unjudged.test/wall";
const URL_WALL_ASK: &str = "http://wall-ask.test/article";
const URL_LOGIN: &str = "http://192.0.2.1/login";
const URL_ACCOUNT: &str = "http://192.0.2.1/account";
const URL_PAUSE_CHALLENGE: &str = "http://192.0.2.1/pause-challenge";
const URL_PAUSE_BROKEN: &str = "http://192.0.2.1/pause-broken";
const URL_PAUSE_WALL: &str = "http://pause-wall.test/article";

struct SettlementClassifier;

impl BlockClassifier for SettlementClassifier {
    fn classify(&self, response: &PageResponse, party: Party, markup: &str) -> Option<Block> {
        if party == Party::Proxy {
            return None;
        }
        if response.status == 403 && markup.contains(WAF_MARKER) {
            return Some(Block {
                cause: BlockCause::IpBlock,
                rule: "scripted_ip_block",
            });
        }
        if response.status == 403 && markup.contains(CHALLENGE_MARKER) {
            return Some(Block {
                cause: BlockCause::Challenge,
                rule: "scripted_challenge",
            });
        }
        None
    }

    fn markers(&self, status: u16) -> &'static [&'static str] {
        match status {
            403 => &[WAF_MARKER, CHALLENGE_MARKER],
            _ => &[],
        }
    }
}

#[derive(Clone, Debug, Default)]
struct BrowserTelemetry {
    navigated_urls: Vec<String>,
    page_check_consent_flags: Vec<(String, bool)>,
    get_cookies_calls: usize,
    response_body_fetches: Vec<String>,
    tracker_fails: usize,
}

#[derive(Clone, Debug)]
struct UnjudgedSpec {
    url: String,
    redirect_from: Option<String>,
    status: u16,
    blocked_trackers: usize,
    /// `(replacement_url, replacement_status, expected_client_load_events)` to
    /// commit during `pageCheck` and synchronize on before answering.
    replace_on_check: Option<(String, u16, usize)>,
    initial_body: Option<String>,
}

enum ScriptCmd {
    Unjudged(UnjudgedSpec),
    SetCookie(Option<(String, String, String)>),
    LateConsentWall(oneshot::Sender<()>),
}

#[derive(Clone, Default)]
struct BehaviorConfig {
    /// Fail `expected_page` (`found: [false]`) on the 1st load of `URL_BROKEN_BY_LISTS`,
    /// passing on the 2nd load (Filter-list retry). Always fail on `URL_PAUSE_BROKEN`.
    broken_by_lists_retry: bool,
    /// Return `CHALLENGE_MARKER` on 1st load of `URL_WATERMARK_CHALLENGE` (clearing on 2nd),
    /// and always on `URL_PAUSE_CHALLENGE`.
    challenge_clears_on_retry: bool,
    /// Report a paywall observation on `URL_WALL_ASK` and `URL_PAUSE_WALL`.
    report_wall: bool,
    /// Emit consent runner `detected` + `wall` on `URL_CONSENT_WALL`.
    report_consent_wall: bool,
    /// On `URL_WATERMARK_CHALLENGE` 2nd load (retry clear), also return a cookie from `Storage.getCookies`.
    cookie_on_challenge_clear: bool,
}

fn binding_event(session_id: &str, context_id: u64, payload: &Value) -> Value {
    json!({
        "method": "Runtime.bindingCalled",
        "sessionId": session_id,
        "params": {
            "name": CONSENT_BINDING,
            "payload": payload.to_string(),
            "executionContextId": context_id,
        },
    })
}

fn doc_events(
    session_id: &str,
    frame_id: &str,
    loader: &str,
    url: &str,
    redirect_from: Option<&str>,
    status: u16,
) -> Vec<Value> {
    let status_text = if status == 403 { "Forbidden" } else { "OK" };
    let lifecycle = |name: &str| {
        json!({
            "method": "Page.lifecycleEvent",
            "sessionId": session_id,
            "params": {
                "frameId": frame_id,
                "loaderId": loader,
                "name": name,
                "timestamp": 0.0,
            },
        })
    };
    let mut events = vec![lifecycle("init")];
    if let Some(origin_url) = redirect_from {
        events.push(json!({
            "method": "Network.requestWillBeSent",
            "sessionId": session_id,
            "params": {
                "requestId": loader,
                "loaderId": loader,
                "documentURL": origin_url,
                "request": {
                    "url": origin_url,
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
        }));
        events.push(json!({
            "method": "Network.requestWillBeSent",
            "sessionId": session_id,
            "params": {
                "requestId": loader,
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
                "redirectResponse": {
                    "url": origin_url,
                    "status": 302,
                    "statusText": "Found",
                    "headers": { "Location": url },
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 0.0,
                    "securityState": "neutral",
                },
                "type": "Document",
                "frameId": frame_id,
            },
        }));
    } else {
        events.push(json!({
            "method": "Network.requestWillBeSent",
            "sessionId": session_id,
            "params": {
                "requestId": loader,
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
        }));
    }
    events.extend([
        json!({
            "method": "Network.responseReceived",
            "sessionId": session_id,
            "params": {
                "requestId": loader,
                "loaderId": loader,
                "timestamp": 0.0,
                "type": "Document",
                "response": {
                    "url": url,
                    "status": status,
                    "statusText": status_text,
                    "headers": { "Content-Type": "text/html; charset=utf-8" },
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
            "method": "Network.dataReceived",
            "sessionId": session_id,
            "params": {
                "requestId": loader,
                "timestamp": 0.0,
                "dataLength": 100,
                "encodedDataLength": 100,
            },
        }),
        json!({
            "method": "Network.loadingFinished",
            "sessionId": session_id,
            "params": {
                "requestId": loader,
                "timestamp": 0.0,
                "encodedDataLength": 100.0,
            },
        }),
        json!({
            "method": "Page.frameNavigated",
            "sessionId": session_id,
            "params": {
                "frame": {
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
                },
                "type": "Navigation",
            },
        }),
        lifecycle("commit"),
        lifecycle("DOMContentLoaded"),
        json!({
            "method": "Page.domContentEventFired",
            "sessionId": session_id,
            "params": { "timestamp": 0.0 },
        }),
        lifecycle("load"),
        json!({
            "method": "Page.loadEventFired",
            "sessionId": session_id,
            "params": { "timestamp": 0.0 },
        }),
    ]);
    events
}

fn tracker_pause_event(session_id: &str, frame_id: &str, fetch_id: &str, net_id: &str) -> Value {
    json!({
        "method": "Fetch.requestPaused",
        "sessionId": session_id,
        "params": {
            "requestId": fetch_id,
            "request": {
                "url": TRACKER_URL,
                "method": "GET",
                "headers": {},
                "initialPriority": "Low",
                "referrerPolicy": "strict-origin-when-cross-origin",
            },
            "frameId": frame_id,
            "resourceType": "Script",
            "networkId": net_id,
        },
    })
}

struct PausedDoc {
    session_id: String,
    frame_id: String,
    loader: String,
    url: String,
    status: u16,
    trackers_to_pause: usize,
}

struct PendingUnjudged {
    session_id: String,
    frame_id: String,
    loader: String,
    spec: UnjudgedSpec,
    remaining_trackers: usize,
}

async fn scripted_browser(
    mut wire: Wire,
    mut cmds: mpsc::UnboundedReceiver<ScriptCmd>,
    mut load_events_rx: watch::Receiver<usize>,
    config: BehaviorConfig,
    telemetry: Arc<Mutex<BrowserTelemetry>>,
) {
    let mut fake = CertifiedFakeCdp::new();
    let mut page = Page::blank();
    let mut fetch_enabled: BTreeSet<String> = BTreeSet::new();
    let mut paused_docs: BTreeMap<String, PausedDoc> = BTreeMap::new();
    let mut paused_trackers: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut pending_after_trackers: BTreeMap<String, PendingUnjudged> = BTreeMap::new();
    let mut pending_nav_trackers: BTreeMap<String, PausedDoc> = BTreeMap::new();
    let mut bodies: BTreeMap<String, String> = BTreeMap::new();
    let mut pending_replacements: BTreeMap<String, (String, u16, usize)> = BTreeMap::new();
    let mut load_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut current_session = String::new();
    let mut current_frame = String::from("TARGET-1");
    let mut current_url = String::from("about:blank");
    let mut current_loader = String::new();
    let mut last_consent_ctx: Option<u64> = None;
    let mut late_wall_ack: Option<oneshot::Sender<()>> = None;
    let mut active_cookie: Option<(String, String, String)> = None;
    let mut next_seq = 0_u64;

    loop {
        tokio::select! {
            cmd = cmds.recv() => {
                let Some(cmd) = cmd else {
                    continue;
                };
                match cmd {
                    ScriptCmd::SetCookie(cookie) => {
                        active_cookie = cookie;
                    }
                    ScriptCmd::LateConsentWall(ack) => {
                        if let Some(ctx) = last_consent_ctx {
                            late_wall_ack = Some(ack);
                            for ev in [
                                binding_event(&current_session, ctx, &json!({ "kind": "detected" })),
                                binding_event(&current_session, ctx, &json!({ "kind": "wall", "id": 9, "reason": "covers" })),
                            ] {
                                if !wire.send(ev.to_string()).await {
                                    return;
                                }
                            }
                        } else {
                            let _ = ack.send(());
                        }
                    }
                    ScriptCmd::Unjudged(spec) => {
                        next_seq += 1;
                        let loader = format!("unjudged-loader-{next_seq}");
                        if let Some(body) = spec.initial_body.clone() {
                            bodies.insert(loader.clone(), body);
                        }
                        if let Some(repl) = spec.replace_on_check.clone() {
                            pending_replacements.insert(loader.clone(), repl);
                        }
                        if spec.blocked_trackers > 0 && fetch_enabled.contains(&current_session) {
                            let group = loader.clone();
                            let count = spec.blocked_trackers;
                            pending_after_trackers.insert(
                                group.clone(),
                                PendingUnjudged {
                                    session_id: current_session.clone(),
                                    frame_id: current_frame.clone(),
                                    loader: loader.clone(),
                                    spec,
                                    remaining_trackers: count,
                                },
                            );
                            for idx in 0..count {
                                let fid = format!("trk-{next_seq}-{idx}");
                                let nid = format!("trk-net-{next_seq}-{idx}");
                                paused_trackers.insert(fid.clone(), Some(group.clone()));
                                let ev = tracker_pause_event(&current_session, &current_frame, &fid, &nid);
                                if !wire.send(ev.to_string()).await {
                                    return;
                                }
                            }
                        } else {
                            *load_counts.entry(spec.url.clone()).or_insert(0) += 1;
                            current_url = spec.url.clone();
                            current_loader = loader.clone();
                            for ev in doc_events(&current_session, &current_frame, &loader, &spec.url, spec.redirect_from.as_deref(), spec.status) {
                                if !wire.send(ev.to_string()).await {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
            raw = wire.next() => {
                let Some(raw) = raw else {
                    return;
                };
                let command: Value = serde_json::from_str(&raw).expect("invariant: CDP JSON");
                let id = command["id"].as_u64().expect("invariant: CDP id");
                let method = command["method"].as_str().unwrap_or_default();
                let params = &command["params"];
                let session_id = command["sessionId"].as_str();
                if let Some(sid) = session_id {
                    current_session = sid.to_owned();
                }
                let frame_id = session_id
                    .and_then(|sid| fake.frame_id_for_session(sid))
                    .unwrap_or(&current_frame)
                    .to_owned();
                if session_id.is_some() {
                    current_frame.clone_from(&frame_id);
                }

                let mut custom: Option<Result<(Value, Vec<Value>), Value>> = None;
                let mut notify_late_wall_settled = false;
                match method {
                    "Network.getResponseBody" => {
                        let req_id = params["requestId"].as_str().unwrap_or_default().to_owned();
                        telemetry.lock().expect("telemetry").response_body_fetches.push(req_id.clone());
                        if let Some(body) = bodies.get(&req_id) {
                            custom = Some(Ok((
                                json!({ "body": body, "base64Encoded": false }),
                                Vec::new(),
                            )));
                        } else {
                            custom = Some(Ok((
                                json!({ "body": "<html>ok</html>", "base64Encoded": false }),
                                Vec::new(),
                            )));
                        }
                    }
                    "Storage.getCookies" => {
                        telemetry.lock().expect("telemetry").get_cookies_calls += 1;
                        let cookies = if let Some((name, value, domain)) = &active_cookie {
                            json!([{
                                "name": name,
                                "value": value,
                                "domain": domain,
                                "path": "/",
                                "expires": -1.0,
                                "size": name.len() + value.len(),
                                "httpOnly": false,
                                "secure": false,
                                "session": true,
                                "priority": "Medium",
                                "sourceScheme": "NonSecure",
                                "sourcePort": 80,
                            }])
                        } else {
                            json!([])
                        };
                        custom = Some(Ok((json!({ "cookies": cookies }), Vec::new())));
                    }
                    "Page.getFrameTree" => {
                        custom = Some(Ok((
                            json!({
                                "frameTree": {
                                    "frame": {
                                        "id": frame_id,
                                        "loaderId": current_loader,
                                        "url": current_url,
                                        "domainAndRegistry": "",
                                        "securityOrigin": current_url,
                                        "mimeType": "text/html",
                                        "secureContextType": "InsecureScheme",
                                        "crossOriginIsolatedContextType": "NotIsolated",
                                        "gatedAPIFeatures": [],
                                    }
                                }
                            }),
                            Vec::new(),
                        )));
                    }
                    "Runtime.callFunctionOn" => {
                        let fn_decl = params["functionDeclaration"].as_str().unwrap_or_default();
                        let arg0 = &params["arguments"][0]["value"];
                        let ctx = params["executionContextId"].as_u64().unwrap_or(0);
                        if fn_decl.contains("function pageCheck(") {
                            let check_consent = arg0["check_consent"] == json!(true);
                            telemetry
                                .lock()
                                .expect("telemetry")
                                .page_check_consent_flags
                                .push((current_url.clone(), check_consent));

                            // If this document has a scheduled replacement, commit it
                            // BEFORE returning `pageCheck` and wait until the client
                            // observes the replacement's `load` event so `PageEvents`
                            // has definitively updated the current document loader.
                            if let Some((repl_url, repl_status, expected_loads)) = pending_replacements.remove(&current_loader) {
                                next_seq += 1;
                                let repl_loader = format!("repl-loader-{next_seq}");
                                *load_counts.entry(repl_url.clone()).or_insert(0) += 1;
                                current_url = repl_url.clone();
                                current_loader = repl_loader.clone();
                                for ev in doc_events(&current_session, &current_frame, &repl_loader, &repl_url, None, repl_status) {
                                    if !wire.send(ev.to_string()).await {
                                        return;
                                    }
                                }
                                let _ = load_events_rx
                                    .wait_for(|&count| count >= expected_loads)
                                    .await;
                            }

                            let count = load_counts.get(&current_url).copied().unwrap_or(1);
                            let markers: Vec<&str> = if (current_url == URL_WATERMARK_CHALLENGE
                                && (!config.challenge_clears_on_retry || count == 1))
                                || current_url == URL_PAUSE_CHALLENGE
                            {
                                vec![CHALLENGE_MARKER]
                            } else {
                                Vec::new()
                            };
                            let found: Vec<bool> = arg0["matches"]
                                .as_array()
                                .map(|matches| {
                                    matches
                                        .iter()
                                        .map(|_| {
                                            if current_url == URL_PAUSE_BROKEN {
                                                false
                                            } else if current_url == URL_BROKEN_BY_LISTS
                                                && config.broken_by_lists_retry
                                                && count == 1
                                            {
                                                false
                                            } else {
                                                true
                                            }
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            let wall = if config.report_wall
                                && (current_url == URL_WALL_ASK || current_url == URL_PAUSE_WALL)
                            {
                                json!({
                                    "kind": "paywall",
                                    "overlay_selector": "#paywall-overlay",
                                    "paid_section_empty": true,
                                    "main_words": 20,
                                })
                            } else {
                                Value::Null
                            };
                            let consent = if check_consent
                                && config.report_consent_wall
                                && current_url == URL_CONSENT_WALL
                            {
                                "detected"
                            } else {
                                "none"
                            };
                            custom = Some(Ok((
                                json!({
                                    "result": {
                                        "type": "object",
                                        "value": {
                                            "markers": markers,
                                            "found": found,
                                            "password": false,
                                            "robots": [],
                                            "wall": wall,
                                            "consent": consent,
                                            "encoding": Value::Null,
                                        }
                                    }
                                }),
                                Vec::new(),
                            )));
                        } else if fn_decl.starts_with("function url()") {
                            custom = Some(Ok((
                                json!({ "result": { "type": "string", "value": current_url } }),
                                Vec::new(),
                            )));
                        } else if fn_decl.contains("Object.entries(localStorage)") {
                            custom = Some(Ok((
                                json!({ "result": { "type": "object", "value": { "localStorage": [], "indexedDB": [] } } }),
                                Vec::new(),
                            )));
                        } else if fn_decl.contains("localStorage") {
                            custom = Some(Ok((
                                json!({ "result": { "type": "object", "value": [] } }),
                                Vec::new(),
                            )));
                        } else if fn_decl.starts_with("function start(") {
                            last_consent_ctx = Some(ctx);
                            let mut events = Vec::new();
                            if config.report_consent_wall && current_url == URL_CONSENT_WALL {
                                events.push(binding_event(&current_session, ctx, &json!({ "kind": "detected" })));
                                events.push(binding_event(&current_session, ctx, &json!({ "kind": "wall", "id": 1, "reason": "covers" })));
                            } else {
                                events.push(binding_event(&current_session, ctx, &json!({ "kind": "settled" })));
                            }
                            custom = Some(Ok((
                                json!({ "result": { "type": "undefined" } }),
                                events,
                            )));
                        } else if fn_decl.starts_with("function answer(") {
                            let req_id = arg0["id"].as_u64().unwrap_or(0);
                            if req_id == 10 {
                                notify_late_wall_settled = true;
                            }
                            let events = if req_id == 1 || req_id == 9 {
                                let mut evs = vec![
                                    binding_event(
                                        &current_session,
                                        ctx,
                                        &json!({
                                            "kind": "outcome",
                                            "url": current_url,
                                            "action": "wall",
                                            "rule": "scripted-consent",
                                            "reason": "covers",
                                        }),
                                    ),
                                    binding_event(&current_session, ctx, &json!({ "kind": "settled" })),
                                ];
                                if req_id == 9 {
                                    // FIFO barrier: `consent::listen` processes `outcome` (`walls.put`)
                                    // and `settled` to completion before dispatching `wall` id=10.
                                    evs.push(binding_event(
                                        &current_session,
                                        ctx,
                                        &json!({ "kind": "wall", "id": 10, "reason": "covers" }),
                                    ));
                                }
                                evs
                            } else {
                                Vec::new()
                            };
                            custom = Some(Ok((
                                json!({ "result": { "type": "undefined" } }),
                                events,
                            )));
                        }
                    }
                    _ => {}
                }

                let (answer, mut events) = match custom
                    .unwrap_or_else(|| answered_with(&mut fake, &raw, method, params, &frame_id, &mut page))
                {
                    Ok((result, events)) => {
                        let mut reply = json!({ "id": id, "result": result });
                        if let Some(sid) = session_id {
                            reply["sessionId"] = json!(sid);
                        }
                        (reply, events)
                    }
                    Err(error) => {
                        let mut reply = json!({ "id": id, "error": error });
                        if let Some(sid) = session_id {
                            reply["sessionId"] = json!(sid);
                        }
                        (reply, Vec::new())
                    }
                };

                if method == "Fetch.enable"
                    && let Some(sid) = session_id
                {
                    fetch_enabled.insert(sid.to_owned());
                } else if method == "Page.navigate"
                    && let Some(sid) = session_id
                {
                    let url = params["url"].as_str().unwrap_or_default().to_owned();
                    if !url.is_empty() && url != "about:blank" {
                        telemetry.lock().expect("telemetry").navigated_urls.push(url.clone());
                        let loader = answer["result"]["loaderId"]
                            .as_str()
                            .unwrap_or("nav-loader")
                            .to_owned();
                        next_seq += 1;
                        let count = {
                            let entry = load_counts.entry(url.clone()).or_insert(0);
                            *entry += 1;
                            *entry
                        };
                        if config.cookie_on_challenge_clear
                            && url == URL_WATERMARK_CHALLENGE
                            && count >= 2
                        {
                            active_cookie = Some((
                                "challenge_cleared".to_owned(),
                                "1".to_owned(),
                                "192.0.2.1".to_owned(),
                            ));
                        }
                        let status = if url == URL_WATERMARK_CHALLENGE && count == 1 {
                            403
                        } else {
                            200
                        };
                        let trackers = usize::from(url == URL_WATERMARK_FIRST);
                        if fetch_enabled.contains(sid) {
                            let fid = format!("doc-fetch-{next_seq}");
                            paused_docs.insert(
                                fid.clone(),
                                PausedDoc {
                                    session_id: sid.to_owned(),
                                    frame_id: frame_id.clone(),
                                    loader: loader.clone(),
                                    url: url.clone(),
                                    status,
                                    trackers_to_pause: trackers,
                                },
                            );
                            events.push(json!({
                                "method": "Fetch.requestPaused",
                                "sessionId": sid,
                                "params": {
                                    "requestId": fid,
                                    "request": {
                                        "url": url,
                                        "method": "GET",
                                        "headers": {},
                                        "initialPriority": "VeryHigh",
                                        "referrerPolicy": "strict-origin-when-cross-origin",
                                    },
                                    "frameId": frame_id,
                                    "resourceType": "Document",
                                    "networkId": loader,
                                },
                            }));
                        } else {
                            current_url = url.clone();
                            current_loader = loader.clone();
                            events.extend(doc_events(sid, &frame_id, &loader, &url, None, status));
                        }
                    }
                } else if method == "Fetch.continueRequest"
                    && let Some(fid) = params["requestId"].as_str()
                    && let Some(doc) = paused_docs.get(fid)
                {
                    let status_text = if doc.status == 403 { "Forbidden" } else { "OK" };
                    events.push(json!({
                        "method": "Fetch.requestPaused",
                        "sessionId": doc.session_id,
                        "params": {
                            "requestId": fid,
                            "request": {
                                "url": doc.url,
                                "method": "GET",
                                "headers": {},
                                "initialPriority": "VeryHigh",
                                "referrerPolicy": "strict-origin-when-cross-origin",
                            },
                            "frameId": doc.frame_id,
                            "resourceType": "Document",
                            "responseStatusCode": doc.status,
                            "responseStatusText": status_text,
                            "responseHeaders": [
                                { "name": "Content-Type", "value": "text/html; charset=utf-8" }
                            ],
                            "networkId": doc.loader,
                        },
                    }));
                } else if method == "Fetch.continueResponse"
                    && let Some(fid) = params["requestId"].as_str()
                    && let Some(doc) = paused_docs.remove(fid)
                {
                    if doc.trackers_to_pause > 0 {
                        next_seq += 1;
                        let tfid = format!("nav-trk-{next_seq}");
                        let tnid = format!("nav-trk-net-{next_seq}");
                        let sid = doc.session_id.clone();
                        let fr = doc.frame_id.clone();
                        pending_nav_trackers.insert(tfid.clone(), doc);
                        events.push(tracker_pause_event(&sid, &fr, &tfid, &tnid));
                    } else {
                        current_url = doc.url.clone();
                        current_loader = doc.loader.clone();
                        events.extend(doc_events(
                            &doc.session_id,
                            &doc.frame_id,
                            &doc.loader,
                            &doc.url,
                            None,
                            doc.status,
                        ));
                    }
                } else if method == "Fetch.failRequest"
                    && let Some(fid) = params["requestId"].as_str()
                {
                    telemetry.lock().expect("telemetry").tracker_fails += 1;
                    if let Some(doc) = pending_nav_trackers.remove(fid) {
                        current_url = doc.url.clone();
                        current_loader = doc.loader.clone();
                        events.extend(doc_events(
                            &doc.session_id,
                            &doc.frame_id,
                            &doc.loader,
                            &doc.url,
                            None,
                            doc.status,
                        ));
                    } else if let Some(Some(group)) = paused_trackers.remove(fid)
                        && let Some(pending) = pending_after_trackers.get_mut(&group)
                    {
                        pending.remaining_trackers = pending.remaining_trackers.saturating_sub(1);
                        if pending.remaining_trackers == 0
                            && let Some(done) = pending_after_trackers.remove(&group)
                        {
                            *load_counts.entry(done.spec.url.clone()).or_insert(0) += 1;
                            current_url = done.spec.url.clone();
                            current_loader = done.loader.clone();
                            events.extend(doc_events(
                                &done.session_id,
                                &done.frame_id,
                                &done.loader,
                                &done.spec.url,
                                done.spec.redirect_from.as_deref(),
                                done.spec.status,
                            ));
                        }
                    }
                }

                if !wire.send(answer.to_string()).await {
                    return;
                }
                for event in events {
                    if !wire.send(event.to_string()).await {
                        return;
                    }
                }
                if notify_late_wall_settled
                    && let Some(ack) = late_wall_ack.take()
                {
                    let _ = ack.send(());
                }
            }
        }
    }
}

struct ParityClient {
    lines: tokio::io::Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    next_id: u64,
    ahead: BTreeMap<u64, Value>,
    load_events: usize,
    load_events_tx: watch::Sender<usize>,
    login_requests: Vec<Value>,
}

impl ParityClient {
    async fn connect(
        dialer: &transport::InMemoryDialer,
        load_events_tx: watch::Sender<usize>,
    ) -> Self {
        let (reader, writer) = dialer
            .connect()
            .await
            .expect("invariant: engine listens")
            .split();
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
            ahead: BTreeMap::new(),
            load_events: 0,
            load_events_tx,
            login_requests: Vec::new(),
        };
        client
            .call(
                HELLO,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .params(),
            )
            .await;
        client
    }

    async fn write(&mut self, msg: &Value) {
        let mut line = msg.to_string();
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write rpc line");
        self.writer.flush().await.expect("flush rpc line");
    }

    async fn start(&mut self, method: &str, params: &Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        id
    }

    async fn grant_credits(&mut self, id: u64, credits: u64) {
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": "$/credit",
            "params": { "id": id, "credits": credits },
        }))
        .await;
    }

    async fn ingest_one(&mut self) -> Option<(u64, Value)> {
        let line = self
            .lines
            .next_line()
            .await
            .expect("read rpc line")
            .expect("engine open");
        let parsed: Value = serde_json::from_str(&line).expect("valid rpc json");
        match parsed.get("method").and_then(Value::as_str) {
            Some("$/events") => {
                if let Some(batch) = parsed["params"]["events"].as_array() {
                    self.load_events += batch.len();
                    self.load_events_tx.send_replace(self.load_events);
                }
                None
            }
            Some(m) if m == goodfetch_protocol::page::recovery::SESSION_LOGIN_HANDLE.name => {
                self.login_requests.push(parsed);
                None
            }
            Some(_) => None,
            None => parsed
                .get("id")
                .and_then(Value::as_u64)
                .map(|id| (id, parsed)),
        }
    }

    async fn answer(&mut self, id: u64) -> Value {
        if let Some(reply) = self.ahead.remove(&id) {
            return reply;
        }
        loop {
            if let Some((got, msg)) = self.ingest_one().await {
                if got == id {
                    return msg;
                }
                self.ahead.insert(got, msg);
            }
        }
    }

    async fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.start(method, params).await;
        let reply = self.answer(id).await;
        assert!(reply.get("result").is_some(), "`{method}` failed: {reply}");
        reply["result"].clone()
    }

    async fn wait_for_load_count(&mut self, expected: usize) {
        while self.load_events < expected {
            if let Some((got, msg)) = self.ingest_one().await {
                self.ahead.insert(got, msg);
            }
        }
    }

    async fn wait_for_login_request(&mut self) -> Value {
        while self.login_requests.is_empty() {
            if let Some((got, msg)) = self.ingest_one().await {
                self.ahead.insert(got, msg);
            }
        }
        self.login_requests.remove(0)
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

fn base_settings(extra: Map<String, Value>) -> Map<String, Value> {
    let mut settings = Map::from_iter([
        (
            "egress".to_owned(),
            json!({
                "private_ranges": [
                    "192.0.2.0/24",
                    "consent-unjudged.test",
                    "wall-ask.test",
                    "pause-wall.test"
                ]
            }),
        ),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 50, "challenge": 2_000, "human_pause": 120 }),
        ),
    ]);
    for (k, v) in extra {
        settings.insert(k, v);
    }
    settings
}

fn read_jsonl(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("valid jsonl"))
        .collect()
}

fn persisted_session_state_is_present(home: &Path) -> bool {
    let db_path = HomeLayout::of(home).run_file(RUN);
    let conn = Connection::open(db_path).expect("open run sqlite");
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM page_sessions WHERE state IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .expect("query page_sessions.state");
    count > 0
}

fn run_harness<F, Fut>(
    config: BehaviorConfig,
    settings: Map<String, Value>,
    drive: F,
) -> (tempfile::TempDir, BrowserTelemetry, Metrics)
where
    F: FnOnce(
        ParityClient,
        mpsc::UnboundedSender<ScriptCmd>,
        String,
        String,
        Arc<Mutex<BrowserTelemetry>>,
        Metrics,
        std::path::PathBuf,
    ) -> Fut,
    Fut: std::future::Future<Output = ParityClient>,
{
    let home = tempfile::tempdir().expect("tempdir");
    let metrics = Metrics::none();
    let telemetry = Arc::new(Mutex::new(BrowserTelemetry::default()));
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("runtime");

    rt.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (load_events_tx, load_events_rx) = watch::channel(0_usize);
        let browser_telemetry = Arc::clone(&telemetry);
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                scripted_browser(wire, cmd_rx, load_events_rx, config, browser_telemetry).await;
            }
        };

        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("literal version"),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_page::contribution_with(
                (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                RecordingGate::new(),
                Arc::new(SettlementClassifier),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("engine composes")
            .with_metrics(metrics.clone());

        let (network, dialer) = transport::in_memory();
        let deps = dependencies(home.path());
        let serve = engine.run_attached(Network::InMemory(network), deps);

        let scenario = async {
            let mut client = ParityClient::connect(&dialer, load_events_tx).await;
            client
                .call(
                    "run.start",
                    &json!({ "run_id": RUN, "settings": base_settings(settings) }),
                )
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let session_id = session["session_id"]
                .as_str()
                .expect("session_id")
                .to_owned();
            let opened = client
                .call("session.new_page", &json!({ "session_id": session_id }))
                .await;
            let page_id = opened["page_id"].as_str().expect("page_id").to_owned();
            client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_START }),
                )
                .await;

            let mut client = drive(
                client,
                cmd_tx,
                session_id.clone(),
                page_id,
                Arc::clone(&telemetry),
                metrics.clone(),
                home.path().to_path_buf(),
            )
            .await;

            client
                .call("session.close", &json!({ "session_id": session_id }))
                .await;
            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
            drop(dialer);
        };

        let (serve_res, (), ()) = tokio::join!(serve, browser, scenario);
        serve_res.expect("engine stopped cleanly");
    });

    let snapshot = telemetry.lock().expect("telemetry").clone();
    (home, snapshot, metrics)
}

#[rstest]
#[case::unjudged_opened(false)]
#[case::wait_for_url(true)]
fn unjudged_and_waited_replaced_document_reclassifies_initial_block_or_advances_replacement(
    #[case] via_wait_for_url: bool,
) {
    let settings = Map::from_iter([("consent".to_owned(), json!({ "handling": "off" }))]);
    let (home, telemetry, _) = run_harness(
        BehaviorConfig::default(),
        settings,
        |mut client, cmds, _session_id, page_id, _tel, _metrics, _home| async move {
            let load_sub = client
                .start("page.on", &json!({ "page_id": page_id, "event": "load" }))
                .await;
            client.grant_credits(load_sub, 32).await;

            // Part A: Initial 403 replaced before `pageCheck` has WAF marker in initial body ->
            // `reclassify_replaced_navigation` fetches initial body and raises `blocked` (`waf`).
            let wait_a = if via_wait_for_url {
                Some(
                    client
                        .start(
                            "page.wait_for_url",
                            &json!({
                                "page_id": page_id,
                                "url": { "kind": "glob", "pattern": "**/replaced-block" },
                            }),
                        )
                        .await,
                )
            } else {
                None
            };
            cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                url: URL_REPLACED_BLOCK.to_owned(),
                redirect_from: None,
                status: 403,
                blocked_trackers: 0,
                replace_on_check: Some((URL_AFTER_BLOCK.to_owned(), 200, 2)),
                initial_body: Some(format!("<html>{WAF_MARKER}</html>")),
            }))
            .expect("send unjudged block");
            let reply_a = if let Some(id) = wait_a {
                client.answer(id).await
            } else {
                client.wait_for_load_count(1).await;
                let id = client
                    .start("page.content", &json!({ "page_id": page_id }))
                    .await;
                client.answer(id).await
            };
            assert_eq!(
                reply_a["error"]["data"]["code"],
                json!("blocked"),
                "{reply_a}"
            );
            assert_eq!(
                reply_a["error"]["data"]["cause"],
                json!("ip_block"),
                "{reply_a}"
            );

            // Consume the replacement document's load event before Part B.
            client.wait_for_load_count(2).await;
            let _ = client
                .call("page.content", &json!({ "page_id": page_id }))
                .await;

            // Part B: Initial 403 replaced before `pageCheck` is NOT a block ->
            // advances response to replacement `/replacement-ok` and settles cleanly.
            let wait_b = if via_wait_for_url {
                Some(
                    client
                        .start(
                            "page.wait_for_url",
                            &json!({
                                "page_id": page_id,
                                "url": { "kind": "glob", "pattern": "**/replaced-clean" },
                            }),
                        )
                        .await,
                )
            } else {
                None
            };
            cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                url: URL_REPLACED_CLEAN.to_owned(),
                redirect_from: None,
                status: 403,
                blocked_trackers: 0,
                replace_on_check: Some((URL_REPLACEMENT_OK.to_owned(), 200, 4)),
                initial_body: Some("<html>not a block</html>".to_owned()),
            }))
            .expect("send unjudged clean replacement");
            let reply_b = if let Some(id) = wait_b {
                client.answer(id).await
            } else {
                client.wait_for_load_count(3).await;
                let id = client
                    .start("page.content", &json!({ "page_id": page_id }))
                    .await;
                client.answer(id).await
            };
            assert!(
                reply_b.get("result").is_some(),
                "clean replacement should settle without block error: {reply_b}"
            );
            client
        },
    );

    assert!(
        telemetry.response_body_fetches.len() >= 2,
        "expected Network.getResponseBody for both replaced 403 documents: {:?}",
        telemetry.response_body_fetches
    );
    let prov = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PROVENANCE));
    assert!(
        prov.iter().any(|entry| {
            entry["action"] == "page_blocking" && entry["url"] == URL_REPLACEMENT_OK
        }),
        "expected page_blocking provenance advanced to replacement URL: {prov:?}"
    );
}

#[rstest]
#[case::unjudged_opened(false)]
#[case::wait_for_url(true)]
fn unjudged_and_waited_navigation_retries_with_filter_lists_off_when_page_check_fails(
    #[case] via_wait_for_url: bool,
) {
    let settings = Map::from_iter([
        ("consent".to_owned(), json!({ "handling": "off" })),
        (
            "session".to_owned(),
            json!({
                "page_check": {
                    "expected_page": { "kind": "css", "selector": "#app" }
                }
            }),
        ),
    ]);
    let (home, telemetry, _) = run_harness(
        BehaviorConfig {
            broken_by_lists_retry: true,
            ..BehaviorConfig::default()
        },
        settings,
        |mut client, cmds, _session_id, page_id, _tel, _metrics, _home| async move {
            let load_sub = client
                .start("page.on", &json!({ "page_id": page_id, "event": "load" }))
                .await;
            client.grant_credits(load_sub, 32).await;

            let wait_id = if via_wait_for_url {
                Some(
                    client
                        .start(
                            "page.wait_for_url",
                            &json!({
                                "page_id": page_id,
                                "url": { "kind": "glob", "pattern": "**/broken-by-lists" },
                            }),
                        )
                        .await,
                )
            } else {
                None
            };
            cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                url: URL_BROKEN_BY_LISTS.to_owned(),
                redirect_from: None,
                status: 200,
                blocked_trackers: 0,
                replace_on_check: None,
                initial_body: None,
            }))
            .expect("send broken-by-lists");

            let reply = if let Some(id) = wait_id {
                client.answer(id).await
            } else {
                client.wait_for_load_count(1).await;
                let id = client
                    .start("page.content", &json!({ "page_id": page_id }))
                    .await;
                client.answer(id).await
            };
            assert!(
                reply.get("result").is_some(),
                "unless_blocking_broke_it retry should recover unjudged page check failure: {reply}"
            );
            client
        },
    );

    assert!(
        telemetry
            .navigated_urls
            .iter()
            .any(|u| u == URL_BROKEN_BY_LISTS),
        "expected Filter-list retry Page.navigate to {URL_BROKEN_BY_LISTS}: {:?}",
        telemetry.navigated_urls
    );
    let prov = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PROVENANCE));
    assert!(
        prov.iter().any(|e| {
            e["action"] == "blocking_off"
                && e["reason"] == "page_check_failed"
                && e["learned"] == json!(true)
        }),
        "expected blocking_off provenance with learned=true: {prov:?}"
    );
}

#[test]
fn unjudged_challenge_uses_lists_blocked_watermark_for_step1_provenance_delta_and_persistence() {
    let settings = Map::from_iter([
        ("consent".to_owned(), json!({ "handling": "off" })),
        (
            "session".to_owned(),
            json!({ "recovery": { "human_pause": false } }),
        ),
    ]);
    let (home, telemetry, _) = run_harness(
        BehaviorConfig {
            challenge_clears_on_retry: true,
            cookie_on_challenge_clear: true,
            ..BehaviorConfig::default()
        },
        settings,
        |mut client, cmds, _session_id, page_id, _tel, _metrics, home_path| async move {
            let load_sub = client
                .start("page.on", &json!({ "page_id": page_id, "event": "load" }))
                .await;
            client.grant_credits(load_sub, 32).await;

            // 1. Explicit goto blocks 1 tracker -> watermark advances to 1.
            client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_WATERMARK_FIRST }),
                )
                .await;
            client.wait_for_load_count(1).await;

            // 2. Unjudged plain nav blocks 2 trackers -> `page_blocking` records delta 2 (not 3),
            //    watermark advances to 3.
            cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                url: URL_WATERMARK_SECOND.to_owned(),
                redirect_from: None,
                status: 200,
                blocked_trackers: 2,
                replace_on_check: None,
                initial_body: None,
            }))
            .expect("send wm-second");
            client.wait_for_load_count(2).await;
            let _ = client
                .call("page.content", &json!({ "page_id": page_id }))
                .await;

            assert!(
                !persisted_session_state_is_present(&home_path),
                "page_sessions.state should still be NULL before post-challenge cookie"
            );

            // 3. Unjudged challenged nav blocks 1 tracker (total 4 > watermark 3 -> touched: true),
            //    so Challenge ladder Step 1 retries with Filter lists off, clears the challenge,
            //    and persists post-recovery Session state (cookie `challenge_cleared=1`).
            let wait_id = client
                .start(
                    "page.wait_for_url",
                    &json!({
                        "page_id": page_id,
                        "url": { "kind": "glob", "pattern": "**/wm-challenge" },
                    }),
                )
                .await;
            cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                url: URL_WATERMARK_CHALLENGE.to_owned(),
                redirect_from: None,
                status: 403,
                blocked_trackers: 1,
                replace_on_check: None,
                initial_body: None,
            }))
            .expect("send wm-challenge");
            let waited = client.answer(wait_id).await;
            assert!(
                waited.get("result").is_some(),
                "Challenge ladder Step 1 must clear challenged unjudged nav via watermark touched=true: {waited}"
            );
            assert!(
                persisted_session_state_is_present(&home_path),
                "post-Challenge-ladder settlement must persist updated Session state into SQLite"
            );
            client
        },
    );

    assert_eq!(telemetry.tracker_fails, 4);
    assert!(
        telemetry
            .navigated_urls
            .iter()
            .any(|u| u == URL_WATERMARK_CHALLENGE),
        "Challenge ladder Step 1 must have issued Page.navigate retry: {:?}",
        telemetry.navigated_urls
    );
    let prov = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PROVENANCE));
    let second_blocking = prov
        .iter()
        .find(|e| e["action"] == "page_blocking" && e["url"] == URL_WATERMARK_SECOND)
        .unwrap_or_else(|| panic!("missing page_blocking for {URL_WATERMARK_SECOND}: {prov:?}"));
    assert_eq!(
        second_blocking["blocked_requests"],
        json!(2),
        "unjudged page_blocking must report delta from watermark, not cumulative total: {second_blocking}"
    );
    assert!(
        prov.iter().any(|e| {
            e["action"] == "blocking_off"
                && e["reason"] == "challenge"
                && e["learned"] == json!(true)
        }),
        "expected Challenge ladder Step 1 blocking_off provenance: {prov:?}"
    );
}

#[rstest]
#[case::unjudged_opened(false)]
#[case::wait_for_url(true)]
fn unjudged_and_waited_navigation_runs_consent_check_on_and_raises_consent_wall(
    #[case] via_wait_for_url: bool,
) {
    let settings = Map::from_iter([("consent".to_owned(), json!({ "on_wall": "report" }))]);
    let (_home, telemetry, _) = run_harness(
        BehaviorConfig {
            report_consent_wall: true,
            ..BehaviorConfig::default()
        },
        settings,
        |mut client, cmds, _session_id, page_id, _tel, _metrics, _home| async move {
            let load_sub = client
                .start("page.on", &json!({ "page_id": page_id, "event": "load" }))
                .await;
            client.grant_credits(load_sub, 32).await;

            let wait_id = if via_wait_for_url {
                Some(
                    client
                        .start(
                            "page.wait_for_url",
                            &json!({
                                "page_id": page_id,
                                "url": { "kind": "glob", "pattern": "**/wall" },
                            }),
                        )
                        .await,
                )
            } else {
                None
            };
            cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                url: URL_CONSENT_WALL.to_owned(),
                redirect_from: None,
                status: 200,
                blocked_trackers: 0,
                replace_on_check: None,
                initial_body: None,
            }))
            .expect("send consent-wall");

            let reply = if let Some(id) = wait_id {
                client.answer(id).await
            } else {
                client.wait_for_load_count(1).await;
                let id = client
                    .start("page.content", &json!({ "page_id": page_id }))
                    .await;
                client.answer(id).await
            };
            assert_eq!(reply["error"]["data"]["code"], json!("blocked"), "{reply}");
            assert_eq!(
                reply["error"]["data"]["cause"],
                json!("consent_required"),
                "{reply}"
            );
            client
        },
    );

    assert!(
        telemetry
            .page_check_consent_flags
            .iter()
            .any(|(u, flag)| u == URL_CONSENT_WALL && *flag),
        "expected ConsentCheck::On (`check_consent: true`) on {URL_CONSENT_WALL}: {:?}",
        telemetry.page_check_consent_flags
    );
}

#[rstest]
#[case::wait_for_request("page.wait_for_request", json!({ "url": { "kind": "glob", "pattern": "**/article" } }))]
#[case::wait_for_response("page.wait_for_response", json!({ "url": { "kind": "glob", "pattern": "**/article" } }))]
#[case::wait_for_url("page.wait_for_url", json!({ "url": { "kind": "glob", "pattern": "**/article" } }))]
#[case::wait_for_load_state("page.wait_for_load_state", json!({ "state": "load" }))]
fn all_four_armed_wait_handlers_run_wall_ask_verdict_on_unjudged_navigation(
    #[case] wait_method: &str,
    #[case] extra_params: Value,
) {
    let settings = Map::from_iter([
        ("consent".to_owned(), json!({ "handling": "off" })),
        ("wall".to_owned(), json!({ "on_wall": "ask" })),
    ]);
    let (home, _telemetry, _) = run_harness(
        BehaviorConfig {
            report_wall: true,
            ..BehaviorConfig::default()
        },
        settings,
        |mut client, cmds, _session_id, page_id, _tel, _metrics, _home| async move {
            let mut params = extra_params;
            params["page_id"] = json!(page_id);
            let reply = if wait_method == "page.wait_for_load_state" {
                let load_sub = client
                    .start("page.on", &json!({ "page_id": page_id, "event": "load" }))
                    .await;
                client.grant_credits(load_sub, 32).await;
                cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                    url: URL_WALL_ASK.to_owned(),
                    redirect_from: None,
                    status: 200,
                    blocked_trackers: 0,
                    replace_on_check: None,
                    initial_body: None,
                }))
                .expect("send wall-ask nav");
                client.wait_for_load_count(1).await;
                let wait_id = client.start(wait_method, &params).await;
                client.answer(wait_id).await
            } else {
                let wait_id = client.start(wait_method, &params).await;
                cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                    url: URL_WALL_ASK.to_owned(),
                    redirect_from: None,
                    status: 200,
                    blocked_trackers: 0,
                    replace_on_check: None,
                    initial_body: None,
                }))
                .expect("send wall-ask nav");
                client.answer(wait_id).await
            };
            assert!(
                reply.get("result").is_some(),
                "{wait_method} should finish cleanly after timed-out wall_ask pause: {reply}"
            );
            client
        },
    );

    let prov = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PROVENANCE));
    assert!(
        prov.iter().any(|e| e["action"] == "wall_ask_declined"),
        "{wait_method} must invoke wall_ask_verdict: {prov:?}"
    );
    let pauses = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PAUSES));
    assert_eq!(
        pauses.len(),
        1,
        "{wait_method} must raise exactly 1 wall_ask Human pause: {pauses:?}"
    );
}

#[test]
fn unjudged_login_recovery_persists_post_recovery_session_state() {
    let settings = Map::from_iter([
        ("consent".to_owned(), json!({ "handling": "off" })),
        (
            "session".to_owned(),
            json!({
                "page_check": {
                    "login_page": { "kind": "glob", "pattern": "**/login" }
                },
                "recovery": { "human_pause": false },
            }),
        ),
    ]);
    let (home, telemetry, _) = run_harness(
        BehaviorConfig::default(),
        settings,
        |mut client, cmds, session_id, page_id, _tel, _metrics, home_path| async move {
            let load_sub = client
                .start("page.on", &json!({ "page_id": page_id, "event": "load" }))
                .await;
            client.grant_credits(load_sub, 32).await;

            let _on_login = client
                .start("session.on_login", &json!({ "session_id": session_id }))
                .await;
            // Sync `session.on_login` arming via a cheap read call before triggering login page.
            let _ = client
                .call("page.content", &json!({ "page_id": page_id }))
                .await;

            assert!(
                !persisted_session_state_is_present(&home_path),
                "page_sessions.state should still be NULL before login recovery"
            );

            // Unjudged navigation originally requested `/account` and redirected to `/login`.
            cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                url: URL_LOGIN.to_owned(),
                redirect_from: Some(URL_ACCOUNT.to_owned()),
                status: 200,
                blocked_trackers: 0,
                replace_on_check: None,
                initial_body: None,
            }))
            .expect("send unjudged login");
            client.wait_for_load_count(1).await;

            // Use `page.content` (which does NOT persist state itself) so ONLY post-recovery
            // `complete_settled` can call `sessions.persist_page_state`.
            let read_call = client
                .start("page.content", &json!({ "page_id": page_id }))
                .await;
            let login_req = client.wait_for_login_request().await;

            // Simulate login setting a new auth cookie WITHOUT calling `page.goto`,
            // so `rejudge_after_recovery` reloads `/account` and ONLY post-recovery
            // `complete_settled` calls `sessions.persist_page_state`.
            cmds.send(ScriptCmd::SetCookie(Some((
                "auth".to_owned(),
                "recovered".to_owned(),
                "192.0.2.1".to_owned(),
            ))))
            .expect("set post-login cookie");
            client
                .write(&json!({
                    "jsonrpc": "2.0",
                    "id": login_req["id"],
                    "result": {},
                }))
                .await;

            let reply = client.answer(read_call).await;
            assert!(
                reply.get("result").is_some(),
                "lost-login recovery should reload `/account` and succeed: {reply}"
            );
            assert!(
                persisted_session_state_is_present(&home_path),
                "post-login-recovery settlement must persist updated Session state into SQLite"
            );
            client
        },
    );

    let _ = home;
    assert!(
        telemetry.get_cookies_calls > 0,
        "expected Storage.getCookies during persistence"
    );
}

#[test]
fn opened_deduplicates_verdicts_for_pending_unjudged_and_keeps_fallback_without_pending() {
    let settings = Map::from_iter([
        ("consent".to_owned(), json!({ "on_wall": "report" })),
        ("wall".to_owned(), json!({ "on_wall": "ask" })),
    ]);
    let (home, telemetry, metrics) = run_harness(
        BehaviorConfig {
            report_wall: true,
            ..BehaviorConfig::default()
        },
        settings,
        |mut client, cmds, _session_id, page_id, _tel, metrics, _home| async move {
            let load_sub = client
                .start("page.on", &json!({ "page_id": page_id, "event": "load" }))
                .await;
            client.grant_credits(load_sub, 32).await;

            // Part A: Pending unjudged document with wall_ask -> `opened` runs `judge_unjudged`
            // once (including `wall_ask_verdict`), returning `true` and skipping fallback checks.
            let reads_before = metrics.counted_work().read(Row::NavigationDetectionReads);
            cmds.send(ScriptCmd::Unjudged(UnjudgedSpec {
                url: URL_WALL_ASK.to_owned(),
                redirect_from: None,
                status: 200,
                blocked_trackers: 0,
                replace_on_check: None,
                initial_body: None,
            }))
            .expect("send wall-ask");
            client.wait_for_load_count(1).await;

            let _ = client
                .call("page.content", &json!({ "page_id": page_id }))
                .await;
            let reads_after = metrics.counted_work().read(Row::NavigationDetectionReads);
            assert!(
                reads_after - reads_before <= 2,
                "unjudged settlement must hold C4.detection_reads <= 2 (got {})",
                reads_after - reads_before
            );

            // Part B: No unjudged document pending -> late consent wall arrives on current doc,
            // so `opened` runs fallback `consent_verdict` and raises `blocked / consent_required`.
            let (late_ack_tx, late_ack_rx) = oneshot::channel();
            cmds.send(ScriptCmd::LateConsentWall(late_ack_tx))
                .expect("send late consent wall");
            // Wait until the consent runner has processed `detected` + `wall` and
            // received `answer` (sending `outcome` + `settled`), so `Walls` is
            // guaranteed pending or settled with the wall before `page.content`.
            late_ack_rx
                .await
                .expect("late consent wall must be answered by consent listener");
            let late_id = client
                .start("page.content", &json!({ "page_id": page_id }))
                .await;
            let late_reply = client.answer(late_id).await;
            assert_eq!(
                late_reply["error"]["data"]["code"],
                json!("blocked"),
                "fallback consent_verdict must fire when no unjudged doc is pending: {late_reply}"
            );
            assert_eq!(
                late_reply["error"]["data"]["cause"],
                json!("consent_required"),
                "{late_reply}"
            );
            client
        },
    );

    let _ = metrics;
    let wall_ask_checks = telemetry
        .page_check_consent_flags
        .iter()
        .filter(|(u, _)| u == URL_WALL_ASK)
        .count();
    assert_eq!(
        wall_ask_checks, 1,
        "opened must run pageCheck exactly once for pending unjudged document"
    );
    let pauses = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PAUSES));
    assert_eq!(
        pauses.len(),
        1,
        "opened must invoke wall_ask_verdict once (not twice): {pauses:?}"
    );
    let prov = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PROVENANCE));
    let declined_count = prov
        .iter()
        .filter(|e| e["action"] == "wall_ask_declined")
        .count();
    assert_eq!(
        declined_count, 1,
        "expected exactly 1 wall_ask_declined entry: {prov:?}"
    );
}

#[rstest]
#[case::challenged_no_ladder_or_filter_retry("challenge")]
#[case::login_page_no_recovery_ladder("login")]
#[case::page_check_failed_no_blocking_off_retry("broken")]
#[case::wall_ask_no_recursive_pause_and_persists_state("wall")]
fn judge_after_pause_uses_post_pause_no_ladders_without_recursion_or_reloads(
    #[case] scenario_kind: &str,
) {
    let settings = Map::from_iter([
        ("wall".to_owned(), json!({ "on_wall": "ask" })),
        (
            "session".to_owned(),
            json!({
                "page_check": {
                    "login_page": { "kind": "glob", "pattern": "**/login" },
                    "expected_page": { "kind": "css", "selector": "#app" },
                },
                "recovery": { "human_pause": false },
            }),
        ),
    ]);
    let (home, telemetry, _) = run_harness(
        BehaviorConfig {
            broken_by_lists_retry: true,
            challenge_clears_on_retry: true,
            report_wall: true,
            ..BehaviorConfig::default()
        },
        settings,
        |mut client, cmds, session_id, page_id, _tel, _metrics, home_path| async move {
            let load_sub = client
                .start("page.on", &json!({ "page_id": page_id, "event": "load" }))
                .await;
            client.grant_credits(load_sub, 32).await;

            let _on_login = client
                .start("session.on_login", &json!({ "session_id": session_id }))
                .await;
            let _ = client
                .call("page.content", &json!({ "page_id": page_id }))
                .await;

            let pause_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "reason": "human check", "timeout": 10_000 }),
                )
                .await;
            // Sync pause entry via a read-only call (`page.content` runs during pause).
            let _ = client
                .call("page.content", &json!({ "page_id": page_id }))
                .await;

            let nav = match scenario_kind {
                "challenge" => UnjudgedSpec {
                    url: URL_PAUSE_CHALLENGE.to_owned(),
                    redirect_from: None,
                    status: 403,
                    blocked_trackers: 1,
                    replace_on_check: None,
                    initial_body: None,
                },
                "login" => UnjudgedSpec {
                    url: URL_LOGIN.to_owned(),
                    redirect_from: None,
                    status: 200,
                    blocked_trackers: 0,
                    replace_on_check: None,
                    initial_body: None,
                },
                "broken" => UnjudgedSpec {
                    url: URL_PAUSE_BROKEN.to_owned(),
                    redirect_from: None,
                    status: 200,
                    blocked_trackers: 0,
                    replace_on_check: None,
                    initial_body: None,
                },
                "wall" => {
                    cmds.send(ScriptCmd::SetCookie(Some((
                        "human_edit".to_owned(),
                        "yes".to_owned(),
                        "pause-wall.test".to_owned(),
                    ))))
                    .expect("set human cookie");
                    UnjudgedSpec {
                        url: URL_PAUSE_WALL.to_owned(),
                        redirect_from: None,
                        status: 200,
                        blocked_trackers: 0,
                        replace_on_check: None,
                        initial_body: None,
                    }
                }
                other => panic!("unexpected case: {other}"),
            };
            cmds.send(ScriptCmd::Unjudged(nav)).expect("send pause nav");
            client.wait_for_load_count(1).await;

            client
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            let pause_reply = client.answer(pause_id).await;

            match scenario_kind {
                "challenge" => {
                    assert_eq!(
                        pause_reply["error"]["data"]["code"],
                        json!("blocked"),
                        "PostPauseNoLadders must return challenge block directly: {pause_reply}"
                    );
                    assert_eq!(
                        pause_reply["error"]["data"]["cause"],
                        json!("challenge"),
                        "{pause_reply}"
                    );
                }
                "login" => {
                    assert_eq!(
                        pause_reply["error"]["data"]["code"],
                        json!("logged_out"),
                        "PostPauseNoLadders must return logged_out directly: {pause_reply}"
                    );
                    assert!(
                        client.login_requests.is_empty(),
                        "PostPauseNoLadders must never invoke session.on_login"
                    );
                }
                "broken" => {
                    assert_eq!(
                        pause_reply["error"]["data"]["code"],
                        json!("page_check_failed"),
                        "PostPauseNoLadders must return page_check_failed directly without retry: {pause_reply}"
                    );
                }
                "wall" => {
                    assert!(
                        pause_reply.get("result").is_some(),
                        "PostPauseNoLadders must settle passing wall page without recursive pause: {pause_reply}"
                    );
                    assert!(
                        persisted_session_state_is_present(&home_path),
                        "PostPauseNoLadders must persist human-edited Session state into SQLite"
                    );
                }
                _ => unreachable!(),
            }
            client
        },
    );

    // Zero retry `Page.navigate` calls after the initial `URL_START` (excluding relay-auth `chrome://version/`).
    let site_navigations: Vec<_> = telemetry
        .navigated_urls
        .iter()
        .filter(|u| !u.starts_with("chrome://"))
        .cloned()
        .collect();
    assert_eq!(
        site_navigations,
        vec![URL_START.to_owned()],
        "PostPauseNoLadders must never reload/retry over human-edited state: {site_navigations:?}"
    );
    // `PostPauseNoLadders` must pass `ConsentCheck::Off` (`check_consent: false`).
    let post_pause_checks: Vec<_> = telemetry
        .page_check_consent_flags
        .iter()
        .filter(|(u, _)| u != URL_START)
        .collect();
    assert!(
        !post_pause_checks.is_empty() && post_pause_checks.iter().all(|(_, flag)| !*flag),
        "PostPauseNoLadders must pass ConsentCheck::Off: {post_pause_checks:?}"
    );
    let prov = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PROVENANCE));
    assert!(
        !prov.iter().any(|e| e["action"] == "blocking_off"),
        "PostPauseNoLadders must never run blocking_off retry: {prov:?}"
    );
    assert!(
        !prov.iter().any(|e| e["action"] == "wall_ask_declined"),
        "PostPauseNoLadders must never trigger wall_ask_verdict: {prov:?}"
    );
    let pauses = read_jsonl(&HomeLayout::of(home.path()).run_trace(RUN, RUN_TRACE_PAUSES));
    assert_eq!(
        pauses.len(),
        1,
        "PostPauseNoLadders must never recurse into a second Human pause: {pauses:?}"
    );
    if scenario_kind == "wall" {
        assert!(
            prov.iter()
                .any(|e| e["action"] == "page_blocking" && e["url"] == URL_PAUSE_WALL),
            "PostPauseNoLadders must record navigation Provenance on passing document: {prov:?}"
        );
    }
}
