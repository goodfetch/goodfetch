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
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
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
use goodfetch_engine::audit::{AuditLog, Origin};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_page::Launcher;
use goodfetch_protocol::audit::{Actor, CONSENT_WALL_ACCEPTED};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::SettingsLayer;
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
    run_engine_phase_with_deps(dependencies(home), state, work);
}

fn run_engine_phase_with_deps<F, Fut>(
    base_deps: Dependencies,
    state: Arc<Mutex<FakeSiteState>>,
    work: F,
) where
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
            ..base_deps
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine exited with error: {ended:?}");
    });
    fake.shutdown();
}

fn assert_no_secrets(label: &str, payload: &str, secrets: &[&str]) {
    for secret in secrets {
        assert!(
            !payload.contains(secret),
            "{label} leaked raw credential `{secret}`: {payload}"
        );
    }
}

fn exec_sqlite(db_path: &Path, sql: &str) {
    let conn = rusqlite::Connection::open(db_path)
        .unwrap_or_else(|err| panic!("open sqlite {}: {err}", db_path.display()));
    conn.execute_batch(sql)
        .unwrap_or_else(|err| panic!("sqlite batch failed on {}: {err}", db_path.display()));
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

/// Covers: error:session_persistence_failed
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

/// Covers: error:session_persistence_failed
#[test]
fn post_input_storage_failure_reports_non_retryable_and_distinguishes_durable_from_observed() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let state = Arc::new(Mutex::new(FakeSiteState::default()));
    let state_for_phase = Arc::clone(&state);
    let home_path = home.path().to_path_buf();
    let secrets = ["CANARY_STORAGE_INIT_1111", "CANARY_STORAGE_AFTER_2222"];

    run_engine_phase(home.path(), state_for_phase, {
        let home_for_work = home_path.clone();
        move |mut rpc| async move {
            let started = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": "run-storage-fail",
                        "settings": { "browser": { "headless": false } }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            let session = rpc
                .call("run.new_session", json!({ "run_id": "run-storage-fail" }))
                .await;
            let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();

            let added = rpc
                .call(
                    "session.add_cookies",
                    json!({
                        "session_id": session_id,
                        "cookies": [{
                            "name": "auth",
                            "value": secrets[0],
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

            // Inject a storage failure on `page_sessions.state` updates.
            let run_db =
                goodfetch_test_client::HomeLayout::of(&home_for_work).run_file("run-storage-fail");
            exec_sqlite(
                &run_db,
                "CREATE TRIGGER fail_session_state_update
                 BEFORE UPDATE OF state ON page_sessions
                 WHEN NEW.state IS NOT NULL AND OLD.state IS NOT NULL
                 BEGIN
                     SELECT RAISE(ABORT, 'injected storage failure');
                 END;",
            );

            // Arm a second cookie mutation on another domain so latest_observation != last_durable.
            {
                let guard = state.lock().unwrap();
                *guard.mutate_cookie_on_action.lock().unwrap() = Some((
                    "order_tok".to_owned(),
                    secrets[1].to_owned(),
                    "checkout.example.test".to_owned(),
                ));
            }

            let clicked = rpc
                .call(
                    "page.mouse.click",
                    json!({ "page_id": page_id, "x": 12.0, "y": 14.0 }),
                )
                .await;
            assert!(
                clicked.get("error").is_some(),
                "expected session_persistence_failed error, got: {clicked}"
            );
            let err = &clicked["error"];
            assert_eq!(err["data"]["code"], "session_persistence_failed");
            assert_eq!(err["data"]["retryable"], false);
            assert_eq!(err["data"]["stage"], "storage");
            assert_eq!(err["data"]["input_dispatched"], true);
            assert_eq!(err["data"]["recovery_confirmed"], false);
            assert_eq!(err["data"]["operation"], "page.mouse.click");
            assert_no_secrets("storage failure error", &clicked.to_string(), &secrets);

            // Exactly one site action was dispatched (zero automatic retries).
            assert_eq!(
                state.lock().unwrap().site_actions.load(Ordering::SeqCst),
                1,
                "storage failure after input must not retry the site action"
            );

            // Remove the fault and confirm a later read succeeds while delivery evidence survives.
            exec_sqlite(&run_db, "DROP TRIGGER fail_session_state_update;");
            let cookies_after = rpc
                .call("session.cookies", json!({ "session_id": session_id }))
                .await;
            assert_eq!(
                cookies_after["result"]["cookies"].as_array().unwrap().len(),
                2,
                "later read should observe both cookies: {cookies_after}"
            );

            let finished = rpc
                .call("run.finish", json!({ "run_id": "run-storage-fail" }))
                .await;
            assert!(finished.get("result").is_some(), "run.finish: {finished}");
            let report = &finished["result"];
            assert_eq!(report["verdict"], "needs_review");
            assert!(
                report["warnings"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|w| w["code"] == "session_recovery_unconfirmed")
            );
            let recovery = report["session_recovery"].as_array().unwrap();
            assert_eq!(recovery.len(), 1);
            assert_eq!(recovery[0]["stage"], "storage");
            assert_eq!(recovery[0]["input_dispatched"], true);
            assert_eq!(recovery[0]["recovery_confirmed"], false);
            assert_eq!(recovery[0]["last_durable"]["cookie_count"], 1);
            assert_eq!(
                recovery[0]["last_durable"]["domains"],
                json!(["shop.example.test"])
            );
            assert_eq!(recovery[0]["latest_observation"]["cookie_count"], 2);
            assert_eq!(
                recovery[0]["latest_observation"]["domains"],
                json!(["checkout.example.test", "shop.example.test"])
            );
            assert_no_secrets("storage failure report", &report.to_string(), &secrets);

            rpc.close().await;
        }
    });

    let entries = read_provenance_entries(&home_path, "run-storage-fail");
    let failure_entry = entries
        .iter()
        .find(|e| e["action"] == "session_persistence_failed")
        .expect("expected session_persistence_failed provenance entry");
    assert_eq!(failure_entry["stage"], "storage");
    assert_eq!(failure_entry["input_dispatched"], true);
    assert_eq!(failure_entry["recovery_confirmed"], false);
    assert_eq!(failure_entry["last_durable"]["cookie_count"], 1);
    assert_eq!(failure_entry["latest_observation"]["cookie_count"], 2);
    assert_no_secrets(
        "storage failure provenance",
        &failure_entry.to_string(),
        &secrets,
    );
}

/// Covers: error:session_persistence_failed
#[test]
fn post_input_encryption_failure_reports_non_retryable_without_repeating_action() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let home_path = home.path().to_path_buf();
    let secrets = ["CANARY_ENC_AFTER_2222"];

    // Phase 1: configure env-backed KEK in user configuration, start Run, open Session, stop cleanly.
    let user_cfg = goodfetch_test_client::HomeLayout::of(&home_path).user_configuration();
    #[expect(
        clippy::disallowed_methods,
        reason = "integration test writes user configuration in its own temporary home"
    )]
    {
        std::fs::create_dir_all(user_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &user_cfg,
            "version = \"0.1\"\n\n[settings.run_state]\nkey_reference = \"env:GF_TEST_ENC_FAIL_KEK\"\n",
        )
        .unwrap();
    }
    let state_p1 = Arc::new(Mutex::new(FakeSiteState::default()));
    let mut deps_p1 = dependencies(home.path());
    deps_p1.environment.insert(
        "GF_TEST_ENC_FAIL_KEK".into(),
        "0123456789abcdef0123456789abcdef".into(),
    );
    let session_id_holder = Arc::new(Mutex::new(String::new()));
    let sid_out = Arc::clone(&session_id_holder);
    run_engine_phase_with_deps(deps_p1, state_p1, move |mut rpc| async move {
        let started = rpc
            .call(
                "run.start",
                json!({
                    "run_id": "run-enc-fail",
                    "settings": { "browser": { "headless": false } }
                }),
            )
            .await;
        assert!(started.get("result").is_some(), "run.start: {started}");

        let session = rpc
            .call("run.new_session", json!({ "run_id": "run-enc-fail" }))
            .await;
        let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
        *sid_out.lock().unwrap() = session_id;

        let stopped = rpc
            .call("run.stop", json!({ "run_id": "run-enc-fail" }))
            .await;
        assert!(stopped.get("result").is_some(), "run.stop: {stopped}");
        rpc.close().await;
    });

    // Clear the stored run key and sealed columns so the resumed Run must
    // lazily initialize its data key on the first post-input seal.
    let run_db = goodfetch_test_client::HomeLayout::of(&home_path).run_file("run-enc-fail");
    exec_sqlite(
        &run_db,
        "DELETE FROM run_key; UPDATE page_sessions SET source = NULL, state = NULL;",
    );

    // Phase 2: resume without GF_TEST_ENC_FAIL_KEK so sealing fails at Encryption stage.
    let state_p2 = Arc::new(Mutex::new(FakeSiteState::default()));
    let state_for_p2 = Arc::clone(&state_p2);
    let session_id = session_id_holder.lock().unwrap().clone();
    let deps_p2 = dependencies(home.path());
    run_engine_phase_with_deps(deps_p2, state_for_p2, move |mut rpc| async move {
        let resumed = rpc
            .call(
                "run.resume",
                json!({
                    "run_id": "run-enc-fail",
                    "settings": { "browser": { "headless": false } }
                }),
            )
            .await;
        assert!(resumed.get("result").is_some(), "run.resume: {resumed}");

        let page = rpc
            .call("session.new_page", json!({ "session_id": session_id }))
            .await;
        assert!(page.get("result").is_some(), "session.new_page: {page}");
        let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();

        {
            let guard = state_p2.lock().unwrap();
            *guard.mutate_cookie_on_action.lock().unwrap() = Some((
                "enc_auth".to_owned(),
                secrets[0].to_owned(),
                "bank.example.test".to_owned(),
            ));
        }

        let clicked = rpc
            .call(
                "page.mouse.click",
                json!({ "page_id": page_id, "x": 8.0, "y": 8.0 }),
            )
            .await;
        assert!(
            clicked.get("error").is_some(),
            "expected encryption-stage session_persistence_failed, got: {clicked}"
        );
        let err = &clicked["error"];
        assert_eq!(err["data"]["code"], "session_persistence_failed");
        assert_eq!(err["data"]["retryable"], false);
        assert_eq!(err["data"]["stage"], "encryption");
        assert_eq!(err["data"]["input_dispatched"], true);
        assert_eq!(err["data"]["recovery_confirmed"], false);
        assert_eq!(err["data"]["operation"], "page.mouse.click");
        assert_no_secrets("encryption failure error", &clicked.to_string(), &secrets);

        assert_eq!(
            state_p2.lock().unwrap().site_actions.load(Ordering::SeqCst),
            1,
            "encryption failure after input must not repeat the site action"
        );

        // A later read succeeds while delivery evidence and non-retryable verdict survive.
        let cookies_after = rpc
            .call("session.cookies", json!({ "session_id": session_id }))
            .await;
        assert_eq!(
            cookies_after["result"]["cookies"].as_array().unwrap().len(),
            1
        );

        let finished = rpc
            .call("run.finish", json!({ "run_id": "run-enc-fail" }))
            .await;
        assert!(finished.get("result").is_some(), "run.finish: {finished}");
        let report = &finished["result"];
        assert_eq!(report["verdict"], "needs_review");
        let recovery = report["session_recovery"].as_array().unwrap();
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0]["stage"], "encryption");
        assert_eq!(recovery[0]["input_dispatched"], true);
        assert_eq!(recovery[0]["recovery_confirmed"], false);
        assert_eq!(recovery[0]["last_durable"]["cookie_count"], 0);
        assert_eq!(recovery[0]["latest_observation"]["cookie_count"], 1);
        assert_no_secrets("encryption failure report", &report.to_string(), &secrets);

        rpc.close().await;
    });

    let entries = read_provenance_entries(&home_path, "run-enc-fail");
    let failure_entry = entries
        .iter()
        .find(|e| e["action"] == "session_persistence_failed")
        .expect("expected session_persistence_failed provenance entry");
    assert_eq!(failure_entry["stage"], "encryption");
    assert_eq!(failure_entry["input_dispatched"], true);
    assert_eq!(failure_entry["recovery_confirmed"], false);
    assert_eq!(failure_entry["last_durable"]["cookie_count"], 0);
    assert_eq!(failure_entry["latest_observation"]["cookie_count"], 1);
    assert_no_secrets(
        "encryption failure provenance",
        &failure_entry.to_string(),
        &secrets,
    );
}

