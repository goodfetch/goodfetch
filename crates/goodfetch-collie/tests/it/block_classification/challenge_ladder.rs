//! Integration tests for the Challenge ladder on Collie's browser page path
//! (ADRs 0035, 0047, 0079, 0080, 0088, 0092, 0093 and 0128; spec #599,
//! ticket #1058):
//! - an invisible challenge clears within `timeout.challenge_wait` with no
//!   solve and the page passes;
//! - an uncleared Challenge raises `challenge_unsolved` carrying
//!   `block_cause`, `url`, `status` and `steps`, and keeps the Session open;
//! - `timeout.challenge` bounds the ladder; `timeout.navigation` does not
//!   expire while the ladder runs;
//! - the Run trace (`trace/provenance.jsonl`) holds every ladder step;
//! - cancelling a call under the ladder ends `cancelled` and returns
//!   `call_cancelled`;
//! - `timeout.challenge_wait` and `timeout.challenge` validate and override
//!   per Session.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests read Run trace files, start a real Collie Daemon, and poll on the test thread, never an async worker (ADR 0060)"
)]

use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, DaemonEndpoint, ProvingGround, RuntimeFile, TestEnv, browser_cache, cli,
};
use serde_json::{Map, Value, json};

use crate::COLLIE;
use crate::daemon::{StopsTheDaemon, runtime_file};
use crate::page::{opened, started_with};
use goodfetch_test_client::Attached;

const SEED: u64 = 1058;

/// Starts `page.goto` to an interstitial challenge URL and deterministically
/// waits until the interstitial document has loaded and the Challenge ladder is
/// waiting (ADR 0064): subscribes to `page.on` (`load`) before sending
/// `page.goto` so slow Chromium startup or navigation latency on arm64 cannot
/// race a blind sleep, cancels the listener once `page.load` arrives, and
/// verifies the engine stays quiet in step 2 (`waiting`).
fn start_goto_into_ladder(
    engine: &mut Attached,
    page: &goodfetch_protocol::page::PageId,
    url: &str,
    goto_id: i64,
) {
    const LOAD_LISTENER_ID: i64 = 90;
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": LOAD_LISTENER_ID,
        "method": "page.on",
        "params": { "page_id": page, "event": "load" },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": LOAD_LISTENER_ID, "credits": 8 },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": goto_id,
        "method": "page.goto",
        "params": { "page_id": page, "url": url },
    }));
    loop {
        let msg = engine
            .next()
            .expect("engine emits page.load while entering challenge ladder");
        assert_ne!(
            msg["id"],
            json!(goto_id),
            "page.goto ended before entering challenge ladder: {msg}"
        );
        if msg["method"] == json!("$/events")
            && msg["params"]["id"] == json!(LOAD_LISTENER_ID)
            && msg["params"]["events"]
                .as_array()
                .is_some_and(|events| events.iter().any(|ev| ev["event"] == json!("page.load")))
        {
            break;
        }
    }
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": LOAD_LISTENER_ID },
    }));
    loop {
        let msg = engine
            .next()
            .expect("engine replies to cancelled page.on listener");
        assert_ne!(
            msg["id"],
            json!(goto_id),
            "page.goto ended while cancelling page.on listener: {msg}"
        );
        if msg["id"] == json!(LOAD_LISTENER_ID) {
            break;
        }
    }
    assert!(
        engine.is_quiet_for(Duration::from_millis(250)),
        "ladder should be waiting quietly on the challenge page after load"
    );
}

/// Reads all `challenge_ladder` Provenance entries written to `run_id`'s Run trace.
pub(super) fn ladder_trace_entries(env: &TestEnv, run_id: &str) -> Vec<Value> {
    let path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["action"] == json!("challenge_ladder"))
        .collect()
}

/// An invisible challenge (`1.protection.test/articles`, whose inline script
/// computes the clearance cookie and reloads the page) clears within
/// `timeout.challenge_wait` with no solver and returns HTTP 200, recording the
/// passed `timed_wait` step in the Run trace.
///
/// Covers: `story:8-66`, `story:8-68`, `story:8-95`
#[test]
fn invisible_challenge_clears_within_challenge_wait_with_no_solve() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
        ),
    ]);
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "inv-clear",
        &settings,
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "inv-clear" }))).page_id;
    let url = proving_ground.url("1.protection.test", "/articles");
    let went = engine.ask(3, "page.goto", &json!({ "page_id": page, "url": url }));
    assert_eq!(
        went["result"]["response"]["status"],
        json!(200),
        "invisible challenge should clear to 200 OK: {went}"
    );
    let title = engine.ask(
        4,
        "page.evaluate",
        &json!({ "page_id": page, "function": "() => document.title" }),
    );
    assert_eq!(title["result"]["value"], json!("Articles"), "{title}");

    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "inv-clear" }));
    let _ = engine.finish();

    let trace = ladder_trace_entries(&env, "inv-clear");
    assert!(
        trace.iter().any(|entry| {
            entry["step"] == json!("timed_wait")
                && entry["outcome"] == json!("passed")
                && entry["state"] == json!("passed")
        }),
        "expected passed timed_wait entry in Run trace, got: {trace:?}"
    );
}

