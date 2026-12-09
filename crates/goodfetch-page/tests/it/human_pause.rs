//! The Human pause (`page.pause` and `page.pause_answer`, ADRs 0092, 0102
//! and 0113; ticket #732) against pinned real Chrome for Testing on the local
//! Proving ground (and [`CertifiedFakeCdp`] for pure transport-level stall and
//! disconnect fault injection):
//! - ends on a person's Done / Hand back / Decline (`human_pause_declined` as
//!   a `RefusedError` with `person` and `note`), on `until` (real Chromium URL
//!   change), on short `timeout.human_pause`, and on the program's `$/cancel`;
//! - `timeout.human_pause` of `0` is refused with `setting_invalid`;
//! - `page.pause_answer` from a non-person surface is refused with
//!   `person_required`;
//! - `progress().pauses` lists the pause with its fields and removes it when
//!   it ends; `trace/pauses.jsonl` records how each pause ended; Audit log
//!   records person answers and browser closes, never condition/timeout/cancel;
//! - enclosing clocks (`timeout.run`, held Gesture's `timeout.action`,
//!   `timeout.wait`) stop during a pause while reads run and a second pause
//!   waits for the first;
//! - closing the paused page's target or quitting the browser ends the pause
//!   at once with `call_cancelled` (`by: "browser"`, `closed: "page"` or
//!   `"browser"`), never `human_pause_declined`;
//! - a Client acting for a model (`mcp`) observes nothing during the pause
//!   while the program's own code reads and receives events normally.
#![expect(
    clippy::disallowed_types,
    reason = "tests connect to debugged Chrome WebSocket to simulate external tab close (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing runs on wall clock against the local Proving ground (ADR 0060)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap; Clippy's test exemption does not reach integration-test helpers"
)]
#![expect(
    clippy::too_many_lines,
    reason = "each integration test drives one multi-step JSON-RPC scenario end to end"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, Succession};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::home::{AUDIT_LOG, RUN_TRACE_PAUSES};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    Canaries, CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, Output, ProvingGround,
    SecretKind, TestEnv, browser_cache, chrome_for_testing_debugged,
};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

use crate::handler_page::{dependencies, proving_ground_settings, real_collie_engine};

const RUN: &str = "human-pause";
const TOKEN: &str = "human-pause-daemon-token";
const HOST: &str = "2.navigation.test";

fn real_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts")
}

struct RpcClient {
    lines: tokio::io::Lines<BufReader<ConnectionReader>>,
    writer: ConnectionWriter,
    next_id: u64,
    ahead: BTreeMap<u64, Value>,
    events: Vec<(u64, Value)>,
    received_raw: Vec<String>,
}

