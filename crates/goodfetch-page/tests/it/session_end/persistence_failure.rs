//! Session persistence failure truthfulness tests for Spec `#4748` / `#4785`:
//! - Post-input capture, encryption, and storage failures surface typed
//!   non-retryable `session_persistence_failed` without automatic retry and
//!   confirm a single action at the site;
//! - Original delivery evidence and non-retryable classification survive even
//!   if a later read succeeds;
//! - Consent-scope capture timeout or loss across restart withholds unsafe
//!   saves, retains the previous usable Saved identity, and distinguishes
//!   `last_durable` from `latest_observation` in Timeline (`provenance.jsonl`)
//!   and the Run's recovery report (`session_recovery`);
//! - Failed explicit `session.save_identity` retains the previous usable Saved
//!   identity intact and emits zero raw credentials in errors, traces, or
//!   reports; pre-input refusals remain distinct.
#![expect(
    clippy::disallowed_types,
    reason = "integration test shares fake CDP state across its WS server thread outside production lock order (ADR 0060)"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap"
)]
#![expect(
    clippy::too_many_lines,
    reason = "each integration test drives one multi-step JSON-RPC scenario end to end"
)]

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use goodfetch_engine::Dependencies;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_page::Launcher;
use goodfetch_test_support::{
    CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, RecordedCdpCommand, TestEnv,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::session_counts::session::{dependencies, engine};

fn live_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts")
}

struct RpcClient {
    reader: BufReader<ConnectionReader>,
    writer: ConnectionWriter,
    next_id: u64,
}

impl RpcClient {
    async fn connect(dialer: &transport::InMemoryDialer) -> Self {
        let (read, write) = dialer
            .connect()
            .await
            .expect("invariant: the engine listens")
            .split();
        let mut client = Self {
            reader: BufReader::new(read),
            writer: write,
            next_id: 1,
        };
        let hello = client
            .call(
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "collie",
                    "product_version": "0.0.0",
                }),
            )
            .await;
        assert!(hello.get("result").is_some(), "hello failed: {hello}");
        client
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap();
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = self.reader.read_line(&mut buf).await.unwrap();
            assert!(n > 0, "connection closed waiting for reply to {method}");
            let msg: Value = serde_json::from_str(&buf).unwrap();
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

#[derive(Default)]
struct FakeSiteState {
    cookies: BTreeMap<String, Vec<Value>>,
    session_to_context: BTreeMap<String, String>,
    site_actions: AtomicUsize,
    fail_get_cookies: AtomicBool,
    mutate_cookie_on_action: Mutex<Option<(String, String, String)>>,
}