/// A Challenge nothing clears raises `challenge_unsolved` carrying
/// `block_cause`, `url`, `status` and `steps` with each step's outcome and why
/// it ended, records the step in the Run trace, and keeps the Session open.
///
/// Covers: `story:8-74`, `story:8-75`, `story:8-95`, `error:challenge_unsolved`
#[test]
fn uncleared_challenge_raises_challenge_unsolved_with_steps_and_keeps_session_open() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 150, "challenge": 5_000 }),
        ),
    ]);
    let mut engine = started_with(&env, &cache, &proving_ground, "unsolved", &settings, |_| {});
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "unsolved" }))).page_id;
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");
    let reply = engine.ask(3, "page.goto", &json!({ "page_id": page, "url": url }));

    let data = &reply["error"]["data"];
    assert_eq!(data["code"], json!("challenge_unsolved"), "{reply}");
    assert_eq!(data["block_cause"], json!("challenge"), "{reply}");
    assert_eq!(data["url"], json!(url), "{reply}");
    assert_eq!(data["status"], json!(403), "{reply}");
    let steps = data["steps"]
        .as_array()
        .expect("challenge_unsolved carries steps");
    assert!(
        steps.iter().any(|step| {
            step["step"] == json!("timed_wait")
                && step["outcome"] == json!("timed_out")
                && step["reason"] == json!("timeout.challenge_wait")
        }),
        "expected timed_wait timed_out step in {steps:?}"
    );

    // Session and page stay open after `challenge_unsolved`.
    let version_url = proving_ground.url("5.access.test", "/version");
    let after = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page, "url": version_url }),
    );
    assert_eq!(
        after["result"]["response"]["status"],
        json!(200),
        "Session must remain open after challenge_unsolved: {after}"
    );

    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "unsolved" }));
    let _ = engine.finish();

    let trace = ladder_trace_entries(&env, "unsolved");
    assert!(
        trace.iter().any(|entry| {
            entry["step"] == json!("timed_wait")
                && entry["outcome"] == json!("timed_out")
                && entry["reason"] == json!("timeout.challenge_wait")
        }),
        "expected timed_wait entry in Run trace, got: {trace:?}"
    );
}

/// `timeout.navigation` does not expire while the Challenge ladder runs, and
/// `timeout.challenge` bounds the whole ladder.
///
/// Covers: `story:8-77`
#[test]
fn challenge_timeout_bounds_the_ladder_without_expiring_navigation_timeout() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    // 1. Keep Run-level `timeout.navigation` generous (15 s) so cold browser
    // launch and `run.new_page` (`page_open_deadline`) do not race a short
    // deadline on slower runners, then pass per-call `timeout` (2500 ms, which
    // overrides `timeout.navigation` for `page.goto`) strictly shorter than
    // `timeout.challenge_wait` (4000 ms): once the page is warm, the ladder
    // completes its timed wait and raises `challenge_unsolved` (not
    // `deadline_exceeded` on `timeout.navigation`).
    let nav_short = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({
                "navigation": 15_000,
                "challenge_wait": 4_000,
                "challenge": 10_000,
            }),
        ),
    ]);
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "nav-excl",
        &nav_short,
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "nav-excl" }))).page_id;
    // Warm the browser/page first with a generous per-call timeout so initial
    // process startup does not race the 2500 ms navigation deadline below.
    let warm_url = proving_ground.url("5.access.test", "/version");
    let warmed = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": warm_url, "timeout": 15_000 }),
    );
    assert_eq!(
        warmed["result"]["response"]["status"],
        json!(200),
        "warm navigation failed: {warmed}"
    );
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");
    // Pass per-call `timeout` (2500 ms) strictly shorter than `timeout.challenge_wait` (4000 ms).
    let reply = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page, "url": url, "timeout": 2_500 }),
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "expected challenge_unsolved rather than navigation deadline_exceeded: {reply}"
    );
    let _ = engine.ask(5, "run.finish", &json!({ "run_id": "nav-excl" }));
    let _ = engine.finish();

    // 2. `timeout.challenge` (150 ms) shorter than `timeout.challenge_wait`
    // (5000 ms): the whole-ladder deadline fires first with `timeout.challenge`.
    let ladder_short = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 5_000, "challenge": 150 }),
        ),
    ]);
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "ladder-cap",
        &ladder_short,
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "ladder-cap" }))).page_id;
    let reply = engine.ask(3, "page.goto", &json!({ "page_id": page, "url": url }));
    let data = &reply["error"]["data"];
    assert_eq!(data["code"], json!("challenge_unsolved"), "{reply}");
    let steps = data["steps"].as_array().expect("steps present");
    assert!(
        steps.iter().any(|step| {
            step["step"] == json!("timed_wait")
                && step["outcome"] == json!("timed_out")
                && step["reason"] == json!("timeout.challenge")
        }),
        "expected timeout.challenge reason in {steps:?}"
    );
    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "ladder-cap" }));
    let _ = engine.finish();
}

