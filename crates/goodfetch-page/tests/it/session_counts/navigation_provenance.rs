//! End-to-end ADR 0140 Q4 per-navigation Provenance integration tests over
//! [`CertifiedFakeCdp`] (spec `#4751`, ticket `#4794`).
//!
//! Proves independently against scripted browser witnesses (never trusting
//! `trace/provenance.jsonl`'s own claims):
//! - Three or more navigations (no prompt, real consent action, Filter-list
//!   retry) satisfy per-navigation Q4 bounds (`ordinary <= 1`,
//!   `consent_extra <= u64::from(consent_acted)`), Filter-list retries are
//!   preserved separately, and moving an extra entry onto a no-consent
//!   navigation while preserving the exact aggregate total fails
//!   [`verify_records_q4`].
//! - Every qualifying runner intervention witness (`DeliveredInput` even when
//!   `verified: false`, `VendorStateChange` without click input, and
//!   `EffectiveFinalHide` with `proves_visitor_choice == false`) grants `+1`,
//!   while non-qualifying work (passive `detect` across multiple frames,
//!   temporary opacity pre-hide + clear `""`, read-only main-world eval,
//!   unlanded/suppressed click `Failed`, failed `CSS.setStyleSheetText`, and
//!   `Wall` / `verified: None`) grants `0` extra allowance while retaining
//!   `Left`, `Wall`, and `Failed` observations inside the single allowed entry.
//! - Across multiple frames and Page reuse, ordered outcomes (`Failed` ->
//!   `Hidden`) stay pinned to their owning navigation, multiple interventions
//!   on one navigation still admit at most `+1`, `C7.runner_registrations == 1`
//!   per opened Page stays separate from per-frame `START` executions,
//!   non-runner actors (`Person`, `GuardLift`, `OrdinaryFiltering`,
//!   `DecisionProvider`, `AgentEffect`) stay strictly separate, and `#4063`
//!   `SitePreferencesNote` attaches to the ordinary entry without duplicating
//!   an event.
//! - With `provenance.log: false`, a late prompt, and a coincident Filter-list
//!   retry, `trace/provenance.jsonl` is absent and `E5.formatting_off == 0`,
//!   `E5.file_opens == 0`, `E5.spawns == 0`, while `AuditLog`
//!   (`CONSENT_WALL_ACCEPTED`) and `RunIndex` (`needs_you.list`) remain intact.
#![expect(
    clippy::disallowed_types,
    reason = "test harness shares witness telemetry between the scripted CDP browser task and assertions"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::runs::{Driving, EndedBy, Start};
use goodfetch_engine::settings::Opening;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Engine, Handler, Identity,
};
use goodfetch_page::blocks::{Block, BlockClassifier};
use goodfetch_page::navigation_provenance::{
    NavigationKey, parse_provenance_entries, verify_records_q4,
};
use goodfetch_page::{Launcher, Party};
use goodfetch_protocol::audit::CONSENT_WALL_ACCEPTED;
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::page::{PageId, PageResponse};
use goodfetch_protocol::run::{RunId, RunKind, Tags};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::{Hello, HomeLayout};
use goodfetch_test_support::CertifiedFakeCdp;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use crate::session_counts::session::{
    Client, Page, RUN, Wire, answered_with, dependencies, devtools_listener,
};

const CONSENT_BINDING: &str = "__goodfetch_consent__";
const CHALLENGE_MARKER: &str = "captcha-delivery";
const TRACKER_SCRIPT: &str = "http://192.0.2.1/js/adobe-analytics.js";
const SUBFRAME_ID: &str = "SUBFRAME-1";

const PREHIDE_CSS: &str =
    "#banner { opacity: 0 !important; z-index: -1 !important; pointer-events: none !important; }";
const FINAL_HIDE_CSS: &str = "#notice { display: none !important; z-index: -1 !important; pointer-events: none !important; }";

const URL_PLAIN: &str = "http://192.0.2.1/plain";
const URL_CLICK_REFUSED: &str = "http://192.0.2.1/click-refused";
const URL_CLICK_UNVERIFIED: &str = "http://192.0.2.1/click-unverified";
const URL_VENDOR_API: &str = "http://192.0.2.1/vendor-api";
const URL_FINAL_HIDE: &str = "http://192.0.2.1/final-hide";
const URL_PREHIDE_LEFT: &str = "http://192.0.2.1/prehide-left";
const URL_SUPPRESSED_CLICK: &str = "http://192.0.2.1/suppressed-click";
const URL_FAILED_SHEET_WALL: &str = "http://failed-sheet.test/wall";
const URL_CHALLENGE_RETRY: &str = "http://192.0.2.1/challenge-retry";
const URL_MULTIFRAME_DETECT: &str = "http://192.0.2.1/multiframe-detect";
const URL_MULTIFRAME_ORDERED: &str = "http://192.0.2.1/multiframe-ordered";
const URL_REUSED_PLAIN: &str = "http://192.0.2.1/reused-plain";
const URL_APPROVED_WALL: &str = "http://approved-wall.test/wall";
const URL_UNAPPROVED_WALL: &str = "http://unapproved-wall.test/wall";
const URL_COINCIDENT_LATE_RETRY: &str = "http://192.0.2.1/coincident-late-retry";
const URL_PREFS_HEADERS: &str = "http://192.0.2.1/prefs-headers";
const URL_PREFS_ABSENT: &str = "http://192.0.2.1/prefs-absent";
const URL_PREFS_PASSIVE_CONSENT: &str = "http://192.0.2.1/prefs-passive-consent";

const START_FOXHOUND_RUN: Operation = Operation {
    name: "test.start_foxhound_run",
    description: "Starts a Foxhound Run with caller settings for provenance.log tests.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: PROTOCOL_VERSION,
};

/// Classifies `403` pages containing [`CHALLENGE_MARKER`] as a Challenge so
/// Filter-list retries run through ADR 0047's `blocking_off` path.
struct ChallengeMarkerClassifier;

impl BlockClassifier for ChallengeMarkerClassifier {
    fn classify(&self, response: &PageResponse, party: Party, markup: &str) -> Option<Block> {
        if party == Party::Proxy {
            return None;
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
            403 => &[CHALLENGE_MARKER],
            _ => &[],
        }
    }
}

/// Independent browser-side witness log observed directly on the CDP wire
/// (never derived from `trace/provenance.jsonl`).
#[derive(Debug, Default)]
struct BrowserWitnesses {
    /// Ordered `(url, loader_id)` for every main-frame navigation committed.
    navigations: Vec<(String, String)>,
    /// Main-frame `loader_id`s where a trusted click landed through the guard.
    delivered_input_loaders: BTreeSet<String>,
    /// Main-frame `loader_id`s where a state-changing vendor API or consent
    /// cookie diff occurred.
    vendor_state_change_loaders: BTreeSet<String>,
    /// Main-frame `loader_id`s where `CSS.setStyleSheetText` succeeded with an
    /// effective final-hide rule.
    effective_final_hide_loaders: BTreeSet<String>,
    /// Total `START` invocations across all frames and documents.
    start_executions: u64,
    /// Total `Page.addScriptToEvaluateOnNewDocument` consent bundle installs.
    runner_script_adds: u64,
}

impl BrowserWitnesses {
    fn acted_loaders(&self) -> BTreeSet<String> {
        let mut acted = BTreeSet::new();
        acted.extend(self.delivered_input_loaders.iter().cloned());
        acted.extend(self.vendor_state_change_loaders.iter().cloned());
        acted.extend(self.effective_final_hide_loaders.iter().cloned());
        acted
    }

    fn loader_of(&self, url: &str) -> String {
        self.navigations.iter().find(|(u, _)| u == url).map_or_else(
            || panic!("no navigation recorded for {url}: {:?}", self.navigations),
            |(_, loader)| loader.clone(),
        )
    }

    fn loaders_of(&self, url: &str) -> Vec<String> {
        self.navigations
            .iter()
            .filter(|(u, _)| u == url)
            .map(|(_, loader)| loader.clone())
            .collect()
    }
}

struct PausedItem {
    session_id: String,
    frame_id: String,
    loader: String,
    network_id: String,
    url: String,
    is_document: bool,
    status: u16,
    status_text: &'static str,
    emit_tracker_subresource: bool,
    emit_subframe: bool,
}

struct ContextMeta {
    url: String,
    main_loader: String,
    is_subframe: bool,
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

fn extra_response_headers(url: &str) -> &'static [(&'static str, &'static str)] {
    match url {
        URL_PREFS_HEADERS => &[
            ("Content-Usage", "ai-use=n, train-ai=n\ntrain-ai=y"),
            ("TDM-Reservation", "1"),
        ],
        URL_PREFS_ABSENT => &[
            ("Content-Usage", "Train-AI=n"),
            ("tdm-reservation", "invalid"),
        ],
        URL_PREFS_PASSIVE_CONSENT => &[("Content-Usage", "ai-use=n"), ("tdm-reservation", "0")],
        _ => &[],
    }
}

fn subframe_conflicting_headers(url: &str) -> &'static [(&'static str, &'static str)] {
    match url {
        URL_PREFS_HEADERS => &[
            ("Content-Usage", "ai-use=y, train-ai=n"),
            ("tdm-reservation", "0"),
        ],
        URL_PREFS_PASSIVE_CONSENT => &[("Content-Usage", "ai-use=y"), ("tdm-reservation", "1")],
        _ => &[],
    }
}

