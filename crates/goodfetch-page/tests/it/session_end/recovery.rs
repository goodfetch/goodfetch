//! Session recovery truthfulness tests for Spec `#4748` / `#4784`:
//! - last-cookie deletion without a Page persists across engine restart;
//! - localStorage removal, departed-origin changes, and two simultaneous accounts;
//! - source authority (omitted vs explicit `null` vs explicit source, rejecting
//!   second source in settings, never substituting a changed Run default);
//! - Block before Page check (429 with login form vs `challenge_unsolved` vs
//!   `logged_out`), direct `page.request` semantics;
//! - consent exclusions outside authorized scope, durability `off` clean pause
//!   vs `fast` restart without Checkpoint, and no save right from loan/pause.
#![expect(
    clippy::disallowed_types,
    reason = "integration test shares fake CDP cookie state across its WS server thread outside production lock order (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing runs on wall clock and prepares temp profile fixtures on disk (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::path::Path;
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

/// Stateful cookie store shared per browser context inside one `CertifiedFakeCdp`
/// instance so `Storage.setCookies`, `Storage.getCookies`, `Storage.clearCookies`,
/// and `Network.deleteCookies` behave like real Chromium.
#[derive(Default)]
struct FakeContextState {
    cookies: BTreeMap<String, Vec<Value>>,
    session_to_context: BTreeMap<String, String>,
}

fn start_stateful_fake_ws(state: Arc<Mutex<FakeContextState>>) -> CertifiedFakeCdpWs {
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
                    let cookies = state
                        .lock()
                        .unwrap()
                        .cookies
                        .get(&ctx)
                        .cloned()
                        .unwrap_or_default();
                    CdpPipeAction::Respond {
                        messages: vec![json!({ "id": id, "result": { "cookies": cookies } })],
                        close_transport: false,
                    }
                }
                "Storage.clearCookies" => {
                    let ctx = cmd
                        .params
                        .get("browserContextId")
                        .and_then(Value::as_str)
                        .unwrap_or("default")
                        .to_owned();
                    state.lock().unwrap().cookies.remove(&ctx);
                    CdpPipeAction::Respond {
                        messages: vec![json!({ "id": id, "result": {} })],
                        close_transport: false,
                    }
                }
                "Network.deleteCookies" => {
                    let sid = cmd.session_id.as_deref().unwrap_or_default();
                    let name = cmd.params["name"].as_str().unwrap_or_default();
                    let domain = cmd.params.get("domain").and_then(Value::as_str);
                    let path = cmd.params.get("path").and_then(Value::as_str);
                    let mut guard = state.lock().unwrap();
                    if let Some(ctx) = guard.session_to_context.get(sid).cloned()
                        && let Some(bucket) = guard.cookies.get_mut(&ctx)
                    {
                        bucket.retain(|c| {
                            let name_eq = c["name"].as_str() == Some(name);
                            let domain_eq = domain.is_none_or(|d| c["domain"].as_str() == Some(d));
                            let path_eq = path.is_none_or(|p| c["path"].as_str() == Some(p));
                            !(name_eq && domain_eq && path_eq)
                        });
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

fn run_engine_phase<F, Fut>(home: &Path, state: Arc<Mutex<FakeContextState>>, work: F)
where
    F: FnOnce(RpcClient) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let fake = start_stateful_fake_ws(state);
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

/// Deleting the final cookie from an owned Session with no open Page must
/// persist to run state so a fresh engine starting and resuming the Run sees
/// zero cookies instead of resurrecting the deleted login cookie (#4784).
#[test]
fn last_cookie_deletion_without_page_persists_across_engine_restart() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let run_id = "run-last-cookie-delete";
    let session_id = Arc::new(Mutex::new(String::new()));

    // Phase 1: Start Run, open Session (no Page), add a cookie, verify persisted.
    let sid_out = Arc::clone(&session_id);
    run_engine_phase(
        home.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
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

            let opened = rpc
                .call("run.new_session", json!({ "run_id": run_id }))
                .await;
            assert!(opened.get("result").is_some(), "run.new_session: {opened}");
            let sid = opened["result"]["session_id"].as_str().unwrap().to_owned();
            *sid_out.lock().unwrap() = sid.clone();

            let added = rpc
                .call(
                    "session.add_cookies",
                    json!({
                        "session_id": sid,
                        "cookies": [{
                            "name": "auth_token",
                            "value": "acct-a-session-1",
                            "domain": "app.example.test",
                            "path": "/"
                        }]
                    }),
                )
                .await;
            assert!(added.get("result").is_some(), "add_cookies: {added}");

            let paused = rpc.call("run.pause", json!({ "run_id": run_id })).await;
            assert!(paused.get("result").is_some(), "run.pause: {paused}");
            rpc.close().await;
        },
    );

    let sid = session_id.lock().unwrap().clone();

    // Phase 2: Fresh engine resumes, confirms cookie survived, then deletes the
    // LAST cookie without opening any Page, and pauses cleanly.
    let sid_p2 = sid.clone();
    run_engine_phase(
        home.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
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

            let cookies = rpc
                .call("session.cookies", json!({ "session_id": sid_p2 }))
                .await;
            assert!(
                cookies.get("result").is_some(),
                "session.cookies: {cookies}"
            );
            let list = cookies["result"]["cookies"].as_array().unwrap();
            assert_eq!(
                list.len(),
                1,
                "cookie added before restart must survive resume: {list:?}"
            );
            assert_eq!(list[0]["name"], "auth_token");

            // Delete the final cookie with no open Page.
            let cleared = rpc
                .call(
                    "session.clear_cookies",
                    json!({
                        "session_id": sid_p2,
                        "name": "auth_token",
                        "domain": "app.example.test"
                    }),
                )
                .await;
            assert!(cleared.get("result").is_some(), "clear_cookies: {cleared}");

            let after_clear = rpc
                .call("session.cookies", json!({ "session_id": sid_p2 }))
                .await;
            assert_eq!(
                after_clear["result"]["cookies"].as_array().unwrap().len(),
                0,
                "live cookies after clear must be empty"
            );

            let paused = rpc.call("run.pause", json!({ "run_id": run_id })).await;
            assert!(paused.get("result").is_some(), "run.pause: {paused}");
            rpc.close().await;
        },
    );

    // Phase 3: Fresh engine resumes again; the deleted last cookie MUST NOT return!
    let sid_p3 = sid;
    run_engine_phase(
        home.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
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

            let cookies = rpc
                .call("session.cookies", json!({ "session_id": sid_p3 }))
                .await;
            assert!(
                cookies.get("result").is_some(),
                "session.cookies: {cookies}"
            );
            let list = cookies["result"]["cookies"].as_array().unwrap();
            assert!(
                list.is_empty(),
                "deleted final cookie must not return after engine restart: {list:?}"
            );
            rpc.close().await;
        },
    );
}