impl RpcClient {
    async fn connect(dialer: &transport::InMemoryDialer, surface: &str, settings: Value) -> Self {
        let (reader, writer) = dialer
            .connect()
            .await
            .expect("invariant: the engine listens")
            .split();
        let mut client = Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
            ahead: BTreeMap::new(),
            events: Vec::new(),
            received_raw: Vec::new(),
        };
        let mut hello = json!({
            "protocol_version": "0.1",
            "surface": surface,
            "needs": "collie",
            "product_version": "0.0.0",
            "token": TOKEN,
        });
        if !settings.is_null() {
            hello["settings"] = settings;
        }
        client.call("hello", &hello).await;
        client
    }

    async fn write(&mut self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await.unwrap();
        self.writer.flush().await.unwrap();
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

    async fn cancel(&mut self, id: u64) {
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": { "id": id },
        }))
        .await;
    }

    async fn grant_credits(&mut self, id: u64, credits: u64) {
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": "$/credit",
            "params": { "id": id, "credits": credits },
        }))
        .await;
    }

    fn ingest(&mut self, line: &str) -> Option<(u64, Value)> {
        self.received_raw.push(line.to_owned());
        let message: Value = serde_json::from_str(line).unwrap();
        if message.get("method").and_then(Value::as_str) == Some("$/events") {
            let sub_id = message["params"]["id"].as_u64().unwrap_or(0);
            if let Some(batch) = message["params"]["events"].as_array() {
                for ev in batch {
                    self.events.push((sub_id, ev.clone()));
                }
            }
            return None;
        }
        if message.get("method").is_some() {
            return None;
        }
        let got = message.get("id").and_then(Value::as_u64)?;
        Some((got, message))
    }

    async fn answer(&mut self, id: u64) -> Value {
        if let Some(reply) = self.ahead.remove(&id) {
            return reply;
        }
        loop {
            let line = self.lines.next_line().await.unwrap().expect("engine open");
            if let Some((got, msg)) = self.ingest(&line) {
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

    fn drain_events_for(&mut self, sub_id: u64) -> Vec<Value> {
        let mut out = Vec::new();
        let mut keep = Vec::new();
        for (sid, ev) in self.events.drain(..) {
            if sid == sub_id {
                out.push(ev);
            } else {
                keep.push((sid, ev));
            }
        }
        self.events = keep;
        out
    }

    async fn next_events_for(&mut self, sub_id: u64, expected_substr: &str) -> Vec<Value> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut collected = Vec::new();
        loop {
            for ev in self.drain_events_for(sub_id) {
                let matched = ev["data"]["url"]
                    .as_str()
                    .is_some_and(|u| u.contains(expected_substr));
                collected.push(ev);
                if matched {
                    return collected;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for event containing `{expected_substr}`; got {collected:?}"
            );
            let line = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
                .await
                .expect("event line timeout")
                .unwrap()
                .expect("engine open");
            if let Some((got, msg)) = self.ingest(&line) {
                self.ahead.insert(got, msg);
            }
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

fn pause_trace_lines(home: &Path) -> Vec<Value> {
    let path = HomeLayout::of(home).run_trace(RUN, RUN_TRACE_PAUSES);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn audit_pause_entries(home: &Path) -> Vec<Value> {
    let path = home.join(AUDIT_LOG);
    if !path.exists() {
        return Vec::new();
    }
    let connection = Connection::open(path).unwrap();
    let mut statement = connection
        .prepare("SELECT entry FROM entries ORDER BY sequence")
        .unwrap();
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(|entry| entry["kind"] == "human_pause_ended")
        .collect()
}

/// Non-person surface calling `page.pause_answer` is refused with `person_required`.
/// Covers: story:5-82, operation:page.pause_answer, error:person_required
#[test]
fn non_person_surface_cannot_answer_human_pause() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let engine = real_collie_engine(RecordingGate::new());

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RpcClient::connect(&dialer, "rust", Value::Null).await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": {} }))
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let id = client
                .start(
                    "page.pause_answer",
                    &json!({ "page_id": opened["page_id"], "answer": "done" }),
                )
                .await;
            let reply = client.answer(id).await;
            assert_eq!(reply["error"]["data"]["code"], json!("person_required"));
            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("the engine got its Connection");
    });
}

/// Person answers (Done, Hand back, Decline), short `timeout.human_pause`,
/// `timeout: 0` refusal, program cancel, `progress().pauses`, Run trace, and
/// Audit log on real Chrome for Testing.
/// Covers: story:5-82, operation:page.pause, operation:page.pause_answer, error:human_pause_declined, setting:timeout.human_pause, story:3-163
#[test]
fn human_pause_answers_decline_timeout_cancel_progress_trace_and_audit() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let engine = real_collie_engine(RecordingGate::new());

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RpcClient::connect(&dialer, "cli", Value::Null).await;
            let mut settings = Map::new();
            settings.insert("timeout".to_owned(), json!({ "human_pause": 250 }));
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = opened["page_id"].clone();

            // 1. timeout: 0 is refused with setting_invalid.
            let zero_id = client
                .start("page.pause", &json!({ "page_id": page_id, "timeout": 0 }))
                .await;
            let zero_reply = client.answer(zero_id).await;
            assert_eq!(
                zero_reply["error"]["data"]["code"],
                json!("setting_invalid")
            );

            // 2. Done answer: appears in progress().pauses, then returns HumanPauseResult.
            let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
            let pause_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "reason": "Sign in", "timeout": null }),
                )
                .await;
            let waiting = client
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": before["position"] }),
                )
                .await;
            let pauses = waiting["pauses"].as_array().unwrap();
            assert_eq!(pauses.len(), 1);
            assert_eq!(pauses[0]["session"], session["session_id"]);
            assert_eq!(pauses[0]["page"], page_id);
            assert_eq!(pauses[0]["reason"], json!("Sign in"));
            assert_eq!(pauses[0]["raised_by"], json!({ "by": "program" }));
            assert!(pauses[0].get("deadline").is_none() || pauses[0]["deadline"].is_null());

            let answered = client
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            assert_eq!(answered["accepted"], json!(true));

            let done_reply = client.answer(pause_id).await;
            assert_eq!(done_reply["result"]["resolved_by"], json!("person"));
            assert!(done_reply["result"]["person"].is_string());
            assert!(done_reply["result"]["waited"].is_u64());

            // Leaves progress().pauses.
            let after = client.call("run.progress", &json!({ "run_id": RUN })).await;
            assert_eq!(after["pauses"], json!([]));

            // 3. Hand back ends a program's pause as Done does.
            let hb_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "timeout": null }),
                )
                .await;
            let _ = client
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": after["position"] }),
                )
                .await;
            let _ = client
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "hand_back" }),
                )
                .await;
            let hb_reply = client.answer(hb_id).await;
            assert_eq!(hb_reply["result"]["resolved_by"], json!("person"));

            // 4. Decline raises human_pause_declined (RefusedError) with note.
            let pos =
                client.call("run.progress", &json!({ "run_id": RUN })).await["position"].clone();
            let decl_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "timeout": null }),
                )
                .await;
            let _ = client
                .call("run.progress", &json!({ "run_id": RUN, "after": pos }))
                .await;
            let _ = client
                .call(
                    "page.pause_answer",
                    &json!({
                        "page_id": page_id,
                        "answer": "decline",
                        "note": "Wrong account",
                    }),
                )
                .await;
            let decl_reply = client.answer(decl_id).await;
            assert_eq!(
                decl_reply["error"]["data"]["code"],
                json!("human_pause_declined")
            );
            assert_eq!(
                goodfetch_protocol::page::pause::HUMAN_PAUSE_DECLINED.group,
                goodfetch_protocol::catalog::ErrorGroup::Refused
            );
            assert_eq!(decl_reply["error"]["data"]["note"], json!("Wrong account"));

            // 5. Short timeout.human_pause expires with deadline_exceeded (and shows deadline in progress).
            let pos =
                client.call("run.progress", &json!({ "run_id": RUN })).await["position"].clone();
            let timeout_id = client
                .start("page.pause", &json!({ "page_id": page_id }))
                .await;
            let timed_waiting = client
                .call("run.progress", &json!({ "run_id": RUN, "after": pos }))
                .await;
            assert!(timed_waiting["pauses"][0]["deadline"].is_string());
            let timeout_reply = client.answer(timeout_id).await;
            assert_eq!(
                timeout_reply["error"]["data"]["code"],
                json!("deadline_exceeded")
            );
            assert_eq!(
                timeout_reply["error"]["data"]["limit"]["key"],
                json!("timeout.human_pause")
            );

            // 6. Program cancel ($/cancel) ends the pause cleanly.
            let pos =
                client.call("run.progress", &json!({ "run_id": RUN })).await["position"].clone();
            let cancel_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "timeout": null }),
                )
                .await;
            let _ = client
                .call("run.progress", &json!({ "run_id": RUN, "after": pos }))
                .await;
            client.cancel(cancel_id).await;
            let _cancel_reply = client.answer(cancel_id).await;

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };

        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("the engine got its Connection");
    });

    let trace = pause_trace_lines(env.home());
    let endings: Vec<&str> = trace.iter().filter_map(|e| e["ended"].as_str()).collect();
    assert_eq!(
        endings,
        vec!["done", "hand_back", "declined", "timeout", "cancelled"]
    );

    let audit = audit_pause_entries(env.home());
    let audit_endings: Vec<&str> = audit
        .iter()
        .filter_map(|e| e["details"]["ended"].as_str())
        .collect();
    assert_eq!(audit_endings, vec!["done", "hand_back", "declined"]);
}

/// `until` URL matcher: "Done" is rejected until `until` holds, then a real
/// Chromium navigation resolves the pause automatically with
/// `resolved_by: "condition"`.
/// Covers: story:5-82, operation:page.pause, operation:page.pause_answer
#[test]
fn human_pause_until_url_gates_done_and_resolves_on_condition() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 7321).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let engine = real_collie_engine(RecordingGate::new());
    let settings = proving_ground_settings(&proving_ground, Map::new());
    let start_url = proving_ground.url(HOST, "/");

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RpcClient::connect(&dialer, "cli", Value::Null).await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = opened["page_id"].clone();
            client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": start_url }),
                )
                .await;

            let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
            let pause_id = client
                .start(
                    "page.pause",
                    &json!({
                        "page_id": page_id,
                        "timeout": null,
                        "until": {
                            "kind": "url",
                            "url": { "kind": "glob", "pattern": "**/account" }
                        }
                    }),
                )
                .await;
            let _ = client
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": before["position"] }),
                )
                .await;

            // Done before URL matches is rejected.
            let early = client
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            assert_eq!(early["accepted"], json!(false));

            // Real same-document navigation in Chromium moves URL to `/account`.
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { history.pushState({}, '', '/account'); }"
                    }),
                )
                .await;

            let reply = client.answer(pause_id).await;
            assert_eq!(reply["result"]["resolved_by"], json!("condition"));
            assert!(reply["result"]["person"].is_null());

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };

        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("the engine got its Connection");
    });

    let trace = pause_trace_lines(env.home());
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0]["ended"], json!("condition"));
    assert_eq!(audit_pause_entries(env.home()), Vec::<Value>::new());
}