/// Cancelling a navigation call while the Challenge ladder is running returns
/// `call_cancelled` and records `cancelled` in the Run trace.
///
/// Covers: `story:8-95`
#[test]
fn cancelling_call_under_ladder_returns_call_cancelled_and_records_trace() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 15_000, "challenge": 60_000 }),
        ),
    ]);
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "cancel-lad",
        &settings,
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "cancel-lad" }))).page_id;
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");

    // Start `page.goto` without blocking for its answer so we can cancel it
    // while step 2 (`waiting`) is active.
    start_goto_into_ladder(&mut engine, &page, &url, 3);
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": 3 },
    }));
    let reply = engine.next().expect("engine replies to cancelled goto");
    assert_eq!(reply["id"], json!(3), "{reply}");
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "expected call_cancelled when cancelling under ladder: {reply}"
    );

    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "cancel-lad" }));
    let _ = engine.finish();

    let trace = ladder_trace_entries(&env, "cancel-lad");
    assert!(
        trace.iter().any(|entry| {
            entry["state"] == json!("cancelled") && entry["outcome"] == json!("cancelled")
        }),
        "expected cancelled entry in Run trace, got: {trace:?}"
    );
}

/// Settings validation and per-Session overrides for `timeout.challenge_wait`
/// and `timeout.challenge`.
///
/// Covers: `story:8-77`, `setting:timeout.challenge_wait`, `setting:timeout.challenge`
#[test]
fn challenge_timeout_settings_validate_and_override_per_session() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    // Run-level long wait overridden by a short Session-level wait.
    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 15_000, "challenge": 60_000 }),
        ),
    ]);
    let mut engine = started_with(&env, &cache, &proving_ground, "sess-to", &settings, |_| {});

    // `null` (not clearable) and negative durations are refused with `setting_invalid`.
    let null_wait = engine.ask(
        2,
        "run.new_session",
        &json!({
            "run_id": "sess-to",
            "settings": { "timeout": { "challenge_wait": null } },
        }),
    );
    assert_eq!(
        null_wait["error"]["data"]["code"],
        json!("setting_invalid"),
        "{null_wait}"
    );
    assert_eq!(
        null_wait["error"]["data"]["key"],
        json!("timeout.challenge_wait"),
        "{null_wait}"
    );

    let neg_ladder = engine.ask(
        3,
        "run.new_session",
        &json!({
            "run_id": "sess-to",
            "settings": { "timeout": { "challenge": -1 } },
        }),
    );
    assert_eq!(
        neg_ladder["error"]["data"]["code"],
        json!("setting_invalid"),
        "{neg_ladder}"
    );
    assert_eq!(
        neg_ladder["error"]["data"]["key"],
        json!("timeout.challenge"),
        "{neg_ladder}"
    );

    // Session overrides Run's 15 s wait down to 120 ms.
    let session = engine.ask(
        4,
        "run.new_session",
        &json!({
            "run_id": "sess-to",
            "settings": { "timeout": { "challenge_wait": 120 } },
        }),
    );
    let session_id = session["result"]["session_id"]
        .as_str()
        .expect("session opened");
    let page =
        opened(&engine.ask(5, "session.new_page", &json!({ "session_id": session_id }))).page_id;
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");
    let reply = engine.ask(6, "page.goto", &json!({ "page_id": page, "url": url }));
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply}"
    );
    let _ = engine.ask(7, "run.finish", &json!({ "run_id": "sess-to" }));
    let _ = engine.finish();
}