/// A changed project default applies to new Sessions only. A lost login on
/// the resumed Session must never bring in the new account (ADR 0092).
/// Covers: `setting:session.source`, `error:logged_out`
#[test]
fn a_resumed_session_without_a_source_skips_reimport_from_a_new_project_default() {
    use goodfetch_recording_gate::RecordingGate;
    use goodfetch_test_support::{ProvingGround, browser_cache};

    use crate::handler_page::{
        RealRpcClient, dependencies as browser_dependencies, proving_ground_settings,
        real_collie_engine,
    };

    async fn phase<T>(deps: Dependencies, work: impl AsyncFnOnce(&mut RealRpcClient) -> T) -> T {
        let engine = real_collie_engine(RecordingGate::new());
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = RealRpcClient::connect(&dialer, "rust").await;
            let result = work(&mut client).await;
            client.close().await;
            result
        };
        let (ended, result) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        ended.expect("attached engine stopped");
        result
    }

    let env = TestEnv::new();
    let ground = ProvingGround::start(&env, 4784).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let deps = || browser_dependencies(env.home(), &cache, Clock::system());
    let run = json!({ "run_id": "no-import" });
    let settings = proving_ground_settings(
        &ground,
        serde_json::Map::from_iter([(
            "session".to_owned(),
            json!({
                "page_check": { "login_page": { "kind": "glob", "pattern": "**/" } },
                "recovery": { "agent": false, "human_pause": false }
            }),
        )]),
    );
    let mut resume = run.clone();
    resume["settings"] = Value::Object(settings);
    resume["project"] = json!({
        "path": "goodfetch.toml",
        "settings": { "session": { "source": {
            "kind": "cookie_header", "header": "account=new", "domain": "1.navigation.test"
        } } }
    });

    live_runtime().block_on(async {
        let original = phase(deps(), async |client| {
            client.call("run.start", &run).await;
            let session = client.call("run.new_session", &run).await;
            client.call("run.pause", &run).await;
            session
        })
        .await;

        phase(deps(), async |client| {
            client.call("run.resume", &resume).await;
            let new_session = client.call("run.new_session", &run).await;
            let seeded = client.call("session.cookies", &new_session).await;
            assert_eq!(seeded["cookies"][0]["value"], "new");

            let page = client.call("session.new_page", &original).await;
            let reply = client
                .ask(
                    "page.goto",
                    &json!({
                        "page_id": page["page_id"], "url": ground.url("1.navigation.test", "/")
                    }),
                )
                .await;
            let error = &reply["error"]["data"];
            assert_eq!(error["code"], "logged_out", "{reply}");
            assert_eq!(error["steps"][1]["step"], "reimport");
            assert_eq!(error["steps"][1]["outcome"], "skipped", "{error}");
            let cookies = client.call("session.cookies", &original).await;
            assert_eq!(cookies["cookies"], json!([]));
            client.call("run.finish", &run).await;
        })
        .await;
    });
}

/// Compares omitted `source`, explicit `null`, and explicit `source`, verifies
/// `session.source` in Session `settings` is refused with
/// `setting_not_applicable`, verifies closed Sessions stay closed across
/// restart, and proves that a changed Run default `session.source` is never
/// substituted after engine restart (#4784).
#[test]
fn source_authority_closure_and_two_accounts_survive_restart_without_default_substitution() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
    let run_id = "run-source-authority";
    let ids = Arc::new(Mutex::new((
        String::new(),
        String::new(),
        String::new(),
        String::new(),
    )));

    let ids_p1 = Arc::clone(&ids);
    run_engine_phase(
        home.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
            let started = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": run_id,
                        "settings": {
                            "browser": { "headless": false },
                            "session": {
                                "source": {
                                    "kind": "cookie_header",
                                    "header": "acct=account-a",
                                    "domain": "app.example.test"
                                }
                            }
                        }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            // Reject a second `session.source` inside Session `settings`.
            let second_source = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": run_id,
                        "settings": {
                            "session.source": {
                                "kind": "cookie_header",
                                "header": "acct=illegal",
                                "domain": "app.example.test"
                            }
                        }
                    }),
                )
                .await;
            assert_eq!(
                second_source["error"]["data"]["code"].as_str(),
                Some("setting_not_applicable"),
                "second session.source in settings must be refused: {second_source}"
            );

            // Session 1: omitted source -> inherits Run default (Account A).
            let s1 = rpc
                .call("run.new_session", json!({ "run_id": run_id }))
                .await;
            let s1_id = s1["result"]["session_id"].as_str().unwrap().to_owned();

            // Session 2: explicit null -> opens fresh (zero cookies).
            let s2 = rpc
                .call(
                    "run.new_session",
                    json!({ "run_id": run_id, "source": null }),
                )
                .await;
            let s2_id = s2["result"]["session_id"].as_str().unwrap().to_owned();

            // Session 3: explicit source -> Account B.
            let s3 = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": run_id,
                        "source": {
                            "kind": "cookie_header",
                            "header": "acct=account-b",
                            "domain": "app.example.test"
                        }
                    }),
                )
                .await;
            let s3_id = s3["result"]["session_id"].as_str().unwrap().to_owned();

            // Session 4: opened and explicitly closed -> must stay closed after restart.
            let s4 = rpc
                .call(
                    "run.new_session",
                    json!({ "run_id": run_id, "source": null }),
                )
                .await;
            let s4_id = s4["result"]["session_id"].as_str().unwrap().to_owned();
            let closed = rpc
                .call("session.close", json!({ "session_id": s4_id }))
                .await;
            assert!(closed.get("result").is_some(), "session.close: {closed}");

            *ids_p1.lock().unwrap() = (s1_id, s2_id, s3_id, s4_id);

            let paused = rpc.call("run.pause", json!({ "run_id": run_id })).await;
            assert!(paused.get("result").is_some(), "run.pause: {paused}");
            rpc.close().await;
        },
    );

    let (s1_id, s2_id, s3_id, s4_id) = ids.lock().unwrap().clone();

    // Phase 2: Fresh engine resumes with a DIFFERENT Run default (Account C).
    // Every Session must preserve its own account/freshness/closure with zero
    // substitution from Account C.
    run_engine_phase(
        home.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
            let resumed = rpc
                .call(
                    "run.resume",
                    json!({
                        "run_id": run_id,
                        "settings": {
                            "browser": { "headless": false },
                            "session": {
                                "source": {
                                    "kind": "cookie_header",
                                    "header": "acct=account-c-override",
                                    "domain": "app.example.test"
                                }
                            }
                        }
                    }),
                )
                .await;
            assert!(resumed.get("result").is_some(), "run.resume: {resumed}");

            let c1 = rpc
                .call("session.cookies", json!({ "session_id": s1_id }))
                .await;
            let c1_list = c1["result"]["cookies"].as_array().unwrap();
            assert_eq!(c1_list.len(), 1, "S1 keeps Account A: {c1_list:?}");
            assert_eq!(c1_list[0]["value"], "account-a");

            let c2 = rpc
                .call("session.cookies", json!({ "session_id": s2_id }))
                .await;
            let c2_list = c2["result"]["cookies"].as_array().unwrap();
            assert!(
                c2_list.is_empty(),
                "explicitly fresh S2 must stay fresh after restart: {c2_list:?}"
            );

            let c3 = rpc
                .call("session.cookies", json!({ "session_id": s3_id }))
                .await;
            let c3_list = c3["result"]["cookies"].as_array().unwrap();
            assert_eq!(c3_list.len(), 1, "S3 keeps Account B: {c3_list:?}");
            assert_eq!(c3_list[0]["value"], "account-b");

            let c4 = rpc
                .call("session.cookies", json!({ "session_id": s4_id }))
                .await;
            assert_eq!(
                c4["error"]["data"]["code"].as_str(),
                Some("closed"),
                "closed S4 must stay closed across restart: {c4}"
            );
            rpc.close().await;
        },
    );
}