/// Enclosing clocks (`timeout.run`, held Gesture's `timeout.action`) stop
/// during a pause; reads run while paused; a second pause waits for the first.
/// Covers: story:5-82, operation:page.pause, setting:timeout.action, setting:timeout.run
#[test]
fn human_pause_stops_enclosing_clocks_holds_gestures_allows_reads_and_queues_second_pause() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let engine = real_collie_engine(RecordingGate::new());

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client =
                RpcClient::connect(&dialer, "cli", json!({ "timeout": { "run": 15_000 } })).await;
            let mut settings = Map::new();
            settings.insert("timeout".to_owned(), json!({ "action": 300 }));
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = opened["page_id"].clone();

            let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
            let pause1_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "timeout": null }),
                )
                .await;
            let _ = client
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": before["position"] }),
                )
                .await;

            // Queue a Gesture (timeout.action = 300ms) and a second pause while paused.
            let gesture_id = client
                .start(
                    "page.keyboard.press",
                    &json!({ "page_id": page_id, "key": "a" }),
                )
                .await;
            let pause2_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "timeout": null }),
                )
                .await;

            // A Read runs immediately on real Chromium while paused.
            let eval_result = client
                .call(
                    "page.evaluate",
                    &json!({ "page_id": page_id, "function": "() => 1" }),
                )
                .await;
            assert_eq!(eval_result["value"], json!(1));

            // Sleep 500ms (> timeout.action 300ms) while paused.
            tokio::time::sleep(Duration::from_millis(500)).await;

            // End first pause -> Gesture succeeds and second pause starts.
            let _ = client
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            let p1_reply = client.answer(pause1_id).await;
            assert_eq!(p1_reply["result"]["resolved_by"], json!("person"));

            let mut progress = client.call("run.progress", &json!({ "run_id": RUN })).await;
            while progress["pauses"].as_array().is_none_or(Vec::is_empty) {
                progress = client
                    .call(
                        "run.progress",
                        &json!({ "run_id": RUN, "after": progress["position"] }),
                    )
                    .await;
            }
            let _ = client
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            let p2_reply = client.answer(pause2_id).await;
            assert_eq!(p2_reply["result"]["resolved_by"], json!("person"));

            let gesture_reply = client.answer(gesture_id).await;
            assert!(
                gesture_reply.get("result").is_some(),
                "held gesture must pass after pause: {gesture_reply}"
            );

            let report = client.call("run.finish", &json!({ "run_id": RUN })).await;
            assert_eq!(report["lifecycle"], json!("finished"), "{report}");
            client.close().await;
        };

        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("the engine got its Connection");
    });

    // Part B: prove `timeout.run` (400ms) stops during a pause by sleeping
    // 650ms (> 400ms) while paused on a fast `CertifiedFakeCdp` session.
    let env_run = TestEnv::new();
    let cache_run = browser_cache(&env_run).expect("Chrome for Testing is installed");
    let fake_cdp =
        CertifiedFakeCdpWs::start(CertifiedFakeCdp::new()).expect("CertifiedFakeCdp starts");
    let cdp_url = fake_cdp.url().to_owned();
    let engine_run = real_collie_engine(RecordingGate::new());

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client =
                RpcClient::connect(&dialer, "cli", json!({ "timeout": { "run": 400 } })).await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": {} }))
                .await;
            let session = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": RUN,
                        "source": { "kind": "cdp_url", "url": cdp_url }
                    }),
                )
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = opened["page_id"].clone();

            let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
            let pause_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "timeout": null }),
                )
                .await;
            let _ = client
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": before["position"] }),
                )
                .await;

            // Sleep 650ms (> timeout.run 400ms) while paused.
            tokio::time::sleep(Duration::from_millis(650)).await;

            let _ = client
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            let pause_reply = client.answer(pause_id).await;
            assert_eq!(pause_reply["result"]["resolved_by"], json!("person"));

            let report = client.call("run.finish", &json!({ "run_id": RUN })).await;
            assert_eq!(
                report["lifecycle"],
                json!("finished"),
                "timeout.run must stay suspended during Human pause: {report}"
            );
            client.close().await;
        };

        let deps = dependencies(env_run.home(), &cache_run, Clock::system());
        let (ended, ()) = tokio::join!(
            engine_run.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("the engine got its Connection");
    });
    fake_cdp.shutdown();
}