/// Starts a real Collie Daemon in `env` with `cache` and `proving_ground`
/// reaching configuration, and returns its endpoint and bearer token (Live view
/// is enabled by default on a Daemon, so it serves as a configured human
/// channel for #1067).
pub(super) fn start_daemon<'a>(
    env: &'a TestEnv,
    cache: &Path,
    proving_ground: &ProvingGround,
) -> (StopsTheDaemon<'a>, DaemonEndpoint, String) {
    env.user_configuration(&proving_ground.description().reaching());
    let stops = StopsTheDaemon::of(env, COLLIE);
    let output = cli(env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, cache)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(
        output.exit,
        Some(0),
        "stdout: {}\nstderr: {}",
        output.stdout,
        output.stderr
    );
    let found = RuntimeFile::read(&runtime_file(env)).unwrap();
    (stops, found.endpoint, found.token)
}

/// Polls `needs_you.list` on a person's `DaemonClient` until a `human_pause`
/// item matching `predicate` appears.
pub(super) fn wait_for_human_pause_item(
    person: &mut DaemonClient,
    next_id: &mut i64,
    label: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let start = Instant::now();
    let mut last = Value::Null;
    while start.elapsed() < Duration::from_secs(30) {
        *next_id += 1;
        let listed = person.call(
            *next_id,
            "needs_you.list",
            &json!({ "kinds": ["human_pause"] }),
        );
        last = listed.clone();
        if let Some(items) = listed["result"]["items"].as_array()
            && let Some(found) = items.iter().find(|item| predicate(item))
        {
            return found.clone();
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for human_pause item ({label}); last list: {last}");
}

/// Solves `3.protection.test/turnstile` directly against the Proving ground
/// HTTP address (simulating a person completing the Turnstile widget in the
/// paused browser) and returns the `turnstile` cookie value issued by the
/// Proving ground.
fn solve_proving_ground_turnstile(proving_ground: &ProvingGround) -> String {
    use sha2::{Digest as _, Sha256};

    let addr = proving_ground.address();
    let html = ureq::get(format!("http://{addr}/turnstile"))
        .header("Host", "3.protection.test")
        .call()
        .expect("GET /turnstile succeeds")
        .body_mut()
        .read_to_string()
        .expect("GET /turnstile body is UTF-8");
    let marker = "data-sitekey=\"";
    let start = html.find(marker).expect("turnstile sitekey present") + marker.len();
    let end = html[start..].find('"').expect("sitekey quote closes") + start;
    let site_key = &html[start..end];

    let mut digest = Sha256::new();
    for part in [
        SEED.to_string().as_str(),
        site_key,
        "3.protection.test",
        "/turnstile",
        "1",
    ] {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    let mac = data_encoding::HEXLOWER.encode(&digest.finalize());
    let token = format!("0.{:016x}.{mac}", 1_u64);

    let reply = ureq::post(format!("http://{addr}/turnstile"))
        .header("Host", "3.protection.test")
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send(format!("cf-turnstile-response={token}"))
        .expect("POST /turnstile succeeds");
    let cookie_header = reply
        .headers()
        .get("set-cookie")
        .expect("POST /turnstile sets turnstile cookie")
        .to_str()
        .expect("set-cookie is UTF-8");
    let pair = cookie_header
        .split(';')
        .next()
        .expect("cookie pair before semicolon");
    pair.strip_prefix("turnstile=")
        .expect("turnstile cookie prefix")
        .to_owned()
}

/// With `session.recovery.human_pause: false` on a Daemon whose Live view human
/// channel is enabled, a Challenge the earlier steps cannot pass raises
/// `challenge_unsolved` at once with `steps` showing no Human pause (#1067).
///
/// Covers: `story:8-73`, `error:challenge_unsolved`, `setting:session.recovery.human_pause`
#[test]
fn unattended_human_pause_false_raises_challenge_unsolved_at_once_even_on_daemon() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);
    let mut program = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );

    let started = program.call(
        1,
        "run.start",
        &json!({
            "run_id": "unattended-chal",
            "settings": {
                "egress": { "offline": true },
                "timeout": { "challenge_wait": 120, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": false } },
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let page = opened(&program.call(2, "run.new_page", &json!({ "run_id": "unattended-chal" })));
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");

    let reply = program.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": url }),
    );
    let data = &reply["error"]["data"];
    assert_eq!(data["code"], json!("challenge_unsolved"), "{reply}");
    let steps = data["steps"].as_array().expect("steps present");
    assert!(
        steps
            .iter()
            .all(|step| step["step"] != json!("human_pause")),
        "unattended challenge_unsolved must list no human_pause step: {steps:?}"
    );
    let listed = person.call(1, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
    assert_eq!(listed["result"]["items"], json!([]), "{listed}");

    let _ = program.call(4, "run.finish", &json!({ "run_id": "unattended-chal" }));
}

/// With a human channel configured on a Daemon and `session.recovery.human_pause`
/// on, the Challenge ladder enters a Human pause shown in "Needs you" with
/// `step: "challenge"`, counts toward no `timeout.challenge`, fails the Page
/// check when a person answers Done without clearing the challenge, and passes
/// once a person completes the CAPTCHA (#1067).
///
/// Covers: `story:8-72`, `story:8-75`, `story:8-77`, `operation:needs_you.list`, `operation:page.pause_answer`
#[test]
fn human_pause_appears_in_needs_you_with_challenge_step_and_passes_only_by_page_check() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);
    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;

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
            "run_id": "human-chal",
            "settings": {
                "egress": { "offline": true },
                "timeout": { "challenge_wait": 120, "challenge": 400, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": true } },
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let session_id = setup.call(2, "run.new_session", &json!({ "run_id": "human-chal" }))["result"]
        ["session_id"]
        .as_str()
        .expect("session_id")
        .to_owned();
    let page1 = opened(&setup.call(3, "session.new_page", &json!({ "session_id": session_id })));
    let page2 = opened(&setup.call(4, "session.new_page", &json!({ "session_id": session_id })));

    // 1. Answering Done without solving the challenge fails the Page check -> `challenge_unsolved`.
    let endpoint_a = endpoint.clone();
    let token_a = token.clone();
    let page1_id = page1.page_id.clone();
    let interstitial_url = proving_ground.url("5.access.test", "/corpus/interstitial");
    let nav1 = std::thread::spawn(move || {
        let mut caller = DaemonClient::opened(
            &endpoint_a,
            &Hello::needing(Product::Collie)
                .surface(Surface::Rust)
                .token(&token_a),
        );
        caller.call(
            1,
            "page.goto",
            &json!({ "page_id": page1_id, "url": interstitial_url }),
        )
    });

    let item1 = wait_for_human_pause_item(
        &mut person,
        &mut person_id,
        "challenge-unsolved-done",
        |item| item["details"]["page"] == json!(page1.page_id),
    );
    assert_eq!(item1["kind"], json!("human_pause"), "{item1}");
    assert_eq!(item1["details"]["step"], json!("challenge"), "{item1}");
    assert_eq!(item1["details"]["session"], json!(session_id), "{item1}");
    assert!(
        item1["actions"]
            .as_array()
            .is_some_and(|actions| actions.contains(&json!("page.pause_answer"))),
        "expected page.pause_answer action in {item1}"
    );
    person_id += 1;
    let progress = person.call(
        person_id,
        "run.progress",
        &json!({ "run_id": "human-chal" }),
    );
    assert_eq!(
        progress["result"]["pauses"][0]["raised_by"],
        json!({ "by": "engine", "step": "challenge_ladder" }),
        "{progress}"
    );

    person_id += 1;
    let ans1 = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page1.page_id, "answer": "done" }),
    );
    assert_eq!(ans1["result"]["accepted"], json!(true), "{ans1}");

    let reply1 = nav1.join().expect("nav1 thread joins");
    assert_eq!(
        reply1["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "answering Done without clearing the challenge must still fail Page check: {reply1}"
    );
    let steps1 = reply1["error"]["data"]["steps"]
        .as_array()
        .expect("steps present");
    assert!(
        steps1
            .iter()
            .any(|s| { s["step"] == json!("human_pause") && s["outcome"] == json!("not_cleared") }),
        "expected human_pause=not_cleared in {steps1:?}"
    );

    // 2. Completing the Proving ground Turnstile widget after exceeding
    //    `timeout.challenge` (400 ms) proves Human pause counts toward no
    //    timeout and passes by Page check.
    let endpoint_b = endpoint.clone();
    let token_b = token.clone();
    let page2_id = page2.page_id.clone();
    let turnstile_url = proving_ground.url("3.protection.test", "/turnstile");
    let nav2 = std::thread::spawn(move || {
        let mut caller = DaemonClient::opened(
            &endpoint_b,
            &Hello::needing(Product::Collie)
                .surface(Surface::Rust)
                .token(&token_b),
        );
        caller.call(
            1,
            "page.goto",
            &json!({ "page_id": page2_id, "url": turnstile_url }),
        )
    });

    let item2 =
        wait_for_human_pause_item(&mut person, &mut person_id, "turnstile-solved", |item| {
            item["details"]["page"] == json!(page2.page_id)
        });
    assert_eq!(item2["details"]["step"], json!("challenge"), "{item2}");

    // Wait longer than `timeout.challenge` (400 ms): Human pause counts toward no timeout.
    std::thread::sleep(Duration::from_millis(550));

    let turnstile_cookie = solve_proving_ground_turnstile(&proving_ground);
    let added = setup.call(
        5,
        "session.add_cookies",
        &json!({
            "session_id": session_id,
            "cookies": [{
                "name": "turnstile",
                "value": turnstile_cookie,
                "url": proving_ground.url("3.protection.test", "/"),
            }]
        }),
    );
    assert!(added["error"].is_null(), "add_cookies failed: {added}");

    person_id += 1;
    let ans2 = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page2.page_id, "answer": "done" }),
    );
    assert_eq!(ans2["result"]["accepted"], json!(true), "{ans2}");

    let reply2 = nav2.join().expect("nav2 thread joins");
    assert_eq!(
        reply2["result"]["response"]["status"],
        json!(200),
        "expected Turnstile page to pass after person solved it: {reply2}"
    );
    let article = setup.call(
        6,
        "page.evaluate",
        &json!({
            "page_id": page2.page_id,
            "function": "() => document.querySelector('article.article')?.textContent ?? ''"
        }),
    );
    assert!(
        article["result"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("The article behind the widget.")),
        "expected article content after solving Turnstile: {article}"
    );

    let _ = setup.call(7, "run.finish", &json!({ "run_id": "human-chal" }));

    let trace = ladder_trace_entries(&env, "human-chal");
    assert!(
        trace.iter().any(|entry| {
            entry["step"] == json!("human_pause")
                && entry["outcome"] == json!("passed")
                && entry["state"] == json!("passed")
        }),
        "expected passed human_pause in Run trace: {trace:?}"
    );
}