/// Clean `run.pause` at `run_state.durability: "off"` persists Session state
/// across restart, and an abrupt engine exit without `run.pause` or Checkpoint
/// at `run_state.durability: "fast"` (a level promising the write) also
/// recovers the persisted cookies (#4784).
#[test]
fn durability_off_clean_pause_and_fast_abrupt_exit_both_recover_cookies() {
    let _env = TestEnv::new();

    // Case 1: `durability: "off"` + clean `run.pause`.
    let home_off = tempfile::tempdir().expect("temp home off");
    let sid_off = Arc::new(Mutex::new(String::new()));
    let sid_off_out = Arc::clone(&sid_off);
    run_engine_phase(
        home_off.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
            let started = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": "run-dur-off",
                        "settings": {
                            "browser": { "headless": false },
                            "run_state": { "durability": "off" }
                        }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start off: {started}");
            let s = rpc
                .call("run.new_session", json!({ "run_id": "run-dur-off" }))
                .await;
            let sid = s["result"]["session_id"].as_str().unwrap().to_owned();
            *sid_off_out.lock().unwrap() = sid.clone();
            let added = rpc
                .call(
                    "session.add_cookies",
                    json!({
                        "session_id": sid,
                        "cookies": [{
                            "name": "off_cookie",
                            "value": "clean-pause-ok",
                            "domain": "app.example.test",
                            "path": "/"
                        }]
                    }),
                )
                .await;
            assert!(added.get("result").is_some(), "add_cookies: {added}");
            let paused = rpc
                .call("run.pause", json!({ "run_id": "run-dur-off" }))
                .await;
            assert!(paused.get("result").is_some(), "run.pause: {paused}");
            rpc.close().await;
        },
    );
    let sid_off_val = sid_off.lock().unwrap().clone();
    run_engine_phase(
        home_off.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
            let resumed = rpc
                .call(
                    "run.resume",
                    json!({
                        "run_id": "run-dur-off",
                        "settings": {
                            "browser": { "headless": false },
                            "run_state": { "durability": "off" }
                        }
                    }),
                )
                .await;
            assert!(resumed.get("result").is_some(), "run.resume off: {resumed}");
            let cookies = rpc
                .call("session.cookies", json!({ "session_id": sid_off_val }))
                .await;
            let list = cookies["result"]["cookies"].as_array().unwrap();
            assert_eq!(
                list.len(),
                1,
                "clean pause at off recovers cookie: {list:?}"
            );
            assert_eq!(list[0]["value"], "clean-pause-ok");
            rpc.close().await;
        },
    );

    // Case 2: `durability: "fast"` + engine close WITHOUT `run.pause` or Checkpoint.
    let home_fast = tempfile::tempdir().expect("temp home fast");
    let sid_fast = Arc::new(Mutex::new(String::new()));
    let sid_fast_out = Arc::clone(&sid_fast);
    run_engine_phase(
        home_fast.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
            let started = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": "run-dur-fast",
                        "settings": {
                            "browser": { "headless": false },
                            "run_state": { "durability": "fast" }
                        }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start fast: {started}");
            let s = rpc
                .call("run.new_session", json!({ "run_id": "run-dur-fast" }))
                .await;
            let sid = s["result"]["session_id"].as_str().unwrap().to_owned();
            *sid_fast_out.lock().unwrap() = sid.clone();
            let added = rpc
                .call(
                    "session.add_cookies",
                    json!({
                        "session_id": sid,
                        "cookies": [{
                            "name": "fast_cookie",
                            "value": "no-checkpoint-ok",
                            "domain": "app.example.test",
                            "path": "/"
                        }]
                    }),
                )
                .await;
            assert!(added.get("result").is_some(), "add_cookies: {added}");
            // Exit without calling `run.pause` or creating a Checkpoint.
            rpc.close().await;
        },
    );
    let sid_fast_val = sid_fast.lock().unwrap().clone();
    run_engine_phase(
        home_fast.path(),
        Arc::new(Mutex::new(FakeContextState::default())),
        move |mut rpc| async move {
            let resumed = rpc
                .call(
                    "run.resume",
                    json!({
                        "run_id": "run-dur-fast",
                        "settings": {
                            "browser": { "headless": false },
                            "run_state": { "durability": "fast" }
                        }
                    }),
                )
                .await;
            assert!(
                resumed.get("result").is_some(),
                "run.resume fast: {resumed}"
            );
            let cookies = rpc
                .call("session.cookies", json!({ "session_id": sid_fast_val }))
                .await;
            let list = cookies["result"]["cookies"].as_array().unwrap();
            assert_eq!(
                list.len(),
                1,
                "fast without checkpoint recovers cookie: {list:?}"
            );
            assert_eq!(list[0]["value"], "no-checkpoint-ok");
            rpc.close().await;
        },
    );
}