fn doc_lifecycle_events(
    session_id: &str,
    frame_id: &str,
    loader: &str,
    request_id: &str,
    url: &str,
    status: u16,
    status_text: &str,
) -> Vec<Value> {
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
    let mut headers =
        Map::from_iter([("Content-Type".to_owned(), json!("text/html; charset=utf-8"))]);
    for &(name, value) in extra_response_headers(url) {
        headers.insert(name.to_owned(), json!(value));
    }
    let mut events = vec![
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
                    "status": status,
                    "statusText": status_text,
                    "headers": Value::Object(headers),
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
                "requestId": request_id,
                "timestamp": 0.0,
                "dataLength": 100,
                "encodedDataLength": 100,
            },
        }),
        json!({
            "method": "Network.loadingFinished",
            "sessionId": session_id,
            "params": {
                "requestId": request_id,
                "timestamp": 0.0,
                "encodedDataLength": 100.0,
            },
        }),
    ];
    let sub_headers = subframe_conflicting_headers(url);
    if !sub_headers.is_empty() {
        let sub_req = format!("{request_id}-sub-doc");
        let sub_url = format!("{url}#subframe");
        let mut sub_map =
            Map::from_iter([("Content-Type".to_owned(), json!("text/html; charset=utf-8"))]);
        for &(name, value) in sub_headers {
            sub_map.insert(name.to_owned(), json!(value));
        }
        // Intentionally reuse `loader` on the subframe document to prove
        // `tracked.is_main_frame_document` prevents subframe responses from
        // overwriting the main frame's attached `SitePreferencesNote`.
        events.push(json!({
            "method": "Network.requestWillBeSent",
            "sessionId": session_id,
            "params": {
                "requestId": sub_req,
                "loaderId": loader,
                "documentURL": sub_url,
                "request": {
                    "url": sub_url,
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
                "frameId": SUBFRAME_ID,
            },
        }));
        events.push(json!({
            "method": "Network.responseReceived",
            "sessionId": session_id,
            "params": {
                "requestId": sub_req,
                "loaderId": loader,
                "timestamp": 0.0,
                "type": "Document",
                "response": {
                    "url": sub_url,
                    "status": 200,
                    "statusText": "OK",
                    "headers": Value::Object(sub_map),
                    "mimeType": "text/html",
                    "charset": "utf-8",
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 64.0,
                    "securityState": "neutral",
                },
                "hasExtraInfo": false,
                "frameId": SUBFRAME_ID,
            },
        }));
        events.push(json!({
            "method": "Network.loadingFinished",
            "sessionId": session_id,
            "params": {
                "requestId": sub_req,
                "timestamp": 0.0,
                "encodedDataLength": 64.0,
            },
        }));
    }
    events.extend([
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

fn subframe_navigated_event(
    session_id: &str,
    parent_frame: &str,
    main_loader: &str,
    url: &str,
) -> Value {
    json!({
        "method": "Page.frameNavigated",
        "sessionId": session_id,
        "params": {
            "frame": {
                "id": SUBFRAME_ID,
                "parentId": parent_frame,
                "loaderId": format!("{main_loader}-sub"),
                "url": format!("{url}#subframe"),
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
    })
}

fn is_challenge_retry_url(url: &str) -> bool {
    url == URL_CHALLENGE_RETRY || url == URL_COINCIDENT_LATE_RETRY
}

fn has_subframe(url: &str) -> bool {
    matches!(
        url,
        URL_MULTIFRAME_DETECT
            | URL_MULTIFRAME_ORDERED
            | URL_PREFS_HEADERS
            | URL_PREFS_PASSIVE_CONSENT
    )
}

fn is_multiframe_detect_url(url: &str) -> bool {
    matches!(url, URL_MULTIFRAME_DETECT | URL_PREFS_PASSIVE_CONSENT)
}

/// Independent fake-browser witness predicate for final-hide CSS (intentionally
/// decoupled from production `is_final_hide_sheet`).
fn literal_final_hide_css(text: &str) -> bool {
    text.contains("display: none") || text.contains("visibility: hidden")
}

/// Scripted CDP browser server backing all Q4 end-to-end tests.
async fn run_q4_browser(
    mut wire: Wire,
    witnesses: Arc<Mutex<BrowserWitnesses>>,
    mut late_trigger: Option<(mpsc::Receiver<()>, oneshot::Sender<()>)>,
) {
    let mut fake = CertifiedFakeCdp::new();
    let mut page = Page::blank();
    let mut fetch_enabled: BTreeSet<String> = BTreeSet::new();
    let mut paused: BTreeMap<String, PausedItem> = BTreeMap::new();
    let mut next_req = 0_u64;

    let mut current_url = String::new();
    let mut current_loader = String::new();
    let mut current_session = String::new();
    let mut current_main_ctx: Option<u64> = None;
    let mut next_sub_ctx = 9_000_u64;
    let mut contexts: BTreeMap<u64, ContextMeta> = BTreeMap::new();
    let mut guard_objects: BTreeMap<String, u64> = BTreeMap::new();
    let mut main_world_objects: BTreeMap<String, u64> = BTreeMap::new();
    let mut click_check_attempts: BTreeMap<u64, u64> = BTreeMap::new();
    let mut challenge_loads: BTreeMap<String, u64> = BTreeMap::new();
    let mut sheet_to_loader: BTreeMap<String, String> = BTreeMap::new();
    let mut accepted_wall_cookie_ready = false;
    let mut pending_late_prompt: Option<(String, u64, String)> = None;
    let mut late_done_tx = late_trigger.as_mut().map(|(_, tx)| {
        let (placeholder, _) = oneshot::channel();
        std::mem::replace(tx, placeholder)
    });
    let mut late_rx = late_trigger.map(|(rx, _)| rx);
    let mut detect_main_ctx: Option<(String, u64)> = None;
    let mut detect_subframe_started = false;
    let mut ordered_main_ctx: Option<(String, u64)> = None;
    let mut ordered_subframe_failed = false;

    loop {
        let next_raw = match late_rx.as_mut() {
            Some(rx) => tokio::select! {
                raw = wire.next() => raw,
                Some(()) = rx.recv() => {
                    let (sid, ctx, _url) = pending_late_prompt
                        .take()
                        .expect("pending_late_prompt must be armed on retried document before trigger");
                    let late = binding_event(
                        &sid,
                        ctx,
                        &json!({ "kind": "sheet", "id": 99, "text": FINAL_HIDE_CSS }),
                    );
                    if !wire.send(late.to_string()).await {
                        return;
                    }
                    continue;
                }
            },
            None => wire.next().await,
        };
        let Some(raw) = next_raw else {
            return;
        };

        let command: Value = serde_json::from_str(&raw).expect("invariant: CDP JSON");
        let id = command["id"].as_u64().expect("invariant: CDP id");
        let method = command["method"].as_str().unwrap_or_default();
        let params = &command["params"];
        let session_id = command["sessionId"].as_str();
        let frame_id = session_id
            .and_then(|sid| fake.frame_id_for_session(sid))
            .unwrap_or("TARGET-1")
            .to_owned();

        if let Some(sid) = session_id {
            current_session = sid.to_owned();
        }

        let mut custom_result: Option<Result<(Value, Vec<Value>), Value>> = None;

        match method {
            "Page.createIsolatedWorld" => {
                if params["frameId"].as_str() == Some(SUBFRAME_ID) {
                    next_sub_ctx += 1;
                    let ctx = next_sub_ctx;
                    custom_result = Some(Ok((json!({ "executionContextId": ctx }), Vec::new())));
                }
            }
            "Page.addScriptToEvaluateOnNewDocument" => {
                if params["worldName"].as_str() == Some("goodfetch-guard")
                    && params["source"]
                        .as_str()
                        .is_some_and(|src| src.contains("goodfetch.consent"))
                {
                    witnesses
                        .lock()
                        .expect("invariant: witnesses lock")
                        .runner_script_adds += 1;
                }
            }
            "CSS.setStyleSheetText" => {
                let sheet_id = params["styleSheetId"].as_str().unwrap_or_default();
                let text = params["text"].as_str().unwrap_or_default();
                let loader = sheet_to_loader
                    .get(sheet_id)
                    .cloned()
                    .unwrap_or_else(|| current_loader.clone());
                if current_url == URL_FAILED_SHEET_WALL && literal_final_hide_css(text) {
                    custom_result = Some(Err(json!({
                        "code": -32000,
                        "message": "Could not set style sheet text",
                    })));
                } else if literal_final_hide_css(text) && text.contains("#notice") {
                    witnesses
                        .lock()
                        .expect("invariant: witnesses lock")
                        .effective_final_hide_loaders
                        .insert(loader);
                }
            }
            "DOM.describeNode" => {
                let obj = params["objectId"].as_str().unwrap_or_default();
                let backend_id = main_world_objects
                    .get(obj)
                    .copied()
                    .and_then(|c| i64::try_from(c).ok())
                    .unwrap_or(1);
                custom_result = Some(Ok((
                    json!({
                        "node": {
                            "nodeId": 1,
                            "backendNodeId": backend_id,
                            "nodeType": 9,
                            "nodeName": "#document",
                            "localName": "",
                            "nodeValue": "",
                        }
                    }),
                    Vec::new(),
                )));
            }
            "DOM.resolveNode" => {
                let backend = params["backendNodeId"].as_u64().unwrap_or(1);
                let obj_id = format!("main-doc-{backend}");
                main_world_objects.insert(obj_id.clone(), backend);
                custom_result = Some(Ok((
                    json!({
                        "object": {
                            "type": "object",
                            "objectId": obj_id,
                        }
                    }),
                    Vec::new(),
                )));
            }
            "DOM.getFrameOwner" => {
                custom_result = Some(Ok((json!({ "backendNodeId": 42 }), Vec::new())));
            }
            "DOM.scrollIntoViewIfNeeded" => {
                custom_result = Some(Ok((json!({}), Vec::new())));
            }
            "DOM.getBoxModel" => {
                custom_result = Some(Ok((
                    json!({
                        "model": {
                            "content": [0.0, 0.0, 400.0, 0.0, 400.0, 300.0, 0.0, 300.0],
                            "padding": [0.0, 0.0, 400.0, 0.0, 400.0, 300.0, 0.0, 300.0],
                            "border": [0.0, 0.0, 400.0, 0.0, 400.0, 300.0, 0.0, 300.0],
                            "margin": [0.0, 0.0, 400.0, 0.0, 400.0, 300.0, 0.0, 300.0],
                            "width": 400,
                            "height": 300,
                        }
                    }),
                    Vec::new(),
                )));
            }
            "Storage.getCookies" => {
                let cookies = if accepted_wall_cookie_ready {
                    witnesses
                        .lock()
                        .expect("invariant: witnesses lock")
                        .vendor_state_change_loaders
                        .insert(current_loader.clone());
                    json!([{
                        "name": "euconsent-v2",
                        "value": "accepted",
                        "domain": "approved-wall.test",
                        "path": "/",
                        "expires": -1.0,
                        "size": 20,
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
                custom_result = Some(Ok((json!({ "cookies": cookies }), Vec::new())));
            }
            "Runtime.evaluate" => {
                let expr = params["expression"].as_str().unwrap_or_default();
                let ctx = params["contextId"].as_u64().unwrap_or(0);
                if expr == "document" {
                    let obj_id = format!("iso-doc-{ctx}");
                    main_world_objects.insert(obj_id.clone(), ctx);
                    custom_result = Some(Ok((
                        json!({ "result": { "type": "object", "objectId": obj_id } }),
                        Vec::new(),
                    )));
                } else if params["returnByValue"] == json!(false) {
                    let obj_id = format!("guard-bundle-{ctx}");
                    guard_objects.insert(obj_id.clone(), ctx);
                    custom_result = Some(Ok((
                        json!({ "result": { "type": "object", "objectId": obj_id } }),
                        Vec::new(),
                    )));
                }
            }
            "Runtime.callFunctionOn" => {
                let fn_decl = params["functionDeclaration"].as_str().unwrap_or_default();
                let arg0 = &params["arguments"][0]["value"];
                let sid = session_id.unwrap_or(&current_session);
                if let Some(obj_id) = params["objectId"].as_str() {
                    if let Some(&ctx) = guard_objects.get(obj_id) {
                        let meta = contexts.get(&ctx);
                        let is_suppressed = meta.is_some_and(|m| {
                            m.url == URL_SUPPRESSED_CLICK
                                || (m.url == URL_MULTIFRAME_ORDERED && m.is_subframe)
                        });
                        if fn_decl.contains("this.check(") {
                            let tries = click_check_attempts.entry(ctx).or_insert(0);
                            *tries += 1;
                            let val = if is_suppressed && *tries > 1 {
                                json!({ "state": "invalid", "selector": "#suppressed", "message": "suppressed" })
                            } else {
                                json!({ "state": "armed", "x": 100.0, "y": 200.0 })
                            };
                            custom_result = Some(Ok((
                                json!({ "result": { "type": "object", "value": val } }),
                                Vec::new(),
                            )));
                        } else if fn_decl.contains("this.disarm()") {
                            let val = if is_suppressed {
                                json!({ "state": "intercepted", "observed": "overlay" })
                            } else {
                                if let Some(m) = meta {
                                    witnesses
                                        .lock()
                                        .expect("invariant: witnesses lock")
                                        .delivered_input_loaders
                                        .insert(m.main_loader.clone());
                                }
                                json!({ "state": "landed" })
                            };
                            custom_result = Some(Ok((
                                json!({ "result": { "type": "object", "value": val } }),
                                Vec::new(),
                            )));
                        }
                    } else if let Some(&ctx) = main_world_objects.get(obj_id) {
                        if (fn_decl.contains("Cookiebot.decline()")
                            || fn_decl.contains("Didomi.setUserDisagreeToAll()"))
                            && let Some(m) = contexts.get(&ctx)
                        {
                            witnesses
                                .lock()
                                .expect("invariant: witnesses lock")
                                .vendor_state_change_loaders
                                .insert(m.main_loader.clone());
                        }
                        custom_result = Some(Ok((
                            json!({ "result": { "type": "boolean", "value": true } }),
                            Vec::new(),
                        )));
                    }
                } else if fn_decl.contains("function pageCheck(") {
                    let is_first_challenge = is_challenge_retry_url(&current_url)
                        && challenge_loads.get(&current_url).copied().unwrap_or(0) == 1;
                    let markers = if is_first_challenge {
                        vec![CHALLENGE_MARKER]
                    } else {
                        Vec::new()
                    };
                    let check_consent = arg0["check_consent"] == json!(true);
                    let stands = if check_consent
                        && !matches!(
                            current_url.as_str(),
                            URL_PLAIN | URL_REUSED_PLAIN | URL_PREFS_HEADERS | URL_PREFS_ABSENT
                        )
                        && !is_challenge_retry_url(&current_url)
                    {
                        "detected"
                    } else {
                        "none"
                    };
                    let encoding = (arg0["read_encoding"] == json!(true)).then_some("UTF-8");
                    custom_result = Some(Ok((
                        json!({
                            "result": {
                                "type": "object",
                                "value": {
                                    "markers": markers,
                                    "found": [],
                                    "password": false,
                                    "robots": [],
                                    "consent": stands,
                                    "encoding": encoding,
                                }
                            }
                        }),
                        Vec::new(),
                    )));
                } else if fn_decl.starts_with("function url()") {
                    custom_result = Some(Ok((
                        json!({ "result": { "type": "string", "value": current_url } }),
                        Vec::new(),
                    )));
                } else if fn_decl.contains("pointermove") || fn_decl.contains("pointerover") {
                    custom_result = Some(Ok((
                        json!({ "result": { "type": "string", "value": "over" } }),
                        Vec::new(),
                    )));
                } else if fn_decl.contains("localStorage") {
                    custom_result = Some(Ok((
                        json!({ "result": { "type": "object", "subtype": "null", "value": null } }),
                        Vec::new(),
                    )));
                } else if fn_decl.starts_with("function start(") {
                    witnesses
                        .lock()
                        .expect("invariant: witnesses lock")
                        .start_executions += 1;
                    let ctx = params["executionContextId"].as_u64().unwrap_or(0);
                    let answering = arg0["answering"] != json!(false);
                    let events = if let Some(meta) = contexts.get(&ctx) {
                        if !meta.is_subframe
                            && meta.url == URL_COINCIDENT_LATE_RETRY
                            && challenge_loads
                                .get(URL_COINCIDENT_LATE_RETRY)
                                .copied()
                                .unwrap_or(0)
                                >= 2
                        {
                            pending_late_prompt = Some((sid.to_owned(), ctx, meta.url.clone()));
                        }
                        if !answering && is_multiframe_detect_url(&meta.url) {
                            let mut reports = Vec::new();
                            if meta.is_subframe {
                                detect_subframe_started = true;
                                reports.push(binding_event(
                                    sid,
                                    ctx,
                                    &json!({
                                        "kind": "outcome",
                                        "url": meta.url,
                                        "action": "left",
                                        "rule": "iframe-detect",
                                    }),
                                ));
                                reports.push(binding_event(
                                    sid,
                                    ctx,
                                    &json!({ "kind": "settled" }),
                                ));
                                if let Some((main_sid, main_ctx)) = &detect_main_ctx {
                                    reports.push(binding_event(
                                        main_sid,
                                        *main_ctx,
                                        &json!({ "kind": "settled" }),
                                    ));
                                }
                            } else {
                                detect_main_ctx = Some((sid.to_owned(), ctx));
                                reports.push(binding_event(
                                    sid,
                                    ctx,
                                    &json!({ "kind": "detected" }),
                                ));
                                reports.push(binding_event(
                                    sid,
                                    ctx,
                                    &json!({
                                        "kind": "outcome",
                                        "url": meta.url,
                                        "action": "left",
                                        "rule": "main-detect",
                                    }),
                                ));
                                if detect_subframe_started {
                                    reports.push(binding_event(
                                        sid,
                                        ctx,
                                        &json!({ "kind": "settled" }),
                                    ));
                                }
                            }
                            reports
                        } else if answering
                            && meta.url == URL_MULTIFRAME_ORDERED
                            && !meta.is_subframe
                        {
                            ordered_main_ctx = Some((sid.to_owned(), ctx));
                            let mut reports =
                                vec![binding_event(sid, ctx, &json!({ "kind": "detected" }))];
                            if ordered_subframe_failed {
                                reports.push(binding_event(
                                    sid,
                                    ctx,
                                    &json!({ "kind": "sheet", "id": 21, "text": FINAL_HIDE_CSS }),
                                ));
                            }
                            reports
                        } else {
                            start_reports(sid, ctx, meta, answering)
                        }
                    } else {
                        Vec::new()
                    };
                    custom_result = Some(Ok((
                        json!({ "result": { "type": "string", "value": "started" } }),
                        events,
                    )));
                } else if fn_decl.starts_with("function answer(") {
                    let ctx = params["executionContextId"].as_u64().unwrap_or(0);
                    let req_id = arg0["id"].as_u64().unwrap_or(0);
                    let req_val = &arg0["value"];
                    let events = if let Some(meta) = contexts.get(&ctx) {
                        if meta.url == URL_APPROVED_WALL
                            && req_id == 1
                            && req_val == &json!("accept")
                        {
                            accepted_wall_cookie_ready = true;
                        }
                        if req_id == 100 {
                            if let Some(tx) = late_done_tx.take() {
                                let _ = tx.send(());
                            }
                            Vec::new()
                        } else if meta.url == URL_MULTIFRAME_ORDERED && req_id == 10 {
                            ordered_subframe_failed = true;
                            let mut reports = vec![
                                binding_event(
                                    sid,
                                    ctx,
                                    &json!({
                                        "kind": "outcome",
                                        "url": format!("{}#subframe", meta.url),
                                        "action": "failed",
                                        "rule": "subframe-click",
                                        "verified": false,
                                    }),
                                ),
                                binding_event(sid, ctx, &json!({ "kind": "settled" })),
                            ];
                            if let Some((main_sid, main_ctx)) = &ordered_main_ctx {
                                reports.push(binding_event(
                                    main_sid,
                                    *main_ctx,
                                    &json!({ "kind": "sheet", "id": 21, "text": FINAL_HIDE_CSS }),
                                ));
                            }
                            reports
                        } else {
                            answer_reports(sid, ctx, meta, req_id, req_val)
                        }
                    } else {
                        Vec::new()
                    };
                    custom_result = Some(Ok((
                        json!({ "result": { "type": "boolean", "value": true } }),
                        events,
                    )));
                }
            }
            _ => {}
        }

        let (answer, mut events) = if let Some(custom) = custom_result {
            match custom {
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
            }
        } else {
            match answered_with(&mut fake, &raw, method, params, &frame_id, &mut page) {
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
            }
        };

        if method == "CSS.createStyleSheet"
            && let Some(sheet_id) = answer["result"]["styleSheetId"].as_str()
        {
            sheet_to_loader.insert(sheet_id.to_owned(), current_loader.clone());
        } else if method == "Page.createIsolatedWorld"
            && let Some(ctx) = answer["result"]["executionContextId"].as_u64()
        {
            let target_frame = params["frameId"].as_str().unwrap_or(&frame_id).to_owned();
            let is_subframe = target_frame == SUBFRAME_ID;
            if !is_subframe {
                current_main_ctx = Some(ctx);
            }
            contexts.insert(
                ctx,
                ContextMeta {
                    url: current_url.clone(),
                    main_loader: current_loader.clone(),
                    is_subframe,
                },
            );
        } else if method == "Fetch.enable"
            && let Some(sid) = session_id
        {
            fetch_enabled.insert(sid.to_owned());
        } else if method == "Page.navigate"
            && let Some(sid) = session_id
        {
            let url = params["url"].as_str().unwrap_or_default();
            if !url.is_empty() && url != "about:blank" && !url.starts_with("chrome://") {
                let loader = answer["result"]["loaderId"]
                    .as_str()
                    .unwrap_or("loader")
                    .to_owned();
                current_url = url.to_owned();
                current_loader.clone_from(&loader);
                accepted_wall_cookie_ready = false;
                witnesses
                    .lock()
                    .expect("invariant: witnesses lock")
                    .navigations
                    .push((url.to_owned(), loader.clone()));

                let load_num = if is_challenge_retry_url(url) {
                    let entry = challenge_loads.entry(url.to_owned()).or_insert(0);
                    *entry += 1;
                    *entry
                } else {
                    1
                };
                let (status, status_text, emit_tracker) =
                    if is_challenge_retry_url(url) && load_num == 1 {
                        (403, "Forbidden", true)
                    } else {
                        (200, "OK", false)
                    };

                next_req += 1;
                let net_id = loader.clone();
                if fetch_enabled.contains(sid) {
                    let fetch_id = format!("fetch-{next_req}");
                    paused.insert(
                        fetch_id.clone(),
                        PausedItem {
                            session_id: sid.to_owned(),
                            frame_id: frame_id.clone(),
                            loader: loader.clone(),
                            network_id: net_id.clone(),
                            url: url.to_owned(),
                            is_document: true,
                            status,
                            status_text,
                            emit_tracker_subresource: emit_tracker,
                            emit_subframe: has_subframe(url),
                        },
                    );
                    events.push(json!({
                        "method": "Fetch.requestPaused",
                        "sessionId": sid,
                        "params": {
                            "requestId": fetch_id,
                            "request": {
                                "url": url,
                                "method": "GET",
                                "headers": {},
                                "initialPriority": "VeryHigh",
                                "referrerPolicy": "strict-origin-when-cross-origin",
                            },
                            "frameId": frame_id,
                            "resourceType": "Document",
                            "networkId": net_id,
                        },
                    }));
                } else {
                    events.extend(doc_lifecycle_events(
                        sid,
                        &frame_id,
                        &loader,
                        &net_id,
                        url,
                        status,
                        status_text,
                    ));
                    if has_subframe(url) {
                        events.push(subframe_navigated_event(sid, &frame_id, &loader, url));
                    }
                }
            }
        } else if method == "Fetch.continueRequest"
            && let Some(fetch_id) = params["requestId"].as_str()
            && let Some(item) = paused.get(fetch_id)
        {
            if item.is_document {
                let mut response_headers = vec![json!({
                    "name": "Content-Type",
                    "value": "text/html; charset=utf-8",
                })];
                for &(name, value) in extra_response_headers(&item.url) {
                    response_headers.push(json!({ "name": name, "value": value }));
                }
                events.push(json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": item.session_id,
                    "params": {
                        "requestId": fetch_id,
                        "request": {
                            "url": item.url,
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "frameId": item.frame_id,
                        "resourceType": "Document",
                        "responseStatusCode": item.status,
                        "responseStatusText": item.status_text,
                        "responseHeaders": response_headers,
                        "networkId": item.network_id,
                    },
                }));
            } else {
                paused.remove(fetch_id);
            }
        } else if method == "Fetch.failRequest"
            && let Some(fetch_id) = params["requestId"].as_str()
        {
            if let Some(item) = paused.remove(fetch_id)
                && !item.is_document
            {
                events.extend(doc_lifecycle_events(
                    &item.session_id,
                    &item.frame_id,
                    &item.loader,
                    &item.network_id,
                    &item.url,
                    item.status,
                    item.status_text,
                ));
            }
        } else if method == "Fetch.continueResponse"
            && let Some(fetch_id) = params["requestId"].as_str()
            && let Some(item) = paused.remove(fetch_id)
        {
            if item.emit_tracker_subresource {
                next_req += 1;
                let sub_fetch_id = format!("fetch-{next_req}");
                let sub_net_id = format!("net-{next_req}");
                paused.insert(
                    sub_fetch_id.clone(),
                    PausedItem {
                        session_id: item.session_id.clone(),
                        frame_id: item.frame_id.clone(),
                        loader: item.loader.clone(),
                        network_id: item.network_id.clone(),
                        url: item.url.clone(),
                        is_document: false,
                        status: item.status,
                        status_text: item.status_text,
                        emit_tracker_subresource: false,
                        emit_subframe: false,
                    },
                );
                events.push(json!({
                    "method": "Fetch.requestPaused",
                    "sessionId": item.session_id,
                    "params": {
                        "requestId": sub_fetch_id,
                        "request": {
                            "url": TRACKER_SCRIPT,
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "High",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "frameId": item.frame_id,
                        "resourceType": "Script",
                        "networkId": sub_net_id,
                    },
                }));
            } else {
                events.extend(doc_lifecycle_events(
                    &item.session_id,
                    &item.frame_id,
                    &item.loader,
                    &item.network_id,
                    &item.url,
                    item.status,
                    item.status_text,
                ));
                if item.emit_subframe {
                    events.push(subframe_navigated_event(
                        &item.session_id,
                        &item.frame_id,
                        &item.loader,
                        &item.url,
                    ));
                }
            }
        }

        let _ = current_main_ctx;
        if !wire.send(answer.to_string()).await {
            return;
        }
        for event in events {
            if !wire.send(event.to_string()).await {
                return;
            }
        }
    }
}

/// Emits the initial runner binding messages when `START` executes in a frame.
fn start_reports(sid: &str, ctx: u64, meta: &ContextMeta, answering: bool) -> Vec<Value> {
    if !answering {
        if is_multiframe_detect_url(&meta.url) {
            let mut reports = Vec::new();
            if !meta.is_subframe {
                reports.push(binding_event(sid, ctx, &json!({ "kind": "detected" })));
            }
            reports.push(binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "left",
                    "rule": if meta.is_subframe { "iframe-detect" } else { "main-detect" },
                }),
            ));
            reports.push(binding_event(sid, ctx, &json!({ "kind": "settled" })));
            return reports;
        }
        return Vec::new();
    }

    match meta.url.as_str() {
        URL_CLICK_REFUSED | URL_CLICK_UNVERIFIED | URL_SUPPRESSED_CLICK => vec![
            binding_event(sid, ctx, &json!({ "kind": "detected" })),
            binding_event(sid, ctx, &json!({ "kind": "click", "id": 1, "handle": 7 })),
        ],
        URL_VENDOR_API => vec![
            binding_event(sid, ctx, &json!({ "kind": "detected" })),
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "eval",
                    "id": 1,
                    "snippet": "EVAL_COOKIEBOT_3",
                    "code": "Cookiebot.decline()",
                }),
            ),
        ],
        URL_FINAL_HIDE | URL_FAILED_SHEET_WALL => vec![
            binding_event(sid, ctx, &json!({ "kind": "detected" })),
            binding_event(
                sid,
                ctx,
                &json!({ "kind": "sheet", "id": 1, "text": FINAL_HIDE_CSS }),
            ),
        ],
        URL_PREHIDE_LEFT => vec![
            binding_event(sid, ctx, &json!({ "kind": "detected" })),
            binding_event(
                sid,
                ctx,
                &json!({ "kind": "sheet", "id": 1, "text": PREHIDE_CSS }),
            ),
        ],
        URL_MULTIFRAME_ORDERED => {
            if meta.is_subframe {
                vec![binding_event(
                    sid,
                    ctx,
                    &json!({ "kind": "click", "id": 10, "handle": 11 }),
                )]
            } else {
                vec![
                    binding_event(sid, ctx, &json!({ "kind": "detected" })),
                    binding_event(
                        sid,
                        ctx,
                        &json!({ "kind": "sheet", "id": 20, "text": PREHIDE_CSS }),
                    ),
                ]
            }
        }
        URL_APPROVED_WALL | URL_UNAPPROVED_WALL => vec![
            binding_event(sid, ctx, &json!({ "kind": "detected" })),
            binding_event(
                sid,
                ctx,
                &json!({ "kind": "wall", "id": 1, "reason": "covers" }),
            ),
        ],
        _ => Vec::new(),
    }
}

/// Emits follow-up runner messages when the engine calls `ANSWER` in a frame.
fn answer_reports(
    sid: &str,
    ctx: u64,
    meta: &ContextMeta,
    req_id: u64,
    req_val: &Value,
) -> Vec<Value> {
    if req_id == 99 {
        return vec![
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "hidden",
                    "rule": "late-notice",
                }),
            ),
            binding_event(
                sid,
                ctx,
                &json!({ "kind": "wall", "id": 100, "reason": "covers" }),
            ),
        ];
    }

    match (meta.url.as_str(), req_id) {
        (URL_CLICK_REFUSED, 1) => vec![
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "refused",
                    "rule": "Onetrust",
                    "verified": true,
                }),
            ),
            binding_event(sid, ctx, &json!({ "kind": "settled" })),
        ],
        (URL_CLICK_UNVERIFIED, 1) => vec![
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "refused",
                    "rule": "Onetrust",
                    "verified": false,
                }),
            ),
            binding_event(sid, ctx, &json!({ "kind": "settled" })),
        ],
        (URL_VENDOR_API, 1) => vec![
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "refused",
                    "rule": "Cybotcookiebot",
                    "verified": true,
                }),
            ),
            binding_event(sid, ctx, &json!({ "kind": "settled" })),
        ],
        (URL_FINAL_HIDE, 1) => vec![
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "hidden",
                    "rule": "heuristic",
                }),
            ),
            binding_event(sid, ctx, &json!({ "kind": "settled" })),
        ],
        (URL_PREHIDE_LEFT, 1) => vec![binding_event(
            sid,
            ctx,
            &json!({
                "kind": "eval",
                "id": 2,
                "snippet": "EVAL_COOKIEBOT_1",
                "code": "Boolean(window.Cookiebot)",
            }),
        )],
        (URL_PREHIDE_LEFT, 2) => vec![binding_event(
            sid,
            ctx,
            &json!({ "kind": "sheet", "id": 3, "text": "" }),
        )],
        (URL_PREHIDE_LEFT, 3) => vec![
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "left",
                    "rule": "heuristic",
                }),
            ),
            binding_event(sid, ctx, &json!({ "kind": "settled" })),
        ],
        (URL_SUPPRESSED_CLICK, 1) => {
            assert_eq!(req_val, &json!(false), "suppressed click must return false");
            vec![
                binding_event(
                    sid,
                    ctx,
                    &json!({
                        "kind": "outcome",
                        "url": meta.url,
                        "action": "failed",
                        "rule": "Onetrust",
                        "verified": false,
                    }),
                ),
                binding_event(sid, ctx, &json!({ "kind": "settled" })),
            ]
        }
        (URL_FAILED_SHEET_WALL, 1) => vec![binding_event(
            sid,
            ctx,
            &json!({ "kind": "wall", "id": 2, "reason": "covers" }),
        )],
        (URL_FAILED_SHEET_WALL, 2) => vec![
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "wall",
                    "rule": "heuristic",
                    "reason": "covers",
                }),
            ),
            binding_event(sid, ctx, &json!({ "kind": "settled" })),
        ],
        (URL_MULTIFRAME_ORDERED, 10) => {
            // Subframe's click was suppressed -> emits Failed (claims Ordinary slot).
            vec![binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": format!("{}#subframe", meta.url),
                    "action": "failed",
                    "rule": "subframe-click",
                    "verified": false,
                }),
            )]
        }
        (URL_MULTIFRAME_ORDERED, 20) => {
            // Main frame waited briefly during pre-hide; now applies EffectiveFinalHide.
            vec![binding_event(
                sid,
                ctx,
                &json!({ "kind": "sheet", "id": 21, "text": FINAL_HIDE_CSS }),
            )]
        }
        (URL_MULTIFRAME_ORDERED, 21) => {
            // Main frame reports Hidden (claims ConsentExtra slot), then also runs a
            // second intervention (`EVAL_DIDOMI_OPT_OUT`) to prove multiple interventions
            // on one navigation still admit at most `+1` extra entry.
            vec![
                binding_event(
                    sid,
                    ctx,
                    &json!({
                        "kind": "outcome",
                        "url": meta.url,
                        "action": "hidden",
                        "rule": "heuristic",
                    }),
                ),
                binding_event(
                    sid,
                    ctx,
                    &json!({
                        "kind": "eval",
                        "id": 22,
                        "snippet": "EVAL_DIDOMI_OPT_OUT",
                        "code": "Didomi.setUserDisagreeToAll()",
                    }),
                ),
            ]
        }
        (URL_MULTIFRAME_ORDERED, 22) => vec![
            binding_event(
                sid,
                ctx,
                &json!({
                    "kind": "outcome",
                    "url": meta.url,
                    "action": "refused",
                    "rule": "Didomi",
                    "verified": true,
                }),
            ),
            binding_event(sid, ctx, &json!({ "kind": "settled" })),
        ],
        (URL_APPROVED_WALL, 1) => {
            assert_eq!(req_val, &json!("accept"));
            vec![
                binding_event(
                    sid,
                    ctx,
                    &json!({
                        "kind": "outcome",
                        "url": meta.url,
                        "action": "accepted",
                        "rule": "heuristic",
                        "reason": "covers",
                        "verified": true,
                    }),
                ),
                binding_event(sid, ctx, &json!({ "kind": "settled" })),
            ]
        }
        (URL_UNAPPROVED_WALL, 1) => {
            assert_eq!(req_val, &json!("block"));
            vec![
                binding_event(
                    sid,
                    ctx,
                    &json!({
                        "kind": "outcome",
                        "url": meta.url,
                        "action": "wall",
                        "rule": "heuristic",
                        "reason": "covers",
                    }),
                ),
                binding_event(sid, ctx, &json!({ "kind": "settled" })),
            ]
        }
        _ => Vec::new(),
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "reads trace/provenance.jsonl once the engine finished its Run"
)]
fn read_provenance_jsonl(home: &Path) -> Option<Vec<Value>> {
    let path = HomeLayout::of(home).run_trace(RUN, RUN_TRACE_PROVENANCE);
    let text = std::fs::read_to_string(path).ok()?;
    Some(
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).expect("invariant: JSONL provenance entry"))
            .collect(),
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "writes user configuration.toml before engine startup"
)]
fn write_user_configuration(home: &Path, body: &str) {
    let path = HomeLayout::of(home).user_configuration();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("invariant: config dir creates");
    }
    std::fs::write(path, body).expect("invariant: configuration.toml writes");
}