/// Declining a Challenge ladder Human pause or letting `timeout.human_pause`
/// run out both end the ladder `unsolved` (`challenge_unsolved`, #1067).
///
/// Covers: `story:8-72`, `error:challenge_unsolved`, `setting:timeout.human_pause`
#[test]
fn human_pause_decline_and_timeout_end_challenge_unsolved() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let (_stops, endpoint, token) = start_daemon(&env, &cache, &proving_ground);
    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;

    // 1. Person declines -> `challenge_unsolved` with `human_pause=not_cleared`.
    let mut decl = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Rust)
            .token(&token),
    );
    let started = decl.call(
        1,
        "run.start",
        &json!({
            "run_id": "decline-chal",
            "settings": {
                "egress": { "offline": true },
                "timeout": { "challenge_wait": 100, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": true } },
            }
        }),
    );
    assert!(started["error"].is_null(), "{started}");
    let page = opened(&decl.call(2, "run.new_page", &json!({ "run_id": "decline-chal" })));
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");

    let endpoint_d = endpoint.clone();
    let token_d = token.clone();
    let page_id = page.page_id.clone();
    let url_d = url.clone();
    let nav = std::thread::spawn(move || {
        let mut caller = DaemonClient::opened(
            &endpoint_d,
            &Hello::needing(Product::Collie)
                .surface(Surface::Rust)
                .token(&token_d),
        );
        caller.call(1, "page.goto", &json!({ "page_id": page_id, "url": url_d }))
    });

    let _ = wait_for_human_pause_item(&mut person, &mut person_id, "decline", |item| {
        item["details"]["page"] == json!(page.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    person_id += 1;
    let ans = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page.page_id, "answer": "decline", "note": "giving up" }),
    );
    assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");

    let reply = nav.join().expect("decline thread joins");
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply}"
    );
    let steps = reply["error"]["data"]["steps"].as_array().expect("steps");
    assert!(
        steps.iter().any(|s| {
            s["step"] == json!("human_pause")
                && s["outcome"] == json!("not_cleared")
                && s["reason"] == json!("human_pause_declined")
        }),
        "expected declined human_pause step in {steps:?}"
    );
    let _ = decl.call(3, "run.finish", &json!({ "run_id": "decline-chal" }));

    // 2. `timeout.human_pause` runs out -> `challenge_unsolved` with `human_pause=timed_out`.
    let started2 = decl.call(
        4,
        "run.start",
        &json!({
            "run_id": "timeout-chal",
            "settings": {
                "egress": { "offline": true },
                "timeout": { "challenge_wait": 100, "human_pause": 250 },
                "session": { "recovery": { "human_pause": true } },
            }
        }),
    );
    assert!(started2["error"].is_null(), "{started2}");
    let page2 = opened(&decl.call(5, "run.new_page", &json!({ "run_id": "timeout-chal" })));
    let reply2 = decl.call(
        6,
        "page.goto",
        &json!({ "page_id": page2.page_id, "url": url }),
    );
    assert_eq!(
        reply2["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply2}"
    );
    let steps2 = reply2["error"]["data"]["steps"].as_array().expect("steps");
    assert!(
        steps2.iter().any(|s| {
            s["step"] == json!("human_pause")
                && s["outcome"] == json!("timed_out")
                && s["reason"] == json!("timeout.human_pause")
        }),
        "expected timed_out human_pause step in {steps2:?}"
    );
    let _ = decl.call(7, "run.finish", &json!({ "run_id": "timeout-chal" }));
}