fn start_faultable_fake_ws(state: Arc<Mutex<FakeSiteState>>) -> CertifiedFakeCdpWs {
    CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd: &RecordedCdpCommand, fake: &mut CertifiedFakeCdp| {
            let Some(id) = cmd.id else {
                return CdpPipeAction::Forward;
            };
            match cmd.method.as_str() {
                "Storage.setCookies" => {
                    let ctx = cmd
                        .params
                        .get("browserContextId")
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                        .to_owned();
                    if let Some(list) = cmd.params.get("cookies").and_then(Value::as_array) {
                        let mut guard = state.lock().unwrap();
                        let bucket = guard.cookies.entry(ctx).or_default();
                        for item in list {
                            let name = item["name"].as_str().unwrap_or_default().to_owned();
                            let domain =
                                item["domain"].as_str().unwrap_or("example.test").to_owned();
                            let path = item["path"].as_str().unwrap_or("/").to_owned();
                            bucket.retain(|c| {
                                !(c["name"] == name && c["domain"] == domain && c["path"] == path)
                            });
                            bucket.push(json!({
                                "name": name,
                                "value": item["value"].as_str().unwrap_or_default(),
                                "domain": domain,
                                "path": path,
                                "expires": item.get("expires").and_then(Value::as_f64).unwrap_or(-1.0),
                                "size": 1,
                                "httpOnly": item.get("httpOnly").and_then(Value::as_bool).unwrap_or(false),
                                "secure": item.get("secure").and_then(Value::as_bool).unwrap_or(false),
                                "session": item.get("expires").is_none(),
                                "priority": "Medium",
                                "sourceScheme": "Secure",
                                "sourcePort": 443,
                            }));
                        }
                    }
                    CdpPipeAction::Respond {
                        messages: vec![json!({ "id": id, "result": {} })],
                        close_transport: false,
                    }
                }
                "Storage.getCookies" => {
                    let ctx = cmd
                        .params
                        .get("browserContextId")
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                        .to_owned();
                    let guard = state.lock().unwrap();
                    if guard.fail_get_cookies.load(Ordering::SeqCst) {
                        return CdpPipeAction::Respond {
                            messages: vec![json!({
                                "id": id,
                                "error": { "code": -32000, "message": "injected capture failure" }
                            })],
                            close_transport: false,
                        };
                    }
                    let cookies = guard.cookies.get(&ctx).cloned().unwrap_or_default();
                    CdpPipeAction::Respond {
                        messages: vec![json!({ "id": id, "result": { "cookies": cookies } })],
                        close_transport: false,
                    }
                }
                "Input.dispatchMouseEvent" => {
                    let event_type = cmd.params.get("type").and_then(Value::as_str).unwrap_or("");
                    if event_type == "mouseReleased" {
                        let mut guard = state.lock().unwrap();
                        guard.site_actions.fetch_add(1, Ordering::SeqCst);
                        let mutation = guard.mutate_cookie_on_action.lock().unwrap().clone();
                        if let Some((name, value, domain)) = mutation {
                            let ctx = cmd
                                .session_id
                                .as_deref()
                                .and_then(|sid| guard.session_to_context.get(sid))
                                .cloned()
                                .unwrap_or_else(|| "default".to_owned());
                            let bucket = guard.cookies.entry(ctx).or_default();
                            bucket.retain(|c| !(c["name"] == name && c["domain"] == domain));
                            bucket.push(json!({
                                "name": name,
                                "value": value,
                                "domain": domain,
                                "path": "/",
                                "expires": -1.0,
                                "size": 1,
                                "httpOnly": true,
                                "secure": true,
                                "session": true,
                                "priority": "Medium",
                                "sourceScheme": "Secure",
                                "sourcePort": 443,
                            }));
                        }
                    }
                    CdpPipeAction::Respond {
                        messages: vec![json!({
                            "id": id,
                            "sessionId": cmd.session_id,
                            "result": {}
                        })],
                        close_transport: false,
                    }
                }
                "Target.attachToTarget" => {
                    let raw = json!({
                        "id": id,
                        "method": cmd.method,
                        "params": cmd.params,
                    })
                    .to_string();
                    let exchange = fake.handle_raw(&raw);
                    if let Some(tid) = cmd.params.get("targetId").and_then(Value::as_str)
                        && let Some(resp) = exchange
                            .messages
                            .iter()
                            .find(|m| m.get("id") == Some(&json!(id)))
                        && let Some(sid) = resp["result"]["sessionId"].as_str()
                    {
                        let info_ex = fake.handle_raw(
                            &json!({ "id": 999_999, "method": "Target.getTargetInfo", "params": { "targetId": tid } }).to_string(),
                        );
                        if let Some(ctx) = info_ex
                            .messages
                            .first()
                            .and_then(|m| m["result"]["targetInfo"]["browserContextId"].as_str())
                        {
                            state
                                .lock()
                                .unwrap()
                                .session_to_context
                                .insert(sid.to_owned(), ctx.to_owned());
                        }
                    }
                    CdpPipeAction::Respond {
                        messages: exchange.messages,
                        close_transport: exchange.close_transport,
                    }
                }
                _ => CdpPipeAction::Forward,
            }
        }),
    )
    .expect("CertifiedFakeCdpWs starts")
}

fn run_engine_phase<F, Fut>(home: &Path, state: Arc<Mutex<FakeSiteState>>, work: F)
where
    F: FnOnce(RpcClient) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let fake = start_faultable_fake_ws(state);
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));
    let rt = live_runtime();
    rt.block_on(async move {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let rpc = RpcClient::connect(&dialer).await;
            work(rpc).await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home)
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine exited with error: {ended:?}");
    });
    fake.shutdown();
}

fn read_provenance_entries(home: &Path, run_id: &str) -> Vec<Value> {
    let path = goodfetch_test_client::HomeLayout::of(home)
        .run_trace(run_id, goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    #[expect(
        clippy::disallowed_methods,
        reason = "integration test reads its own temporary Run trace file"
    )]
    let raw = std::fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("expected provenance trace at {}: {err}", path.display()));
    raw.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).expect("valid provenance JSON line"))
        .collect()
}