async fn wait_needs_you_domain(client: &mut Client, domain: &str) -> Value {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let listed = client.call("needs_you.list", &json!({})).await;
            if listed.to_string().contains(domain) {
                return listed;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("needs_you.list must expose the recorded consent wall domain")
}

fn base_settings() -> Map<String, Value> {
    Map::from_iter([
        (
            "egress".to_owned(),
            json!({
                "private_ranges": [
                    "192.0.2.0/24",
                    "failed-sheet.test",
                    "approved-wall.test",
                    "unapproved-wall.test",
                ]
            }),
        ),
        (
            "network".to_owned(),
            json!({
                "resolve": {
                    "failed-sheet.test": ["192.0.2.1"],
                    "approved-wall.test": ["192.0.2.1"],
                    "unapproved-wall.test": ["192.0.2.1"],
                }
            }),
        ),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 1, "challenge": 2_000 }),
        ),
        (
            "session".to_owned(),
            json!({ "recovery": { "human_pause": false } }),
        ),
    ])
}

/// Proves ADR 0140 Q4 across >=3 navigations (no prompt, real consent click,
/// and Filter-list retry) over `CertifiedFakeCdp` and verifies that moving the
/// extra entry onto a no-consent navigation while preserving the exact
/// aggregate count and plausible average fails `verify_records_q4` against
/// independent browser witnesses (spec `#4751`, `#4794`).
#[test]
fn three_navigations_and_misplaced_entry_counterexample_over_cdp() {
    let home = tempfile::tempdir().expect("invariant: temporary home creates");
    let metrics = Metrics::none();
    let witnesses = Arc::new(Mutex::new(BrowserWitnesses::default()));
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");

    let page_id = runtime.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let browser_witnesses = Arc::clone(&witnesses);
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                run_q4_browser(wire, browser_witnesses, None).await;
            }
        };

        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_page::contribution_with(
                (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                RecordingGate::new(),
                Arc::new(ChallengeMarkerClassifier),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("invariant: engine composes")
            .with_metrics(metrics.clone());

        let (network, dialer) = transport::in_memory();
        let serve = engine.run_attached(Network::InMemory(network), dependencies(home.path()));

        let drive = async {
            let mut client = Client::connected(&dialer).await;
            client
                .call(
                    HELLO,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .params(),
                )
                .await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": RUN,
                        "settings": base_settings(),
                    }),
                )
                .await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let page_id = opened["page_id"].as_str().expect("page opened").to_owned();

            // 1. Plain page with no consent prompt.
            let id1 = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_PLAIN }),
                )
                .await;
            let r1 = client.answer(id1).await;
            assert_eq!(r1["result"]["response"]["status"], json!(200), "{r1}");

            // 2. Real consent action via delivered trusted input (Refused, verified: true).
            let id2 = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_CLICK_REFUSED }),
                )
                .await;
            let r2 = client.answer(id2).await;
            assert_eq!(r2["result"]["response"]["status"], json!(200), "{r2}");

            // 3. Challenge page with Filter-list-blocked subresource -> ADR 0047 Filter-list retry.
            let id3 = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_CHALLENGE_RETRY }),
                )
                .await;
            let r3 = client.answer(id3).await;
            assert_eq!(r3["result"]["response"]["status"], json!(200), "{r3}");

            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            drop(client);
            page_id
        };

        let (_, page_id, ()) = tokio::join!(serve, drive, browser);
        page_id
    });

    let entries = read_provenance_jsonl(home.path()).expect("trace/provenance.jsonl written");
    let summary = parse_provenance_entries(&entries);
    let w = witnesses.lock().expect("invariant: witnesses lock");

    let plain_loader = w.loader_of(URL_PLAIN);
    let consent_loader = w.loader_of(URL_CLICK_REFUSED);
    let acted_loaders = w.acted_loaders();
    assert_eq!(
        acted_loaders,
        BTreeSet::from([consent_loader.clone()]),
        "only the delivered-input click navigation should have an independent consent witness"
    );
    assert_eq!(w.navigations.len(), 4, "3 calls + 1 Filter-list retry load");

    verify_records_q4(&summary.by_navigation, |key, _| {
        acted_loaders.contains(&key.loader_id)
    })
    .expect("valid run satisfies Q4 per navigation");

    let plain_key = NavigationKey::new(PageId(page_id.clone()), plain_loader.clone());
    let consent_key = NavigationKey::new(PageId(page_id), consent_loader.clone());
    assert_eq!(summary.by_navigation[&plain_key].ordinary_entries, 1);
    assert_eq!(summary.by_navigation[&plain_key].consent_extra_entries, 0);
    assert_eq!(summary.by_navigation[&consent_key].ordinary_entries, 1);
    assert_eq!(summary.by_navigation[&consent_key].consent_extra_entries, 1);
    assert_eq!(
        summary.total_filter_list_retries, 1,
        "Filter-list retry evidence must be preserved separately from C4"
    );

    let work = metrics.counted_work();
    assert_eq!(
        summary.total_c4_entries,
        work.read(Row::NavigationProvenanceEntries),
        "C4.provenance_entries must match parsed JSONL C4 entries"
    );
    assert!(work.read(Row::NavigationDetectionReads) <= 2 * 4);
    assert_eq!(work.read(Row::NavigationCompilations), 0);
    assert_eq!(work.read(Row::NavigationScriptCompilations), 0);
    assert_eq!(work.read(Row::RunnerRegistrations), 1);
    assert!(work.read(Row::PageOpeningCommands) <= 13);

    // Counterexample A: move the consent_extra entry from `consent_loader` onto
    // `plain_loader`, preserving the EXACT aggregate C4 total and plausible average.
    let mut moved_consent = entries.clone();
    let moved_slot = moved_consent
        .iter_mut()
        .find(|entry| {
            entry["action"] == json!("consent") && entry["loader_id"] == json!(&consent_loader)
        })
        .expect("consent extra entry exists in trace/provenance.jsonl");
    moved_slot["loader_id"] = json!(&plain_loader);

    let moved_summary = parse_provenance_entries(&moved_consent);
    assert_eq!(
        moved_summary.total_c4_entries, summary.total_c4_entries,
        "counterexample must preserve the exact aggregate C4 total"
    );
    let violations = verify_records_q4(&moved_summary.by_navigation, |key, _| {
        acted_loaders.contains(&key.loader_id)
    })
    .expect_err("moving extra entry onto no-consent navigation MUST fail Q4");
    assert_eq!(violations.len(), 1);
    assert_eq!(violations[0].key, plain_key);
    assert!(!violations[0].consent_acted);

    // Counterexample B: plant an extra ordinary entry on `plain_loader` while
    // removing the extra consent entry from `consent_loader` (same aggregate total!).
    let mut planted_ordinary = entries
        .into_iter()
        .filter(|entry| {
            !(entry["action"] == json!("consent") && entry["loader_id"] == json!(&consent_loader))
        })
        .collect::<Vec<_>>();
    planted_ordinary.push(json!({
        "action": "page_weakly_checked",
        "page_id": &plain_key.page_id,
        "loader_id": &plain_loader,
        "verdict": "passed",
        "slot": "ordinary",
    }));
    let planted_summary = parse_provenance_entries(&planted_ordinary);
    assert_eq!(planted_summary.total_c4_entries, summary.total_c4_entries);
    let violations_b = verify_records_q4(&planted_summary.by_navigation, |key, _| {
        acted_loaders.contains(&key.loader_id)
    })
    .expect_err("planting an extra ordinary entry on no-consent navigation MUST fail Q4");
    assert_eq!(violations_b.len(), 1);
    assert_eq!(violations_b[0].key, plain_key);
}