/// When `page.go_back()` lands on a Challenge, enters Human pause, and a
/// person clears the clearance without navigating in the page
/// (`take_unjudged() == None`), answering Done reloads the challenged URL
/// rather than stepping back a second history entry (spec #599, #1067).
///
/// Covers: `story:8-72`, `operation:page.go_back`
#[test]
fn go_back_human_pause_reloads_challenged_page_instead_of_stepping_back_again() {
    let env = TestEnv::new();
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
            "run_id": "goback-chal",
            "settings": {
                "egress": { "offline": true },
                "timeout": { "challenge_wait": 100, "challenge": 5_000, "human_pause": 60_000 },
                "session": { "recovery": { "human_pause": true } },
            }
        }),
    );
    assert!(started["error"].is_null(), "run.start failed: {started}");
    let page = opened(&setup.call(2, "run.new_page", &json!({ "run_id": "goback-chal" })));
    let session_id = page.session_id.clone();

    let mut person = DaemonClient::opened(
        &endpoint,
        &Hello::needing(Product::Collie)
            .surface(Surface::Cli)
            .token(&token),
    );
    let mut person_id = 0_i64;

    // Build a 3-entry history: `/version` -> `/turnstile` (with cookie) -> `/version`.
    let version_url = proving_ground.url("5.access.test", "/version");
    let turnstile_url = proving_ground.url("3.protection.test", "/turnstile");
    let first = setup.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": version_url }),
    );
    assert_eq!(first["result"]["response"]["status"], json!(200), "{first}");

    // Visit `/turnstile` without a clearance cookie and decline its Human pause
    // so `/turnstile` enters browser history as an uncleared Challenge page
    // (avoiding BFCache restoring a previously-cleared article on `go_back`).
    let endpoint_init = endpoint.clone();
    let token_init = token.clone();
    let page_id_init = page.page_id.clone();
    let turnstile_init = turnstile_url.clone();
    let init_call = std::thread::spawn(move || {
        let mut caller = DaemonClient::opened(
            &endpoint_init,
            &Hello::needing(Product::Collie)
                .surface(Surface::Rust)
                .token(&token_init),
        );
        caller.call(
            1,
            "page.goto",
            &json!({ "page_id": page_id_init, "url": turnstile_init }),
        )
    });
    let _ = wait_for_human_pause_item(&mut person, &mut person_id, "goback-seed", |item| {
        item["details"]["page"] == json!(page.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    person_id += 1;
    let declined = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page.page_id, "answer": "decline" }),
    );
    assert_eq!(declined["result"]["accepted"], json!(true), "{declined}");
    let seed_reply = init_call.join().expect("seed goto thread joins");
    assert_eq!(
        seed_reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{seed_reply}"
    );

    let end = setup.call(
        6,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": version_url }),
    );
    assert_eq!(end["result"]["response"]["status"], json!(200), "{end}");

    let endpoint_bg = endpoint.clone();
    let token_bg = token.clone();
    let page_id_bg = page.page_id.clone();
    let back_call = std::thread::spawn(move || {
        let mut caller = DaemonClient::opened(
            &endpoint_bg,
            &Hello::needing(Product::Collie)
                .surface(Surface::Rust)
                .token(&token_bg),
        );
        caller.call(1, "page.go_back", &json!({ "page_id": page_id_bg }))
    });

    let item = wait_for_human_pause_item(&mut person, &mut person_id, "goback-turnstile", |item| {
        item["details"]["page"] == json!(page.page_id)
            && item["details"]["step"] == json!("challenge")
    });
    assert_eq!(item["kind"], json!("human_pause"), "{item}");

    // Restore clearance without navigating the page (`take_unjudged() == None`).
    let cookie2 = solve_proving_ground_turnstile(&proving_ground);
    let readded = setup.call(
        8,
        "session.add_cookies",
        &json!({
            "session_id": session_id,
            "cookies": [{
                "name": "turnstile",
                "value": cookie2,
                "url": proving_ground.url("3.protection.test", "/"),
            }]
        }),
    );
    assert!(readded["error"].is_null(), "add_cookies failed: {readded}");

    person_id += 1;
    let ans = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page.page_id, "answer": "done" }),
    );
    assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");

    let reply = back_call.join().expect("go_back thread joins");
    assert_eq!(
        reply["result"]["response"]["status"],
        json!(200),
        "expected go_back to reload /turnstile and pass: {reply}"
    );
    assert!(
        reply["result"]["response"]["url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/turnstile")),
        "expected reload of /turnstile rather than stepping back again to /version: {reply}"
    );
    let article = setup.call(
        9,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => document.querySelector('article.article')?.textContent ?? ''"
        }),
    );
    assert!(
        article["result"]["value"]
            .as_str()
            .is_some_and(|text| text.contains("The article behind the widget.")),
        "expected Turnstile article content after reload: {article}"
    );
    let _ = setup.call(10, "run.finish", &json!({ "run_id": "goback-chal" }));
}