/// Departed-origin `localStorage` additions, updates, key removals, and
/// last-key deletion persist across cross-origin navigation and full engine
/// restart (#4784).
#[test]
fn departed_origin_local_storage_capture_and_removal_survive_cross_origin_navigation_and_restart() {
    use std::time::Duration;

    use goodfetch_engine::{Channel, Composition, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_recording_gate::RecordingGate;
    use goodfetch_test_client::Hello;
    use goodfetch_test_support::{ProvingGround, browser_cache};

    use crate::handler_page::{
        NoBlocks, dependencies as pg_dependencies, pins, proving_ground_settings,
    };

    type RealPhaseWork = Box<
        dyn FnOnce(RpcClient) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'static>>,
    >;

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 4784).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let settings = proving_ground_settings(&proving_ground, serde_json::Map::new());
    let origin_a = proving_ground.url("1.navigation.test", "/");
    let origin_b = proving_ground.url("2.navigation.test", "/");
    let run_id = "run-departed-local-storage";

    let run_real_phase = |work: RealPhaseWork| {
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
        let rt = live_runtime();
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let deps = pg_dependencies(env.home(), &cache, Clock::system());
            let driver = async {
                let (read, write) = dialer
                    .connect()
                    .await
                    .expect("invariant: the engine listens")
                    .split();
                let mut rpc = RpcClient {
                    reader: BufReader::new(read),
                    writer: write,
                    next_id: 1,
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
                tokio::time::timeout(Duration::from_secs(90), work(rpc))
                    .await
                    .expect("real browser phase timed out");
            };
            let (ended, ()) =
                tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
            assert!(ended.is_ok(), "engine exited with error: {ended:?}");
        });
    };

    let sid_holder = Arc::new(Mutex::new(String::new()));

    // Phase 1: Set k1/k2 on origin A, depart to origin B, return to A, remove k2 & update k1, depart to B, pause.
    {
        let settings_p1 = settings.clone();
        let first_origin_p1 = origin_a.clone();
        let second_origin_p1 = origin_b.clone();
        let sid_out = Arc::clone(&sid_holder);
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                let started = rpc
                    .call(
                        "run.start",
                        json!({ "run_id": run_id, "settings": settings_p1 }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "run.start: {started}");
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

                assert!(
                    rpc.call(
                        "page.goto",
                        json!({ "page_id": pid, "url": first_origin_p1 })
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                assert!(
                    rpc.call(
                        "page.evaluate",
                        json!({
                            "page_id": pid,
                            "function": "() => { localStorage.setItem('k1', 'v1'); localStorage.setItem('k2', 'v2'); return true; }"
                        }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                // Navigate cross-origin to B so departed origin A's storage is captured.
                assert!(
                    rpc.call(
                        "page.goto",
                        json!({ "page_id": pid, "url": second_origin_p1 })
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                // Return to A, mutate k1 and remove k2, then depart to B again.
                assert!(
                    rpc.call(
                        "page.goto",
                        json!({ "page_id": pid, "url": first_origin_p1 })
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                assert!(
                    rpc.call(
                        "page.evaluate",
                        json!({
                            "page_id": pid,
                            "function": "() => { localStorage.setItem('k1', 'v1-updated'); localStorage.removeItem('k2'); return true; }"
                        }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                assert!(
                    rpc.call(
                        "page.goto",
                        json!({ "page_id": pid, "url": second_origin_p1 })
                    )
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
            })
        }));
    }

    let sid = sid_holder.lock().unwrap().clone();

    // Phase 2: Fresh engine resumes, confirms k1 updated and k2 gone, deletes final key k1, departs to B, pauses.
    {
        let settings_p2 = settings.clone();
        let first_origin_p2 = origin_a.clone();
        let second_origin_p2 = origin_b.clone();
        let sid_p2 = sid.clone();
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                assert!(
                    rpc.call(
                        "run.resume",
                        json!({ "run_id": run_id, "settings": settings_p2 }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                let pid = rpc
                    .call("session.new_page", json!({ "session_id": sid_p2 }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                assert!(
                    rpc.call(
                        "page.goto",
                        json!({ "page_id": pid, "url": first_origin_p2 })
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                let read = rpc
                    .call(
                        "page.evaluate",
                        json!({
                            "page_id": pid,
                            "function": "() => ({ k1: localStorage.getItem('k1'), k2: localStorage.getItem('k2') })"
                        }),
                    )
                    .await;
                assert_eq!(read["result"]["value"]["k1"], json!("v1-updated"));
                assert!(read["result"]["value"]["k2"].is_null());

                // Delete the final localStorage key on A and depart to B.
                assert!(
                    rpc.call(
                        "page.evaluate",
                        json!({
                            "page_id": pid,
                            "function": "() => { localStorage.removeItem('k1'); return localStorage.length; }"
                        }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                assert!(
                    rpc.call(
                        "page.goto",
                        json!({ "page_id": pid, "url": second_origin_p2 })
                    )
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
            })
        }));
    }

    // Phase 3: Fresh engine resumes again; deleted final localStorage key must not resurrect.
    {
        let settings_p3 = settings;
        let origin_a_p3 = origin_a;
        let sid_p3 = sid;
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                assert!(
                    rpc.call(
                        "run.resume",
                        json!({ "run_id": run_id, "settings": settings_p3 }),
                    )
                    .await
                    .get("result")
                    .is_some()
                );
                let pid = rpc
                    .call("session.new_page", json!({ "session_id": sid_p3 }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                assert!(
                    rpc.call("page.goto", json!({ "page_id": pid, "url": origin_a_p3 }))
                        .await
                        .get("result")
                        .is_some()
                );
                let len = rpc
                    .call(
                        "page.evaluate",
                        json!({
                            "page_id": pid,
                            "function": "() => localStorage.length"
                        }),
                    )
                    .await;
                assert_eq!(
                    len["result"]["value"],
                    json!(0),
                    "deleted final departed-origin localStorage key must not return after restart: {len}"
                );
                assert!(
                    rpc.call("run.finish", json!({ "run_id": run_id }))
                        .await
                        .get("result")
                        .is_some()
                );
                rpc.close().await;
            })
        }));
    }
}

/// Block classification runs before Page check (#4784):
/// - HTTP 429 containing a login form raises `blocked` (`rate_limit`), NOT `logged_out`;
/// - HTTP 403 challenge containing a login form runs the Challenge ladder and raises
///   `challenge_unsolved`, NOT `logged_out`;
/// - HTTP 200 containing the same login form runs Page check and raises `logged_out`.
#[test]
fn block_precedes_page_check_for_429_rate_limit_challenge_unsolved_and_logged_out() {
    use std::time::Duration;

    use goodfetch_engine::{Channel, Composition, Engine, Identity};
    use goodfetch_page::Party;
    use goodfetch_page::blocks::{Block, BlockClassifier};
    use goodfetch_protocol::block::BlockCause;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_protocol::page::PageResponse;
    use goodfetch_recording_gate::RecordingGate;
    use goodfetch_test_client::Hello;
    use goodfetch_test_support::{ProvingGround, browser_cache};

    use crate::handler_page::{dependencies as pg_dependencies, pins, proving_ground_settings};

    struct RateLimitAndChallengeBlocks;

    impl BlockClassifier for RateLimitAndChallengeBlocks {
        fn classify(&self, response: &PageResponse, _party: Party, _markup: &str) -> Option<Block> {
            match response.status {
                429 => Some(Block {
                    cause: BlockCause::RateLimit,
                    rule: "test_rate_limit",
                }),
                403 => Some(Block {
                    cause: BlockCause::Challenge,
                    rule: "test_challenge",
                }),
                _ => None,
            }
        }
    }

    struct RouteRpc {
        reader: BufReader<ConnectionReader>,
        writer: ConnectionWriter,
        next_id: u64,
        ahead: BTreeMap<u64, Value>,
    }

    impl RouteRpc {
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

        async fn write_msg(&mut self, msg: &Value) {
            let line = serde_json::to_string(msg).unwrap();
            self.writer
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
            self.writer.flush().await.unwrap();
        }

        async fn start(&mut self, method: &str, params: Value) -> u64 {
            let id = self.next_id;
            self.next_id += 1;
            self.write_msg(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }))
            .await;
            id
        }

        async fn call(&mut self, method: &str, params: Value) -> Value {
            let id = self.start(method, params).await;
            self.recv_id(id).await
        }

        async fn recv_id(&mut self, target_id: u64) -> Value {
            if let Some(msg) = self.ahead.remove(&target_id) {
                return msg;
            }
            tokio::time::timeout(Duration::from_secs(45), async {
                let mut buf = String::new();
                loop {
                    buf.clear();
                    let n = self.reader.read_line(&mut buf).await.unwrap();
                    assert!(n > 0, "connection closed waiting for reply {target_id}");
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
            .unwrap_or_else(|_| panic!("timed out waiting for reply {target_id}"))
        }

        async fn goto_fulfilled(
            &mut self,
            page_id: &str,
            url: &str,
            status: u16,
            body_b64: &str,
        ) -> Value {
            let goto_id = self
                .start("page.goto", json!({ "page_id": page_id, "url": url }))
                .await;
            let mut pending_fulfill: Option<(u64, Value)> = None;
            tokio::time::timeout(Duration::from_secs(45), async {
                let mut buf = String::new();
                loop {
                    buf.clear();
                    let n = self.reader.read_line(&mut buf).await.unwrap();
                    assert!(n > 0, "connection closed during goto_fulfilled");
                    let msg: Value = serde_json::from_str(&buf).unwrap();
                    if msg.get("method").and_then(Value::as_str) == Some("route.handle") {
                        let req_id = msg["id"].clone();
                        let route_id = msg["params"]["route_id"].clone();
                        let fulfill_id = self
                            .start(
                                "route.fulfill",
                                json!({
                                    "route_id": route_id,
                                    "status": status,
                                    "content_type": "text/html; charset=utf-8",
                                    "body": body_b64,
                                }),
                            )
                            .await;
                        pending_fulfill = Some((fulfill_id, req_id));
                        continue;
                    }
                    if msg.get("method").is_some() {
                        continue;
                    }
                    let Some(got) = msg.get("id").and_then(Value::as_u64) else {
                        continue;
                    };
                    if let Some((fid, req_id)) = pending_fulfill.as_ref()
                        && *fid == got
                    {
                        assert!(msg.get("result").is_some(), "route.fulfill failed: {msg}");
                        let req_id = req_id.clone();
                        pending_fulfill = None;
                        self.write_msg(&json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {},
                        }))
                        .await;
                        continue;
                    }
                    if got == goto_id {
                        return msg;
                    }
                    self.ahead.insert(got, msg);
                }
            })
            .await
            .expect("goto_fulfilled timed out")
        }

        async fn close(mut self) {
            let _ = self.writer.shutdown().await;
        }
    }

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 4786).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let gate = RecordingGate::new();
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pins(), Launcher::Executable),
            gate,
            Arc::new(RateLimitAndChallengeBlocks),
        ));
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let eng = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(Metrics::none());

    let base_settings = serde_json::Map::from_iter([
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 250, "challenge": 2_000 }),
        ),
        (
            "session".to_owned(),
            json!({
                "page_check": {
                    "login_page": { "kind": "css", "selector": "form#login-form" },
                },
                "recovery": { "human_pause": false },
            }),
        ),
    ]);
    let settings = proving_ground_settings(&proving_ground, base_settings);
    let login_html_b64 = data_encoding::BASE64.encode(
        b"<!doctype html><html><body><form id=\"login-form\"><input type=\"password\" name=\"pw\"></form></body></html>",
    );
    let run_id = "run-block-before-page-check";
    let url_429 = proving_ground.url("1.navigation.test", "/block-vs-login-429");
    let url_403 = proving_ground.url("1.navigation.test", "/block-vs-login-403");
    let url_200 = proving_ground.url("1.navigation.test", "/block-vs-login-200");

    let rt = live_runtime();
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = pg_dependencies(env.home(), &cache, Clock::system());

        let driver = async {
            let mut rpc = RouteRpc::connect(&dialer).await;
            assert!(
                rpc.call(
                    "run.start",
                    json!({ "run_id": run_id, "settings": settings }),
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
            let pid = rpc
                .call("session.new_page", json!({ "session_id": sid }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let _route_id = rpc
                .start(
                    "page.route",
                    json!({
                        "page_id": pid,
                        "url": { "kind": "glob", "pattern": "**/block-vs-login-*" },
                    }),
                )
                .await;

            // 1. 429 with login form -> blocked (`rate_limit`), never `logged_out`.
            let r_429 = rpc
                .goto_fulfilled(&pid, &url_429, 429, &login_html_b64)
                .await;
            assert_eq!(
                r_429["error"]["data"]["code"],
                json!("blocked"),
                "429 with login form must classify as blocked before Page check: {r_429}"
            );
            assert_eq!(r_429["error"]["data"]["cause"], json!("rate_limit"));

            // 2. 403 challenge with login form -> `challenge_unsolved`, never `logged_out`.
            let r_403 = rpc
                .goto_fulfilled(&pid, &url_403, 403, &login_html_b64)
                .await;
            assert_eq!(
                r_403["error"]["data"]["code"],
                json!("challenge_unsolved"),
                "403 challenge with login form must classify as challenge_unsolved before Page check: {r_403}"
            );

            // 3. 200 with login form -> Page check raises `logged_out`.
            let r_200 = rpc
                .goto_fulfilled(&pid, &url_200, 200, &login_html_b64)
                .await;
            assert_eq!(
                r_200["error"]["data"]["code"],
                json!("logged_out"),
                "200 with login form must raise logged_out: {r_200}"
            );

            assert!(
                rpc.call("run.finish", json!({ "run_id": run_id }))
                    .await
                    .get("result")
                    .is_some()
            );
            rpc.close().await;
        };

        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine exited with error: {ended:?}");
    });
}

/// Recipe/model bound Session (`requires_human_approval=true`) resumed via
/// `run.resume` navigating to an unlisted domain raises a `human_pause`
/// approval (NOT immediate `domain_not_allowed`), approves via
/// `needs_you.answer_approval`, widens `source_domains`, and persists the
/// widened domain across a 2nd engine restart (#4748, #4784).
#[test]
fn resumed_recipe_bound_session_pauses_for_approval_widens_domains_and_persists() {
    use std::time::Duration;

    use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, NoHandover};
    use goodfetch_engine::ops::Ops;
    use goodfetch_engine::{Channel, Composition, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_protocol::daemon::DaemonEndpoint;
    use goodfetch_recording_gate::RecordingGate;
    use goodfetch_test_client::Hello;
    use goodfetch_test_support::{ProvingGround, browser_cache};
    use tokio_util::sync::CancellationToken;

    use crate::handler_page::{
        NoBlocks, dependencies as pg_dependencies, pins, proving_ground_settings,
    };

    const APPROVAL_DAEMON_TOKEN: &str = "resume-approval-daemon-token";

    type DualPhaseWork = Box<
        dyn FnOnce(
            RpcClient,
            RpcClient,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'static>>,
    >;

    async fn approve_next_pending(
        person: &mut RpcClient,
        expected_action: &str,
        answer: &str,
    ) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        loop {
            let listed = person.call("needs_you.list", json!({})).await;
            assert!(listed.get("result").is_some(), "needs_you.list: {listed}");
            if let Some(item) = listed["result"]["items"].as_array().and_then(|items| {
                items.iter().find(|i| {
                    i["kind"] == json!("human_pause")
                        && i["details"]["action"] == json!(expected_action)
                })
            }) {
                let item = item.clone();
                let id = item["id"].as_str().unwrap().to_owned();
                let answered = person
                    .call(
                        "human_pause.answer",
                        json!({ "pause": id, "answer": answer }),
                    )
                    .await;
                assert_eq!(
                    answered["result"]["accepted"],
                    json!(true),
                    "human_pause.answer: {answered}"
                );
                return item;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for `human_pause` ({expected_action}) in needs_you.list; last={listed}"
            );
            tokio::task::yield_now().await;
        }
    }

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 4787).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let profile_dir = tempfile::tempdir().expect("temp profile dir");
    let profile_path = profile_dir.path().display().to_string();

    let base_settings = serde_json::Map::from_iter([(
        "session".to_owned(),
        json!({ "recovery": { "human_pause": false } }),
    )]);
    let settings = proving_ground_settings(&proving_ground, base_settings);
    let allowed_url = proving_ground.url("1.navigation.test", "/");
    let unlisted_url = proving_ground.url("1.access.test", "/consistency/1");
    let run_id = "run-resume-approval-widening";
    let manifest = json!({
        "version": "0.1",
        "name": "bound-approval-resume",
        "product": "collie",
        "entry": { "program": "index.js" },
        "runtime": { "language": "node", "version": "24" },
    });

    let run_dual_phase = |work: DualPhaseWork| {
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
        let rt = live_runtime();
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let socket = env.home().join("approval-daemon.sock");
            let (listener, _) = Network::InMemory(network)
                .listen(&socket)
                .expect("invariant: an in-memory listener");
            let shutdown = CancellationToken::new();
            let shutdown_driver = shutdown.clone();
            let deps = pg_dependencies(env.home(), &cache, Clock::system());
            let driver = async {
                let connect_cli = || async {
                    let (read, write) = dialer
                        .connect()
                        .await
                        .expect("invariant: the engine listens")
                        .split();
                    let mut rpc = RpcClient {
                        reader: BufReader::new(read),
                        writer: write,
                        next_id: 1,
                    };
                    let hello = rpc
                        .call(
                            HELLO,
                            serde_json::to_value(
                                Hello::needing(Product::Collie)
                                    .token(APPROVAL_DAEMON_TOKEN)
                                    .surface(Surface::Cli)
                                    .params(),
                            )
                            .unwrap(),
                        )
                        .await;
                    assert!(hello.get("result").is_some(), "hello: {hello}");
                    rpc
                };
                let recipe_rpc = connect_cli().await;
                let person_rpc = connect_cli().await;
                tokio::time::timeout(Duration::from_secs(90), work(recipe_rpc, person_rpc))
                    .await
                    .expect("real browser approval phase timed out");
                shutdown_driver.cancel();
            };
            let options = DaemonOptions {
                token: APPROVAL_DAEMON_TOKEN.to_owned(),
                endpoint: DaemonEndpoint::Unix(socket),
                pid: 1,
                idle_timeout: Duration::from_secs(60),
                keep_alive: false,
                holds: Holds::new(),
                succession: Arc::new(NoHandover),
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
            let (ended, ()) = tokio::join!(eng.run_daemon(listener, deps, options), driver);
            assert!(
                matches!(ended, DaemonEnd::Drained | DaemonEnd::Idle),
                "daemon ended unexpectedly: {ended:?}"
            );
        });
    };

    let sid_holder = Arc::new(Mutex::new(String::new()));

    // Phase 1: Start Recipe run, open profile_directory Session bound to `navigation.test`
    // (approving open), confirm allowed URL succeeds, pause cleanly.
    {
        let settings_p1 = settings.clone();
        let manifest_p1 = manifest.clone();
        let profile_path_p1 = profile_path.clone();
        let allowed_p1 = allowed_url.clone();
        let sid_out = Arc::clone(&sid_holder);
        run_dual_phase(Box::new(move |mut recipe, mut person| {
            Box::pin(async move {
                let started = recipe
                    .call(
                        "run.start",
                        json!({
                            "run_id": run_id,
                            "recipe": manifest_p1,
                            "settings": settings_p1,
                        }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "run.start: {started}");

                let (opened, open_approval) = tokio::join!(
                    recipe.call(
                        "run.new_session",
                        json!({
                            "run_id": run_id,
                            "source": {
                                "kind": "profile_directory",
                                "path": profile_path_p1,
                                "browser": "chromium",
                                "domains": ["navigation.test"],
                            }
                        }),
                    ),
                    approve_next_pending(&mut person, "import_login", "approve"),
                );
                assert_eq!(open_approval["kind"], json!("human_pause"));
                assert_eq!(open_approval["details"]["action"], json!("import_login"));
                assert!(opened.get("result").is_some(), "run.new_session: {opened}");
                let sid = opened["result"]["session_id"].as_str().unwrap().to_owned();
                *sid_out.lock().unwrap() = sid.clone();

                let pid = recipe
                    .call("session.new_page", json!({ "session_id": sid }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let went = recipe
                    .call("page.goto", json!({ "page_id": pid, "url": allowed_p1 }))
                    .await;
                assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");

                let paused = recipe.call("run.pause", json!({ "run_id": run_id })).await;
                assert!(paused.get("result").is_some(), "run.pause: {paused}");
                recipe.close().await;
                person.close().await;
            })
        }));
    }

    let sid = sid_holder.lock().unwrap().clone();

    // Phase 2: Fresh engine resumes, opens page on reopened Session, navigates to unlisted
    // `1.access.test` -> must raise a `human_pause` approval (NOT immediate
    // `domain_not_allowed`), approve, widen `source_domains`, and persist across restart.
    {
        let settings_p2 = settings.clone();
        let unlisted_p2 = unlisted_url.clone();
        let sid_p2 = sid.clone();
        run_dual_phase(Box::new(move |mut recipe, mut person| {
            Box::pin(async move {
                let resumed = recipe
                    .call(
                        "run.resume",
                        json!({ "run_id": run_id, "settings": settings_p2 }),
                    )
                    .await;
                assert!(resumed.get("result").is_some(), "run.resume p2: {resumed}");

                let page = recipe
                    .call("session.new_page", json!({ "session_id": sid_p2 }))
                    .await;
                assert!(page.get("result").is_some(), "session.new_page p2: {page}");
                let pid = page["result"]["page_id"].as_str().unwrap().to_owned();

                let (went, nav_approval) = tokio::join!(
                    recipe.call("page.goto", json!({ "page_id": pid, "url": unlisted_p2 })),
                    approve_next_pending(&mut person, "navigate_unlisted_domain", "add_domain"),
                );
                assert_eq!(
                    nav_approval["kind"],
                    json!("human_pause"),
                    "resumed Recipe bound Session must raise human_pause approval: {nav_approval}"
                );
                assert_eq!(
                    nav_approval["details"]["action"],
                    json!("navigate_unlisted_domain"),
                    "approval must be for unlisted domain navigation: {nav_approval}"
                );
                assert_eq!(
                    nav_approval["details"]["target_domain"],
                    json!("access.test"),
                    "approval must name unlisted domain: {nav_approval}"
                );
                assert_eq!(
                    went["result"]["response"]["status"],
                    json!(200),
                    "approved unlisted navigation must succeed instead of domain_not_allowed: {went}"
                );

                let paused = recipe.call("run.pause", json!({ "run_id": run_id })).await;
                assert!(paused.get("result").is_some(), "run.pause p2: {paused}");
                recipe.close().await;
                person.close().await;
            })
        }));
    }

    // Phase 3: 2nd fresh engine resumes; previously approved `access.test` must now be
    // persisted in `page_sessions.source` and succeed without another approval pause.
    {
        let settings_p3 = settings;
        let unlisted_p3 = unlisted_url;
        let sid_p3 = sid;
        run_dual_phase(Box::new(move |mut recipe, mut person| {
            Box::pin(async move {
                let resumed = recipe
                    .call(
                        "run.resume",
                        json!({ "run_id": run_id, "settings": settings_p3 }),
                    )
                    .await;
                assert!(resumed.get("result").is_some(), "run.resume p3: {resumed}");

                let page = recipe
                    .call("session.new_page", json!({ "session_id": sid_p3 }))
                    .await;
                assert!(page.get("result").is_some(), "session.new_page p3: {page}");
                let pid = page["result"]["page_id"].as_str().unwrap().to_owned();

                // No concurrent approver: must succeed directly because `access.test` persisted.
                let went = recipe
                    .call("page.goto", json!({ "page_id": pid, "url": unlisted_p3 }))
                    .await;
                assert_eq!(
                    went["result"]["response"]["status"],
                    json!(200),
                    "widened domain must persist across 2nd restart without re-prompting: {went}"
                );

                let listed = person.call("needs_you.list", json!({})).await;
                assert_eq!(
                    listed["result"]["items"].as_array().map(Vec::len),
                    Some(0),
                    "no pending approval should exist after widened domain persisted: {listed}"
                );

                let finished = recipe.call("run.finish", json!({ "run_id": run_id })).await;
                assert!(finished.get("result").is_some(), "run.finish: {finished}");
                recipe.close().await;
                person.close().await;
            })
        }));
    }
}

/// Real Chromium `profile_directory` Session persists its descriptor in
/// `page_sessions.source`, reopens in place on `run.resume` (preserving
/// on-disk profile `localStorage` and `Preferences` locale), and fails closed
/// without launching an empty browser when the Profile directory is locked or
/// deleted before restart (#4748, #4784).
#[test]
fn resumed_profile_directory_session_reopens_in_place_and_fails_closed_when_unavailable() {
    use std::time::Duration;

    use goodfetch_engine::{Channel, Composition, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_recording_gate::RecordingGate;
    use goodfetch_test_client::Hello;
    use goodfetch_test_support::{ProvingGround, browser_cache};

    use crate::handler_page::{
        NoBlocks, dependencies as pg_dependencies, pins, proving_ground_settings,
    };

    type PhaseWork = Box<
        dyn FnOnce(RpcClient) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'static>>,
    >;

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 4788).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let profile_dir = tempfile::tempdir().expect("temp profile dir");
    let profile_path = profile_dir.path().to_path_buf();
    std::fs::create_dir_all(profile_path.join("Default")).expect("Default profile subdir");
    std::fs::write(
        profile_path.join("Default").join("Preferences"),
        r#"{"intl":{"accept_languages":"fr-FR,en-US"}}"#,
    )
    .expect("Preferences file");
    let profile_path_str = profile_path.display().to_string();

    let base_settings = serde_json::Map::from_iter([(
        "session".to_owned(),
        json!({ "recovery": { "human_pause": false } }),
    )]);
    let settings = proving_ground_settings(&proving_ground, base_settings);
    let target_url = proving_ground.url("1.navigation.test", "/");
    let run_id = "run-profile-directory-reopen";

    let run_real_phase = |work: PhaseWork| {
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
        let rt = live_runtime();
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let deps = pg_dependencies(env.home(), &cache, Clock::system());
            let driver = async {
                let (read, write) = dialer
                    .connect()
                    .await
                    .expect("invariant: the engine listens")
                    .split();
                let mut rpc = RpcClient {
                    reader: BufReader::new(read),
                    writer: write,
                    next_id: 1,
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
                tokio::time::timeout(Duration::from_secs(90), work(rpc))
                    .await
                    .expect("real browser profile_directory phase timed out");
            };
            let (ended, ()) =
                tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
            assert!(ended.is_ok(), "engine exited with error: {ended:?}");
        });
    };

    let sid_holder = Arc::new(Mutex::new(String::new()));

    // Phase 1: open `profile_directory` Session, persist a marker in the
    // on-disk profile's `localStorage`, and pause cleanly.
    {
        let settings_p1 = settings.clone();
        let profile_path_p1 = profile_path_str.clone();
        let target_p1 = target_url.clone();
        let sid_out = Arc::clone(&sid_holder);
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                let started = rpc
                    .call(
                        "run.start",
                        json!({ "run_id": run_id, "settings": settings_p1 }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "run.start: {started}");

                let opened = rpc
                    .call(
                        "run.new_session",
                        json!({
                            "run_id": run_id,
                            "source": {
                                "kind": "profile_directory",
                                "path": profile_path_p1,
                                "browser": "chromium",
                                "chromium_profile": "Default",
                                "domains": ["navigation.test"],
                            }
                        }),
                    )
                    .await;
                assert!(opened.get("result").is_some(), "run.new_session: {opened}");
                let sid = opened["result"]["session_id"].as_str().unwrap().to_owned();
                *sid_out.lock().unwrap() = sid.clone();

                let pid = rpc
                    .call("session.new_page", json!({ "session_id": sid }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let went = rpc
                    .call("page.goto", json!({ "page_id": pid, "url": target_p1 }))
                    .await;
                assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
                let wrote = rpc
                    .call(
                        "page.evaluate",
                        json!({
                            "page_id": pid,
                            "function": "() => { localStorage.setItem('profile_marker', 'disk-v1'); return navigator.language; }"
                        }),
                    )
                    .await;
                assert_eq!(wrote["result"]["value"], json!("fr-FR"), "{wrote}");

                let paused = rpc.call("run.pause", json!({ "run_id": run_id })).await;
                assert!(paused.get("result").is_some(), "run.pause: {paused}");
                rpc.close().await;
            })
        }));
    }

    let sid = sid_holder.lock().unwrap().clone();

    // Phase 2: fresh engine resumes -> must reopen in place on `profile_dir`,
    // retaining `disk-v1` (which is NOT in `page_sessions.state`) and `fr-FR`.
    {
        let settings_p2 = settings.clone();
        let target_p2 = target_url.clone();
        let sid_p2 = sid.clone();
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                let resumed = rpc
                    .call(
                        "run.resume",
                        json!({ "run_id": run_id, "settings": settings_p2 }),
                    )
                    .await;
                assert!(resumed.get("result").is_some(), "run.resume p2: {resumed}");

                let pid = rpc
                    .call("session.new_page", json!({ "session_id": sid_p2 }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let went = rpc
                    .call("page.goto", json!({ "page_id": pid, "url": target_p2 }))
                    .await;
                assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
                let read = rpc
                    .call(
                        "page.evaluate",
                        json!({
                            "page_id": pid,
                            "function": "() => ({ lang: navigator.language, marker: localStorage.getItem('profile_marker') })"
                        }),
                    )
                    .await;
                assert_eq!(
                    read["result"]["value"]["lang"],
                    json!("fr-FR"),
                    "resumed profile_directory Session must preserve profile locale: {read}"
                );
                assert_eq!(
                    read["result"]["value"]["marker"],
                    json!("disk-v1"),
                    "resumed profile_directory Session must reopen on-disk profile rather than an empty browser: {read}"
                );

                let paused = rpc.call("run.pause", json!({ "run_id": run_id })).await;
                assert!(paused.get("result").is_some(), "run.pause p2: {paused}");
                rpc.close().await;
            })
        }));
    }

    // Phase 3: simulate active lock file -> resume must record `reopen_failed`
    // and refuse `new_page`, `get_cookies`, and `add_cookies` without launching.
    let lock_path = profile_path.join("SingletonLock");
    std::fs::write(&lock_path, b"locked").expect("write SingletonLock");
    {
        let settings_p3 = settings.clone();
        let sid_p3 = sid.clone();
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                let resumed = rpc
                    .call(
                        "run.resume",
                        json!({ "run_id": run_id, "settings": settings_p3 }),
                    )
                    .await;
                assert!(resumed.get("result").is_some(), "run.resume p3: {resumed}");

                let page = rpc
                    .call("session.new_page", json!({ "session_id": sid_p3 }))
                    .await;
                assert_eq!(
                    page["error"]["data"]["code"],
                    json!("profile_directory_in_use"),
                    "locked profile_directory must fail closed on new_page: {page}"
                );
                let get_c = rpc
                    .call("session.cookies", json!({ "session_id": sid_p3 }))
                    .await;
                assert_eq!(
                    get_c["error"]["data"]["code"],
                    json!("profile_directory_in_use"),
                    "locked profile_directory must fail closed on session.cookies: {get_c}"
                );
                let add_c = rpc
                    .call(
                        "session.add_cookies",
                        json!({
                            "session_id": sid_p3,
                            "cookies": [{
                                "name": "blocked",
                                "value": "1",
                                "domain": "navigation.test",
                                "path": "/"
                            }]
                        }),
                    )
                    .await;
                assert_eq!(
                    add_c["error"]["data"]["code"],
                    json!("profile_directory_in_use"),
                    "locked profile_directory must fail closed on add_cookies: {add_c}"
                );

                let paused = rpc.call("run.pause", json!({ "run_id": run_id })).await;
                assert!(paused.get("result").is_some(), "run.pause p3: {paused}");
                rpc.close().await;
            })
        }));
    }

    // Phase 4: remove profile directory -> resume must fail closed with
    // `invalid_params` and refuse all operations without launching an empty browser.
    std::fs::remove_dir_all(&profile_path).expect("remove profile_dir");
    {
        let settings_p4 = settings;
        let sid_p4 = sid;
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                let resumed = rpc
                    .call(
                        "run.resume",
                        json!({ "run_id": run_id, "settings": settings_p4 }),
                    )
                    .await;
                assert!(resumed.get("result").is_some(), "run.resume p4: {resumed}");

                let page = rpc
                    .call("session.new_page", json!({ "session_id": sid_p4 }))
                    .await;
                assert_eq!(
                    page["error"]["code"],
                    json!(-32602),
                    "missing profile_directory must fail closed with InvalidParams on new_page: {page}"
                );
                let get_c = rpc
                    .call("session.cookies", json!({ "session_id": sid_p4 }))
                    .await;
                assert_eq!(
                    get_c["error"]["code"],
                    json!(-32602),
                    "missing profile_directory must fail closed on session.cookies: {get_c}"
                );

                let finished = rpc.call("run.finish", json!({ "run_id": run_id })).await;
                assert!(finished.get("result").is_some(), "run.finish: {finished}");
                rpc.close().await;
            })
        }));
    }
}