/// Proves all qualifying (`DeliveredInput` even when banner stays `verified: false`,
/// `VendorStateChange` without click input, `EffectiveFinalHide` with
/// `proves_visitor_choice == false`) vs non-qualifying (temporary opacity pre-hide +
/// clear `""` + read-only eval, suppressed click `Failed`, failed
/// `CSS.setStyleSheetText` + `Wall`, and passive `detect` across multiple frames)
/// witnesses end-to-end over `CertifiedFakeCdp` (spec `#4751`, `#4794`).
#[test]
fn qualifying_and_non_qualifying_witnesses_and_passive_multiframe_over_cdp() {
    let home = tempfile::tempdir().expect("invariant: temporary home creates");
    write_user_configuration(
        home.path(),
        "version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 250\n",
    );
    let metrics = Metrics::none();
    let witnesses = Arc::new(Mutex::new(BrowserWitnesses::default()));
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");

    let (page_id, wall_needs_you) = runtime.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let browser_witnesses = Arc::clone(&witnesses);
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                run_q4_browser(wire, browser_witnesses, None).await;
            }
        };

        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_page::contribution_with(
                (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                RecordingGate::new(),
                Arc::new(ChallengeMarkerClassifier),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("invariant: engine composes")
            .with_governor(goodfetch_engine::governor::System::os())
            .with_metrics(metrics.clone());

        let (network, dialer) = transport::in_memory();
        let serve = engine.run_attached(Network::InMemory(network), dependencies(home.path()));

        let drive = async {
            let mut client = Client::connected(&dialer).await;
            client
                .call(
                    HELLO,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .params(),
                )
                .await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": RUN,
                        "settings": base_settings(),
                    }),
                )
                .await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let page_id = opened["page_id"].as_str().expect("page opened").to_owned();

            // Qualifying 1: DeliveredInput even when banner stays (verified: false).
            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_CLICK_UNVERIFIED }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["result"]["response"]["status"], json!(200), "{r}");

            // Qualifying 2: VendorStateChange without any click input.
            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_VENDOR_API }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["result"]["response"]["status"], json!(200), "{r}");

            // Qualifying 3: EffectiveFinalHide (proves_visitor_choice == false).
            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_FINAL_HIDE }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["result"]["response"]["status"], json!(200), "{r}");

            // Non-qualifying 1: temporary opacity pre-hide + read-only eval + clear "" + Left.
            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_PREHIDE_LEFT }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["result"]["response"]["status"], json!(200), "{r}");

            // Non-qualifying 2: suppressed / unlanded click -> Failed retained.
            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_SUPPRESSED_CLICK }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["result"]["response"]["status"], json!(200), "{r}");

            // Non-qualifying 3: failed CSS.setStyleSheetText + Wall retained.
            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_FAILED_SHEET_WALL }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["error"]["data"]["code"], json!("blocked"), "{r}");
            assert_eq!(
                r["error"]["data"]["cause"],
                json!("consent_required"),
                "{r}"
            );

            let needs_you = wait_needs_you_domain(&mut client, "failed-sheet.test").await;

            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            drop(client);
            (page_id, needs_you)
        };

        let (_, res, ()) = tokio::join!(serve, drive, browser);
        res
    });

    let entries = read_provenance_jsonl(home.path()).expect("trace/provenance.jsonl written");
    let summary = parse_provenance_entries(&entries);
    let w = witnesses.lock().expect("invariant: witnesses lock");

    let l_click = w.loader_of(URL_CLICK_UNVERIFIED);
    let l_vendor = w.loader_of(URL_VENDOR_API);
    let l_hide = w.loader_of(URL_FINAL_HIDE);
    let l_prehide = w.loader_of(URL_PREHIDE_LEFT);
    let l_suppressed = w.loader_of(URL_SUPPRESSED_CLICK);
    let l_failed_sheet = w.loader_of(URL_FAILED_SHEET_WALL);

    assert!(w.delivered_input_loaders.contains(&l_click));
    assert!(!w.delivered_input_loaders.contains(&l_vendor));
    assert!(w.vendor_state_change_loaders.contains(&l_vendor));
    assert!(w.effective_final_hide_loaders.contains(&l_hide));
    assert!(!w.acted_loaders().contains(&l_prehide));
    assert!(!w.acted_loaders().contains(&l_suppressed));
    assert!(!w.acted_loaders().contains(&l_failed_sheet));

    let acted = w.acted_loaders();
    verify_records_q4(&summary.by_navigation, |key, _| {
        acted.contains(&key.loader_id)
    })
    .expect("all 6 witness scenarios satisfy Q4");

    let nav_key = |loader: &str| NavigationKey::new(PageId(page_id.clone()), loader.to_owned());
    // Qualifying navigations each have 1 ordinary + 1 consent_extra.
    for loader in [&l_click, &l_vendor, &l_hide] {
        let rec = &summary.by_navigation[&nav_key(loader)];
        assert_eq!((rec.ordinary_entries, rec.consent_extra_entries), (1, 1));
    }
    // Non-qualifying navigations each have 1 ordinary + 0 consent_extra, retaining Left/Failed/Wall.
    for loader in [&l_prehide, &l_suppressed, &l_failed_sheet] {
        let rec = &summary.by_navigation[&nav_key(loader)];
        assert_eq!((rec.ordinary_entries, rec.consent_extra_entries), (1, 0));
    }

    let consent_entry = |loader: &str| {
        entries
            .iter()
            .find(|e| e["action"] == json!("consent") && e["loader_id"] == json!(loader))
            .unwrap_or_else(|| panic!("expected consent entry for {loader}: {entries:?}"))
    };
    assert_eq!(consent_entry(&l_click)["answer"], json!("refused"));
    assert_eq!(consent_entry(&l_click)["verification"], json!("unverified"));
    assert_eq!(consent_entry(&l_click)["verified"], json!(false));
    assert_eq!(
        consent_entry(&l_click)["witnessed_intervention"],
        json!(true)
    );
    assert_eq!(
        consent_entry(&l_click)["proves_visitor_choice"],
        json!(true)
    );

    assert_eq!(consent_entry(&l_vendor)["answer"], json!("refused"));
    assert_eq!(
        consent_entry(&l_vendor)["witnessed_intervention"],
        json!(true)
    );
    assert_eq!(
        consent_entry(&l_vendor)["proves_visitor_choice"],
        json!(true)
    );

    assert_eq!(consent_entry(&l_hide)["answer"], json!("hidden"));
    assert_eq!(consent_entry(&l_hide)["verification"], json!("unknown"));
    assert_eq!(
        consent_entry(&l_hide)["witnessed_intervention"],
        json!(true)
    );
    assert_eq!(
        consent_entry(&l_hide)["proves_visitor_choice"],
        json!(false),
        "effective final hide must never prove visitor choice"
    );

    assert_eq!(consent_entry(&l_prehide)["slot"], json!("ordinary"));
    assert_eq!(consent_entry(&l_prehide)["answer"], json!("left"));
    assert_eq!(
        consent_entry(&l_prehide)["witnessed_intervention"],
        json!(false)
    );

    assert_eq!(consent_entry(&l_suppressed)["slot"], json!("ordinary"));
    assert_eq!(consent_entry(&l_suppressed)["answer"], json!("failed"));
    assert_eq!(
        consent_entry(&l_suppressed)["witnessed_intervention"],
        json!(false)
    );

    assert_eq!(consent_entry(&l_failed_sheet)["slot"], json!("ordinary"));
    assert_eq!(consent_entry(&l_failed_sheet)["answer"], json!("wall"));
    assert_eq!(
        consent_entry(&l_failed_sheet)["witnessed_intervention"],
        json!(false)
    );
    assert!(
        wall_needs_you.to_string().contains("failed-sheet.test"),
        "failed-sheet wall domain must appear in needs_you.list: {wall_needs_you}"
    );
    assert_eq!(metrics.counted_work().read(Row::RunnerRegistrations), 1);

    // Passive `consent.handling: detect` across multiple frames adds ZERO extra allowance.
    let detect_home = tempfile::tempdir().expect("invariant: detect temp home");
    let detect_metrics = Metrics::none();
    let detect_witnesses = Arc::new(Mutex::new(BrowserWitnesses::default()));
    let detect_page_id = runtime.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let bw = Arc::clone(&detect_witnesses);
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                run_q4_browser(wire, bw, None).await;
            }
        };
        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_page::contribution_with(
                (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                RecordingGate::new(),
                Arc::new(ChallengeMarkerClassifier),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("invariant: engine composes")
            .with_metrics(detect_metrics.clone());
        let (network, dialer) = transport::in_memory();
        let serve =
            engine.run_attached(Network::InMemory(network), dependencies(detect_home.path()));
        let drive = async {
            let mut settings = base_settings();
            settings.insert("consent".to_owned(), json!({ "handling": "detect" }));
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let pid = opened["page_id"].as_str().expect("page opened").to_owned();
            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": pid, "url": URL_MULTIFRAME_DETECT }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["result"]["response"]["status"], json!(200), "{r}");
            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            drop(client);
            pid
        };
        let (_, pid, ()) = tokio::join!(serve, drive, browser);
        pid
    });

    let detect_entries =
        read_provenance_jsonl(detect_home.path()).expect("detect trace/provenance.jsonl written");
    let detect_summary = parse_provenance_entries(&detect_entries);
    let dw = detect_witnesses.lock().expect("invariant: witnesses lock");
    assert!(
        dw.acted_loaders().is_empty(),
        "passive detect must never act"
    );
    assert!(
        dw.start_executions >= 2,
        "START must execute in both main frame and subframe (got {})",
        dw.start_executions
    );
    assert_eq!(
        detect_metrics.counted_work().read(Row::RunnerRegistrations),
        1,
        "one runner registration per opened Page despite multi-frame START executions"
    );
    let detect_key =
        NavigationKey::new(PageId(detect_page_id), dw.loader_of(URL_MULTIFRAME_DETECT));
    assert_eq!(
        detect_summary.by_navigation[&detect_key].ordinary_entries,
        1
    );
    assert_eq!(
        detect_summary.by_navigation[&detect_key].consent_extra_entries,
        0
    );
    verify_records_q4(&detect_summary.by_navigation, |_, _| false)
        .expect("passive multi-frame detect passes Q4 with zero extra allowance");
}