/// Covers: error:session_persistence_failed
#[test]
fn consent_scope_restart_loss_withholds_unsafe_save_and_retains_saved_identity() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let home_path = home.path().to_path_buf();
    let secrets = ["CANARY_PREV_SAVED_3333", "CANARY_UNSAFE_CONSENT_4444"];

    // Phase 1: open Session, add initial login cookie, save usable Saved identity, stop Run.
    let state_p1 = Arc::new(Mutex::new(FakeSiteState::default()));
    let session_id_holder = Arc::new(Mutex::new(String::new()));
    let sid_out = Arc::clone(&session_id_holder);
    run_engine_phase(home.path(), state_p1, move |mut rpc| async move {
        let started = rpc
            .call(
                "run.start",
                json!({
                    "run_id": "run-consent-loss",
                    "settings": { "browser": { "headless": false } }
                }),
            )
            .await;
        assert!(started.get("result").is_some(), "run.start: {started}");

        let session = rpc
            .call("run.new_session", json!({ "run_id": "run-consent-loss" }))
            .await;
        let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
        *sid_out.lock().unwrap() = session_id.clone();

        let added = rpc
            .call(
                "session.add_cookies",
                json!({
                    "session_id": session_id,
                    "cookies": [{
                        "name": "auth",
                        "value": secrets[0],
                        "domain": "shop.example.test",
                        "path": "/"
                    }]
                }),
            )
            .await;
        assert!(added.get("result").is_some(), "add_cookies: {added}");

        let saved = rpc
            .call(
                "session.save_identity",
                json!({ "session_id": session_id, "name": "acct-main" }),
            )
            .await;
        assert!(saved.get("result").is_some(), "save_identity: {saved}");

        let stopped = rpc
            .call("run.stop", json!({ "run_id": "run-consent-loss" }))
            .await;
        assert!(stopped.get("result").is_some(), "run.stop: {stopped}");
        rpc.close().await;
    });

    // Simulate losing consent-scope evidence across restart: the Audit log
    // recorded `consent_wall_accepted` for `shop.example.test`, while
    // `page_sessions.source` holds no verified consent-scope entry for it.
    {
        let rt = live_runtime();
        let audit_home = dependencies(&home_path).home;
        rt.block_on(async move {
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
            let audit = AuditLog::of(&audit_home, None, Arc::clone(&owner));
            let origin = Origin {
                actor: Actor::Engine,
                surface: None,
                layer: Some(SettingsLayer::UserConfiguration),
                run_id: Some(RunId::parse("run-consent-loss").unwrap()),
            };
            audit
                .record(
                    &origin,
                    &CONSENT_WALL_ACCEPTED,
                    json!({ "domain": "shop.example.test", "layer": "user_configuration" }),
                    Clock::system().timestamp(),
                )
                .await
                .expect("append consent_wall_accepted audit entry");
            owner.stop().await;
        });
    }

    // Phase 2: resume after restart; both post-input persistence and explicit
    // save_identity withhold unsafe saves while retaining `acct-main` intact.
    let state_p2 = Arc::new(Mutex::new(FakeSiteState::default()));
    let state_for_p2 = Arc::clone(&state_p2);
    let session_id = session_id_holder.lock().unwrap().clone();
    run_engine_phase(home.path(), state_for_p2, move |mut rpc| async move {
        let resumed = rpc
            .call(
                "run.resume",
                json!({
                    "run_id": "run-consent-loss",
                    "settings": { "browser": { "headless": false } }
                }),
            )
            .await;
        assert!(resumed.get("result").is_some(), "run.resume: {resumed}");

        let page = rpc
            .call("session.new_page", json!({ "session_id": session_id }))
            .await;
        assert!(page.get("result").is_some(), "session.new_page: {page}");
        let page_id = page["result"]["page_id"].as_str().unwrap().to_owned();

        {
            let guard = state_p2.lock().unwrap();
            *guard.mutate_cookie_on_action.lock().unwrap() = Some((
                "consent_tok".to_owned(),
                secrets[1].to_owned(),
                "tracker.example.test".to_owned(),
            ));
        }

        let clicked = rpc
            .call(
                "page.mouse.click",
                json!({ "page_id": page_id, "x": 10.0, "y": 10.0 }),
            )
            .await;
        assert!(
            clicked.get("error").is_some(),
            "expected consent_scope refusal after input, got: {clicked}"
        );
        let click_err = &clicked["error"];
        assert_eq!(click_err["data"]["code"], "session_persistence_failed");
        assert_eq!(click_err["data"]["retryable"], false);
        assert_eq!(click_err["data"]["stage"], "consent_scope");
        assert_eq!(click_err["data"]["input_dispatched"], true);
        assert_eq!(click_err["data"]["recovery_confirmed"], false);
        assert_no_secrets("consent-scope click error", &clicked.to_string(), &secrets);
        assert_eq!(
            state_p2.lock().unwrap().site_actions.load(Ordering::SeqCst),
            1
        );

        let save_failed = rpc
            .call(
                "session.save_identity",
                json!({ "session_id": session_id, "name": "acct-main" }),
            )
            .await;
        assert!(
            save_failed.get("error").is_some(),
            "expected consent_scope save withholding, got: {save_failed}"
        );
        let save_err = &save_failed["error"];
        assert_eq!(save_err["data"]["code"], "session_persistence_failed");
        assert_eq!(save_err["data"]["retryable"], false);
        assert_eq!(save_err["data"]["stage"], "consent_scope");
        assert_eq!(save_err["data"]["input_dispatched"], true);
        assert_eq!(save_err["data"]["recovery_confirmed"], false);
        assert_eq!(save_err["data"]["saved_identity_retained"], "acct-main");
        assert_no_secrets(
            "consent-scope save_identity error",
            &save_failed.to_string(),
            &secrets,
        );

        let finished = rpc
            .call("run.finish", json!({ "run_id": "run-consent-loss" }))
            .await;
        assert!(finished.get("result").is_some(), "run.finish: {finished}");
        let report = &finished["result"];
        assert_eq!(report["verdict"], "needs_review");
        let recovery = report["session_recovery"].as_array().unwrap();
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0]["stage"], "consent_scope");
        assert_eq!(recovery[0]["input_dispatched"], true);
        assert_eq!(recovery[0]["recovery_confirmed"], false);
        assert_eq!(recovery[0]["saved_identity_retained"], "acct-main");
        assert_eq!(recovery[0]["last_durable"]["cookie_count"], 1);
        assert_eq!(recovery[0]["latest_observation"]["cookie_count"], 2);
        assert_no_secrets("consent-scope report", &report.to_string(), &secrets);

        // Verify the previously saved `acct-main` Saved identity is intact and usable.
        let verify_run = rpc
            .call(
                "run.start",
                json!({
                    "run_id": "run-verify-consent-retained",
                    "settings": { "browser": { "headless": false } }
                }),
            )
            .await;
        assert!(verify_run.get("result").is_some());
        let restored = rpc
            .call(
                "run.new_session",
                json!({
                    "run_id": "run-verify-consent-retained",
                    "source": { "kind": "saved_identity", "name": "acct-main" }
                }),
            )
            .await;
        assert!(restored.get("result").is_some(), "new_session: {restored}");
        let restored_sid = restored["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let cookies = rpc
            .call("session.cookies", json!({ "session_id": restored_sid }))
            .await;
        let list = cookies["result"]["cookies"].as_array().unwrap();
        assert_eq!(
            list.len(),
            1,
            "retained identity must hold only original cookie: {cookies}"
        );
        assert_eq!(list[0]["value"], secrets[0]);

        let _ = rpc
            .call(
                "run.finish",
                json!({ "run_id": "run-verify-consent-retained" }),
            )
            .await;
        rpc.close().await;
    });

    let entries = read_provenance_entries(&home_path, "run-consent-loss");
    let failure_entry = entries
        .iter()
        .find(|e| {
            e["action"] == "session_persistence_failed"
                && e["stage"] == "consent_scope"
                && e["operation"] == "page.mouse.click"
        })
        .expect("expected post-input consent_scope provenance entry");
    assert_eq!(failure_entry["last_durable"]["cookie_count"], 1);
    assert_eq!(failure_entry["latest_observation"]["cookie_count"], 2);
    assert!(
        entries.iter().any(|e| {
            e["action"] == "session_persistence_failed"
                && e["operation"] == "session.save_identity"
                && e["saved_identity_retained"] == "acct-main"
        }),
        "expected withheld save_identity provenance entry retaining acct-main: {entries:?}"
    );
    for entry in &entries {
        assert_no_secrets("consent-scope provenance", &entry.to_string(), &secrets);
    }
}