/// Real-browser test: an in-page cross-origin transition `A -> B` followed
/// directly by `session.save_identity` or `session.add_cookies` must capture
/// departed origin `A`'s fresh `localStorage` instead of dropping it (#4784, #4785).
#[test]
fn departed_origin_local_storage_captured_on_direct_save_identity_and_add_cookies() {
    use std::time::Duration;

    use goodfetch_engine::{Channel, Composition, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
    use goodfetch_recording_gate::RecordingGate;
    use goodfetch_test_client::Hello;
    use goodfetch_test_support::{ProvingGround, browser_cache};

    use crate::handler_page::{
        NoBlocks, dependencies as pg_dependencies, pins, proving_ground_settings,
    };

    type RealPhaseWork = Box<
        dyn FnOnce(RpcClient) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + 'static>>,
    >;

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 47840).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let settings = proving_ground_settings(&proving_ground, serde_json::Map::new());
    let origin_a = proving_ground.url("1.navigation.test", "/");
    let origin_b = proving_ground.url("2.navigation.test", "/");
    let run_id = "run-departed-direct-save-cookies";
    let saved_name = "departed-direct-save";

    let run_real_phase = |work: RealPhaseWork| {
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
        let rt = live_runtime();
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let deps = pg_dependencies(env.home(), &cache, Clock::system());
            let driver = async {
                let (read, write) = dialer
                    .connect()
                    .await
                    .expect("invariant: the engine listens")
                    .split();
                let mut rpc = RpcClient {
                    reader: BufReader::new(read),
                    writer: write,
                    next_id: 1,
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
                tokio::time::timeout(Duration::from_secs(90), work(rpc))
                    .await
                    .expect("real browser phase timed out");
            };
            let (ended, ()) =
                tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
            assert!(ended.is_ok(), "engine exited with error: {ended:?}");
        });
    };

    let sid_holder = Arc::new(Mutex::new(String::new()));

    // Phase 1: A -> in-page jump to B -> direct `session.save_identity`, then
    // back to A -> in-page jump to B -> direct `session.add_cookies` -> pause.
    {
        let settings_p1 = settings.clone();
        let first_origin = origin_a.clone();
        let second_origin = origin_b.clone();
        let sid_out = Arc::clone(&sid_holder);
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                let started = rpc
                    .call(
                        "run.start",
                        json!({ "run_id": run_id, "settings": settings_p1 }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "run.start: {started}");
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

                let g1 = rpc
                    .call("page.goto", json!({ "page_id": pid, "url": first_origin }))
                    .await;
                assert!(g1.get("result").is_some(), "goto A: {g1}");

                // Mutate A and navigate in-page to B without calling `page.goto`.
                let nav_script = format!(
                    "() => {{ localStorage.setItem('k1', 'v2-before-save'); window.location.href = {}; return true; }}",
                    serde_json::to_string(&second_origin).unwrap()
                );
                let _ = rpc
                    .call(
                        "page.evaluate",
                        json!({ "page_id": pid, "function": nav_script }),
                    )
                    .await;
                let mut last_host = Value::Null;
                let settled = tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        let host = rpc
                            .call(
                                "page.evaluate",
                                json!({ "page_id": pid, "function": "() => location.hostname" }),
                            )
                            .await;
                        if host.pointer("/result/value") == Some(&json!("2.navigation.test")) {
                            break;
                        }
                        last_host = host;
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await;
                assert!(
                    settled.is_ok(),
                    "in-page navigation A -> B did not settle on 2.navigation.test (last response: {last_host})"
                );

                // Call `session.save_identity` directly while `last_origin` is still A.
                let saved = rpc
                    .call(
                        "session.save_identity",
                        json!({ "session_id": sid, "name": saved_name }),
                    )
                    .await;
                assert!(saved.get("result").is_some(), "save_identity: {saved}");

                // Return to A, mutate again, jump in-page to B, then call `session.add_cookies` directly.
                let g2 = rpc
                    .call("page.goto", json!({ "page_id": pid, "url": first_origin }))
                    .await;
                assert!(g2.get("result").is_some(), "goto A second time: {g2}");
                let nav_script2 = format!(
                    "() => {{ localStorage.setItem('k1', 'v3-before-add-cookies'); window.location.href = {}; return true; }}",
                    serde_json::to_string(&second_origin).unwrap()
                );
                let _ = rpc
                    .call(
                        "page.evaluate",
                        json!({ "page_id": pid, "function": nav_script2 }),
                    )
                    .await;
                let mut last_host = Value::Null;
                let settled = tokio::time::timeout(Duration::from_secs(20), async {
                    loop {
                        let host = rpc
                            .call(
                                "page.evaluate",
                                json!({ "page_id": pid, "function": "() => location.hostname" }),
                            )
                            .await;
                        if host.pointer("/result/value") == Some(&json!("2.navigation.test")) {
                            break;
                        }
                        last_host = host;
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await;
                assert!(
                    settled.is_ok(),
                    "second in-page navigation A -> B did not settle on 2.navigation.test (last response: {last_host})"
                );

                let added = rpc
                    .call(
                        "session.add_cookies",
                        json!({
                            "session_id": sid,
                            "cookies": [{
                                "name": "direct_cookie",
                                "value": "1",
                                "domain": "2.navigation.test",
                                "path": "/"
                            }]
                        }),
                    )
                    .await;
                assert!(added.get("result").is_some(), "add_cookies: {added}");

                let paused = rpc.call("run.pause", json!({ "run_id": run_id })).await;
                assert!(paused.get("result").is_some(), "run.pause: {paused}");
                rpc.close().await;
            })
        }));
    }

    // Phase 2: Fresh engine resumes `sid` (must have `v3-before-add-cookies`) and
    // opens a Session from Saved identity `departed-direct-save` (must have `v2-before-save`).
    let sid = sid_holder.lock().unwrap().clone();
    {
        let settings_p2 = settings;
        let origin_a_p2 = origin_a;
        run_real_phase(Box::new(move |mut rpc| {
            Box::pin(async move {
                let resumed = rpc
                    .call(
                        "run.resume",
                        json!({ "run_id": run_id, "settings": settings_p2 }),
                    )
                    .await;
                assert!(resumed.get("result").is_some(), "run.resume: {resumed}");

                let pid = rpc
                    .call("session.new_page", json!({ "session_id": sid }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let g = rpc
                    .call("page.goto", json!({ "page_id": pid, "url": origin_a_p2 }))
                    .await;
                assert!(g.get("result").is_some(), "resumed goto A: {g}");
                let read_resumed = rpc
                    .call(
                        "page.evaluate",
                        json!({ "page_id": pid, "function": "() => localStorage.getItem('k1')" }),
                    )
                    .await;
                assert_eq!(
                    read_resumed["result"]["value"],
                    json!("v3-before-add-cookies"),
                    "direct add_cookies after A -> B must capture departed A localStorage: {read_resumed}"
                );

                let sid_saved = rpc
                    .call(
                        "run.new_session",
                        json!({
                            "run_id": run_id,
                            "source": { "kind": "saved_identity", "name": saved_name }
                        }),
                    )
                    .await["result"]["session_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let pid_saved = rpc
                    .call("session.new_page", json!({ "session_id": sid_saved }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let g_saved = rpc
                    .call(
                        "page.goto",
                        json!({ "page_id": pid_saved, "url": origin_a_p2 }),
                    )
                    .await;
                assert!(g_saved.get("result").is_some(), "saved goto A: {g_saved}");
                let read_saved = rpc
                    .call(
                        "page.evaluate",
                        json!({ "page_id": pid_saved, "function": "() => localStorage.getItem('k1')" }),
                    )
                    .await;
                assert_eq!(
                    read_saved["result"]["value"],
                    json!("v2-before-save"),
                    "direct save_identity after A -> B must capture departed A localStorage: {read_saved}"
                );

                let finished = rpc.call("run.finish", json!({ "run_id": run_id })).await;
                assert!(finished.get("result").is_some(), "run.finish: {finished}");
                rpc.close().await;
            })
        }));
    }
}