/// Proves multi-frame + Page reuse ordered outcomes (`Failed` -> `Hidden`),
/// capping multiple interventions on one navigation at `+1`, separating
/// `C7.runner_registrations == 1` from per-frame `START` executions, isolating
/// all five non-runner actors, and `#4063` `SitePreferencesNote` coordination
/// (spec `#4751`, `#4794`).
#[test]
fn multiframe_page_reuse_ordered_outcomes_non_runner_actors_and_site_prefs_over_cdp() {
    let home = tempfile::tempdir().expect("invariant: temporary home creates");
    let metrics = Metrics::none();
    let witnesses = Arc::new(Mutex::new(BrowserWitnesses::default()));
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");

    let page_id = runtime.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let bw = Arc::clone(&witnesses);
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                run_q4_browser(wire, bw, None).await;
            }
        };

        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_page::contribution_with(
                (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                RecordingGate::new(),
                Arc::new(ChallengeMarkerClassifier),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("invariant: engine composes")
            .with_metrics(metrics.clone());
        let (network, dialer) = transport::in_memory();
        let serve = engine.run_attached(Network::InMemory(network), dependencies(home.path()));

        let drive = async {
            let mut client = Client::connected(&dialer).await;
            client
                .call(
                    HELLO,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .params(),
                )
                .await;
            client
                .call(
                    "run.start",
                    &json!({
                        "run_id": RUN,
                        "settings": base_settings(),
                    }),
                )
                .await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let page_id = opened["page_id"].as_str().expect("page opened").to_owned();

            // Navigation 1: multi-frame with subframe Failed -> main-frame EffectiveFinalHide
            // (Hidden) -> second intervention (VendorStateChange Refused).
            let id1 = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_MULTIFRAME_ORDERED }),
                )
                .await;
            let r1 = client.answer(id1).await;
            assert_eq!(r1["result"]["response"]["status"], json!(200), "{r1}");

            // Navigation 2: reuse the SAME Page for a plain document (no prompt).
            let id2 = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": URL_REUSED_PLAIN }),
                )
                .await;
            let r2 = client.answer(id2).await;
            assert_eq!(r2["result"]["response"]["status"], json!(200), "{r2}");

            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            drop(client);
            page_id
        };

        let (_, page_id, ()) = tokio::join!(serve, drive, browser);
        page_id
    });

    let entries = read_provenance_jsonl(home.path()).expect("trace/provenance.jsonl written");
    let summary = parse_provenance_entries(&entries);
    let w = witnesses.lock().expect("invariant: witnesses lock");

    let l_multi = w.loader_of(URL_MULTIFRAME_ORDERED);
    let l_reused = w.loader_of(URL_REUSED_PLAIN);
    let acted = w.acted_loaders();
    assert!(acted.contains(&l_multi));
    assert!(!acted.contains(&l_reused));
    assert!(
        w.effective_final_hide_loaders.contains(&l_multi)
            && w.vendor_state_change_loaders.contains(&l_multi),
        "both interventions ran on the multi-frame navigation"
    );

    let k_multi = NavigationKey::new(PageId(page_id.clone()), l_multi.clone());
    let k_reused = NavigationKey::new(PageId(page_id), l_reused.clone());
    assert_eq!(
        summary.by_navigation[&k_multi].ordinary_entries, 1,
        "at most 1 ordinary entry on multi-frame nav"
    );
    assert_eq!(
        summary.by_navigation[&k_multi].consent_extra_entries, 1,
        "multiple interventions on one navigation still admit at most +1 extra entry"
    );
    assert_eq!(summary.by_navigation[&k_reused].ordinary_entries, 1);
    assert_eq!(
        summary.by_navigation[&k_reused].consent_extra_entries, 0,
        "reused Page navigation stays isolated with zero leaked consent entries"
    );
    verify_records_q4(&summary.by_navigation, |key, _| {
        acted.contains(&key.loader_id)
    })
    .expect("multi-frame + Page reuse passes Q4");

    // Verify ordered outcomes preserved (`failed` followed by `hidden`) when the
    // subframe's `Failed` raced ahead of or alongside the main frame's `Hidden`.
    let multi_consent_entries: Vec<&Value> = entries
        .iter()
        .filter(|e| e["action"] == json!("consent") && e["loader_id"] == json!(&l_multi))
        .collect();
    assert!(
        !multi_consent_entries.is_empty() && multi_consent_entries.len() <= 2,
        "multi-frame nav emits at most 2 C4 consent entries (ordinary + 1 extra): {multi_consent_entries:?}"
    );
    let hidden_entry = multi_consent_entries
        .iter()
        .find(|e| e["answer"] == json!("hidden"))
        .expect("Hidden outcome emitted on multi-frame nav");
    assert_eq!(
        hidden_entry["proves_visitor_choice"],
        json!(false),
        "EffectiveFinalHide outcome must record proves_visitor_choice == false"
    );
    let ordered = hidden_entry
        .get("outcomes")
        .and_then(Value::as_array)
        .expect("synchronized multi-frame nav must record ordered outcomes");
    let kinds: Vec<&str> = ordered
        .iter()
        .filter_map(|o| o["outcome"].as_str())
        .collect();
    assert_eq!(
        kinds,
        vec!["failed", "hidden"],
        "ordered outcomes must unconditionally preserve Failed -> Hidden"
    );

    // Separate C7.runner_registrations (1 per opened Page) from per-frame START executions (>=3).
    assert_eq!(metrics.counted_work().read(Row::RunnerRegistrations), 1);
    assert_eq!(w.runner_script_adds, 1);
    assert!(
        w.start_executions >= 3,
        "START runs per frame and reused document (main + subframe + reused main, got {})",
        w.start_executions
    );
}