/// A non-challenge 403 page that self-redirects via inline JS to `/login`
/// must not be fabricated into `BlockCause::Challenge`, must not enter the
/// Challenge ladder, and must settle on the replacement document instead.
///
/// Covers: `story:8-66`
#[test]
#[expect(
    clippy::disallowed_types,
    reason = "local test HTTP server serves a non-challenge 403 JS redirect on loopback (ADR 0060)"
)]
fn non_challenge_403_js_redirect_does_not_enter_challenge_ladder() {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind local test server");
    let port = listener.local_addr().expect("local addr").port();
    listener.set_nonblocking(true).expect("set nonblocking");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let server = std::thread::spawn(move || {
        while !stop_bg.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let mut buf = [0_u8; 2048];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (status_line, body) = if path == "/denied" {
                        (
                            "HTTP/1.1 403 Forbidden",
                            "<!doctype html><html><body><script>window.location.replace('/login');</script><p>Access denied</p></body></html>",
                        )
                    } else {
                        (
                            "HTTP/1.1 200 OK",
                            "<!doctype html><html><head><title>Sign in</title></head><body><h1>Sign in</h1></body></html>",
                        )
                    };
                    let resp = format!(
                        "{status_line}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        (
            "egress".to_owned(),
            json!({ "private_ranges": ["127.0.0.1"] }),
        ),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 1_500, "challenge": 5_000 }),
        ),
        (
            "session".to_owned(),
            json!({
                "page_check": {
                    "login_page": { "kind": "glob", "pattern": "**/login*" },
                },
                "recovery": { "human_pause": false, "agent": false },
            }),
        ),
    ]);
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "non-chal-403",
        &settings,
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "non-chal-403" }))).page_id;
    let denied_url = format!("http://127.0.0.1:{port}/denied");
    let reply = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": denied_url }),
    );
    assert_ne!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "non-challenge 403 JS redirect must not raise challenge_unsolved: {reply}"
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("logged_out"),
        "expected replacement /login document to trip Page check with logged_out: {reply}"
    );
    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "non-chal-403" }));
    let _ = engine.finish();

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();

    let trace = ladder_trace_entries(&env, "non-chal-403");
    assert!(
        trace.is_empty(),
        "non-challenge 403 redirect must not enter the Challenge ladder: {trace:?}"
    );
}