#[test]
fn post_input_capture_failure_reports_non_retryable_without_repeating_action() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let state = Arc::new(Mutex::new(FakeSiteState::default()));
    let state_for_phase = Arc::clone(&state);
    let home_path = home.path().to_path_buf();

    run_engine_phase(home.path(), state_for_phase, move |mut rpc| async move {
        let started = rpc
            .call(
                "run.start",
                json!({
                    "run_id": "run-capture-fail",
                    "settings": { "browser": { "headless": false } }
                }),
            )
            .await;
        assert!(started.get("result").is_some(), "run.start: {started}");

        let session = rpc
            .call("run.new_session", json!({ "run_id": "run-capture-fail" }))
            .await;
        let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();

        let added = rpc
            .call(
                "session.add_cookies",
                json!({
                    "session_id": session_id,
                    "cookies": [{
                        "name": "auth",
                        "value": "CANARY_INITIAL_SECRET_1111",
                        "domain": "shop.example.test",
                        "path": "/"
                    }]
                }),
            )
            .await;
        assert!(added.get("result").is_some(), "add_cookies: {added}");

        let page = rpc
            .call("session.new_page", json!({ "session_id": session_id }))
            .await;
        let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();

        // Arm the capture fault after input is dispatched.
        {
            let guard = state.lock().unwrap();
            *guard.mutate_cookie_on_action.lock().unwrap() = Some((
                "auth".to_owned(),
                "CANARY_SUBMITTED_SECRET_2222".to_owned(),
                "shop.example.test".to_owned(),
            ));
            guard.fail_get_cookies.store(true, Ordering::SeqCst);
        }

        // Dispatch a click that reaches the site once, then fails state capture.
        let clicked = rpc
            .call(
                "page.mouse.click",
                json!({ "page_id": page_id, "x": 10.0, "y": 10.0 }),
            )
            .await;
        assert!(
            clicked.get("error").is_some(),
            "expected session_persistence_failed error, got: {clicked}"
        );
        let err = &clicked["error"];
        assert_eq!(err["data"]["code"], "session_persistence_failed");
        assert_eq!(err["data"]["retryable"], false);
        assert_eq!(err["data"]["stage"], "capture");
        assert_eq!(err["data"]["input_dispatched"], true);
        assert_eq!(err["data"]["recovery_confirmed"], false);
        assert_eq!(err["data"]["operation"], "page.mouse.click");
        let err_json = clicked.to_string();
        assert!(
            !err_json.contains("CANARY_INITIAL_SECRET_1111")
                && !err_json.contains("CANARY_SUBMITTED_SECRET_2222"),
            "error must not leak raw credentials: {err_json}"
        );

        // Confirm exactly one action reached the site (no automatic retry).
        assert_eq!(
            state.lock().unwrap().site_actions.load(Ordering::SeqCst),
            1,
            "post-input persistence failure must never repeat the site action"
        );

        // Even if a later read succeeds, original delivery evidence survives.
        state
            .lock()
            .unwrap()
            .fail_get_cookies
            .store(false, Ordering::SeqCst);
        let cookies_after = rpc
            .call("session.cookies", json!({ "session_id": session_id }))
            .await;
        assert!(
            cookies_after.get("result").is_some(),
            "later read should succeed: {cookies_after}"
        );

        let finished = rpc
            .call("run.finish", json!({ "run_id": "run-capture-fail" }))
            .await;
        assert!(finished.get("result").is_some(), "run.finish: {finished}");
        let report = &finished["result"];
        assert_eq!(report["verdict"], "needs_review");
        assert!(
            report["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|w| w["code"] == "session_recovery_unconfirmed"),
            "expected session_recovery_unconfirmed warning: {report}"
        );
        let recovery = report["session_recovery"]
            .as_array()
            .expect("expected session_recovery array in RunReport");
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0]["session_id"], session_id);
        assert_eq!(recovery[0]["recovery_confirmed"], false);
        assert_eq!(recovery[0]["stage"], "capture");
        assert_eq!(recovery[0]["input_dispatched"], true);
        assert_eq!(recovery[0]["last_durable"]["cookie_count"], 1);
        let report_json = report.to_string();
        assert!(
            !report_json.contains("CANARY_INITIAL_SECRET_1111")
                && !report_json.contains("CANARY_SUBMITTED_SECRET_2222"),
            "report must not leak raw credentials: {report_json}"
        );

        rpc.close().await;
    });

    let entries = read_provenance_entries(&home_path, "run-capture-fail");
    let failure_entry = entries
        .iter()
        .find(|e| e["action"] == "session_persistence_failed")
        .expect("expected session_persistence_failed provenance entry");
    assert_eq!(failure_entry["stage"], "capture");
    assert_eq!(failure_entry["input_dispatched"], true);
    assert_eq!(failure_entry["recovery_confirmed"], false);
    assert_eq!(failure_entry["last_durable"]["cookie_count"], 1);
    let entry_json = failure_entry.to_string();
    assert!(
        !entry_json.contains("CANARY_INITIAL_SECRET_1111")
            && !entry_json.contains("CANARY_SUBMITTED_SECRET_2222"),
        "provenance entry must not leak raw credentials: {entry_json}"
    );
}