/// Proves disabled trace (`provenance.log: false`) alongside an accepted
/// consent wall (`AuditLog` `CONSENT_WALL_ACCEPTED`), an unapproved consent
/// wall (`RunIndex` `needs_you.list`), a coincident Filter-list retry, and a
/// late prompt arriving after navigation settled: `trace/provenance.jsonl` is
/// absent, `E5.formatting_off == 0`, `E5.file_opens == 0`, `E5.spawns == 0`,
/// Audit & Needs-you obligations remain intact, and C4 bounds still hold
/// (spec `#4751`, `#4794`).
#[test]
fn disabled_trace_late_prompt_coincident_retry_and_audit_needs_you_intact_over_cdp() {
    let home = tempfile::tempdir().expect("invariant: temporary home creates");
    write_user_configuration(
        home.path(),
        "version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 250\n\n[settings.consent]\ndomains = [\"approved-wall.test\"]\n",
    );
    let metrics = Metrics::none();
    let witnesses = Arc::new(Mutex::new(BrowserWitnesses::default()));
    let (late_tx, late_rx) = mpsc::channel::<()>(1);
    let (late_done_tx, late_done_rx) = oneshot::channel::<()>();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");

    let (audit_export, needs_you_list, (d1, d2, d3_before_late, d3_after_late)) =
        runtime.block_on(async {
            let (listener, endpoint) = devtools_listener().await;
            let bw = Arc::clone(&witnesses);
            let browser = async move {
                if let Some(wire) = Wire::accept(&listener).await {
                    run_q4_browser(wire, bw, Some((late_rx, late_done_tx))).await;
                }
            };

            let identity = Identity {
                product: Product::Foxhound,
                product_version: ProductVersion::parse("0.0.0")
                    .expect("invariant: literal version"),
                channel: Channel::CratesIo,
            };
            let composition = Composition::default()
                .with(goodfetch_engine::contribution())
                .with(
                    Contribution::new("test_provenance_log_off")
                        .with_driver(
                            RunKind::Crawl,
                            Arc::new(|_, _, _| Box::pin(async {})),
                            Driving {
                                provenance_log: Some(
                                    goodfetch_engine::settings::setting("provenance.log")
                                        .expect("invariant: provenance.log setting is registered"),
                                ),
                                ..Driving::default()
                            },
                        )
                        .with_handler(Handler::new(
                            &START_FOXHOUND_RUN,
                            |params: Value, context: CallContext| async move {
                                let settings_map =
                                    params["settings"].as_object().cloned().unwrap_or_default();
                                let (resolved, _) = context
                                    .engine()
                                    .settings()
                                    .open(Opening {
                                        run: Some(Product::Foxhound),
                                        settings: settings_map,
                                        ..Opening::default()
                                    })
                                    .await
                                    .expect("invariant: test Foxhound settings resolve");
                                let run_id = params["run_id"].as_str().map(|id| {
                                    RunId::parse(id).expect("invariant: valid test RunId")
                                });
                                let _ = context
                                    .runs()
                                    .start(Start {
                                        run_id,
                                        tags: Tags::default(),
                                        kind: RunKind::Crawl,
                                        needs: Product::Foxhound,
                                        inputs: BTreeMap::new(),
                                        ended_by: EndedBy::Finish,
                                        initialize: None,
                                        policy_version: None,
                                        weakened: Vec::new(),
                                        binding: None,
                                        clean_up_digest: None,
                                        checkpoint_interval: None,
                                        timeout: None,
                                        settings: Some(resolved),
                                        detached: false,
                                    })
                                    .await
                                    .expect("invariant: test Foxhound Run starts");
                                Ok::<Value, CallError>(json!({ "started": true }))
                            },
                        )),
                )
                .with(goodfetch_page::contribution_with(
                    (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                    RecordingGate::new(),
                    Arc::new(ChallengeMarkerClassifier),
                ));
            let engine = Engine::new(identity, &composition)
                .expect("invariant: engine composes")
                .with_governor(goodfetch_engine::governor::System::os())
                .with_metrics(metrics.clone());
            let (network, dialer) = transport::in_memory();
            let serve = engine.run_attached(Network::InMemory(network), dependencies(home.path()));

            let drive = async {
                let mut client = Client::connected(&dialer).await;
                client
                    .call(
                        HELLO,
                        &Hello::needing(Product::Foxhound)
                            .surface(Surface::Cli)
                            .params(),
                    )
                    .await;
                let mut settings = base_settings();
                settings.insert("provenance".to_owned(), json!({ "log": false }));
                client
                    .call(
                        "test.start_foxhound_run",
                        &json!({
                            "run_id": RUN,
                            "settings": settings,
                        }),
                    )
                    .await;

                let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
                let page_id = opened["page_id"].as_str().expect("page opened").to_owned();

                let c4_entries = || {
                    metrics
                        .counted_work()
                        .read(Row::NavigationProvenanceEntries)
                };

                // 1. Approved consent wall -> accepted, cookie diff, AuditLog CONSENT_WALL_ACCEPTED.
                let b1 = c4_entries();
                let id1 = client
                    .start(
                        "page.goto",
                        &json!({ "page_id": page_id, "url": URL_APPROVED_WALL }),
                    )
                    .await;
                let r1 = client.answer(id1).await;
                assert_eq!(r1["result"]["response"]["status"], json!(200), "{r1}");
                let d1 = c4_entries() - b1;

                // 2. Unapproved consent wall -> blocked (consent_required), RunIndex needs_you.list.
                let b2 = c4_entries();
                let id2 = client
                    .start(
                        "page.goto",
                        &json!({ "page_id": page_id, "url": URL_UNAPPROVED_WALL }),
                    )
                    .await;
                let r2 = client.answer(id2).await;
                assert_eq!(r2["error"]["data"]["code"], json!("blocked"), "{r2}");
                assert_eq!(
                    r2["error"]["data"]["cause"],
                    json!("consent_required"),
                    "{r2}"
                );
                let d2 = c4_entries() - b2;

                // 3. Coincident Filter-list retry + late consent prompt after navigation returns.
                let b3 = c4_entries();
                let id3 = client
                    .start(
                        "page.goto",
                        &json!({ "page_id": page_id, "url": URL_COINCIDENT_LATE_RETRY }),
                    )
                    .await;
                let r3 = client.answer(id3).await;
                assert_eq!(r3["result"]["response"]["status"], json!(200), "{r3}");
                let d3_before_late = c4_entries() - b3;

                // Trigger late prompt after `page.goto` settled and returned.
                late_tx
                    .send(())
                    .await
                    .expect("browser receives late prompt trigger");
                tokio::time::timeout(Duration::from_secs(5), late_done_rx)
                    .await
                    .expect("late prompt must complete within timeout")
                    .expect("browser signals late prompt completion");
                let d3_after_late = c4_entries() - b3;

                let audit = client.call("audit.export", &json!({})).await;
                let needs_you = wait_needs_you_domain(&mut client, "unapproved-wall.test").await;

                let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
                drop(client);
                (audit, needs_you, (d1, d2, d3_before_late, d3_after_late))
            };

            let (_, res, ()) = tokio::join!(serve, drive, browser);
            res
        });

    // Disabled trace MUST write no `trace/provenance.jsonl` and format nothing (`E5.formatting_off == 0`).
    assert!(
        read_provenance_jsonl(home.path()).is_none(),
        "provenance.log: false must not create trace/provenance.jsonl"
    );
    let work = metrics.counted_work();
    assert_eq!(work.read(Row::RunTraceFormattingOff), 0);
    assert_eq!(work.read(Row::RunTraceFileOpens), 0);
    assert_eq!(work.read(Row::RunTraceSpawns), 0);

    // AuditLog (`CONSENT_WALL_ACCEPTED`) and RunIndex (`needs_you.list`) MUST stay intact.
    assert!(
        audit_export
            .to_string()
            .contains(CONSENT_WALL_ACCEPTED.name)
            && audit_export.to_string().contains("approved-wall.test"),
        "AuditLog must keep CONSENT_WALL_ACCEPTED when provenance.log is false: {audit_export}"
    );
    assert!(
        needs_you_list.to_string().contains("unapproved-wall.test"),
        "RunIndex needs_you.list must keep unapproved consent wall domain when provenance.log is false: {needs_you_list}"
    );

    // Independent witnesses confirm both the accepted wall cookie diff AND the late
    // final hide acted on their respective navigations, and C4 bounds stay respected
    // even with tracing disabled (so turning off output never hides extra work).
    let w = witnesses.lock().expect("invariant: witnesses lock");
    let approved_loader = w.loader_of(URL_APPROVED_WALL);
    let retry_loaders = w.loaders_of(URL_COINCIDENT_LATE_RETRY);
    assert_eq!(
        retry_loaders.len(),
        2,
        "coincident Filter-list retry must produce initial + retried load"
    );
    assert!(
        w.vendor_state_change_loaders.contains(&approved_loader),
        "accepted wall must witness cookie diff vendor state change"
    );
    assert!(
        w.effective_final_hide_loaders.contains(&retry_loaders[1]),
        "late prompt on retried document must witness effective final hide"
    );
    // Nav 1 (approved wall, acted: 1 ordinary + 1 consent_extra = 2),
    // Nav 2 (unapproved wall, not acted: 1 ordinary = 1),
    // Nav 3 initial challenge (blocked, no ordinary built-in entry = 0),
    // Nav 3 retried load (ordinary = 1 + late prompt effective final hide = 1 -> 2).
    // Total counted C4 entries = 5 across 4 loads (within every navigation's Q4 allowance).
    assert_eq!(
        (d1, d2, d3_before_late, d3_after_late),
        (2, 1, 1, 2),
        "per-nav C4 deltas with provenance.log: false"
    );
    assert_eq!(work.read(Row::NavigationProvenanceEntries), 5);
    assert!(work.read(Row::NavigationDetectionReads) <= 2 * 4);
    assert_eq!(work.read(Row::NavigationCompilations), 0);
}

/// Proves `#4063` typed `site_preferences` (`purpose`, `content_usage`,
/// `tdm_reservation`) end-to-end over `CertifiedFakeCdp`:
/// - Ordinary `page_weakly_checked` carries typed `site_preferences`, ignores
///   conflicting subframe response headers (even with the same `loaderId`),
///   omits `content_usage`/`tdm_reservation` when absent/invalid (leaving only
///   `purpose`), and emits zero extra C4 entries (Q4 holds).
/// - Passive multi-frame `consent.handling: "detect"` attaches the main
///   frame's typed `site_preferences` onto the single ordinary `consent` entry
///   with zero extra C4 allowance and no subframe overwrite.
/// - With `provenance.log: false`, `trace/provenance.jsonl` is absent and
///   `E5.* == 0` while C4 bounds stay intact.
#[test]
fn site_preferences_on_ordinary_entries_subframe_isolation_and_log_off_over_cdp() {
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");

    // 1. Ordinary `page_weakly_checked`: headers present (+ conflicting subframe) vs absent/invalid.
    let home_plain = tempfile::tempdir().expect("invariant: temporary home creates");
    let metrics_plain = Metrics::none();
    let witnesses_plain = Arc::new(Mutex::new(BrowserWitnesses::default()));
    let plain_page_id = runtime.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let bw = Arc::clone(&witnesses_plain);
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                run_q4_browser(wire, bw, None).await;
            }
        };
        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_page::contribution_with(
                (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                RecordingGate::new(),
                Arc::new(ChallengeMarkerClassifier),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("invariant: engine composes")
            .with_metrics(metrics_plain.clone());
        let (network, dialer) = transport::in_memory();
        let serve =
            engine.run_attached(Network::InMemory(network), dependencies(home_plain.path()));
        let drive = async {
            let mut settings = base_settings();
            settings.insert(
                "site_preferences".to_owned(),
                json!({ "purpose": "ai-train" }),
            );
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let pid = opened["page_id"].as_str().expect("page opened").to_owned();

            let id1 = client
                .start(
                    "page.goto",
                    &json!({ "page_id": pid, "url": URL_PREFS_HEADERS }),
                )
                .await;
            let r1 = client.answer(id1).await;
            assert_eq!(r1["result"]["response"]["status"], json!(200), "{r1}");

            let id2 = client
                .start(
                    "page.goto",
                    &json!({ "page_id": pid, "url": URL_PREFS_ABSENT }),
                )
                .await;
            let r2 = client.answer(id2).await;
            assert_eq!(r2["result"]["response"]["status"], json!(200), "{r2}");

            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            drop(client);
            pid
        };
        let (_, pid, ()) = tokio::join!(serve, drive, browser);
        pid
    });

    let entries_plain =
        read_provenance_jsonl(home_plain.path()).expect("trace/provenance.jsonl written");
    let summary_plain = parse_provenance_entries(&entries_plain);
    let wp = witnesses_plain.lock().expect("invariant: witnesses lock");
    assert!(wp.acted_loaders().is_empty());
    verify_records_q4(&summary_plain.by_navigation, |_, _| false)
        .expect("ordinary site_preferences navigations must satisfy Q4");

    let l_headers = wp.loader_of(URL_PREFS_HEADERS);
    let l_absent = wp.loader_of(URL_PREFS_ABSENT);
    let k_headers = NavigationKey::new(PageId(plain_page_id.clone()), l_headers.clone());
    let k_absent = NavigationKey::new(PageId(plain_page_id), l_absent.clone());
    assert_eq!(
        (
            summary_plain.by_navigation[&k_headers].ordinary_entries,
            summary_plain.by_navigation[&k_headers].consent_extra_entries,
            summary_plain.by_navigation[&k_absent].ordinary_entries,
            summary_plain.by_navigation[&k_absent].consent_extra_entries,
        ),
        (1, 0, 1, 0)
    );
    assert_eq!(summary_plain.total_c4_entries, 2);
    assert_eq!(
        metrics_plain
            .counted_work()
            .read(Row::NavigationProvenanceEntries),
        2
    );

    let entry_headers = entries_plain
        .iter()
        .find(|e| {
            e["action"] == json!("page_weakly_checked") && e["loader_id"] == json!(&l_headers)
        })
        .unwrap_or_else(|| {
            panic!("missing page_weakly_checked for {l_headers}: {entries_plain:?}")
        });
    assert_eq!(
        entry_headers["site_preferences"],
        json!({
            "purpose": "ai-train",
            "content_usage": { "ai-use": false, "train-ai": true },
            "tdm_reservation": "reserved",
        }),
        "main-frame response site_preferences must survive conflicting subframe headers: {entry_headers}"
    );

    let entry_absent = entries_plain
        .iter()
        .find(|e| e["action"] == json!("page_weakly_checked") && e["loader_id"] == json!(&l_absent))
        .unwrap_or_else(|| panic!("missing page_weakly_checked for {l_absent}: {entries_plain:?}"));
    assert_eq!(
        entry_absent["site_preferences"],
        json!({ "purpose": "ai-train" }),
        "absent/invalid preference headers must omit content_usage and tdm_reservation: {entry_absent}"
    );

    // 2. Passive multi-frame `consent` claiming the single Ordinary slot carries typed site_preferences.
    let home_passive = tempfile::tempdir().expect("invariant: passive temp home");
    let metrics_passive = Metrics::none();
    let witnesses_passive = Arc::new(Mutex::new(BrowserWitnesses::default()));
    let passive_page_id = runtime.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let bw = Arc::clone(&witnesses_passive);
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                run_q4_browser(wire, bw, None).await;
            }
        };
        let identity = Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_page::contribution_with(
                (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                RecordingGate::new(),
                Arc::new(ChallengeMarkerClassifier),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("invariant: engine composes")
            .with_metrics(metrics_passive.clone());
        let (network, dialer) = transport::in_memory();
        let serve = engine.run_attached(
            Network::InMemory(network),
            dependencies(home_passive.path()),
        );
        let drive = async {
            let mut settings = base_settings();
            settings.insert("consent".to_owned(), json!({ "handling": "detect" }));
            settings.insert(
                "site_preferences".to_owned(),
                json!({ "purpose": "ai-input" }),
            );
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let pid = opened["page_id"].as_str().expect("page opened").to_owned();

            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": pid, "url": URL_PREFS_PASSIVE_CONSENT }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["result"]["response"]["status"], json!(200), "{r}");

            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            drop(client);
            pid
        };
        let (_, pid, ()) = tokio::join!(serve, drive, browser);
        pid
    });

    let entries_passive =
        read_provenance_jsonl(home_passive.path()).expect("passive trace/provenance.jsonl written");
    let summary_passive = parse_provenance_entries(&entries_passive);
    let w_pass = witnesses_passive.lock().expect("invariant: witnesses lock");
    assert!(w_pass.acted_loaders().is_empty());
    assert!(w_pass.start_executions >= 2);
    let l_passive = w_pass.loader_of(URL_PREFS_PASSIVE_CONSENT);
    let k_passive = NavigationKey::new(PageId(passive_page_id), l_passive.clone());
    assert_eq!(
        summary_passive.by_navigation[&k_passive].ordinary_entries,
        1
    );
    assert_eq!(
        summary_passive.by_navigation[&k_passive].consent_extra_entries,
        0
    );
    assert_eq!(summary_passive.total_c4_entries, 1);
    verify_records_q4(&summary_passive.by_navigation, |_, _| false)
        .expect("passive multi-frame consent with site_preferences must satisfy Q4");

    let passive_entry = entries_passive
        .iter()
        .find(|e| e["action"] == json!("consent") && e["loader_id"] == json!(&l_passive))
        .unwrap_or_else(|| {
            panic!("missing passive consent entry for {l_passive}: {entries_passive:?}")
        });
    assert_eq!(passive_entry["slot"], json!("ordinary"));
    assert_eq!(passive_entry["answer"], json!("left"));
    assert_eq!(
        passive_entry["site_preferences"],
        json!({
            "purpose": "ai-input",
            "content_usage": { "ai-use": false },
            "tdm_reservation": "not_reserved",
        }),
        "ordinary passive consent entry must carry main-frame site_preferences without subframe overwrite: {passive_entry}"
    );

    // 3. `provenance.log: false` with site_preferences headers keeps `trace/provenance.jsonl`
    //    absent and `E5.* == 0` while keeping C4 counts intact.
    let home_off = tempfile::tempdir().expect("invariant: log-off temp home");
    let metrics_off = Metrics::none();
    let witnesses_off = Arc::new(Mutex::new(BrowserWitnesses::default()));
    runtime.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let bw = Arc::clone(&witnesses_off);
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                run_q4_browser(wire, bw, None).await;
            }
        };
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
            channel: Channel::CratesIo,
        };
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(
                Contribution::new("test_site_prefs_log_off")
                    .with_driver(
                        RunKind::Crawl,
                        Arc::new(|_, _, _| Box::pin(async {})),
                        Driving {
                            provenance_log: Some(
                                goodfetch_engine::settings::setting("provenance.log")
                                    .expect("invariant: provenance.log setting is registered"),
                            ),
                            ..Driving::default()
                        },
                    )
                    .with_handler(Handler::new(
                        &START_FOXHOUND_RUN,
                        |params: Value, context: CallContext| async move {
                            let settings_map =
                                params["settings"].as_object().cloned().unwrap_or_default();
                            let (resolved, _) = context
                                .engine()
                                .settings()
                                .open(Opening {
                                    run: Some(Product::Foxhound),
                                    project: None,
                                    recipe: None,
                                    settings: settings_map,
                                    origin: None,
                                    registered: Map::new(),
                                    acting_for_model: false,
                                    connection_acting_for_model: false,
                                    connection_settings: Map::new(),
                                    exposed: false,
                                })
                                .await
                                .expect("invariant: test Foxhound settings resolve");
                            let run_id = params["run_id"]
                                .as_str()
                                .map(|id| RunId::parse(id).expect("invariant: valid test RunId"));
                            let _ = context
                                .runs()
                                .start(Start {
                                    run_id,
                                    tags: Tags::default(),
                                    kind: RunKind::Crawl,
                                    needs: Product::Foxhound,
                                    inputs: BTreeMap::new(),
                                    ended_by: EndedBy::Finish,
                                    initialize: None,
                                    policy_version: None,
                                    weakened: Vec::new(),
                                    binding: None,
                                    clean_up_digest: None,
                                    checkpoint_interval: None,
                                    timeout: None,
                                    settings: Some(resolved),
                                    detached: false,
                                })
                                .await
                                .expect("invariant: test Foxhound Run starts");
                            Ok::<Value, CallError>(json!({ "started": true }))
                        },
                    )),
            )
            .with(goodfetch_page::contribution_with(
                (Vec::new(), Launcher::cdp_endpoint(endpoint, None)),
                RecordingGate::new(),
                Arc::new(ChallengeMarkerClassifier),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("invariant: engine composes")
            .with_metrics(metrics_off.clone());
        let (network, dialer) = transport::in_memory();
        let serve = engine.run_attached(Network::InMemory(network), dependencies(home_off.path()));
        let drive = async {
            let mut client = Client::connected(&dialer).await;
            client
                .call(
                    HELLO,
                    &Hello::needing(Product::Foxhound)
                        .surface(Surface::Cli)
                        .params(),
                )
                .await;
            let mut settings = base_settings();
            settings.insert("provenance".to_owned(), json!({ "log": false }));
            settings.insert(
                "site_preferences".to_owned(),
                json!({ "purpose": "ai-train" }),
            );
            client
                .call(
                    "test.start_foxhound_run",
                    &json!({ "run_id": RUN, "settings": settings }),
                )
                .await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let pid = opened["page_id"].as_str().expect("page opened").to_owned();
            let id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": pid, "url": URL_PREFS_HEADERS }),
                )
                .await;
            let r = client.answer(id).await;
            assert_eq!(r["result"]["response"]["status"], json!(200), "{r}");
            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            drop(client);
        };
        let (_, (), ()) = tokio::join!(serve, drive, browser);
    });

    assert!(
        read_provenance_jsonl(home_off.path()).is_none(),
        "provenance.log: false must not write trace/provenance.jsonl"
    );
    let work_off = metrics_off.counted_work();
    assert_eq!(work_off.read(Row::RunTraceFormattingOff), 0);
    assert_eq!(work_off.read(Row::RunTraceFileOpens), 0);
    assert_eq!(work_off.read(Row::RunTraceSpawns), 0);
    assert_eq!(work_off.read(Row::NavigationProvenanceEntries), 1);
}
