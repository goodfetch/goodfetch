//! Shared path C4 counted-work proof for demand-for-payment (`402` and paywall
//! redirect) and the Challenge ladder (`challenge_unsolved`) over
//! [`CertifiedFakeCdp`] (ADR 0140, register rows `C4.detection_reads` and
//! `C4.compilations`; ticket #712).
//!
//! Proves, without editing the frozen B2 benchmark harness, that:
//! - HTTP `402` (`payment_required`) and an HTTP `302` paywall redirect into
//!   `tollbit.<domain>` (`payment_required`) are classified purely from
//!   `PageResponse` metadata through [`BlockClassifier`] and
//!   `pages::blocked`, adding zero document reads and zero compilations on C4;
//! - an uncleared Challenge (`challenge_unsolved`) adds zero compilations and
//!   zero extra detection reads across its Challenge ladder timed wait;
//! - with `consent.handling: "off"`, HTTP `402` and a status-only paywall
//!   redirect perform `0` `C4.detection_reads` and `0` `C4.compilations`;
//! - with default `consent.handling: "answer"`, every navigation holds
//!   `C4.detection_reads <= 2` and `C4.compilations == 0` /
//!   `C4.script_compilations == 0`.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "scripted CDP server handles Fetch request/response pauses and redirect chains for 200, 402, 302->tollbit, and 403 challenge pages"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use goodfetch_counted_work::Row;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{Channel, Composition, Engine, Identity};
use goodfetch_page::blocks::{Block, BlockClassifier};
use goodfetch_page::{Launcher, Party};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::page::PageResponse;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::CertifiedFakeCdp;
use serde_json::{Map, Value, json};

use crate::session_counts::session::{
    Client, Page, RUN, Wire, answered_with, dependencies, devtools_listener,
};

const OK_URL: &str = "http://192.0.2.1/ok";
const PAID_402_URL: &str = "http://192.0.2.1/paid";
const PAYWALL_START_URL: &str = "http://192.0.2.1/paywall";
const PAYWALL_FINAL_URL: &str = "http://tollbit.publisher.test/articles/1";
const CHALLENGE_URL: &str = "http://192.0.2.1/challenge";
const CHALLENGE_MARKER: &str = "captcha-delivery";

/// Mirrors Collie's `Detector` contract for C4 verification:
/// - `402` and `3xx -> tollbit.*` paywall redirects classify purely from
///   `PageResponse` metadata with zero markers (`markers(402) == &[]`,
///   `markers(302) == &[]`);
/// - `403` inspects [`CHALLENGE_MARKER`] (when `markers_on_200` is false,
///   status `200` requires zero markers so a followed `302 -> 200` paywall
///   redirect also performs zero detection reads under `consent.handling: off`).
struct PaymentAndChallengeClassifier {
    markers_on_200: bool,
}

impl BlockClassifier for PaymentAndChallengeClassifier {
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
        if response.status == 402 {
            return Some(Block {
                cause: BlockCause::PaymentRequired,
                rule: "payment_required",
            });
        }
        let redirected_to_tollbit = response.url.starts_with("http://tollbit.")
            && response
                .redirect_chain
                .iter()
                .any(|hop| !hop.refresh && (300..400).contains(&hop.status));
        if redirected_to_tollbit {
            return Some(Block {
                cause: BlockCause::PaymentRequired,
                rule: "paywall_redirect",
            });
        }
        None
    }

    fn markers(&self, status: u16) -> &'static [&'static str] {
        match status {
            403 => &[CHALLENGE_MARKER],
            200 if self.markers_on_200 => &[CHALLENGE_MARKER],
            _ => &[],
        }
    }
}

struct NavSpec {
    status: u16,
    status_text: &'static str,
    final_url: &'static str,
    redirect_from: Option<&'static str>,
}