/// Closing a paused page's window (`Target.closeTarget` externally on real
/// Chrome) or closing the page from the program ends the pause at once with
/// `call_cancelled` (`by: "browser"` / `"program"`, `closed: "page"`), never
/// `human_pause_declined`, and records both Run trace and Audit log.
/// Covers: story:5-83, operation:page.pause
#[test]
fn human_pause_ends_with_call_cancelled_on_page_close_and_browser_quit() {
    // Part A: real Chromium tab closed from outside every Client via Target.closeTarget.
    let env_page = TestEnv::new();
    let cache_page = browser_cache(&env_page).expect("Chrome for Testing is installed");
    let debugged_profile = env_page.home().join("debugged-profile");
    std::fs::create_dir_all(&debugged_profile).expect("debugged profile directory");
    let debugged =
        chrome_for_testing_debugged(&env_page, &cache_page, &debugged_profile, &[] as &[&str])
            .expect("debugged Chrome for Testing starts");
    let cdp_url = debugged.url.clone();
    let cdp_port = debugged.port;
    let engine_page = real_collie_engine(RecordingGate::new());

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RpcClient::connect(&dialer, "rust", Value::Null).await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": {} }))
                .await;
            let session = client
                .call(
                    "run.new_session",
                    &json!({
                        "run_id": RUN,
                        "source": { "kind": "cdp_url", "url": cdp_url }
                    }),
                )
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = opened["page_id"].clone();
            // Tag the target URL so we can locate its exact targetId externally.
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { document.title = 'gf-pause-close-target'; }"
                    }),
                )
                .await;

            let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
            let pause_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "timeout": null }),
                )
                .await;
            let _ = client
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": before["position"] }),
                )
                .await;
            let gesture_id = client
                .start(
                    "page.keyboard.press",
                    &json!({ "page_id": page_id, "key": "a" }),
                )
                .await;

            // Connect directly to Chromium's debugging socket and close that tab
            // (simulating the person closing the tab window).
            let tcp = tokio::net::TcpStream::connect(("127.0.0.1", cdp_port))
                .await
                .unwrap();
            let (mut ws, _) = tokio_tungstenite::client_async(cdp_url.as_str(), tcp)
                .await
                .unwrap();
            ws.send(Message::text(
                json!({ "id": 1, "method": "Target.getTargets", "params": {} }).to_string(),
            ))
            .await
            .unwrap();
            let target_id = loop {
                let Some(Ok(Message::Text(txt))) = ws.next().await else {
                    panic!("ws closed before Target.getTargets");
                };
                let msg: Value = serde_json::from_str(txt.as_str()).unwrap();
                if msg.get("id") == Some(&json!(1)) {
                    break msg["result"]["targetInfos"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|t| t["title"] == json!("gf-pause-close-target"))
                        .expect("tagged target exists")["targetId"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                }
            };
            ws.send(Message::text(
                json!({
                    "id": 2,
                    "method": "Target.closeTarget",
                    "params": { "targetId": target_id }
                })
                .to_string(),
            ))
            .await
            .unwrap();
            let _ = ws.close(None).await;

            let pause_reply = client.answer(pause_id).await;
            assert_eq!(
                pause_reply["error"]["data"]["code"],
                json!("call_cancelled")
            );
            assert_eq!(pause_reply["error"]["data"]["by"], json!("browser"));
            assert_eq!(pause_reply["error"]["data"]["closed"], json!("page"));

            let gesture_reply = client.answer(gesture_id).await;
            assert_eq!(
                gesture_reply["error"]["data"]["code"],
                json!("call_cancelled")
            );
            assert_eq!(gesture_reply["error"]["data"]["by"], json!("browser"));
            assert_eq!(gesture_reply["error"]["data"]["closed"], json!("page"));

            // Later call on the closed page raises `closed`.
            let after_id = client
                .start(
                    "page.evaluate",
                    &json!({ "page_id": page_id, "function": "() => 1" }),
                )
                .await;
            let after_reply = client.answer(after_id).await;
            assert_eq!(after_reply["error"]["data"]["code"], json!("closed"));

            // Session stays open and opens a new page.
            let second_page = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            assert!(second_page["page_id"].is_string());

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };

        let deps = dependencies(env_page.home(), &cache_page, Clock::system());
        let (ended, ()) = tokio::join!(
            engine_page.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("the engine got its Connection");
    });
    let _ = debugged.process.stop();

    let trace = pause_trace_lines(env_page.home());
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0]["ended"], json!("stopped"));
    assert_eq!(trace[0]["by"], json!("browser"));
    assert_eq!(trace[0]["closed"], json!("page"));
    let audit = audit_pause_entries(env_page.home());
    assert_eq!(audit.len(), 1);
    assert_eq!(audit[0]["details"]["by"], json!("browser"));
    assert_eq!(audit[0]["details"]["closed"], json!("page"));

    // Part B: program closes the paused page from another call -> call_cancelled (by: program, closed: page).
    let env_prog = TestEnv::new();
    let cache_prog = browser_cache(&env_prog).expect("Chrome for Testing is installed");
    let engine_prog = real_collie_engine(RecordingGate::new());

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RpcClient::connect(&dialer, "rust", Value::Null).await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": {} }))
                .await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = opened["page_id"].clone();

            let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
            let pause_id = client
                .start(
                    "page.pause",
                    &json!({ "page_id": page_id, "timeout": null }),
                )
                .await;
            let _ = client
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": before["position"] }),
                )
                .await;

            client
                .call("page.close", &json!({ "page_id": page_id }))
                .await;

            let pause_reply = client.answer(pause_id).await;
            assert_eq!(
                pause_reply["error"]["data"]["code"],
                json!("call_cancelled")
            );
            assert_eq!(pause_reply["error"]["data"]["by"], json!("program"));
            assert_eq!(pause_reply["error"]["data"]["closed"], json!("page"));

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };

        let deps = dependencies(env_prog.home(), &cache_prog, Clock::system());
        let (ended, ()) = tokio::join!(
            engine_prog.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("the engine got its Connection");
    });

    let trace = pause_trace_lines(env_prog.home());
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0]["ended"], json!("stopped"));
    assert_eq!(trace[0]["by"], json!("program"));
    assert_eq!(trace[0]["closed"], json!("page"));
}