/// Covers: error:session_persistence_failed, error:session_not_savable, error:domain_not_allowed
#[test]
fn failed_explicit_save_retains_previous_saved_identity_and_keeps_pre_input_refusals_distinct() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let home_path = home.path().to_path_buf();
    let state = Arc::new(Mutex::new(FakeSiteState::default()));
    let state_for_phase = Arc::clone(&state);
    let borrowed_ws = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("borrowed CertifiedFakeCdpWs starts");
    let borrowed_url = borrowed_ws.url().to_owned();
    let secrets = ["CANARY_OLD_CRED_5555", "CANARY_NEW_CRED_6666"];

    run_engine_phase(home.path(), state_for_phase, {
        let home_for_work = home_path.clone();
        move |mut rpc| async move {
            let started = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": "run-explicit-save",
                        "settings": { "browser": { "headless": false } }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            let session = rpc
                .call("run.new_session", json!({ "run_id": "run-explicit-save" }))
                .await;
            let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();

            // Save initial usable Saved identity `vault-acct`.
            let added = rpc
                .call(
                    "session.add_cookies",
                    json!({
                        "session_id": session_id,
                        "cookies": [{
                            "name": "auth",
                            "value": secrets[0],
                            "domain": "acct.example.test",
                            "path": "/"
                        }]
                    }),
                )
                .await;
            assert!(added.get("result").is_some());
            let saved = rpc
                .call(
                    "session.save_identity",
                    json!({ "session_id": session_id, "name": "vault-acct" }),
                )
                .await;
            assert!(saved.get("result").is_some(), "initial save: {saved}");

            // Update live cookie to a new credential value.
            let updated = rpc
                .call(
                    "session.add_cookies",
                    json!({
                        "session_id": session_id,
                        "cookies": [{
                            "name": "auth",
                            "value": secrets[1],
                            "domain": "acct.example.test",
                            "path": "/"
                        }]
                    }),
                )
                .await;
            assert!(updated.get("result").is_some());

            // 1. Capture failure during explicit save retains `vault-acct` without leaking secrets.
            state
                .lock()
                .unwrap()
                .fail_get_cookies
                .store(true, Ordering::SeqCst);
            let cap_fail = rpc
                .call(
                    "session.save_identity",
                    json!({ "session_id": session_id, "name": "vault-acct" }),
                )
                .await;
            let cap_err = &cap_fail["error"];
            assert_eq!(cap_err["data"]["code"], "session_persistence_failed");
            assert_eq!(cap_err["data"]["retryable"], false);
            assert_eq!(cap_err["data"]["stage"], "capture");
            assert_eq!(cap_err["data"]["input_dispatched"], false);
            assert_eq!(cap_err["data"]["recovery_confirmed"], false);
            assert_eq!(cap_err["data"]["saved_identity_retained"], "vault-acct");
            assert_no_secrets("explicit capture error", &cap_fail.to_string(), &secrets);
            state
                .lock()
                .unwrap()
                .fail_get_cookies
                .store(false, Ordering::SeqCst);

            // 2. Storage failure in saved-identities.sqlite retains `vault-acct` intact.
            let identities_db = goodfetch_test_client::HomeLayout::of(&home_for_work)
                .per_major()
                .join(goodfetch_protocol::home::SAVED_IDENTITIES);
            exec_sqlite(
                &identities_db,
                "CREATE TRIGGER fail_saved_identity_insert
                 BEFORE INSERT ON saved_identities
                 BEGIN
                     SELECT RAISE(ABORT, 'injected saved identity storage failure');
                 END;
                 CREATE TRIGGER fail_saved_identity_update
                 BEFORE UPDATE ON saved_identities
                 BEGIN
                     SELECT RAISE(ABORT, 'injected saved identity storage failure');
                 END;",
            );
            let store_fail = rpc
                .call(
                    "session.save_identity",
                    json!({ "session_id": session_id, "name": "vault-acct" }),
                )
                .await;
            let store_err = &store_fail["error"];
            assert_eq!(store_err["data"]["code"], "session_persistence_failed");
            assert_eq!(store_err["data"]["retryable"], false);
            assert_eq!(store_err["data"]["stage"], "storage");
            assert_eq!(store_err["data"]["input_dispatched"], false);
            assert_eq!(store_err["data"]["recovery_confirmed"], false);
            assert_eq!(store_err["data"]["saved_identity_retained"], "vault-acct");
            assert_no_secrets("explicit storage error", &store_fail.to_string(), &secrets);
            exec_sqlite(
                &identities_db,
                "DROP TRIGGER fail_saved_identity_insert; DROP TRIGGER fail_saved_identity_update;",
            );

            // Confirm `vault-acct` still restores the original credential, never the failed update.
            let restored = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": "run-explicit-save",
                        "source": { "kind": "saved_identity", "name": "vault-acct" }
                    }),
                )
                .await;
            assert!(
                restored.get("result").is_some(),
                "restore saved: {restored}"
            );
            let restored_sid = restored["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let restored_cookies = rpc
                .call("session.cookies", json!({ "session_id": restored_sid }))
                .await;
            let list = restored_cookies["result"]["cookies"].as_array().unwrap();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0]["value"], secrets[0]);

            // 3. Pre-input refusals remain distinct from `session_persistence_failed`.
            let borrowed = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": "run-explicit-save",
                        "source": {
                            "kind": "cdp_url",
                            "url": borrowed_url,
                            "domains": ["example.test"]
                        }
                    }),
                )
                .await;
            assert!(
                borrowed.get("result").is_some(),
                "borrowed session: {borrowed}"
            );
            let borrowed_sid = borrowed["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let domain_refused = rpc
                .call(
                    "session.add_cookies",
                    json!({
                        "session_id": borrowed_sid,
                        "cookies": [{
                            "name": "x",
                            "value": "1",
                            "domain": "other.test",
                            "path": "/"
                        }]
                    }),
                )
                .await;
            assert_eq!(
                domain_refused["error"]["data"]["code"],
                "domain_not_allowed"
            );
            assert_eq!(domain_refused["error"]["data"]["retryable"], false);

            let not_savable = rpc
                .call(
                    "session.save_identity",
                    json!({ "session_id": borrowed_sid, "name": "blocked-save" }),
                )
                .await;
            assert_eq!(not_savable["error"]["data"]["code"], "session_not_savable");
            assert_eq!(not_savable["error"]["data"]["retryable"], false);

            let finished = rpc
                .call("run.finish", json!({ "run_id": "run-explicit-save" }))
                .await;
            assert!(finished.get("result").is_some(), "run.finish: {finished}");
            assert_no_secrets(
                "explicit save failure report",
                &finished["result"].to_string(),
                &secrets,
            );

            rpc.close().await;
        }
    });
    borrowed_ws.shutdown();

    let entries = read_provenance_entries(&home_path, "run-explicit-save");
    for entry in &entries {
        assert_no_secrets("explicit save provenance", &entry.to_string(), &secrets);
    }
}