fn nav_spec(url: &str) -> NavSpec {
    match url {
        PAID_402_URL => NavSpec {
            status: 402,
            status_text: "Payment Required",
            final_url: PAID_402_URL,
            redirect_from: None,
        },
        PAYWALL_START_URL => NavSpec {
            status: 200,
            status_text: "OK",
            final_url: PAYWALL_FINAL_URL,
            redirect_from: Some(PAYWALL_START_URL),
        },
        CHALLENGE_URL => NavSpec {
            status: 403,
            status_text: "Forbidden",
            final_url: CHALLENGE_URL,
            redirect_from: None,
        },
        _ => NavSpec {
            status: 200,
            status_text: "OK",
            final_url: OK_URL,
            redirect_from: None,
        },
    }
}

fn document_events(
    session_id: &str,
    frame_id: &str,
    loader: &str,
    request_id: &str,
    spec: &NavSpec,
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
    let mut events = vec![lifecycle("init")];
    if let Some(origin_url) = spec.redirect_from {
        events.push(json!({
            "method": "Network.requestWillBeSent",
            "sessionId": session_id,
            "params": {
                "requestId": request_id,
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
                "requestId": request_id,
                "loaderId": loader,
                "documentURL": spec.final_url,
                "request": {
                    "url": spec.final_url,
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
                    "headers": { "Location": spec.final_url },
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
                "requestId": request_id,
                "loaderId": loader,
                "documentURL": spec.final_url,
                "request": {
                    "url": spec.final_url,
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
                "requestId": request_id,
                "loaderId": loader,
                "timestamp": 0.0,
                "type": "Document",
                "response": {
                    "url": spec.final_url,
                    "status": spec.status,
                    "statusText": spec.status_text,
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
        json!({
            "method": "Page.frameNavigated",
            "sessionId": session_id,
            "params": {
                "frame": {
                    "id": frame_id,
                    "loaderId": loader,
                    "url": spec.final_url,
                    "domainAndRegistry": "",
                    "securityOrigin": spec.final_url,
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

struct PausedDoc {
    session_id: String,
    frame_id: String,
    loader: String,
    network_id: String,
    url: String,
}

async fn scripted_browser(mut wire: Wire) {
    let mut fake = CertifiedFakeCdp::new();
    let mut page = Page::blank();
    let mut fetch_enabled: BTreeSet<String> = BTreeSet::new();
    let mut paused: BTreeMap<String, PausedDoc> = BTreeMap::new();
    let mut next_req = 0_u64;

    while let Some(raw) = wire.next().await {
        let command: Value = serde_json::from_str(&raw).expect("invariant: CDP JSON");
        let id = command["id"].as_u64().expect("invariant: CDP id");
        let method = command["method"].as_str().unwrap_or_default();
        let params = &command["params"];
        let session_id = command["sessionId"].as_str();
        let frame_id = session_id
            .and_then(|sid| fake.frame_id_for_session(sid))
            .unwrap_or("TARGET-1")
            .to_owned();

        let (answer, mut events) =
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
            };

        if method == "Fetch.enable"
            && let Some(sid) = session_id
        {
            fetch_enabled.insert(sid.to_owned());
        } else if method == "Page.navigate"
            && let Some(sid) = session_id
        {
            let url = params["url"].as_str().unwrap_or_default();
            if !url.is_empty() && url != "about:blank" {
                let loader = answer["result"]["loaderId"]
                    .as_str()
                    .unwrap_or("loader")
                    .to_owned();
                next_req += 1;
                let net_id = format!("net-{next_req}");
                if fetch_enabled.contains(sid) {
                    let fetch_id = format!("fetch-{next_req}");
                    paused.insert(
                        fetch_id.clone(),
                        PausedDoc {
                            session_id: sid.to_owned(),
                            frame_id: frame_id.clone(),
                            loader,
                            network_id: net_id.clone(),
                            url: url.to_owned(),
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
                    let spec = nav_spec(url);
                    events.extend(document_events(sid, &frame_id, &loader, &net_id, &spec));
                }
            }
        } else if method == "Fetch.continueRequest"
            && let Some(fetch_id) = params["requestId"].as_str()
            && let Some(doc) = paused.get(fetch_id)
        {
            let spec = nav_spec(&doc.url);
            events.push(json!({
                "method": "Fetch.requestPaused",
                "sessionId": doc.session_id,
                "params": {
                    "requestId": fetch_id,
                    "request": {
                        "url": spec.final_url,
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "frameId": doc.frame_id,
                    "resourceType": "Document",
                    "responseStatusCode": spec.status,
                    "responseStatusText": spec.status_text,
                    "responseHeaders": [
                        { "name": "Content-Type", "value": "text/html; charset=utf-8" }
                    ],
                    "networkId": doc.network_id,
                },
            }));
        } else if method == "Fetch.continueResponse"
            && let Some(fetch_id) = params["requestId"].as_str()
            && let Some(doc) = paused.remove(fetch_id)
        {
            let spec = nav_spec(&doc.url);
            events.extend(document_events(
                &doc.session_id,
                &doc.frame_id,
                &doc.loader,
                &doc.network_id,
                &spec,
            ));
        }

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

struct NavCounts {
    detection_reads: u64,
    compilations: u64,
    script_compilations: u64,
}

fn read_c4(metrics: &Metrics) -> NavCounts {
    let work = metrics.counted_work();
    NavCounts {
        detection_reads: work.read(Row::NavigationDetectionReads),
        compilations: work.read(Row::NavigationCompilations),
        script_compilations: work.read(Row::NavigationScriptCompilations),
    }
}

type NavDelta = (u64, u64, u64);

struct ScenarioDeltas {
    ok: NavDelta,
    paid_402: NavDelta,
    paywall_redirect: NavDelta,
    challenge: NavDelta,
}

fn delta(before: &NavCounts, after: &NavCounts) -> NavDelta {
    (
        after.detection_reads - before.detection_reads,
        after.compilations - before.compilations,
        after.script_compilations - before.script_compilations,
    )
}

fn run_c4_scenario(consent_handling: &str, markers_on_200: bool) -> ScenarioDeltas {
    let home = tempfile::tempdir().expect("invariant: temporary home creates");
    let metrics = Metrics::none();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");

    runtime.block_on(async {
        let (listener, endpoint) = devtools_listener().await;
        let browser = async move {
            if let Some(wire) = Wire::accept(&listener).await {
                scripted_browser(wire).await;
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
                Arc::new(PaymentAndChallengeClassifier { markers_on_200 }),
            ));
        let engine = Engine::new(identity, &composition)
            .expect("invariant: engine composes")
            .with_metrics(metrics.clone());

        let (network, dialer) = transport::in_memory();
        let deps = dependencies(home.path());
        let serve = engine.run_attached(Network::InMemory(network), deps);

        let settings = Map::from_iter([
            (
                "egress".to_owned(),
                json!({ "private_ranges": ["192.0.2.0/24", "tollbit.publisher.test"] }),
            ),
            (
                "consent".to_owned(),
                json!({ "handling": consent_handling }),
            ),
            (
                "timeout".to_owned(),
                json!({ "challenge_wait": 50, "challenge": 2_000 }),
            ),
            (
                "session".to_owned(),
                json!({ "recovery": { "human_pause": false } }),
            ),
        ]);

        let drive = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let page_id = opened["page_id"].as_str().expect("page opened").to_owned();

            // 1. Ordinary 200 page
            let b_ok = read_c4(&metrics);
            let id_ok = client
                .start("page.goto", &json!({ "page_id": page_id, "url": OK_URL }))
                .await;
            let r_ok = client.answer(id_ok).await;
            let d_ok = delta(&b_ok, &read_c4(&metrics));
            assert_eq!(r_ok["result"]["response"]["status"], json!(200), "{r_ok}");

            // 2. HTTP 402 payment_required
            let b_402 = read_c4(&metrics);
            let id_402 = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": PAID_402_URL }),
                )
                .await;
            let r_402 = client.answer(id_402).await;
            let d_402 = delta(&b_402, &read_c4(&metrics));
            assert_eq!(r_402["error"]["data"]["code"], json!("blocked"), "{r_402}");
            assert_eq!(
                r_402["error"]["data"]["cause"],
                json!("payment_required"),
                "{r_402}"
            );
            assert_eq!(r_402["error"]["data"]["status"], json!(402), "{r_402}");

            // 3. HTTP 302 -> tollbit.publisher.test paywall redirect
            let b_redir = read_c4(&metrics);
            let id_redir = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": PAYWALL_START_URL }),
                )
                .await;
            let r_redir = client.answer(id_redir).await;
            let d_redir = delta(&b_redir, &read_c4(&metrics));
            assert_eq!(
                r_redir["error"]["data"]["code"],
                json!("blocked"),
                "{r_redir}"
            );
            assert_eq!(
                r_redir["error"]["data"]["cause"],
                json!("payment_required"),
                "{r_redir}"
            );
            assert_eq!(
                r_redir["error"]["data"]["url"],
                json!(PAYWALL_FINAL_URL),
                "{r_redir}"
            );

            // 4. HTTP 403 Challenge -> Challenge ladder -> challenge_unsolved
            let b_chal = read_c4(&metrics);
            let id_chal = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": CHALLENGE_URL }),
                )
                .await;
            let r_chal = client.answer(id_chal).await;
            let d_chal = delta(&b_chal, &read_c4(&metrics));
            assert_eq!(
                r_chal["error"]["data"]["code"],
                json!("challenge_unsolved"),
                "{r_chal}"
            );
            assert_eq!(
                r_chal["error"]["data"]["block_cause"],
                json!("challenge"),
                "{r_chal}"
            );
            assert!(
                r_chal["error"]["data"]["steps"]
                    .as_array()
                    .is_some_and(|steps| !steps.is_empty()),
                "challenge_unsolved must carry ladder steps: {r_chal}"
            );

            let _ = client.call("run.finish", &json!({ "run_id": RUN })).await;
            drop(client);
            ScenarioDeltas {
                ok: d_ok,
                paid_402: d_402,
                paywall_redirect: d_redir,
                challenge: d_chal,
            }
        };

        let (_, deltas, ()) = tokio::join!(serve, drive, browser);
        deltas
    })
}

/// Proves C4 register invariants across HTTP 402, a 302 TollBit paywall
/// redirect, and an uncleared Challenge ladder navigation over
/// `CertifiedFakeCdp` (ADR 0140, #712).
///
/// Covers: story:5-92, story:5-93
#[test]
fn payment_402_paywall_redirect_and_challenge_hold_c4_counted_work_limits() {
    // 1. Default consent handling (`answer`) with Collie-equivalent marker sets
    // (markers on 200 and 403, none on 402): every navigation holds
    // C4.detection_reads <= 2 and C4.compilations == 0.
    let answer = run_c4_scenario("answer", true);
    for (label, (reads, compilations, script_compilations)) in [
        ("200 ok", answer.ok),
        ("402 payment_required", answer.paid_402),
        ("302->tollbit paywall_redirect", answer.paywall_redirect),
        ("403 challenge_unsolved", answer.challenge),
    ] {
        assert!(
            reads <= 2,
            "{label} exceeded C4.detection_reads <= 2: got {reads}"
        );
        assert_eq!(compilations, 0, "{label} added C4.compilations");
        assert_eq!(
            script_compilations, 0,
            "{label} added C4.script_compilations"
        );
    }

    // 2. With `consent.handling: "off"` and no 200-status markers: HTTP 402 and
    // the followed paywall redirect perform 0 detection reads and 0
    // compilations; the marker-based 403 challenge performs exactly 1 read and
    // 0 compilations across the Challenge ladder.
    let off = run_c4_scenario("off", false);
    assert_eq!(
        off.ok,
        (0, 0, 0),
        "200 without markers or consent does 0 reads"
    );
    assert_eq!(
        off.paid_402,
        (0, 0, 0),
        "402 payment_required must do 0 C4.detection_reads and 0 compilations"
    );
    assert_eq!(
        off.paywall_redirect,
        (0, 0, 0),
        "paywall_redirect metadata classification must do 0 extra C4.detection_reads and 0 compilations"
    );
    assert_eq!(
        off.challenge,
        (1, 0, 0),
        "403 challenge + Challenge ladder must do 1 detection read and 0 compilations"
    );
}