/// Verifies that:
/// 1. `Pages::input` genuinely enforces `timeout.action` when NOT paused (via `CertifiedFakeCdp` stall hook).
/// 2. `timeout.wait` (`page.wait_for_url`) suspends during an active Human pause on real Chromium.
/// 3. `schedule.pause_timeout` caps the Human pause deadline ahead of `timeout.human_pause` on real Chromium.
/// 4. Browser quit during a Human pause (`CertifiedFakeCdp` disconnect) ends it with `call_cancelled` (`by: browser`, `closed: browser`).
///
/// Covers: story:5-82, operation:page.pause, setting:timeout.action, setting:timeout.wait, setting:schedule.pause_timeout
#[test]
fn human_pause_suspends_wait_enforces_action_respects_schedule_cap_and_handles_browser_quit() {
    // 1. Without a pause, stalled `Input.dispatchKeyEvent` exceeds `timeout.action`.
    {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let fake_cdp = CertifiedFakeCdpWs::start_with_hook(
            CertifiedFakeCdp::new(),
            Box::new(|cmd, _cdp| {
                if cmd.method == "Input.dispatchKeyEvent" {
                    CdpPipeAction::Withhold
                } else {
                    CdpPipeAction::Forward
                }
            }),
        )
        .expect("CertifiedFakeCdp starts");
        let cdp_url = fake_cdp.url().to_owned();
        let engine = real_collie_engine(RecordingGate::new());

        real_runtime().block_on(async {
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut client = RpcClient::connect(&dialer, "rust", Value::Null).await;
                client
                    .call(
                        "run.start",
                        &json!({ "run_id": RUN, "settings": { "timeout": { "action": 150 } } }),
                    )
                    .await;
                let session = client
                    .call(
                        "run.new_session",
                        &json!({
                            "run_id": RUN,
                            "source": { "kind": "cdp_url", "url": cdp_url }
                        }),
                    )
                    .await;
                let opened = client
                    .call(
                        "session.new_page",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                let page_id = opened["page_id"].clone();
                let key_id = client
                    .start(
                        "page.keyboard.press",
                        &json!({ "page_id": page_id, "key": "a" }),
                    )
                    .await;
                let reply = client.answer(key_id).await;
                assert_eq!(
                    reply["error"]["data"]["code"],
                    json!("deadline_exceeded"),
                    "stalled page.keyboard.press without pause must fail with deadline_exceeded: {reply}"
                );
                assert_eq!(
                    reply["error"]["data"]["limit"]["key"],
                    json!("timeout.action"),
                    "expected timeout.action limit: {reply}"
                );
                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
            };
            let deps = dependencies(env.home(), &cache, Clock::system());
            let (ended, ()) =
                tokio::join!(engine.run_attached(Network::InMemory(network), deps), driver);
            ended.expect("the engine got its Connection");
        });
        fake_cdp.shutdown();
    }

    // 2. `timeout.wait` (300ms) on `page.wait_for_url` suspends during a 500ms Human pause on real Chromium.
    {
        let env = TestEnv::new();
        let proving_ground = ProvingGround::start(&env, 7322).expect("the Proving ground starts");
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let engine = real_collie_engine(RecordingGate::new());
        let mut base = Map::new();
        base.insert("timeout".to_owned(), json!({ "wait": 300 }));
        let settings = proving_ground_settings(&proving_ground, base);
        let start_url = proving_ground.url(HOST, "/");

        real_runtime().block_on(async {
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut client = RpcClient::connect(&dialer, "cli", Value::Null).await;
                client
                    .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                    .await;
                let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
                let page_id = opened["page_id"].clone();
                client
                    .call(
                        "page.goto",
                        &json!({ "page_id": page_id, "url": start_url }),
                    )
                    .await;

                let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
                let pause_id = client
                    .start(
                        "page.pause",
                        &json!({ "page_id": page_id, "timeout": null }),
                    )
                    .await;
                let _ = client
                    .call(
                        "run.progress",
                        &json!({ "run_id": RUN, "after": before["position"] }),
                    )
                    .await;

                let wait_id = client
                    .start(
                        "page.wait_for_url",
                        &json!({
                            "page_id": page_id,
                            "url": { "kind": "glob", "pattern": "**/dashboard" }
                        }),
                    )
                    .await;

                tokio::time::sleep(Duration::from_millis(500)).await;

                let _ = client
                    .call(
                        "page.pause_answer",
                        &json!({ "page_id": page_id, "answer": "done" }),
                    )
                    .await;
                let p_reply = client.answer(pause_id).await;
                assert_eq!(p_reply["result"]["resolved_by"], json!("person"));

                client
                    .call(
                        "page.evaluate",
                        &json!({
                            "page_id": page_id,
                            "function": "() => { history.pushState({}, '', '/dashboard'); }"
                        }),
                    )
                    .await;
                let wait_reply = client.answer(wait_id).await;
                assert!(
                    wait_reply.get("result").is_some(),
                    "page.wait_for_url must survive pause longer than timeout.wait: {wait_reply}"
                );

                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
            };
            let deps = dependencies(env.home(), &cache, Clock::system());
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                driver
            );
            ended.expect("the engine got its Connection");
        });
    }

    // 3. `schedule.pause_timeout` (150ms) caps `page.pause` ahead of `timeout.human_pause` (5000ms).
    {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let engine = real_collie_engine(RecordingGate::new());
        real_runtime().block_on(async {
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut client = RpcClient::connect(&dialer, "rust", Value::Null).await;
                client
                    .call(
                        "run.start",
                        &json!({
                            "run_id": RUN,
                            "settings": {
                                "timeout": { "human_pause": 5000 },
                                "schedule": { "pause_timeout": 150 }
                            }
                        }),
                    )
                    .await;
                let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
                let page_id = opened["page_id"].clone();
                let pause_id = client
                    .start("page.pause", &json!({ "page_id": page_id }))
                    .await;
                let reply = client.answer(pause_id).await;
                assert_eq!(reply["error"]["data"]["code"], json!("deadline_exceeded"));
                assert_eq!(
                    reply["error"]["data"]["limit"]["key"],
                    json!("schedule.pause_timeout"),
                    "expected schedule.pause_timeout to cap human pause: {reply}"
                );
                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
            };
            let deps = dependencies(env.home(), &cache, Clock::system());
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                driver
            );
            ended.expect("the engine got its Connection");
        });
    }

    // 4. Browser quit during Human pause (`CertifiedFakeCdp` closes its CDP WebSocket)
    // -> `call_cancelled` (`by: browser`, `closed: browser`) + Audit log.
    {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let fake_cdp =
            CertifiedFakeCdpWs::start(CertifiedFakeCdp::new()).expect("CertifiedFakeCdp starts");
        let cdp_url = fake_cdp.url().to_owned();
        let mut fake_cdp = Some(fake_cdp);
        let engine = real_collie_engine(RecordingGate::new());

        real_runtime().block_on(async {
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut client = RpcClient::connect(&dialer, "rust", Value::Null).await;
                client
                    .call("run.start", &json!({ "run_id": RUN, "settings": {} }))
                    .await;
                let session = client
                    .call(
                        "run.new_session",
                        &json!({
                            "run_id": RUN,
                            "source": { "kind": "cdp_url", "url": cdp_url }
                        }),
                    )
                    .await;
                let opened = client
                    .call(
                        "session.new_page",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                let page_id = opened["page_id"].clone();

                let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
                let pause_id = client
                    .start(
                        "page.pause",
                        &json!({ "page_id": page_id, "timeout": null }),
                    )
                    .await;
                let _ = client
                    .call(
                        "run.progress",
                        &json!({ "run_id": RUN, "after": before["position"] }),
                    )
                    .await;

                if let Some(server) = fake_cdp.take() {
                    server.shutdown();
                }
                let reply = client.answer(pause_id).await;
                assert_eq!(
                    reply["error"]["data"]["code"],
                    json!("call_cancelled"),
                    "browser quit during pause must raise call_cancelled: {reply}"
                );
                assert_eq!(reply["error"]["data"]["by"], json!("browser"));
                assert_eq!(reply["error"]["data"]["closed"], json!("browser"));

                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
            };
            let deps = dependencies(env.home(), &cache, Clock::system());
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                driver
            );
            ended.expect("the engine got its Connection");
        });
        let audit = audit_pause_entries(env.home());
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0]["details"]["by"], json!("browser"));
        assert_eq!(audit[0]["details"]["closed"], json!("browser"));
    }
}