/// A renderer crash while the Challenge ladder is running records
/// `"reason": "page_crashed"` in Provenance rather than falling through to
/// `CancelTrace::drop`'s `"call_cancelled"`.
///
/// Covers: `story:8-95`
#[cfg(unix)]
#[test]
fn renderer_crash_during_timed_wait_records_page_crashed_reason_not_call_cancelled() {
    use std::process::Command;

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 15_000, "challenge": 60_000 }),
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
        "crash-chal",
        &settings,
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "crash-chal" }))).page_id;
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");

    start_goto_into_ladder(&mut engine, &page, &url, 3);

    // Kill the test's browser process so the page ends with `page_crashed`.
    let marker = env.home().to_string_lossy().into_owned();
    let listed = Command::new("ps")
        .args(["-axww", "-o", "pid=,args="])
        .output()
        .expect("ps runs");
    let pids: Vec<String> = String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter(|line| line.contains(&marker) && line.contains("--user-data-dir="))
        .filter_map(|line| line.split_whitespace().next().map(str::to_owned))
        .collect();
    assert!(!pids.is_empty(), "expected browser pid matching {marker}");
    for pid in &pids {
        let _ = Command::new("kill").args(["-KILL", pid]).status();
    }

    let reply = loop {
        let msg = engine.next().expect("engine replies after browser crash");
        if msg["id"] == json!(3) {
            break msg;
        }
    };
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("page_crashed"),
        "expected page_crashed error from goto after browser kill: {reply}"
    );
    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "crash-chal" }));
    let _ = engine.finish();

    let trace = ladder_trace_entries(&env, "crash-chal");
    assert!(
        trace.iter().any(|entry| {
            entry["state"] == json!("cancelled")
                && entry["outcome"] == json!("cancelled")
                && entry["reason"] == json!("page_crashed")
        }),
        "expected cancelled entry with reason=page_crashed (not call_cancelled): {trace:?}"
    );
}
