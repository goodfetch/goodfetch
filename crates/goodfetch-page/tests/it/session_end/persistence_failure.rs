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
    fail_read_storage: AtomicBool,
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
                "Runtime.callFunctionOn" => {
                    let decl = cmd
                        .params
                        .get("functionDeclaration")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if decl.contains("localStorage") {
                        if state
                            .lock()
                            .unwrap()
                            .fail_read_storage
                            .load(Ordering::SeqCst)
                        {
                            return CdpPipeAction::Respond {
                                messages: vec![json!({
                                    "id": id,
                                    "sessionId": cmd.session_id,
                                    "error": { "code": -32000, "message": "injected localStorage capture failure" }
                                })],
                                close_transport: false,
                            };
                        }
                        return CdpPipeAction::Respond {
                            messages: vec![json!({
                                "id": id,
                                "sessionId": cmd.session_id,
                                "result": {
                                    "result": {
                                        "type": "object",
                                        "value": { "origin": "about:blank", "items": [] }
                                    }
                                }
                            })],
                            close_transport: false,
                        };
                    }
                    CdpPipeAction::Forward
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
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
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

/// Covers: `error:session_persistence_failed`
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

/// Covers: `error:session_persistence_failed`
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

/// Covers: `error:session_persistence_failed`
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

/// Covers: `error:session_persistence_failed`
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

/// Covers: `error:session_persistence_failed`, `error:session_not_savable`, `error:domain_not_allowed`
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

/// Covers: `error:session_persistence_failed`
#[test]
fn multi_session_consent_audit_loss_is_isolated_to_accepting_session_across_restart() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let home_path = home.path().to_path_buf();

    // Phase 1: open two Sessions (`s1`, `s2`), seed each with a cookie, stop cleanly.
    let sids = Arc::new(Mutex::new((String::new(), String::new())));
    let sids_p1 = Arc::clone(&sids);
    run_engine_phase(
        home.path(),
        Arc::new(Mutex::new(FakeSiteState::default())),
        move |mut rpc| async move {
            let started = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": "run-consent-multi",
                        "settings": { "browser": { "headless": false } }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            let s1 = rpc
                .call("run.new_session", json!({ "run_id": "run-consent-multi" }))
                .await["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let s2 = rpc
                .call("run.new_session", json!({ "run_id": "run-consent-multi" }))
                .await["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            for sid in [&s1, &s2] {
                let added = rpc
                    .call(
                        "session.add_cookies",
                        json!({
                            "session_id": sid,
                            "cookies": [{
                                "name": "auth",
                                "value": "ok-cookie",
                                "domain": "shop.example.test",
                                "path": "/"
                            }]
                        }),
                    )
                    .await;
                assert!(added.get("result").is_some(), "add_cookies: {added}");
            }
            *sids_p1.lock().unwrap() = (s1, s2);
            let stopped = rpc
                .call("run.stop", json!({ "run_id": "run-consent-multi" }))
                .await;
            assert!(stopped.get("result").is_some(), "run.stop: {stopped}");
            rpc.close().await;
        },
    );

    let (s1, s2) = sids.lock().unwrap().clone();

    // Record `consent_wall_accepted` in the Audit log scoped ONLY to `s1`.
    {
        let rt = live_runtime();
        let audit_home = dependencies(&home_path).home;
        let s1_for_audit = s1.clone();
        rt.block_on(async move {
            let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
            let audit = AuditLog::of(&audit_home, None, Arc::clone(&owner));
            let origin = Origin {
                actor: Actor::Engine,
                surface: None,
                layer: Some(SettingsLayer::UserConfiguration),
                run_id: Some(RunId::parse("run-consent-multi").unwrap()),
            };
            audit
                .record(
                    &origin,
                    &CONSENT_WALL_ACCEPTED,
                    json!({
                        "domain": "shop.example.test",
                        "layer": "user_configuration",
                        "session_id": s1_for_audit,
                    }),
                    Clock::system().timestamp(),
                )
                .await
                .expect("append scoped consent_wall_accepted audit entry");
            owner.stop().await;
        });
    }

    // Phase 2: resume; `s1` withholds unsafe saves while innocent sibling `s2` stays healthy.
    let state_p2 = Arc::new(Mutex::new(FakeSiteState::default()));
    let state_for_p2 = Arc::clone(&state_p2);
    run_engine_phase(home.path(), state_for_p2, move |mut rpc| async move {
        let resumed = rpc
            .call(
                "run.resume",
                json!({
                    "run_id": "run-consent-multi",
                    "settings": { "browser": { "headless": false } }
                }),
            )
            .await;
        assert!(resumed.get("result").is_some(), "run.resume: {resumed}");

        let p1 = rpc
            .call("session.new_page", json!({ "session_id": s1 }))
            .await["result"]["page_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let p2 = rpc
            .call("session.new_page", json!({ "session_id": s2 }))
            .await["result"]["page_id"]
            .as_str()
            .unwrap()
            .to_owned();

        *state_p2
            .lock()
            .unwrap()
            .mutate_cookie_on_action
            .lock()
            .unwrap() = Some((
            "tok".to_owned(),
            "after-click".to_owned(),
            "shop.example.test".to_owned(),
        ));

        let click_s1 = rpc
            .call(
                "page.mouse.click",
                json!({ "page_id": p1, "x": 10.0, "y": 10.0 }),
            )
            .await;
        assert_eq!(
            click_s1["error"]["data"]["code"],
            "session_persistence_failed"
        );
        assert_eq!(click_s1["error"]["data"]["stage"], "consent_scope");

        let click_s2 = rpc
            .call(
                "page.mouse.click",
                json!({ "page_id": p2, "x": 10.0, "y": 10.0 }),
            )
            .await;
        assert!(
            click_s2.get("result").is_some(),
            "innocent sibling s2 must not be poisoned by s1 consent loss: {click_s2}"
        );
        let save_s2 = rpc
            .call(
                "session.save_identity",
                json!({ "session_id": s2, "name": "acct-s2-clean" }),
            )
            .await;
        assert!(
            save_s2.get("result").is_some(),
            "innocent sibling s2 save_identity must succeed: {save_s2}"
        );

        let finished = rpc
            .call("run.finish", json!({ "run_id": "run-consent-multi" }))
            .await;
        let recovery = finished["result"]["session_recovery"].as_array().unwrap();
        assert_eq!(
            recovery.len(),
            1,
            "only s1 should be unconfirmed: {recovery:?}"
        );
        assert_eq!(recovery[0]["session_id"], s1);
        rpc.close().await;
    });
}

/// Covers: `error:session_persistence_failed`
#[test]
fn post_input_local_storage_capture_failure_reports_non_retryable_capture_stage() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let state = Arc::new(Mutex::new(FakeSiteState::default()));
    let state_for_phase = Arc::clone(&state);

    run_engine_phase(home.path(), state_for_phase, move |mut rpc| async move {
        let started = rpc
            .call(
                "run.start",
                json!({
                    "run_id": "run-ls-capture-fail",
                    "settings": { "browser": { "headless": false } }
                }),
            )
            .await;
        assert!(started.get("result").is_some(), "run.start: {started}");

        let session_id = rpc
            .call(
                "run.new_session",
                json!({ "run_id": "run-ls-capture-fail" }),
            )
            .await["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let page_id = rpc
            .call("session.new_page", json!({ "session_id": session_id }))
            .await["result"]["page_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // Fail ONLY localStorage capture (`Runtime.callFunctionOn`), leaving `Storage.getCookies` healthy.
        state
            .lock()
            .unwrap()
            .fail_read_storage
            .store(true, Ordering::SeqCst);

        let clicked = rpc
            .call(
                "page.mouse.click",
                json!({ "page_id": page_id, "x": 15.0, "y": 15.0 }),
            )
            .await;
        assert!(
            clicked.get("error").is_some(),
            "localStorage capture failure must fail closed: {clicked}"
        );
        let err = &clicked["error"];
        assert_eq!(err["data"]["code"], "session_persistence_failed");
        assert_eq!(err["data"]["retryable"], false);
        assert_eq!(err["data"]["stage"], "capture");
        assert_eq!(err["data"]["input_dispatched"], true);
        assert_eq!(err["data"]["recovery_confirmed"], false);
        assert_eq!(err["data"]["operation"], "page.mouse.click");
        assert_eq!(
            state.lock().unwrap().site_actions.load(Ordering::SeqCst),
            1,
            "localStorage capture failure must not repeat the site action"
        );

        let finished = rpc
            .call("run.finish", json!({ "run_id": "run-ls-capture-fail" }))
            .await;
        let report = &finished["result"];
        assert_eq!(report["verdict"], "needs_review");
        let recovery = report["session_recovery"].as_array().unwrap();
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0]["stage"], "capture");
        assert_eq!(recovery[0]["input_dispatched"], true);
        rpc.close().await;
    });
}

/// Covers: `error:session_persistence_failed`
#[test]
fn unconfirmed_recovery_survives_restart_without_session_calls_when_closed_and_after_save_identity_storage_failure()
 {
    let _env = TestEnv::new();

    // Case A: `run.resume` -> `run.finish` with zero `session.*`/`page.*` calls.
    {
        let home = tempfile::tempdir().expect("temp home direct finish");
        let run_id = "run-restart-direct-finish";
        let state_p1 = Arc::new(Mutex::new(FakeSiteState::default()));
        let state_for_p1 = Arc::clone(&state_p1);
        let sid_holder = Arc::new(Mutex::new(String::new()));
        let sid_out = Arc::clone(&sid_holder);

        run_engine_phase(home.path(), state_for_p1, move |mut rpc| async move {
            assert!(
                rpc.call(
                    "run.start",
                    json!({
                        "run_id": run_id,
                        "settings": { "browser": { "headless": false } }
                    }),
                )
                .await
                .get("result")
                .is_some()
            );
            let sid = rpc
                .call("run.new_session", json!({ "run_id": run_id }))
                .await["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            *sid_out.lock().unwrap() = sid.clone();
            let pid = rpc
                .call("session.new_page", json!({ "session_id": sid }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            state_p1
                .lock()
                .unwrap()
                .fail_get_cookies
                .store(true, Ordering::SeqCst);
            let clicked = rpc
                .call(
                    "page.mouse.click",
                    json!({ "page_id": pid, "x": 5.0, "y": 5.0 }),
                )
                .await;
            assert_eq!(
                clicked["error"]["data"]["code"],
                "session_persistence_failed"
            );
            assert!(
                rpc.call("run.stop", json!({ "run_id": run_id }))
                    .await
                    .get("result")
                    .is_some()
            );
            rpc.close().await;
        });

        let expected_sid = sid_holder.lock().unwrap().clone();
        run_engine_phase(
            home.path(),
            Arc::new(Mutex::new(FakeSiteState::default())),
            move |mut rpc| async move {
                assert!(
                    rpc.call(
                        "run.resume",
                        json!({
                            "run_id": run_id,
                            "settings": { "browser": { "headless": false } }
                        }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                // Finish immediately without touching any session or page.
                let finished = rpc.call("run.finish", json!({ "run_id": run_id })).await;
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
                assert_eq!(recovery[0]["session_id"], expected_sid);
                assert_eq!(recovery[0]["stage"], "capture");
                assert_eq!(recovery[0]["input_dispatched"], true);
                rpc.close().await;
            },
        );
    }

    // Case B: Session suffered post-input failure, was closed (`session.close`), and restarted.
    {
        let home = tempfile::tempdir().expect("temp home closed session");
        let run_id = "run-restart-closed-session";
        let state_p1 = Arc::new(Mutex::new(FakeSiteState::default()));
        let state_for_p1 = Arc::clone(&state_p1);
        let sid_holder = Arc::new(Mutex::new(String::new()));
        let sid_out = Arc::clone(&sid_holder);

        run_engine_phase(home.path(), state_for_p1, move |mut rpc| async move {
            assert!(
                rpc.call(
                    "run.start",
                    json!({
                        "run_id": run_id,
                        "settings": { "browser": { "headless": false } }
                    }),
                )
                .await
                .get("result")
                .is_some()
            );
            let sid = rpc
                .call("run.new_session", json!({ "run_id": run_id }))
                .await["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            *sid_out.lock().unwrap() = sid.clone();
            let pid = rpc
                .call("session.new_page", json!({ "session_id": sid }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            state_p1
                .lock()
                .unwrap()
                .fail_get_cookies
                .store(true, Ordering::SeqCst);
            let clicked = rpc
                .call(
                    "page.mouse.click",
                    json!({ "page_id": pid, "x": 6.0, "y": 6.0 }),
                )
                .await;
            assert_eq!(
                clicked["error"]["data"]["code"],
                "session_persistence_failed"
            );
            assert!(
                rpc.call("session.close", json!({ "session_id": sid }))
                    .await
                    .get("result")
                    .is_some()
            );
            assert!(
                rpc.call("run.pause", json!({ "run_id": run_id }))
                    .await
                    .get("result")
                    .is_some()
            );
            rpc.close().await;
        });

        let expected_sid = sid_holder.lock().unwrap().clone();
        run_engine_phase(
            home.path(),
            Arc::new(Mutex::new(FakeSiteState::default())),
            move |mut rpc| async move {
                assert!(
                    rpc.call(
                        "run.resume",
                        json!({
                            "run_id": run_id,
                            "settings": { "browser": { "headless": false } }
                        }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                // Open a healthy sibling Session, then finish: the closed failed Session still reports.
                assert!(
                    rpc.call("run.new_session", json!({ "run_id": run_id }))
                        .await
                        .get("result")
                        .is_some()
                );
                let finished = rpc.call("run.finish", json!({ "run_id": run_id })).await;
                let report = &finished["result"];
                assert_eq!(report["verdict"], "needs_review");
                let recovery = report["session_recovery"].as_array().unwrap();
                assert_eq!(recovery.len(), 1);
                assert_eq!(recovery[0]["session_id"], expected_sid);
                assert_eq!(recovery[0]["input_dispatched"], true);
                rpc.close().await;
            },
        );
    }

    // Case C: `session.save_identity` fails on `saved-identities.sqlite` (`Storage`) and survives restart.
    {
        let home = tempfile::tempdir().expect("temp home save_identity restart");
        let home_path = home.path().to_path_buf();
        let run_id = "run-restart-save-identity-fail";
        let sid_holder = Arc::new(Mutex::new(String::new()));
        let sid_out = Arc::clone(&sid_holder);

        run_engine_phase(
            home.path(),
            Arc::new(Mutex::new(FakeSiteState::default())),
            {
                let home_for_work = home_path.clone();
                move |mut rpc| async move {
                    assert!(
                        rpc.call(
                            "run.start",
                            json!({
                                "run_id": run_id,
                                "settings": { "browser": { "headless": false } }
                            }),
                        )
                        .await
                        .get("result")
                        .is_some()
                    );
                    let sid = rpc
                        .call("run.new_session", json!({ "run_id": run_id }))
                        .await["result"]["session_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    *sid_out.lock().unwrap() = sid.clone();
                    assert!(
                        rpc.call(
                            "session.add_cookies",
                            json!({
                                "session_id": sid,
                                "cookies": [{
                                    "name": "auth",
                                    "value": "init-token",
                                    "domain": "acct.example.test",
                                    "path": "/"
                                }]
                            }),
                        )
                        .await
                        .get("result")
                        .is_some()
                    );
                    assert!(
                        rpc.call(
                            "session.save_identity",
                            json!({ "session_id": sid, "name": "vault-restart" }),
                        )
                        .await
                        .get("result")
                        .is_some()
                    );
                    let identities_db = goodfetch_test_client::HomeLayout::of(&home_for_work)
                        .per_major()
                        .join(goodfetch_protocol::home::SAVED_IDENTITIES);
                    exec_sqlite(
                        &identities_db,
                        "CREATE TRIGGER fail_saved_identity_restart
                         BEFORE INSERT ON saved_identities
                         BEGIN
                             SELECT RAISE(ABORT, 'injected saved identity storage failure');
                         END;
                         CREATE TRIGGER fail_saved_identity_restart_upd
                         BEFORE UPDATE ON saved_identities
                         BEGIN
                             SELECT RAISE(ABORT, 'injected saved identity storage failure');
                         END;",
                    );
                    let failed = rpc
                        .call(
                            "session.save_identity",
                            json!({ "session_id": sid, "name": "vault-restart" }),
                        )
                        .await;
                    assert_eq!(
                        failed["error"]["data"]["code"],
                        "session_persistence_failed"
                    );
                    assert_eq!(failed["error"]["data"]["stage"], "storage");
                    assert_eq!(
                        failed["error"]["data"]["saved_identity_retained"],
                        "vault-restart"
                    );
                    exec_sqlite(
                        &identities_db,
                        "DROP TRIGGER fail_saved_identity_restart; DROP TRIGGER fail_saved_identity_restart_upd;",
                    );
                    assert!(
                        rpc.call("run.stop", json!({ "run_id": run_id }))
                            .await
                            .get("result")
                            .is_some()
                    );
                    rpc.close().await;
                }
            },
        );

        let expected_sid = sid_holder.lock().unwrap().clone();
        run_engine_phase(
            home.path(),
            Arc::new(Mutex::new(FakeSiteState::default())),
            move |mut rpc| async move {
                assert!(
                    rpc.call(
                        "run.resume",
                        json!({
                            "run_id": run_id,
                            "settings": { "browser": { "headless": false } }
                        }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                let finished = rpc.call("run.finish", json!({ "run_id": run_id })).await;
                let report = &finished["result"];
                assert_eq!(report["verdict"], "needs_review");
                let recovery = report["session_recovery"].as_array().unwrap();
                assert_eq!(recovery.len(), 1);
                assert_eq!(recovery[0]["session_id"], expected_sid);
                assert_eq!(recovery[0]["stage"], "storage");
                assert_eq!(recovery[0]["operation"], "session.save_identity");
                assert_eq!(recovery[0]["saved_identity_retained"], "vault-restart");
                rpc.close().await;
            },
        );
    }
}

/// Covers: `error:session_persistence_failed`
#[test]
fn consent_on_wall_ask_sqlite_source_failure_reports_session_persistence_failed() {
    use std::time::Duration;

    use goodfetch_engine::{Channel, Composition, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_recording_gate::RecordingGate;
    use goodfetch_test_client::{Hello, HomeLayout};
    use goodfetch_test_support::{ProvingGround, browser_cache};

    use crate::handler_page::{
        NoBlocks, dependencies as pg_dependencies, pins, proving_ground_settings,
    };

    struct AsyncRpc {
        reader: BufReader<ConnectionReader>,
        writer: ConnectionWriter,
        next_id: u64,
        ahead: BTreeMap<u64, Value>,
    }

    impl AsyncRpc {
        async fn connect(dialer: &transport::InMemoryDialer) -> Self {
            let (read, write) = dialer
                .connect()
                .await
                .expect("invariant: the engine listens")
                .split();
            let mut rpc = Self {
                reader: BufReader::new(read),
                writer: write,
                next_id: 1,
                ahead: BTreeMap::new(),
            };
            let hello = rpc
                .call(
                    HELLO,
                    serde_json::to_value(
                        Hello::needing(Product::Collie)
                            .surface(Surface::Cli)
                            .params(),
                    )
                    .unwrap(),
                )
                .await;
            assert!(hello.get("result").is_some(), "hello: {hello}");
            rpc
        }

        async fn start(&mut self, method: &str, params: Value) -> u64 {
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
            self.writer.flush().await.unwrap();
            id
        }

        async fn recv(&mut self, target_id: u64) -> Value {
            if let Some(msg) = self.ahead.remove(&target_id) {
                return msg;
            }
            tokio::time::timeout(Duration::from_secs(45), async {
                let mut buf = String::new();
                loop {
                    buf.clear();
                    let n = self.reader.read_line(&mut buf).await.unwrap();
                    assert!(n > 0, "connection closed waiting for id {target_id}");
                    let msg: Value = serde_json::from_str(&buf).unwrap();
                    if msg.get("method").is_some() {
                        continue;
                    }
                    if let Some(got) = msg.get("id").and_then(Value::as_u64) {
                        if got == target_id {
                            return msg;
                        }
                        self.ahead.insert(got, msg);
                    }
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for RPC reply id {target_id}"))
        }

        async fn call(&mut self, method: &str, params: Value) -> Value {
            let id = self.start(method, params).await;
            self.recv(id).await
        }

        async fn close(mut self) {
            let _ = self.writer.shutdown().await;
        }
    }

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 4785).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let gate = RecordingGate::new();
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pins(), Launcher::Executable),
            gate,
            Arc::new(NoBlocks),
        ));
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let eng = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(Metrics::none());

    let mut base_settings = serde_json::Map::new();
    base_settings.insert("consent".to_owned(), json!({ "on_wall": "ask" }));
    let settings = proving_ground_settings(&proving_ground, base_settings);
    let target_url = proving_ground.url("consent.test", "/wall");
    let run_id = "run-consent-ask-fail";
    let home_path = env.home().to_path_buf();

    let rt = live_runtime();
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = pg_dependencies(env.home(), &cache, Clock::system());

        let driver = async {
            let mut rpc = AsyncRpc::connect(&dialer).await;
            assert!(
                rpc.call(
                    "run.start",
                    json!({ "run_id": run_id, "settings": settings }),
                )
                .await
                .get("result")
                .is_some()
            );
            let session_id = rpc
                .call("run.new_session", json!({ "run_id": run_id }))
                .await["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let page_id = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut pos =
                rpc.call("run.progress", json!({ "run_id": run_id })).await["result"]["position"]
                    .clone();

            let goto_id = rpc
                .start(
                    "page.goto",
                    json!({ "page_id": page_id, "url": target_url }),
                )
                .await;

            // Wait until the consent wall Human pause appears in `run.progress`.
            tokio::time::timeout(Duration::from_secs(30), async {
                loop {
                    let prog = rpc
                        .call("run.progress", json!({ "run_id": run_id, "after": pos }))
                        .await;
                    pos = prog["result"]["position"].clone();
                    if prog["result"]["pauses"]
                        .as_array()
                        .is_some_and(|p| !p.is_empty())
                    {
                        break;
                    }
                }
            })
            .await
            .expect("consent.on_wall ask Human pause did not appear within 30s");

            // Record an observed consent cookie during the Human pause so
            // `#4926` classifies the pause ending as `ConfirmedAccepted` and
            // requires persisting the consent scope to `page_sessions.source`.
            let added = rpc
                .call(
                    "session.add_cookies",
                    json!({
                        "session_id": session_id,
                        "cookies": [{
                            "name": "consent_choice",
                            "value": "accepted_all",
                            "url": target_url,
                        }],
                    }),
                )
                .await;
            assert!(
                added.get("result").is_some(),
                "session.add_cookies during consent ask pause: {added}"
            );

            // Inject a SQLite failure on `page_sessions.source` updates right before answering Done.
            let run_db = HomeLayout::of(&home_path).run_file(run_id);
            exec_sqlite(
                &run_db,
                "CREATE TRIGGER fail_consent_ask_source_update
                 BEFORE UPDATE OF source ON page_sessions
                 BEGIN
                     SELECT RAISE(ABORT, 'injected source storage failure');
                 END;",
            );

            let ans = rpc
                .call(
                    "page.pause_answer",
                    json!({ "page_id": page_id, "answer": "done" }),
                )
                .await;
            assert_eq!(
                ans["result"]["accepted"],
                json!(true),
                "pause_answer: {ans}"
            );

            let goto_reply = rpc.recv(goto_id).await;
            assert!(
                goto_reply.get("error").is_some(),
                "SQLite failure persisting consent.on_wall ask must fail closed: {goto_reply}"
            );
            let err = &goto_reply["error"];
            assert_eq!(err["data"]["code"], "session_persistence_failed");
            assert_eq!(err["data"]["retryable"], false);
            assert_eq!(err["data"]["stage"], "storage");
            assert_eq!(err["data"]["input_dispatched"], true);
            assert_eq!(err["data"]["recovery_confirmed"], false);
            assert_eq!(err["data"]["operation"], "page.goto");

            exec_sqlite(&run_db, "DROP TRIGGER fail_consent_ask_source_update;");

            let finished = rpc.call("run.finish", json!({ "run_id": run_id })).await;
            assert_eq!(finished["result"]["verdict"], "needs_review");
            let recovery = finished["result"]["session_recovery"].as_array().unwrap();
            assert_eq!(recovery.len(), 1);
            assert_eq!(recovery[0]["stage"], "storage");

            rpc.close().await;
        };

        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine exited with error: {ended:?}");
    });
}

/// Covers: `error:session_persistence_failed`
///
/// Transient `capture_origin_local_storage(A)` failure after `A -> B` must keep
/// `A` in `pending_departed` so the next persist on `B`, an `A -> B -> C` chain,
/// or a zero-page `session.add_cookies` after tab close still captures fresh `A`
/// (and fails closed while the departed origin remains unreadable) without
/// overwriting durable state with stale `A` (#4784, #4785).
#[test]
fn departed_origin_local_storage_survives_transient_capture_failure_chain_and_tab_close() {
    use std::collections::BTreeSet;

    #[derive(Default)]
    struct DepartedFakeState {
        current_origin: String,
        origin_storage: BTreeMap<String, Vec<(String, String)>>,
        session_origin: BTreeMap<String, String>,
        fail_departed_origins: BTreeSet<String>,
        cookies: Vec<Value>,
    }

    let start_departed_ws = |state: Arc<Mutex<DepartedFakeState>>| {
        CertifiedFakeCdpWs::start_with_hook(
            CertifiedFakeCdp::new(),
            Box::new(
                move |cmd: &RecordedCdpCommand, _fake: &mut CertifiedFakeCdp| {
                    let Some(id) = cmd.id else {
                        return CdpPipeAction::Forward;
                    };
                    match cmd.method.as_str() {
                        "Page.navigate" => {
                            let raw_url = cmd
                                .params
                                .get("url")
                                .and_then(Value::as_str)
                                .unwrap_or("about:blank");
                            let origin = url::Url::parse(raw_url).ok().map_or_else(
                                || "null".to_owned(),
                                |parsed| parsed.origin().ascii_serialization(),
                            );
                            let host = url::Url::parse(raw_url)
                                .ok()
                                .and_then(|parsed| parsed.host_str().map(str::to_owned))
                                .unwrap_or_default();
                            if let Some(sid) = cmd.session_id.as_deref() {
                                state
                                    .lock()
                                    .unwrap()
                                    .session_origin
                                    .insert(sid.to_owned(), origin.clone());
                            }
                            CdpPipeAction::Respond {
                                messages: vec![
                                    json!({
                                        "method": "Page.frameNavigated",
                                        "sessionId": cmd.session_id,
                                        "params": {
                                            "frame": {
                                                "id": "frame-departed",
                                                "loaderId": "loader-departed",
                                                "url": raw_url,
                                                "domainAndRegistry": host,
                                                "securityOrigin": origin,
                                                "mimeType": "text/html",
                                                "secureContextType": "Secure",
                                                "crossOriginIsolatedContextType": "NotIsolated",
                                                "gatedAPIFeatures": []
                                            },
                                            "type": "Navigation"
                                        }
                                    }),
                                    json!({
                                        "id": id,
                                        "sessionId": cmd.session_id,
                                        "result": {
                                            "frameId": "frame-departed",
                                            "loaderId": "loader-departed"
                                        }
                                    }),
                                ],
                                close_transport: false,
                            }
                        }
                        "Storage.setCookies" => {
                            if let Some(list) = cmd.params.get("cookies").and_then(Value::as_array)
                            {
                                let mut guard = state.lock().unwrap();
                                for item in list {
                                    let name = item["name"].as_str().unwrap_or_default().to_owned();
                                    let domain = item["domain"]
                                        .as_str()
                                        .unwrap_or("example.test")
                                        .to_owned();
                                    let path = item["path"].as_str().unwrap_or("/").to_owned();
                                    guard.cookies.retain(|c| {
                                        !(c["name"] == name
                                            && c["domain"] == domain
                                            && c["path"] == path)
                                    });
                                    guard.cookies.push(json!({
                                        "name": name,
                                        "value": item["value"].as_str().unwrap_or_default(),
                                        "domain": domain,
                                        "path": path,
                                        "expires": -1.0,
                                        "size": 1,
                                        "httpOnly": false,
                                        "secure": true,
                                        "session": true,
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
                            let cookies = state.lock().unwrap().cookies.clone();
                            CdpPipeAction::Respond {
                                messages: vec![
                                    json!({ "id": id, "result": { "cookies": cookies } }),
                                ],
                                close_transport: false,
                            }
                        }
                        "Input.dispatchMouseEvent" => CdpPipeAction::Respond {
                            messages: vec![json!({
                                "id": id,
                                "sessionId": cmd.session_id,
                                "result": {}
                            })],
                            close_transport: false,
                        },
                        "Runtime.callFunctionOn" => {
                            let decl = cmd
                                .params
                                .get("functionDeclaration")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if decl.contains("localStorage.setItem") {
                                let mut guard = state.lock().unwrap();
                                if let Some(origin) = cmd
                                    .session_id
                                    .as_deref()
                                    .and_then(|sid| guard.session_origin.get(sid))
                                    .cloned()
                                {
                                    let entry = guard.origin_storage.entry(origin).or_default();
                                    if let Some(items) = cmd
                                        .params
                                        .get("arguments")
                                        .and_then(Value::as_array)
                                        .and_then(|args| args.first())
                                        .and_then(|arg| arg.get("value"))
                                        .and_then(Value::as_array)
                                    {
                                        for pair in items {
                                            if let Some(arr) = pair.as_array()
                                                && arr.len() == 2
                                                && let (Some(k), Some(v)) =
                                                    (arr[0].as_str(), arr[1].as_str())
                                            {
                                                entry.retain(|(existing, _)| existing != k);
                                                entry.push((k.to_owned(), v.to_owned()));
                                            }
                                        }
                                    }
                                }
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": cmd.session_id,
                                        "result": { "result": { "type": "boolean", "value": true } }
                                    })],
                                    close_transport: false,
                                };
                            }
                            if decl.contains("localStorageItems") {
                                let guard = state.lock().unwrap();
                                let origin = cmd
                                    .session_id
                                    .as_deref()
                                    .and_then(|sid| guard.session_origin.get(sid))
                                    .cloned()
                                    .unwrap_or_default();
                                if guard.fail_departed_origins.contains(&origin) {
                                    return CdpPipeAction::Respond {
                                        messages: vec![json!({
                                            "id": id,
                                            "sessionId": cmd.session_id,
                                            "error": {
                                                "code": -32000,
                                                "message": "injected departed capture failure"
                                            }
                                        })],
                                        close_transport: false,
                                    };
                                }
                                let items = guard
                                    .origin_storage
                                    .get(&origin)
                                    .cloned()
                                    .unwrap_or_default();
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": cmd.session_id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": {
                                                    "localStorage": items,
                                                    "indexedDB": []
                                                }
                                            }
                                        }
                                    })],
                                    close_transport: false,
                                };
                            }
                            if decl.contains("localStorage") {
                                let guard = state.lock().unwrap();
                                let origin = guard.current_origin.clone();
                                let items = guard
                                    .origin_storage
                                    .get(&origin)
                                    .cloned()
                                    .unwrap_or_default();
                                return CdpPipeAction::Respond {
                                    messages: vec![json!({
                                        "id": id,
                                        "sessionId": cmd.session_id,
                                        "result": {
                                            "result": {
                                                "type": "object",
                                                "value": { "origin": origin, "items": items }
                                            }
                                        }
                                    })],
                                    close_transport: false,
                                };
                            }
                            CdpPipeAction::Forward
                        }
                        _ => CdpPipeAction::Forward,
                    }
                },
            ),
        )
        .expect("CertifiedFakeCdpWs starts")
    };

    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let run_id = "run-departed-pending-chain";
    let session1_holder = Arc::new(Mutex::new(String::new()));
    let session2_holder = Arc::new(Mutex::new(String::new()));

    // Phase 1: exercise A->B transient failure + retry on B, B->C->D chain,
    // and failed departed capture followed by tab close + zero-page add_cookies.
    {
        let state = Arc::new(Mutex::new(DepartedFakeState::default()));
        let fake = start_departed_ws(Arc::clone(&state));
        let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));
        let home_path = home.path().to_path_buf();
        let s1_out = Arc::clone(&session1_holder);
        let s2_out = Arc::clone(&session2_holder);
        let rt = live_runtime();
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let deps = Dependencies {
                clock: Clock::system(),
                ..dependencies(&home_path)
            };
            let driver = async {
                let mut rpc = RpcClient::connect(&dialer).await;
                let started = rpc
                    .call(
                        "run.start",
                        json!({
                            "run_id": run_id,
                            "settings": { "browser": { "headless": false } }
                        }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "run.start: {started}");

                // Session 1: A -> B (transient capture fail) -> retry on B -> C (fail B) -> D (drains B & C).
                let s1 = rpc
                    .call("run.new_session", json!({ "run_id": run_id }))
                    .await["result"]["session_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                *s1_out.lock().unwrap() = s1.clone();
                let p1 = rpc
                    .call("session.new_page", json!({ "session_id": s1 }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();

                {
                    let mut g = state.lock().unwrap();
                    g.current_origin = "https://a.example".to_owned();
                    g.origin_storage.insert(
                        "https://a.example".to_owned(),
                        vec![("k_a".to_owned(), "a-v1".to_owned())],
                    );
                }
                let ok1 = rpc
                    .call(
                        "page.mouse.click",
                        json!({ "page_id": p1, "x": 10.0, "y": 10.0 }),
                    )
                    .await;
                assert!(ok1.get("result").is_some(), "initial click on A: {ok1}");

                // Mutate A, depart to B, inject transient capture_origin_local_storage(A) failure.
                {
                    let mut g = state.lock().unwrap();
                    g.origin_storage.insert(
                        "https://a.example".to_owned(),
                        vec![("k_a".to_owned(), "a-v2-fresh".to_owned())],
                    );
                    g.current_origin = "https://b.example".to_owned();
                    g.origin_storage.insert(
                        "https://b.example".to_owned(),
                        vec![("k_b".to_owned(), "b-v1".to_owned())],
                    );
                    g.fail_departed_origins
                        .insert("https://a.example".to_owned());
                }
                let fail_a = rpc
                    .call(
                        "page.mouse.click",
                        json!({ "page_id": p1, "x": 10.0, "y": 10.0 }),
                    )
                    .await;
                assert_eq!(
                    fail_a["error"]["data"]["code"], "session_persistence_failed",
                    "transient departed A capture failure must fail closed: {fail_a}"
                );
                assert_eq!(fail_a["error"]["data"]["stage"], "capture", "{fail_a}");

                // Disarm fault and persist again on B (same origin): pending A must be drained now.
                state
                    .lock()
                    .unwrap()
                    .fail_departed_origins
                    .remove("https://a.example");
                let retry_b = rpc
                    .call(
                        "page.mouse.click",
                        json!({ "page_id": p1, "x": 10.0, "y": 10.0 }),
                    )
                    .await;
                assert!(
                    retry_b.get("result").is_some(),
                    "retry on B should drain pending A: {retry_b}"
                );

                // Chain B -> C (fail B) -> D (disarm B; both B and C must drain).
                {
                    let mut g = state.lock().unwrap();
                    g.origin_storage.insert(
                        "https://b.example".to_owned(),
                        vec![("k_b".to_owned(), "b-v2-chain".to_owned())],
                    );
                    g.current_origin = "https://c.example".to_owned();
                    g.origin_storage.insert(
                        "https://c.example".to_owned(),
                        vec![("k_c".to_owned(), "c-v1".to_owned())],
                    );
                    g.fail_departed_origins
                        .insert("https://b.example".to_owned());
                }
                let fail_b = rpc
                    .call(
                        "page.mouse.click",
                        json!({ "page_id": p1, "x": 10.0, "y": 10.0 }),
                    )
                    .await;
                assert_eq!(
                    fail_b["error"]["data"]["code"], "session_persistence_failed",
                    "chain B capture failure must fail closed: {fail_b}"
                );
                {
                    let mut g = state.lock().unwrap();
                    g.origin_storage.insert(
                        "https://c.example".to_owned(),
                        vec![("k_c".to_owned(), "c-v2-chain".to_owned())],
                    );
                    g.current_origin = "https://d.example".to_owned();
                    g.origin_storage.insert(
                        "https://d.example".to_owned(),
                        vec![("k_d".to_owned(), "d-v1".to_owned())],
                    );
                    g.fail_departed_origins.remove("https://b.example");
                }
                let drain_chain = rpc
                    .call(
                        "page.mouse.click",
                        json!({ "page_id": p1, "x": 10.0, "y": 10.0 }),
                    )
                    .await;
                assert!(
                    drain_chain.get("result").is_some(),
                    "D click must drain both pending B and newly departed C: {drain_chain}"
                );

                // Session 2: departed D fails on D -> E, then tab closes (`pages.is_empty()`),
                // zero-page `add_cookies` fails closed while D fails and drains D once healthy.
                let s2 = rpc
                    .call("run.new_session", json!({ "run_id": run_id }))
                    .await["result"]["session_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                *s2_out.lock().unwrap() = s2.clone();
                let p2 = rpc
                    .call("session.new_page", json!({ "session_id": s2 }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                {
                    let mut g = state.lock().unwrap();
                    g.current_origin = "https://d2.example".to_owned();
                    g.origin_storage.insert(
                        "https://d2.example".to_owned(),
                        vec![("k_d2".to_owned(), "d2-v1".to_owned())],
                    );
                }
                assert!(
                    rpc.call(
                        "page.mouse.click",
                        json!({ "page_id": p2, "x": 10.0, "y": 10.0 }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                {
                    let mut g = state.lock().unwrap();
                    g.origin_storage.insert(
                        "https://d2.example".to_owned(),
                        vec![("k_d2".to_owned(), "d2-v2-closed-tab".to_owned())],
                    );
                    g.current_origin = "https://e2.example".to_owned();
                    g.origin_storage.insert(
                        "https://e2.example".to_owned(),
                        vec![("k_e2".to_owned(), "e2-v1".to_owned())],
                    );
                    g.fail_departed_origins
                        .insert("https://d2.example".to_owned());
                }
                let fail_d2 = rpc
                    .call(
                        "page.mouse.click",
                        json!({ "page_id": p2, "x": 10.0, "y": 10.0 }),
                    )
                    .await;
                assert_eq!(fail_d2["error"]["data"]["stage"], "capture", "{fail_d2}");

                // Close tab so `pages.is_empty()` is true while `d2.example` is pending.
                let closed = rpc.call("page.close", json!({ "page_id": p2 })).await;
                assert!(closed.get("result").is_some(), "page.close: {closed}");

                let blocked_add = rpc
                    .call(
                        "session.add_cookies",
                        json!({
                            "session_id": s2,
                            "cookies": [{
                                "name": "c_blocked",
                                "value": "1",
                                "domain": "e2.example",
                                "path": "/"
                            }]
                        }),
                    )
                    .await;
                assert_eq!(
                    blocked_add["error"]["data"]["code"], "session_persistence_failed",
                    "zero-page add_cookies must fail closed while pending departed origin fails: {blocked_add}"
                );
                assert_eq!(
                    blocked_add["error"]["data"]["stage"], "capture",
                    "{blocked_add}"
                );

                // Disarm d2 fault: zero-page add_cookies now drains pending d2.
                state
                    .lock()
                    .unwrap()
                    .fail_departed_origins
                    .remove("https://d2.example");
                let ok_add = rpc
                    .call(
                        "session.add_cookies",
                        json!({
                            "session_id": s2,
                            "cookies": [{
                                "name": "c_ok",
                                "value": "1",
                                "domain": "e2.example",
                                "path": "/"
                            }]
                        }),
                    )
                    .await;
                assert!(
                    ok_add.get("result").is_some(),
                    "zero-page add_cookies should drain pending d2 once readable: {ok_add}"
                );

                let paused = rpc.call("run.pause", json!({ "run_id": run_id })).await;
                assert!(paused.get("result").is_some(), "run.pause: {paused}");
                rpc.close().await;
            };
            let (ended, ()) =
                tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
            assert!(ended.is_ok(), "engine exited with error: {ended:?}");
        });
        fake.shutdown();
    }

    // Phase 2: Fresh engine resumes and seats both Sessions; `driver.restore` writes
    // the durably persisted `localStorage` into `resumed_state.origin_storage`.
    let s1 = session1_holder.lock().unwrap().clone();
    let s2 = session2_holder.lock().unwrap().clone();
    let resumed_state = Arc::new(Mutex::new(DepartedFakeState::default()));
    {
        let fake = start_departed_ws(Arc::clone(&resumed_state));
        let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));
        let home_path = home.path().to_path_buf();
        let rt = live_runtime();
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let deps = Dependencies {
                clock: Clock::system(),
                ..dependencies(&home_path)
            };
            let driver = async {
                let mut rpc = RpcClient::connect(&dialer).await;
                let resumed = rpc
                    .call(
                        "run.resume",
                        json!({
                            "run_id": run_id,
                            "settings": { "browser": { "headless": false } }
                        }),
                    )
                    .await;
                assert!(resumed.get("result").is_some(), "run.resume: {resumed}");
                let p1 = rpc
                    .call("session.new_page", json!({ "session_id": s1 }))
                    .await;
                assert!(p1.get("result").is_some(), "resumed s1 new_page: {p1}");
                let p2 = rpc
                    .call("session.new_page", json!({ "session_id": s2 }))
                    .await;
                assert!(p2.get("result").is_some(), "resumed s2 new_page: {p2}");
                let finished = rpc.call("run.finish", json!({ "run_id": run_id })).await;
                assert!(finished.get("result").is_some(), "run.finish: {finished}");
                rpc.close().await;
            };
            let (ended, ()) =
                tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
            assert!(ended.is_ok(), "engine exited with error: {ended:?}");
        });
        fake.shutdown();
    }

    let restored = &resumed_state.lock().unwrap().origin_storage;
    assert_eq!(
        restored.get("https://a.example"),
        Some(&vec![("k_a".to_owned(), "a-v2-fresh".to_owned())]),
        "retried departed A must persist fresh localStorage: {restored:?}"
    );
    assert_eq!(
        restored.get("https://b.example"),
        Some(&vec![("k_b".to_owned(), "b-v2-chain".to_owned())]),
        "chained departed B must persist fresh localStorage: {restored:?}"
    );
    assert_eq!(
        restored.get("https://c.example"),
        Some(&vec![("k_c".to_owned(), "c-v2-chain".to_owned())]),
        "chained departed C must persist fresh localStorage: {restored:?}"
    );
    assert_eq!(
        restored.get("https://d.example"),
        Some(&vec![("k_d".to_owned(), "d-v1".to_owned())]),
        "current origin D must persist localStorage: {restored:?}"
    );
    assert_eq!(
        restored.get("https://d2.example"),
        Some(&vec![("k_d2".to_owned(), "d2-v2-closed-tab".to_owned())]),
        "departed D2 drained after tab close via add_cookies must survive resume: {restored:?}"
    );
}