/// While a Human pause holds a real Chromium page, a Client acting for a model
/// (`mcp`) observes nothing of it: its reads (`page.read`), DOM snapshots
/// (`page.formats`), and evaluations (`page.evaluate`) wait and complete only
/// after the pause ends; real `page.on("request")` events during the pause are
/// withheld from it while the Run trace (`trace/pauses.jsonl`) marks the gap;
/// the program's own code (`rust`) reads the page and receives its events
/// during the pause (positive control); and a value typed by the person during
/// the pause is absent from everything the model client received (Secret
/// canary).
///
/// Covers: story:4-61, operation:page.pause, operation:page.read, operation:page.formats, operation:page.evaluate, operation:page.on
#[test]
fn model_client_observes_nothing_during_human_pause_while_program_reads_normally() {
    struct Pick;
    impl Succession for Pick {
        fn is_pick(&self) -> bool {
            true
        }
        fn begin_handover(&self) -> Box<dyn Send> {
            Box::new(())
        }
    }

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 7329).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let engine = real_collie_engine(RecordingGate::new());
    let settings = proving_ground_settings(&proving_ground, Map::new());
    let start_url = proving_ground.url(HOST, "/");

    let mut canaries = Canaries::new(0x0659);
    let typed_secret = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let secret_for_driver = typed_secret.clone();

    let model_received = real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let socket = env.home().join("daemon.sock");
        let (listener, _) = Network::InMemory(network)
            .listen(&socket)
            .expect("invariant: an in-memory listener");
        let shutdown = CancellationToken::new();
        let shutdown_driver = shutdown.clone();
        let driver = async {
            let mut program = RpcClient::connect(&dialer, "rust", Value::Null).await;
            let mut model = RpcClient::connect(&dialer, "mcp", Value::Null).await;
            let mut person = RpcClient::connect(&dialer, "cli", Value::Null).await;

            program
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let session = program
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = program
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = opened["page_id"].clone();
            program
                .call("page.goto", &json!({ "page_id": page_id, "url": start_url }))
                .await;

            // Arm `page.on("request")` on both the program and the model client.
            let prog_on = program
                .start(
                    "page.on",
                    &json!({ "page_id": page_id, "event": "request" }),
                )
                .await;
            program.grant_credits(prog_on, 32).await;
            let model_on = model
                .start(
                    "page.on",
                    &json!({ "page_id": page_id, "event": "request" }),
                )
                .await;
            model.grant_credits(model_on, 32).await;
            program
                .call(
                    "page.evaluate",
                    &json!({ "page_id": page_id, "function": "() => 1" }),
                )
                .await;
            model
                .call(
                    "page.evaluate",
                    &json!({ "page_id": page_id, "function": "() => 1" }),
                )
                .await;

            // Start the Human pause and wait until `run.progress` reports it.
            let before = program
                .call("run.progress", &json!({ "run_id": RUN }))
                .await;
            let pause_id = program
                .start(
                    "page.pause",
                    &json!({
                        "page_id": page_id,
                        "reason": "Sign in manually",
                        "timeout": null
                    }),
                )
                .await;
            let paused_progress = program
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": before["position"] }),
                )
                .await;
            assert_eq!(paused_progress["pauses"].as_array().unwrap().len(), 1);

            // Person types their secret on the real Chromium page during the pause.
            program
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "(secret) => { document.body.innerHTML = `<p>${secret}</p>`; }",
                        "arg": secret_for_driver,
                    }),
                )
                .await;

            // Positive control: the program's own code reads the page during the pause.
            let prog_eval = program
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => document.body.innerText"
                    }),
                )
                .await;
            assert_eq!(prog_eval["value"], json!(secret_for_driver));
            let prog_read = program
                .call(
                    "page.read",
                    &json!({
                        "page_id": page_id,
                        "fields": { "body": { "locator": { "kind": "css", "selector": "p" } } }
                    }),
                )
                .await;
            assert_eq!(prog_read["values"]["body"], json!(secret_for_driver));

            // Queue model client's read, DOM snapshot (`page.formats`), and evaluation
            // while the pause holds the page: all three must wait.
            let model_read_id = model
                .start(
                    "page.read",
                    &json!({
                        "page_id": page_id,
                        "fields": { "body": { "locator": { "kind": "css", "selector": "p" } } }
                    }),
                )
                .await;
            let model_snapshot_id = model
                .start(
                    "page.formats",
                    &json!({
                        "page_id": page_id,
                        "formats": { "text": true }
                    }),
                )
                .await;
            let model_eval_id = model
                .start(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => document.body.innerText"
                    }),
                )
                .await;

            // Fire a real browser network request during the pause.
            program
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "(secret) => fetch('/login/submit', { method: 'POST', body: 'password=' + secret }).then(() => true).catch(() => true)",
                        "arg": secret_for_driver,
                    }),
                )
                .await;

            // Positive control: the program's `page.on("request")` receives it during the pause.
            let prog_events = program.next_events_for(prog_on, "/login/submit").await;
            assert!(
                prog_events.iter().any(|e| {
                    e["data"]["url"]
                        .as_str()
                        .is_some_and(|u| u.contains("/login/submit"))
                }),
                "program listener must receive in-pause event: {prog_events:?}"
            );

            // Confirm the model client received NO response or event while paused.
            let during_progress = model.call("run.progress", &json!({ "run_id": RUN })).await;
            assert_eq!(during_progress["pauses"].as_array().unwrap().len(), 1);
            assert!(
                !model.ahead.contains_key(&model_read_id)
                    && !model.ahead.contains_key(&model_snapshot_id)
                    && !model.ahead.contains_key(&model_eval_id),
                "model reads/snapshots must still be waiting during Human pause: {:?}",
                model.ahead
            );
            assert!(
                model.drain_events_for(model_on).is_empty(),
                "model listener must receive no events during Human pause"
            );

            // Person finishes login: real page moves to the post-login dashboard (no secret).
            program
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { document.body.innerHTML = '<p>Dashboard ready</p>'; }"
                    }),
                )
                .await;
            let answered = person
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            assert_eq!(answered["accepted"], json!(true));
            let pause_result = program.answer(pause_id).await;
            assert_eq!(pause_result["result"]["resolved_by"], json!("person"));

            // Now the model client's held read, snapshot, and evaluate complete with
            // ONLY post-pause content from real Chromium.
            let model_read = model.answer(model_read_id).await;
            assert_eq!(
                model_read["result"]["values"]["body"],
                json!("Dashboard ready"),
                "model page.read after pause: {model_read}"
            );
            let model_snapshot = model.answer(model_snapshot_id).await;
            assert!(
                model_snapshot["result"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .contains("Dashboard ready"),
                "model page.formats snapshot after pause: {model_snapshot}"
            );
            let model_eval = model.answer(model_eval_id).await;
            assert_eq!(
                model_eval["result"]["value"],
                json!("Dashboard ready"),
                "model page.evaluate after pause: {model_eval}"
            );

            // Post-pause real fetch event IS delivered to the model client's `page.on` listener.
            program
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => fetch('/api/dashboard').then(() => true).catch(() => true)"
                    }),
                )
                .await;
            let model_events = model.next_events_for(model_on, "/api/dashboard").await;
            assert!(
                model_events.iter().any(|e| {
                    e["data"]["url"]
                        .as_str()
                        .is_some_and(|u| u.contains("/api/dashboard"))
                }),
                "model listener must receive post-pause event: {model_events:?}"
            );
            assert!(
                !model_events.iter().any(|e| {
                    e["data"]["url"]
                        .as_str()
                        .is_some_and(|u| u.contains("/login/submit"))
                }),
                "withheld in-pause event must never leak to model listener: {model_events:?}"
            );

            program.cancel(prog_on).await;
            model.cancel(model_on).await;
            program.call("run.finish", &json!({ "run_id": RUN })).await;
            let raw = model.received_raw.join("\n");
            person.close().await;
            model.close().await;
            program.close().await;
            shutdown_driver.cancel();
            raw
        };

        let deps = dependencies(env.home(), &cache, Clock::system());
        let options = DaemonOptions {
            token: TOKEN.to_owned(),
            endpoint: DaemonEndpoint::Unix(socket),
            pid: 1,
            idle_timeout: Duration::from_secs(60),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(Pick),
            drain: Drain {
                asked: Some(shutdown),
                grace: Duration::from_secs(5),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            accounts: None,
            live_view: None,
            http_listener: None,
        };
        let (ended, raw) = tokio::join!(engine.run_daemon(listener, deps, options), driver);
        assert!(
            matches!(ended, DaemonEnd::Drained | DaemonEnd::Idle),
            "daemon ended unexpectedly: {ended:?}"
        );
        raw
    });

    // Secret canary check: the person's typed value is absent from everything
    // the model client received.
    let leaks = canaries
        .leaks(&[Output::Read {
            name: "model-client-wire",
            bytes: model_received.as_bytes(),
        }])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "person's typed secret leaked to model client: {leaks:?}"
    );
    assert!(
        !model_received.contains(&typed_secret),
        "raw typed secret appeared on model client wire"
    );

    // Run trace marks the gap in `trace/pauses.jsonl`.
    let trace = pause_trace_lines(env.home());
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0]["ended"], json!("done"));
    assert_eq!(trace[0]["model_observation_gap"], json!(true));
    assert!(trace[0]["since"].as_str().is_some());
    assert!(trace[0]["ended_at"].as_str().is_some());
    assert!(
        trace[0]["events_withheld_from_models"]
            .as_u64()
            .unwrap_or(0)
            >= 1,
        "Run trace must record withheld events during the Human pause gap: {}",
        trace[0]
    );
}

/// Holds Tokio's paused current-thread clock still during real loopback TCP
/// I/O so `tokio::time::advance` controls simulated time deterministically
/// without auto-advancing while local fake-CDP socket frames are in flight.
struct ClockHold {
    release: Option<std::sync::mpsc::Sender<()>>,
    task: Option<tokio::task::JoinHandle<bool>>,
}

impl ClockHold {
    fn acquire() -> Self {
        let (release, released) = std::sync::mpsc::channel::<()>();
        let task = tokio::task::spawn_blocking(move || released.recv().is_err());
        Self {
            release: Some(release),
            task: Some(task),
        }
    }

    async fn advance(&mut self, duration: Duration) {
        drop(self.release.take());
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
        tokio::time::advance(duration).await;
        *self = Self::acquire();
    }

    async fn finish(mut self) {
        drop(self.release.take());
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ClockHold {
    fn drop(&mut self) {
        drop(self.release.take());
    }
}

/// Deterministic paused-clock proof of #1313 AC: an enclosing `timeout.action`
/// of 1 s does not fail while a Human pause lasts 5 s (the clock stops for
/// every enclosing timeout), paired with a positive control where the same 1 s
/// `timeout.action` fails without a pause once simulated time advances past 1 s.
///
/// Covers: story:11-49, story:11-94, operation:page.pause, setting:timeout.action
#[test]
fn human_pause_stops_enclosing_one_second_action_timeout_across_five_second_pause() {
    let base_wall = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    // Part A: 1 s `timeout.action` survives a 5 s Human pause on the paused clock.
    {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let fake_cdp = CertifiedFakeCdpWs::start_with_hook(
            CertifiedFakeCdp::new(),
            Box::new(|cmd, _cdp| {
                if cmd.method == "Input.dispatchKeyEvent" {
                    let mut reply = json!({ "id": cmd.id, "result": {} });
                    if let Some(session_id) = cmd.session_id.as_deref() {
                        reply["sessionId"] = json!(session_id);
                    }
                    CdpPipeAction::Respond {
                        messages: vec![reply],
                        close_transport: false,
                    }
                } else {
                    CdpPipeAction::Forward
                }
            }),
        )
        .expect("CertifiedFakeCdp starts");
        let cdp_url = fake_cdp.url().to_owned();
        let engine = real_collie_engine(RecordingGate::new());

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("invariant: paused runtime starts");
        rt.block_on(async {
            let clock = Clock::paused(base_wall);
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut hold = ClockHold::acquire();
                let mut client = RpcClient::connect(&dialer, "cli", Value::Null).await;
                client
                    .call(
                        "run.start",
                        &json!({ "run_id": RUN, "settings": { "timeout": { "action": 1000 } } }),
                    )
                    .await;
                let session = client
                    .call(
                        "run.new_session",
                        &json!({
                            "run_id": RUN,
                            "source": { "kind": "cdp_url", "url": cdp_url }
                        }),
                    )
                    .await;
                let opened = client
                    .call(
                        "session.new_page",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                let page_id = opened["page_id"].clone();

                let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
                let pause_id = client
                    .start(
                        "page.pause",
                        &json!({ "page_id": page_id, "timeout": null }),
                    )
                    .await;
                let _ = client
                    .call(
                        "run.progress",
                        &json!({ "run_id": RUN, "after": before["position"] }),
                    )
                    .await;

                // Queue a Gesture (timeout.action = 1000 ms) while the page is paused.
                let gesture_id = client
                    .start(
                        "page.keyboard.press",
                        &json!({ "page_id": page_id, "key": "a" }),
                    )
                    .await;
                // Round-trip a read and yield so the queued Gesture has entered
                // the engine's pause hold before the paused clock advances.
                let _ = client
                    .call(
                        "session.pages",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                for _ in 0..8 {
                    tokio::task::yield_now().await;
                }

                // Advance the paused clock by 5 full seconds (5x timeout.action).
                hold.advance(Duration::from_secs(5)).await;
                let _ = client
                    .call(
                        "session.pages",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                assert!(
                    !client.ahead.contains_key(&gesture_id),
                    "held Gesture must not time out during 5 s pause: {:?}",
                    client.ahead
                );

                let answered = client
                    .call(
                        "page.pause_answer",
                        &json!({ "page_id": page_id, "answer": "done" }),
                    )
                    .await;
                assert_eq!(answered["accepted"], json!(true));

                let pause_reply = client.answer(pause_id).await;
                assert_eq!(pause_reply["result"]["resolved_by"], json!("person"));
                assert!(
                    pause_reply["result"]["waited"].as_u64().unwrap_or(0) >= 5000,
                    "expected waited >= 5000 ms on paused clock: {pause_reply}"
                );

                let gesture_reply = client.answer(gesture_id).await;
                assert!(
                    gesture_reply.get("result").is_some(),
                    "1 s timeout.action Gesture must succeed after 5 s pause: {gesture_reply}"
                );

                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
                hold.finish().await;
            };
            let deps = dependencies(env.home(), &cache, clock);
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                driver
            );
            ended.expect("the engine got its Connection");
        });
        fake_cdp.shutdown();
    }

    // Part B (positive control): without a pause, the same 1 s `timeout.action`
    // fails with `deadline_exceeded` once simulated time passes 1 s.
    {
        let env = TestEnv::new();
        let cache = browser_cache(&env).expect("Chrome for Testing is installed");
        let dispatched = Arc::new(tokio::sync::Notify::new());
        let dispatched_hook = Arc::clone(&dispatched);
        let fake_cdp = CertifiedFakeCdpWs::start_with_hook(
            CertifiedFakeCdp::new(),
            Box::new(move |cmd, _cdp| {
                if cmd.method == "Input.dispatchKeyEvent" {
                    dispatched_hook.notify_one();
                    CdpPipeAction::Withhold
                } else {
                    CdpPipeAction::Forward
                }
            }),
        )
        .expect("CertifiedFakeCdp starts");
        let cdp_url = fake_cdp.url().to_owned();
        let engine = real_collie_engine(RecordingGate::new());

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .expect("invariant: paused runtime starts");
        rt.block_on(async {
            let clock = Clock::paused(base_wall);
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut hold = ClockHold::acquire();
                let mut client = RpcClient::connect(&dialer, "rust", Value::Null).await;
                client
                    .call(
                        "run.start",
                        &json!({ "run_id": RUN, "settings": { "timeout": { "action": 1000 } } }),
                    )
                    .await;
                let session = client
                    .call(
                        "run.new_session",
                        &json!({
                            "run_id": RUN,
                            "source": { "kind": "cdp_url", "url": cdp_url }
                        }),
                    )
                    .await;
                let opened = client
                    .call(
                        "session.new_page",
                        &json!({ "session_id": session["session_id"] }),
                    )
                    .await;
                let page_id = opened["page_id"].clone();

                let key_id = client
                    .start(
                        "page.keyboard.press",
                        &json!({ "page_id": page_id, "key": "a" }),
                    )
                    .await;
                dispatched.notified().await;
                hold.advance(Duration::from_millis(1_100)).await;

                let reply = client.answer(key_id).await;
                assert_eq!(
                    reply["error"]["data"]["code"],
                    json!("deadline_exceeded"),
                    "stalled 1 s timeout.action without pause must fail: {reply}"
                );
                assert_eq!(
                    reply["error"]["data"]["limit"]["key"],
                    json!("timeout.action"),
                    "expected timeout.action limit: {reply}"
                );

                client.call("run.finish", &json!({ "run_id": RUN })).await;
                client.close().await;
                hold.finish().await;
            };
            let deps = dependencies(env.home(), &cache, clock);
            let (ended, ()) = tokio::join!(
                engine.run_attached(Network::InMemory(network), deps),
                driver
            );
            ended.expect("the engine got its Connection");
        });
        fake_cdp.shutdown();
    }
}

/// Real-Chrome proof that `PauseUntil::Visible` accepts a composed semantic
/// locator (`by` + `steps`): `page.pause_answer(done)` is rejected until the
/// composed locator becomes visible, and once the page renders it, `page.pause`
/// resolves automatically with `resolved_by: "condition"`.
///
/// Covers: story:11-94, operation:page.pause
#[test]
fn human_pause_ends_when_composed_semantic_locator_becomes_visible() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 7331).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let engine = real_collie_engine(RecordingGate::new());
    let settings = proving_ground_settings(&proving_ground, Map::new());
    let start_url = proving_ground.url(HOST, "/");

    real_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RpcClient::connect(&dialer, "cli", Value::Null).await;
            client
                .call("run.start", &json!({ "run_id": RUN, "settings": settings }))
                .await;
            let opened = client.call("run.new_page", &json!({ "run_id": RUN })).await;
            let page_id = opened["page_id"].clone();
            client
                .call(
                    "page.goto",
                    &json!({ "page_id": page_id, "url": start_url }),
                )
                .await;

            let before = client.call("run.progress", &json!({ "run_id": RUN })).await;
            let pause_id = client
                .start(
                    "page.pause",
                    &json!({
                        "page_id": page_id,
                        "reason": "Sign in until the Signed in heading appears",
                        "until": {
                            "kind": "visible",
                            "by": {
                                "kind": "role",
                                "role": "heading",
                                "name": "Signed in"
                            },
                            "steps": [{ "kind": "first" }]
                        },
                        "timeout": null
                    }),
                )
                .await;
            let _ = client
                .call(
                    "run.progress",
                    &json!({ "run_id": RUN, "after": before["position"] }),
                )
                .await;

            // Answering "done" while the composed locator is not yet visible is refused.
            let premature = client
                .call(
                    "page.pause_answer",
                    &json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            assert_eq!(
                premature["accepted"],
                json!(false),
                "done must be rejected before composed until locator is visible: {premature}"
            );

            // Render a matching heading on the real Chromium page.
            client
                .call(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id,
                        "function": "() => { const h = document.createElement('h2'); h.textContent = 'Signed in'; document.body.appendChild(h); }"
                    }),
                )
                .await;

            let pause_reply = client.answer(pause_id).await;
            assert_eq!(
                pause_reply["result"]["resolved_by"],
                json!("condition"),
                "composed semantic PauseUntil::Visible must resolve by condition: {pause_reply}"
            );
            assert!(
                pause_reply["result"].get("person").is_none()
                    || pause_reply["result"]["person"].is_null(),
                "condition resolution must have no person: {pause_reply}"
            );
            assert!(
                pause_reply["result"]["waited"].is_u64(),
                "waited must be whole milliseconds: {pause_reply}"
            );

            client.call("run.finish", &json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("the engine got its Connection");
    });

    let trace = pause_trace_lines(env.home());
    assert_eq!(trace.len(), 1);
    assert_eq!(trace[0]["ended"], json!("condition"));
}
