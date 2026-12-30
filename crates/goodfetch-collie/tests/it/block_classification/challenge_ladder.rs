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

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use data_encoding::BASE64;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::run::warning::FILTER_VENDOR_FLAGGED;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, DaemonEndpoint, ProvingGround, RuntimeFile, TestEnv, browser_cache, cli,
};
use serde_json::{Map, Value, json};

use crate::COLLIE;
use crate::daemon::{StopsTheDaemon, runtime_file};
use crate::page::{opened, started_with};
use goodfetch_test_client::Attached;

pub(super) const SEED: u64 = 1058;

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

/// Reads all Provenance entries with `action` written to `run_id`'s Run trace.
fn provenance_entries(env: &TestEnv, run_id: &str, action: &str) -> Vec<Value> {
    let path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["action"] == json!(action))
        .collect()
}

/// Reads all `challenge_ladder` Provenance entries written to `run_id`'s Run trace.
pub(super) fn ladder_trace_entries(env: &TestEnv, run_id: &str) -> Vec<Value> {
    provenance_entries(env, run_id, "challenge_ladder")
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
    start_daemon_with_extra_config(env, cache, proving_ground, "")
}

/// Starts a real Collie Daemon in `env` with `proving_ground` reaching
/// configuration plus extra TOML lines under `[settings]`.
pub(super) fn start_daemon_with_extra_config<'a>(
    env: &'a TestEnv,
    cache: &Path,
    proving_ground: &ProvingGround,
    extra_settings: &str,
) -> (StopsTheDaemon<'a>, DaemonEndpoint, String) {
    let mut config = proving_ground.description().reaching();
    if !extra_settings.is_empty() {
        config.push('\n');
        config.push_str(extra_settings);
        config.push('\n');
    }
    env.user_configuration(&config);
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
pub(super) fn solve_proving_ground_turnstile(proving_ground: &ProvingGround) -> String {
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
            .is_some_and(|actions| actions.contains(&json!("human_pause.answer"))),
        "expected human_pause.answer action in {item1}"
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

/// Counts requests the Proving ground received for `(host, target)`.
fn proving_ground_request_count(proving_ground: &ProvingGround, host: &str, target: &str) -> usize {
    proving_ground
        .received_requests()
        .expect("proving ground records received requests")
        .of_the_case()
        .filter(|req| req.host == host && req.target == target)
        .count()
}

/// Returns warnings carried in a `run.finish` reply (empty when omitted).
fn finish_warnings(finished: &Value) -> Vec<&Value> {
    finished["result"]["warnings"]
        .as_array()
        .map(|items| items.iter().collect())
        .unwrap_or_default()
}

/// Synthetic HTML response returned by a test `page.route` handler.
struct RouteHtml {
    status: u16,
    headers: Option<Value>,
    body: String,
}

/// Registers a `page.route` matching `matcher`, sends `(method, params)`,
/// answers every `route.handle` request with `route.fulfill` until `call_id`
/// replies, cancels and drains the `page.route` call, and returns the reply
/// along with the number of fulfilled route hits.
fn call_with_matcher<F>(
    engine: &mut Attached,
    call_id: i64,
    method: &str,
    params: &Value,
    page: &goodfetch_protocol::page::PageId,
    matcher: &Value,
    mut on_route: F,
) -> (Value, usize)
where
    F: FnMut(usize, &Value) -> RouteHtml,
{
    let route_call_id = call_id + 1_000;
    let mut next_id = call_id + 1_100;
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": route_call_id,
        "method": "page.route",
        "params": {
            "page_id": page,
            "url": matcher,
        },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": call_id,
        "method": method,
        "params": params,
    }));

    let mut answers: BTreeMap<i64, Value> = BTreeMap::new();
    let mut queued_routes: VecDeque<Value> = VecDeque::new();
    let mut hits = 0_usize;

    let call_reply = loop {
        if let Some(route_err) = answers.remove(&route_call_id) {
            panic!("page.route ended unexpectedly before {method} finished: {route_err}");
        }
        if let Some(reply) = answers.remove(&call_id) {
            break reply;
        }
        let handle = if let Some(queued) = queued_routes.pop_front() {
            queued
        } else {
            let msg = engine
                .next()
                .unwrap_or_else(|| panic!("engine responds during routed {method}"));
            if msg["method"] == json!("route.handle") {
                msg
            } else {
                if let Some(id) = msg["id"].as_i64() {
                    answers.insert(id, msg);
                }
                continue;
            }
        };

        hits += 1;
        let spec = on_route(hits, &handle);
        let fulfill_id = next_id;
        next_id += 1;
        let mut fulfill_params = Map::from_iter([
            ("route_id".to_owned(), handle["params"]["route_id"].clone()),
            ("status".to_owned(), json!(spec.status)),
            ("content_type".to_owned(), json!("text/html; charset=utf-8")),
            (
                "body".to_owned(),
                json!(BASE64.encode(spec.body.as_bytes())),
            ),
        ]);
        if let Some(headers) = spec.headers {
            fulfill_params.insert("headers".to_owned(), headers);
        }
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": fulfill_id,
            "method": "route.fulfill",
            "params": Value::Object(fulfill_params),
        }));
        let fulfill_reply = loop {
            if let Some(reply) = answers.remove(&fulfill_id) {
                break reply;
            }
            let msg = engine.next().unwrap_or_else(|| {
                panic!("engine replies to route.fulfill during routed {method}")
            });
            if msg["method"] == json!("route.handle") {
                queued_routes.push_back(msg);
            } else if let Some(id) = msg["id"].as_i64() {
                answers.insert(id, msg);
            }
        };
        assert!(
            fulfill_reply["error"].is_null(),
            "route.fulfill failed: {fulfill_reply}"
        );
        engine.send(&json!({
            "jsonrpc": "2.0",
            "id": handle["id"],
            "result": {},
        }));
    };

    // Cancel and drain the long-lived `page.route` subscription so later
    // `engine.ask` calls on this connection never race its shutdown reply.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": route_call_id },
    }));
    while !answers.contains_key(&route_call_id) {
        let msg = engine
            .next()
            .expect("engine replies to cancelled page.route");
        if let Some(id) = msg["id"].as_i64() {
            answers.insert(id, msg);
        }
    }

    (call_reply, hits)
}

/// Registers a `page.route` matching `matcher`, sends `page.goto`, answers
/// every `route.handle` request with `route.fulfill` until `page.goto`
/// replies, cancels and drains the `page.route` call, and returns the
/// `page.goto` reply along with the number of fulfilled route hits.
fn goto_with_matcher<F>(
    engine: &mut Attached,
    goto_id: i64,
    page: &goodfetch_protocol::page::PageId,
    matcher: &Value,
    url: &str,
    on_route: F,
) -> (Value, usize)
where
    F: FnMut(usize, &Value) -> RouteHtml,
{
    call_with_matcher(
        engine,
        goto_id,
        "page.goto",
        &json!({ "page_id": page, "url": url }),
        page,
        matcher,
        on_route,
    )
}

/// Convenience wrapper around [`goto_with_matcher`] for glob patterns.
fn goto_with_route<F>(
    engine: &mut Attached,
    goto_id: i64,
    page: &goodfetch_protocol::page::PageId,
    pattern: &str,
    url: &str,
    on_route: F,
) -> (Value, usize)
where
    F: FnMut(usize, &Value) -> RouteHtml,
{
    goto_with_matcher(
        engine,
        goto_id,
        page,
        &json!({ "kind": "glob", "pattern": pattern }),
        url,
        on_route,
    )
}

/// A challenge whose check script Filter lists blocked (`clean-up.test/listed-challenge`)
/// clears on one retry with blocking off, learns blocking off for `clean-up.test`,
/// records `challenge_ladder` (`filter_retry`/`passed`/`filter_retry_cleared`),
/// `blocking_off` (`learned: true`), and flags the vendor in Provenance and the
/// Run report (`filter_vendor_flagged`) (ADR 0047; spec #598, ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn filter_blocked_challenge_retries_once_learns_off_and_flags_vendor() {
    const HOST: &str = "clean-up.test";
    const LISTED_CHALLENGE: &str = "/listed-challenge";
    const CLEARING_SCRIPT: &str = "/js/fingerprint2.min.js";
    const AD: &str = "/img/top-ad-sidebar.gif";
    const TRACKER: &str = "/js/adobe-analytics.js";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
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
        "filter-retry-clear",
        &settings,
        |_| {},
    );
    let page = opened(&engine.ask(
        2,
        "run.new_page",
        &json!({ "run_id": "filter-retry-clear" }),
    ))
    .page_id;

    let challenge_url = proving_ground.url(HOST, LISTED_CHALLENGE);
    let first = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": challenge_url }),
    );
    assert!(
        first["error"].is_null(),
        "challenge retry should pass: {first}"
    );
    assert_eq!(
        first["result"]["response"]["status"],
        json!(403),
        "in-place cleared /listed-challenge keeps its 403 document response: {first}"
    );
    let cleared = engine.ask(
        4,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(
        cleared["result"]["value"],
        json!(true),
        "expected cleared #content DOM after one filter-list retry: {cleared}"
    );
    assert_eq!(
        (
            proving_ground_request_count(&proving_ground, HOST, LISTED_CHALLENGE),
            proving_ground_request_count(&proving_ground, HOST, CLEARING_SCRIPT),
        ),
        (2, 1),
        "challenge must load twice (initial + 1 retry) with its check script loaded only on the retry"
    );

    // Blocking was learned off for `clean-up.test`: a second visit loads once
    // with its script, and `/ads` loads its ad and tracker.
    let second = engine.ask(
        5,
        "page.goto",
        &json!({ "page_id": page, "url": challenge_url }),
    );
    assert!(
        second["error"].is_null(),
        "second visit should pass: {second}"
    );
    assert_eq!(
        (
            proving_ground_request_count(&proving_ground, HOST, LISTED_CHALLENGE),
            proving_ground_request_count(&proving_ground, HOST, CLEARING_SCRIPT),
        ),
        (3, 2),
        "learned-off domain must load /listed-challenge once with its script and no retry"
    );
    let ads_url = proving_ground.url(HOST, "/ads");
    let ads = engine.ask(6, "page.goto", &json!({ "page_id": page, "url": ads_url }));
    assert_eq!(ads["result"]["response"]["status"], json!(200), "{ads}");
    assert_eq!(
        (
            proving_ground_request_count(&proving_ground, HOST, AD),
            proving_ground_request_count(&proving_ground, HOST, TRACKER),
        ),
        (1, 1),
        "learned-off domain must allow ads and trackers on subsequent pages"
    );

    let finished = engine.ask(7, "run.finish", &json!({ "run_id": "filter-retry-clear" }));
    let _ = engine.finish();

    let warnings = finish_warnings(&finished);
    let vendor_warnings: Vec<&Value> = warnings
        .into_iter()
        .filter(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
        .collect();
    assert_eq!(
        vendor_warnings.len(),
        1,
        "expected exactly one filter_vendor_flagged warning in run.finish: {finished}"
    );
    let warning = vendor_warnings[0];
    assert_eq!(warning["details"]["domain"], json!(HOST), "{warning}");
    assert_eq!(warning["details"]["vendor"], json!(HOST), "{warning}");
    assert_eq!(
        warning["details"]["block_cause"],
        json!("challenge"),
        "{warning}"
    );
    assert_eq!(
        warning["details"]["lists"],
        json!(["trackers"]),
        "{warning}"
    );
    assert!(
        warning["details"]["blocked_requests"]
            .as_array()
            .is_some_and(|reqs| reqs.iter().any(|req| {
                req["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with(CLEARING_SCRIPT))
                    && req["list"] == json!("trackers")
            })),
        "expected blocked check script in warning details: {warning}"
    );

    let ladder = ladder_trace_entries(&env, "filter-retry-clear");
    assert_eq!(
        ladder.len(),
        1,
        "expected exactly one challenge_ladder step entry: {ladder:?}"
    );
    assert_eq!(ladder[0]["step"], json!("filter_retry"), "{ladder:?}");
    assert_eq!(ladder[0]["outcome"], json!("passed"), "{ladder:?}");
    assert_eq!(
        ladder[0]["reason"],
        json!("filter_retry_cleared"),
        "{ladder:?}"
    );
    assert_eq!(ladder[0]["state"], json!("passed"), "{ladder:?}");

    let blocking_off = provenance_entries(&env, "filter-retry-clear", "blocking_off");
    assert!(
        blocking_off.iter().any(|entry| {
            entry["reason"] == json!("challenge")
                && entry["learned"] == json!(true)
                && entry["domain"] == json!(HOST)
                && entry["block"]["cause"] == json!("challenge")
        }),
        "expected blocking_off challenge learned=true entry: {blocking_off:?}"
    );
    assert!(
        blocking_off
            .iter()
            .any(|entry| entry["reason"] == json!("learned") && entry["domain"] == json!(HOST)),
        "expected blocking_off learned entry on subsequent visit: {blocking_off:?}"
    );

    let flagged = provenance_entries(&env, "filter-retry-clear", FILTER_VENDOR_FLAGGED);
    assert_eq!(
        flagged.len(),
        1,
        "expected exactly one filter_vendor_flagged Provenance entry: {flagged:?}"
    );
    assert_eq!(flagged[0]["domain"], json!(HOST), "{flagged:?}");
    assert_eq!(flagged[0]["vendor"], json!(HOST), "{flagged:?}");
    assert_eq!(
        flagged[0]["block"]["cause"],
        json!("challenge"),
        "{flagged:?}"
    );
    assert_eq!(flagged[0]["lists"], json!(["trackers"]), "{flagged:?}");
    assert!(
        flagged[0]["blocked_requests"]
            .as_array()
            .is_some_and(|reqs| reqs.iter().any(|req| {
                req["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with(CLEARING_SCRIPT))
                    && req["list"] == json!("trackers")
            })),
        "expected blocked check script in filter_vendor_flagged Provenance: {flagged:?}"
    );
}

/// When a vendor-specific challenge rule fires (`cf-mitigated: challenge` ->
/// `cloudflare_challenge`) and a Filter-list-blocked script clears on the one
/// retry, `filter_vendor_flagged` in Provenance and `run.finish` reports the
/// classifier's vendor name (`"Cloudflare"`).
///
/// Covers: `story:8-67`
#[test]
fn filter_blocked_named_vendor_challenge_flags_classifier_vendor_name() {
    const HOST: &str = "clean-up.test";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const CF_CHALLENGE_HTML: &str = "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge\">Checking</main><script src=\"/js/adobe-analytics.js\"></script></body></html>";
    const CLEARED_HTML: &str = "<!doctype html><html><head><title>Cleared</title></head><body><main id=\"content\">Passed</main><script src=\"/js/adobe-analytics.js\"></script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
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
        "filter-retry-cf",
        &settings,
        |_| {},
    );
    let page =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "filter-retry-cf" }))).page_id;

    let url = proving_ground.url(HOST, "/cf-listed-challenge");
    let (reply, hits) = goto_with_route(
        &mut engine,
        3,
        &page,
        "**/cf-listed-challenge",
        &url,
        |hit, _| {
            if hit == 1 {
                RouteHtml {
                    status: 403,
                    headers: Some(json!({ "cf-mitigated": "challenge" })),
                    body: CF_CHALLENGE_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: CLEARED_HTML.to_owned(),
                }
            }
        },
    );
    assert!(
        reply["error"].is_null(),
        "expected Cloudflare retry to clear: {reply}"
    );
    assert_eq!(reply["result"]["response"]["status"], json!(200), "{reply}");
    assert_eq!(
        hits, 2,
        "expected exactly initial load + 1 filter-list retry"
    );
    assert_eq!(
        proving_ground_request_count(&proving_ground, HOST, TRACKER),
        1,
        "blocked script must be blocked on hit 1 and loaded once on retry hit 2"
    );

    let finished = engine.ask(5, "run.finish", &json!({ "run_id": "filter-retry-cf" }));
    let _ = engine.finish();

    let warnings = finish_warnings(&finished);
    let warning = warnings
        .into_iter()
        .find(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
        .expect("expected filter_vendor_flagged warning in run.finish");
    assert_eq!(
        warning["details"]["vendor"],
        json!("Cloudflare"),
        "{warning}"
    );
    assert_eq!(
        warning["details"]["block_rule"],
        json!("cloudflare_challenge"),
        "{warning}"
    );
    assert_eq!(warning["details"]["domain"], json!(HOST), "{warning}");
    assert_eq!(
        warning["details"]["lists"],
        json!(["trackers"]),
        "{warning}"
    );
    assert!(
        warning["message"]
            .as_str()
            .is_some_and(|msg| msg.contains("Cloudflare")),
        "warning message must name Cloudflare: {warning}"
    );

    let flagged = provenance_entries(&env, "filter-retry-cf", FILTER_VENDOR_FLAGGED);
    assert_eq!(flagged.len(), 1, "{flagged:?}");
    assert_eq!(flagged[0]["vendor"], json!("Cloudflare"), "{flagged:?}");
    assert_eq!(
        flagged[0]["block"],
        json!({ "cause": "challenge", "rule": "cloudflare_challenge" }),
        "{flagged:?}"
    );
    assert_eq!(flagged[0]["lists"], json!(["trackers"]), "{flagged:?}");
    assert!(
        flagged[0]["blocked_requests"]
            .as_array()
            .is_some_and(|reqs| reqs.iter().any(|req| {
                req["url"].as_str().is_some_and(|u| u.ends_with(TRACKER))
                    && req["list"] == json!("trackers")
            })),
        "expected blocked script in filter_vendor_flagged Provenance: {flagged:?}"
    );

    let ladder = ladder_trace_entries(&env, "filter-retry-cf");
    assert_eq!(ladder.len(), 1, "{ladder:?}");
    assert_eq!(ladder[0]["step"], json!("filter_retry"), "{ladder:?}");
    assert_eq!(ladder[0]["outcome"], json!("passed"), "{ladder:?}");
    assert_eq!(
        ladder[0]["reason"],
        json!("filter_retry_cleared"),
        "{ladder:?}"
    );
    assert_eq!(ladder[0]["state"], json!("passed"), "{ladder:?}");
}

/// An unblocked challenge (`5.access.test/corpus/interstitial`) runs zero
/// filter-list retries, emits no `blocking_off` or `filter_vendor_flagged`, and
/// leaves Filter-list blocking active (ADR 0047; spec #598, ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn unblocked_challenge_runs_zero_filter_retries_and_keeps_blocking_active() {
    const CLEAN_UP_HOST: &str = "clean-up.test";
    const AD: &str = "/img/top-ad-sidebar.gif";
    const TRACKER: &str = "/js/adobe-analytics.js";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 150, "challenge": 5_000 }),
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
        "unblocked-chal",
        &settings,
        |_| {},
    );
    let page =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "unblocked-chal" }))).page_id;
    let interstitial_url = proving_ground.url("5.access.test", "/corpus/interstitial");
    let before_interstitial =
        proving_ground_request_count(&proving_ground, "5.access.test", "/corpus/interstitial");
    let reply = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": interstitial_url }),
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply}"
    );
    let steps = reply["error"]["data"]["steps"]
        .as_array()
        .expect("challenge_unsolved carries steps");
    assert!(
        !steps.iter().any(|s| s["step"] == json!("filter_retry")),
        "unblocked challenge must not run filter_retry: {steps:?}"
    );
    assert_eq!(
        proving_ground_request_count(&proving_ground, "5.access.test", "/corpus/interstitial")
            - before_interstitial,
        1,
        "unblocked challenge must be loaded exactly once (0 retries)"
    );
    let ads_url = proving_ground.url(CLEAN_UP_HOST, "/ads");
    let ads = engine.ask(4, "page.goto", &json!({ "page_id": page, "url": ads_url }));
    assert_eq!(ads["result"]["response"]["status"], json!(200), "{ads}");
    assert_eq!(
        (
            proving_ground_request_count(&proving_ground, CLEAN_UP_HOST, AD),
            proving_ground_request_count(&proving_ground, CLEAN_UP_HOST, TRACKER),
        ),
        (0, 0),
        "Filter lists must stay active after an unblocked challenge"
    );
    let finished = engine.ask(5, "run.finish", &json!({ "run_id": "unblocked-chal" }));
    let _ = engine.finish();

    assert!(
        !finish_warnings(&finished)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED)),
        "unblocked challenge must not emit filter_vendor_flagged warning: {finished}"
    );
    assert!(
        provenance_entries(&env, "unblocked-chal", "blocking_off").is_empty(),
        "unblocked challenge must emit no blocking_off Provenance"
    );
    assert!(
        provenance_entries(&env, "unblocked-chal", FILTER_VENDOR_FLAGGED).is_empty(),
        "unblocked challenge must emit no filter_vendor_flagged Provenance"
    );
    assert!(
        !ladder_trace_entries(&env, "unblocked-chal")
            .iter()
            .any(|e| e["step"] == json!("filter_retry")),
        "unblocked challenge must emit no filter_retry ladder step"
    );
}

/// A stubborn challenge whose script (`/js/adobe-analytics.js`) Filter lists
/// blocked runs only one retry, advances via `filter_retry_ended` to `waiting`,
/// does not learn blocking off, and emits no `filter_vendor_flagged`
/// (ADR 0047; spec #598, ticket #1065). Full `timeout.challenge_wait` budget
/// preservation is proven deterministically on `Clock::paused()` in
/// `goodfetch_page::challenge_ladder::tests`.
///
/// Covers: `story:8-67`
#[test]
fn stubborn_filter_blocked_challenge_retries_once_advances_to_waiting_and_keeps_blocking_active() {
    const CLEAN_UP_HOST: &str = "clean-up.test";
    const AD: &str = "/img/top-ad-sidebar.gif";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const STUBBORN_HTML: &str = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><script src=\"/js/adobe-analytics.js\"></script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 150, "challenge": 5_000 }),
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
        "stubborn-chal",
        &settings,
        |_| {},
    );
    let page =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "stubborn-chal" }))).page_id;
    let before_ad = proving_ground_request_count(&proving_ground, CLEAN_UP_HOST, AD);
    let before_tracker = proving_ground_request_count(&proving_ground, CLEAN_UP_HOST, TRACKER);

    let stubborn_url = proving_ground.url(CLEAN_UP_HOST, "/stubborn-challenge");
    let (reply, hits) = goto_with_route(
        &mut engine,
        3,
        &page,
        "**/stubborn-challenge",
        &stubborn_url,
        |_, _| RouteHtml {
            status: 403,
            headers: None,
            body: STUBBORN_HTML.to_owned(),
        },
    );

    assert_eq!(
        hits, 2,
        "stubborn challenge must load once and retry only once"
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply}"
    );
    let steps = reply["error"]["data"]["steps"]
        .as_array()
        .expect("challenge_unsolved carries steps");
    assert_eq!(
        steps.len(),
        2,
        "expected exactly [filter_retry, timed_wait] steps: {steps:?}"
    );
    assert_eq!(steps[0]["step"], json!("filter_retry"), "{steps:?}");
    assert_eq!(steps[0]["outcome"], json!("not_cleared"), "{steps:?}");
    assert_eq!(steps[0]["reason"], json!("still_challenge"), "{steps:?}");
    assert_eq!(steps[1]["step"], json!("timed_wait"), "{steps:?}");
    assert_eq!(steps[1]["outcome"], json!("timed_out"), "{steps:?}");
    assert_eq!(
        steps[1]["reason"],
        json!("timeout.challenge_wait"),
        "{steps:?}"
    );
    assert_eq!(
        proving_ground_request_count(&proving_ground, CLEAN_UP_HOST, TRACKER) - before_tracker,
        1,
        "blocked script must load only once, during the single filter-list retry"
    );

    // Failed retry must NOT learn blocking off for `clean-up.test`.
    let ads_url = proving_ground.url(CLEAN_UP_HOST, "/ads");
    let ads_after = engine.ask(5, "page.goto", &json!({ "page_id": page, "url": ads_url }));
    assert_eq!(
        ads_after["result"]["response"]["status"],
        json!(200),
        "{ads_after}"
    );
    assert_eq!(
        (
            proving_ground_request_count(&proving_ground, CLEAN_UP_HOST, AD) - before_ad,
            proving_ground_request_count(&proving_ground, CLEAN_UP_HOST, TRACKER) - before_tracker,
        ),
        (0, 1),
        "Filter lists must stay active for clean-up.test after a failed challenge retry"
    );

    let finished = engine.ask(6, "run.finish", &json!({ "run_id": "stubborn-chal" }));
    let _ = engine.finish();

    assert!(
        !finish_warnings(&finished)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED)),
        "failed retry must not emit filter_vendor_flagged warning: {finished}"
    );

    let ladder = ladder_trace_entries(&env, "stubborn-chal");
    assert_eq!(
        ladder.len(),
        2,
        "expected filter_retry + timed_wait ladder Provenance entries: {ladder:?}"
    );
    assert_eq!(ladder[0]["step"], json!("filter_retry"), "{ladder:?}");
    assert_eq!(ladder[0]["outcome"], json!("not_cleared"), "{ladder:?}");
    assert_eq!(ladder[0]["reason"], json!("still_challenge"), "{ladder:?}");
    assert_eq!(
        ladder[0]["state"],
        json!("waiting"),
        "filter_retry_ended must transition ladder to waiting: {ladder:?}"
    );
    assert_eq!(ladder[1]["step"], json!("timed_wait"), "{ladder:?}");
    assert_eq!(ladder[1]["outcome"], json!("timed_out"), "{ladder:?}");
    assert_eq!(
        ladder[1]["reason"],
        json!("timeout.challenge_wait"),
        "{ladder:?}"
    );
    assert_eq!(ladder[1]["state"], json!("unsolved"), "{ladder:?}");

    let blocking_off = provenance_entries(&env, "stubborn-chal", "blocking_off");
    assert_eq!(
        blocking_off.len(),
        1,
        "expected exactly one blocking_off entry for the failed retry: {blocking_off:?}"
    );
    assert_eq!(
        blocking_off[0]["reason"],
        json!("challenge"),
        "{blocking_off:?}"
    );
    assert_eq!(blocking_off[0]["learned"], json!(false), "{blocking_off:?}");
    assert_eq!(
        blocking_off[0]["domain"],
        json!(CLEAN_UP_HOST),
        "{blocking_off:?}"
    );

    assert!(
        provenance_entries(&env, "stubborn-chal", FILTER_VENDOR_FLAGGED).is_empty(),
        "failed retry must emit no filter_vendor_flagged Provenance"
    );
}

/// Regression for #1065 R1 Blocker #1: a header-classified 403 vendor
/// challenge (`cf-mitigated: challenge`) whose unblocked script calls
/// `location.replace('/cleared')` -> 200 OK advances `judged_again_opt` to the
/// committed replacement document before header/DOM block detection, so the
/// retry clears cleanly, learns blocking off (`blocking_off.learned == true`),
/// emits `filter_vendor_flagged` in Provenance, and surfaces the `run.finish`
/// warning (ADR 0047; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn filter_blocked_self_reloading_vendor_challenge_clears_and_flags_vendor() {
    const HOST: &str = "clean-up.test";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const CF_SELF_RELOAD_HTML: &str = "<!doctype html><html><head><title>Just a moment...</title></head><body><main id=\"challenge\">Checking</main><script src=\"/js/adobe-analytics.js\" onload=\"location.replace('/cleared')\"></script></body></html>";
    const CLEARED_HTML: &str = "<!doctype html><html><head><title>Cleared</title></head><body><main id=\"content\"><h1>Cleared after reload</h1><p>Challenge cleared.</p></main></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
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
        "self-reload-cf",
        &settings,
        |_| {},
    );
    let page =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "self-reload-cf" }))).page_id;

    let url = proving_ground.url(HOST, "/cf-self-reload");
    let (reply, hits) = goto_with_matcher(
        &mut engine,
        3,
        &page,
        &json!({ "kind": "regex", "pattern": "/(cf-self-reload|cleared)$" }),
        &url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/cleared") {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: CLEARED_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 403,
                    headers: Some(json!({ "cf-mitigated": "challenge" })),
                    body: CF_SELF_RELOAD_HTML.to_owned(),
                }
            }
        },
    );
    assert!(
        reply["error"].is_null(),
        "self-reloading header-classified challenge retry should clear: {reply}"
    );
    assert_eq!(
        reply["result"]["response"]["status"],
        json!(200),
        "committed replacement 200 OK response should be returned: {reply}"
    );
    assert!(
        reply["result"]["response"]["url"]
            .as_str()
            .is_some_and(|u| u.ends_with("/cleared")),
        "response URL should advance to /cleared: {reply}"
    );
    // Initial 403 + retry 403 + replacement /cleared 200.
    assert_eq!(hits, 3, "expected initial 403, retry 403, and /cleared 200");
    let cleared = engine.ask(
        4,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(cleared["result"]["value"], json!(true), "{cleared}");
    assert_eq!(
        proving_ground_request_count(&proving_ground, HOST, TRACKER),
        1,
        "blocked check script must run once on retry"
    );

    let finished = engine.ask(5, "run.finish", &json!({ "run_id": "self-reload-cf" }));
    let _ = engine.finish();

    let blocking_off = provenance_entries(&env, "self-reload-cf", "blocking_off");
    assert!(
        blocking_off.iter().any(|entry| {
            entry["reason"] == json!("challenge")
                && entry["learned"] == json!(true)
                && entry["domain"] == json!(HOST)
                && entry["block"]["rule"] == json!("cloudflare_challenge")
        }),
        "expected blocking_off.learned == true for self-reloading challenge: {blocking_off:?}"
    );

    let flagged = provenance_entries(&env, "self-reload-cf", FILTER_VENDOR_FLAGGED);
    assert_eq!(flagged.len(), 1, "{flagged:?}");
    assert_eq!(flagged[0]["vendor"], json!("Cloudflare"), "{flagged:?}");
    assert_eq!(flagged[0]["domain"], json!(HOST), "{flagged:?}");

    let warnings = finish_warnings(&finished);
    let warning = warnings
        .into_iter()
        .find(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
        .expect("expected filter_vendor_flagged warning in run.finish");
    assert_eq!(
        warning["details"]["vendor"],
        json!("Cloudflare"),
        "{warning}"
    );
    assert_eq!(warning["details"]["domain"], json!(HOST), "{warning}");
    assert_eq!(
        warning["details"]["block_rule"],
        json!("cloudflare_challenge"),
        "{warning}"
    );

    let ladder = ladder_trace_entries(&env, "self-reload-cf");
    assert_eq!(ladder.len(), 1, "{ladder:?}");
    assert_eq!(ladder[0]["step"], json!("filter_retry"), "{ladder:?}");
    assert_eq!(ladder[0]["outcome"], json!("passed"), "{ladder:?}");
    assert_eq!(
        ladder[0]["reason"],
        json!("filter_retry_cleared"),
        "{ladder:?}"
    );
}

/// Regression for #1065 R1 Blocker #2: a departing page's `pagehide` beacon
/// (`navigator.sendBeacon('/js/adobe-analytics.js')`) must not bleed into the
/// incoming navigation's `document_list_blocks` and trigger a spurious
/// `filter_retry` on an unblocked challenge page (ADR 0047; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn departing_pagehide_beacon_does_not_trigger_spurious_filter_retry() {
    const HOST: &str = "clean-up.test";
    const LEAVE_BEACON_HTML: &str = "<!doctype html><html><head><title>Departing</title></head><body><main id=\"content\"><h1>Departing page</h1><p>Fires a tracker beacon on pagehide.</p></main><script>window.addEventListener('pagehide', () => { navigator.sendBeacon('/js/adobe-analytics.js', 'bye'); });</script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 150, "challenge": 5_000 }),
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
        "leave-beacon-chal",
        &settings,
        |_| {},
    );
    let page =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "leave-beacon-chal" }))).page_id;

    let leave_url = proving_ground.url(HOST, "/leave-beacon");
    let (leave_reply, leave_hits) = goto_with_route(
        &mut engine,
        3,
        &page,
        "**/leave-beacon",
        &leave_url,
        |_, _| RouteHtml {
            status: 200,
            headers: None,
            body: LEAVE_BEACON_HTML.to_owned(),
        },
    );
    assert!(leave_reply["error"].is_null(), "{leave_reply}");
    assert_eq!(leave_hits, 1);

    let interstitial_url = proving_ground.url("5.access.test", "/corpus/interstitial");
    let before =
        proving_ground_request_count(&proving_ground, "5.access.test", "/corpus/interstitial");
    let reply = engine.ask(
        4,
        "page.goto",
        &json!({ "page_id": page, "url": interstitial_url }),
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply}"
    );
    let steps = reply["error"]["data"]["steps"]
        .as_array()
        .expect("challenge_unsolved carries steps");
    assert!(
        !steps.iter().any(|s| s["step"] == json!("filter_retry")),
        "departing pagehide beacon must not trigger a spurious filter_retry: {steps:?}"
    );
    assert_eq!(
        proving_ground_request_count(&proving_ground, "5.access.test", "/corpus/interstitial")
            - before,
        1,
        "unblocked challenge must receive exactly 1 hit (no spurious filter_retry)"
    );

    let finished = engine.ask(5, "run.finish", &json!({ "run_id": "leave-beacon-chal" }));
    let _ = engine.finish();

    assert!(
        !finish_warnings(&finished)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED)),
        "spurious vendor warning must not be emitted: {finished}"
    );
    assert!(
        provenance_entries(&env, "leave-beacon-chal", "blocking_off").is_empty(),
        "departing beacon must not trigger blocking_off Provenance"
    );
    assert!(
        provenance_entries(&env, "leave-beacon-chal", FILTER_VENDOR_FLAGGED).is_empty(),
        "departing beacon must not trigger filter_vendor_flagged Provenance"
    );
}

/// Regression for #1065 R1 Blocker #3: when a page on `clean-up.test` frames a
/// cross-origin challenge iframe on `clean-up-frame.test` whose check script is
/// blocked by Filter lists, Visit 1 retries with blocking off, learns
/// `clean-up.test` off, and flags the vendor; Visit 2 also keeps Filter lists
/// off for the cross-origin iframe owned by `clean-up.test` and succeeds with
/// zero `challenge_unsolved` (ADR 0047 "document or frames"; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn cross_origin_challenge_iframe_learns_domain_off_and_passes_second_visit() {
    const HOST: &str = "clean-up.test";
    const FRAME_HOST: &str = "clean-up-frame.test";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const FRAME_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Challenge Frame</title></head><body><script src=\"/js/adobe-analytics.js\" onload=\"window.parent.postMessage('cleared', '*')\"></script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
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
        "oopif-chal",
        &settings,
        |_| {},
    );
    let page = opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "oopif-chal" }))).page_id;

    let frame_url = proving_ground.url(FRAME_HOST, "/challenge-frame");
    let parent_html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><iframe src=\"{frame_url}\" width=\"200\" height=\"80\"></iframe><script>window.addEventListener('message', (ev) => {{ if (ev.data === 'cleared') {{ document.title = 'Cleared framed challenge'; const el = document.getElementById('challenge'); if (el) el.outerHTML = '<main id=\"content\"><h1>Cleared framed challenge</h1><p>Passed after iframe check.</p></main>'; }} }});</script></body></html>"
    );
    let parent_url = proving_ground.url(HOST, "/framed-challenge");
    let route_matcher =
        json!({ "kind": "regex", "pattern": "/(framed-challenge|challenge-frame)$" });

    // Visit 1: blocked iframe script triggers filter_retry, clears, learns
    // `clean-up.test` off, and flags `clean-up-frame.test`.
    let (visit1, hits1) = goto_with_matcher(
        &mut engine,
        3,
        &page,
        &route_matcher,
        &parent_url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/challenge-frame") {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: FRAME_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 403,
                    headers: None,
                    body: parent_html.clone(),
                }
            }
        },
    );
    assert!(
        visit1["error"].is_null(),
        "Visit 1 cross-origin framed challenge should clear via filter_retry: {visit1}"
    );
    // Initial parent + initial frame + retry parent + retry frame = 4.
    assert_eq!(
        hits1, 4,
        "Visit 1 must load parent+frame initially and once on retry"
    );
    let cleared1 = engine.ask(
        4,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(cleared1["result"]["value"], json!(true), "{cleared1}");
    assert_eq!(
        proving_ground_request_count(&proving_ground, FRAME_HOST, TRACKER),
        1,
        "iframe check script must be blocked initially and loaded once during retry"
    );

    // Visit 2: `clean-up.test` is learned off, so the cross-origin iframe it
    // owns must also have Filter lists off and pass immediately with zero
    // `challenge_unsolved` and zero retries.
    let (visit2, hits2) = goto_with_matcher(
        &mut engine,
        5,
        &page,
        &route_matcher,
        &parent_url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/challenge-frame") {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: FRAME_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 403,
                    headers: None,
                    body: parent_html.clone(),
                }
            }
        },
    );
    assert!(
        visit2["error"].is_null(),
        "Visit 2 cross-origin framed challenge must succeed with zero challenge_unsolved: {visit2}"
    );
    assert_eq!(
        hits2, 2,
        "Visit 2 must load parent+frame once with no filter_retry"
    );
    let cleared2 = engine.ask(
        6,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(cleared2["result"]["value"], json!(true), "{cleared2}");
    assert_eq!(
        proving_ground_request_count(&proving_ground, FRAME_HOST, TRACKER),
        2,
        "iframe check script must load unblocked on Visit 2"
    );

    let finished = engine.ask(7, "run.finish", &json!({ "run_id": "oopif-chal" }));
    let _ = engine.finish();

    let blocking_off = provenance_entries(&env, "oopif-chal", "blocking_off");
    assert!(
        blocking_off.iter().any(|entry| {
            entry["reason"] == json!("challenge")
                && entry["learned"] == json!(true)
                && entry["domain"] == json!(HOST)
        }),
        "expected blocking_off.learned == true for clean-up.test: {blocking_off:?}"
    );
    assert!(
        blocking_off
            .iter()
            .any(|entry| entry["reason"] == json!("learned") && entry["domain"] == json!(HOST)),
        "expected blocking_off reason=learned on Visit 2: {blocking_off:?}"
    );

    let flagged = provenance_entries(&env, "oopif-chal", FILTER_VENDOR_FLAGGED);
    assert_eq!(flagged.len(), 1, "{flagged:?}");
    assert_eq!(flagged[0]["domain"], json!(HOST), "{flagged:?}");
    assert_eq!(flagged[0]["vendor"], json!(FRAME_HOST), "{flagged:?}");

    let warnings = finish_warnings(&finished);
    let vendor_warnings: Vec<&Value> = warnings
        .into_iter()
        .filter(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
        .collect();
    assert_eq!(vendor_warnings.len(), 1, "{finished}");
    assert_eq!(vendor_warnings[0]["details"]["domain"], json!(HOST));
    assert_eq!(vendor_warnings[0]["details"]["vendor"], json!(FRAME_HOST));
}

/// Regression for #1065 R2 Blocker B1: non-committing main-frame navigations
/// (`204 No Content` and `Content-Disposition: attachment` download) to an
/// unlearned domain preserve the committed `clean-up.test` document's
/// `top_document`, so a cross-origin iframe dynamically injected afterwards
/// still inherits `lists_off == true` and loads its script unblocked
/// (ADR 0047 "document or frames"; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn non_committing_204_and_download_preserve_learned_off_cross_origin_iframe_and_blocks() {
    const HOST: &str = "clean-up.test";
    const FRAME_HOST: &str = "clean-up-frame.test";
    const OTHER_HOST: &str = "5.access.test";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const FRAME_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Challenge Frame</title></head><body><script src=\"/js/adobe-analytics.js\" onload=\"window.parent.postMessage('cleared', '*')\"></script></body></html>";
    const AFTER_FRAME_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>After Frame</title></head><body><script src=\"/js/adobe-analytics.js\" onload=\"window.parent.postMessage('cleared-after', '*')\"></script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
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
        "b1-non-commit",
        &settings,
        |_| {},
    );
    let page =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "b1-non-commit" }))).page_id;

    let frame_url = proving_ground.url(FRAME_HOST, "/challenge-frame");
    let parent_html = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><iframe src=\"{frame_url}\" width=\"200\" height=\"80\"></iframe><script>window.addEventListener('message', (ev) => {{ if (ev.data === 'cleared') {{ document.title = 'Cleared framed challenge'; const el = document.getElementById('challenge'); if (el) el.outerHTML = '<main id=\"content\"><h1>Cleared framed challenge</h1><p>Passed after iframe check.</p></main>'; }} }});</script></body></html>"
    );
    let parent_url = proving_ground.url(HOST, "/framed-challenge");
    let route_matcher =
        json!({ "kind": "regex", "pattern": "/(framed-challenge|challenge-frame)$" });

    // Visit 1: learn `clean-up.test` off on `/framed-challenge`.
    let (visit1, hits1) = goto_with_matcher(
        &mut engine,
        3,
        &page,
        &route_matcher,
        &parent_url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/challenge-frame") {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: FRAME_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 403,
                    headers: None,
                    body: parent_html.clone(),
                }
            }
        },
    );
    assert!(visit1["error"].is_null(), "Visit 1 failed: {visit1}");
    assert_eq!(hits1, 4);
    assert_eq!(
        proving_ground_request_count(&proving_ground, FRAME_HOST, TRACKER),
        1
    );

    // Visit 2: committed `clean-up.test/framed-challenge` passes immediately.
    let (visit2, hits2) = goto_with_matcher(
        &mut engine,
        4,
        &page,
        &route_matcher,
        &parent_url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/challenge-frame") {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: FRAME_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 403,
                    headers: None,
                    body: parent_html.clone(),
                }
            }
        },
    );
    assert!(visit2["error"].is_null(), "Visit 2 failed: {visit2}");
    assert_eq!(hits2, 2);
    assert_eq!(
        proving_ground_request_count(&proving_ground, FRAME_HOST, TRACKER),
        2
    );

    // Trigger a main-frame 204 No Content navigation to an unlearned domain.
    let noop_url = proving_ground.url(OTHER_HOST, "/noop-204");
    let (_noop_reply, noop_hits) =
        goto_with_route(&mut engine, 5, &page, "**/noop-204", &noop_url, |_, _| {
            RouteHtml {
                status: 204,
                headers: None,
                body: String::new(),
            }
        });
    assert_eq!(noop_hits, 1, "expected 204 route to be hit once");

    // Trigger a main-frame download navigation to an unlearned domain.
    let dl_url = proving_ground.url(OTHER_HOST, "/report.bin");
    let (_dl_reply, dl_hits) =
        goto_with_route(&mut engine, 6, &page, "**/report.bin", &dl_url, |_, _| {
            RouteHtml {
                status: 200,
                headers: Some(json!({
                    "content-disposition": "attachment; filename=\"report.bin\"",
                })),
                body: "report-bytes".to_owned(),
            }
        });
    assert_eq!(dl_hits, 1, "expected download route to be hit once");

    // Dynamically inject another cross-origin iframe into the still-committed
    // `clean-up.test` document: its `/js/adobe-analytics.js` must still load
    // unblocked (`lists_off == true` via preserved `top_document`).
    let after_frame_url = proving_ground.url(FRAME_HOST, "/challenge-frame-after");
    let eval_fn = format!(
        "() => new Promise((resolve) => {{ const timer = setTimeout(() => resolve({{ href: location.href, clearedAfter: false }}), 5000); window.addEventListener('message', (ev) => {{ if (ev.data === 'cleared-after') {{ clearTimeout(timer); resolve({{ href: location.href, clearedAfter: true }}); }} }}); const f = document.createElement('iframe'); f.src = '{after_frame_url}'; document.body.appendChild(f); }})"
    );
    let (eval_reply, after_hits) = call_with_matcher(
        &mut engine,
        7,
        "page.evaluate",
        &json!({ "page_id": page, "function": eval_fn }),
        &page,
        &json!({ "kind": "glob", "pattern": "**/challenge-frame-after" }),
        |_, _| RouteHtml {
            status: 200,
            headers: None,
            body: AFTER_FRAME_HTML.to_owned(),
        },
    );
    assert!(
        eval_reply["error"].is_null(),
        "page.evaluate after 204 and download failed: {eval_reply}"
    );
    assert_eq!(after_hits, 1);
    assert_eq!(
        eval_reply["result"]["value"]["clearedAfter"],
        json!(true),
        "cross-origin iframe injected after 204/download must still have lists_off == true: {eval_reply}"
    );
    assert_eq!(
        eval_reply["result"]["value"]["href"],
        json!(parent_url),
        "clean-up.test document must stay live after 204 and download: {eval_reply}"
    );
    assert_eq!(
        proving_ground_request_count(&proving_ground, FRAME_HOST, TRACKER),
        3,
        "newly injected cross-origin iframe's tracker script must load unblocked"
    );

    let _ = engine.ask(8, "run.finish", &json!({ "run_id": "b1-non-commit" }));
    let _ = engine.finish();
}

/// Regression for #1065 R2 Blockers B2a + B2b: departing `pagehide` beacons
/// (`navigator.sendBeacon` + `keepalive fetch`) under cross-origin
/// `Referrer-Policy: no-referrer` AND under same-origin `Referrer-Policy: origin`
/// must never bleed into the incoming unblocked challenge and trigger a
/// spurious `filter_retry` (ADR 0047; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn departing_pagehide_beacons_no_referrer_cross_origin_and_origin_only_same_origin_do_not_trigger_filter_retry()
 {
    const HOST: &str = "clean-up.test";
    const LEAVE_NO_REF_HTML: &str = "<!doctype html><html><head><title>Departing No-Referrer</title></head><body><main id=\"content\"><h1>Departing</h1></main><script>window.addEventListener('pagehide', () => { navigator.sendBeacon('/js/adobe-analytics.js', 'bye'); fetch('/js/adobe-analytics.js', { keepalive: true, mode: 'no-cors' }); });</script></body></html>";
    const LEAVE_ORIGIN_HTML: &str = "<!doctype html><html><head><title>Departing Origin</title></head><body><main id=\"content\"><h1>Departing</h1></main><script>window.addEventListener('pagehide', () => { navigator.sendBeacon('/js/adobe-analytics.js', 'bye'); fetch('/js/adobe-analytics.js', { keepalive: true }); });</script></body></html>";
    const UNBLOCKED_INTERSTITIAL_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 150, "challenge": 5_000 }),
        ),
        (
            "session".to_owned(),
            json!({ "recovery": { "human_pause": false } }),
        ),
    ]);

    // Sub-case A: cross-origin `Referrer-Policy: no-referrer`.
    let mut engine_a = started_with(
        &env,
        &cache,
        &proving_ground,
        "b2-cross-noref",
        &settings,
        |_| {},
    );
    let page_a =
        opened(&engine_a.ask(2, "run.new_page", &json!({ "run_id": "b2-cross-noref" }))).page_id;
    let leave_noref_url = proving_ground.url(HOST, "/leave-no-referrer");
    let (leave_a, hits_a) = goto_with_route(
        &mut engine_a,
        3,
        &page_a,
        "**/leave-no-referrer",
        &leave_noref_url,
        |_, _| RouteHtml {
            status: 200,
            headers: Some(json!({ "referrer-policy": "no-referrer" })),
            body: LEAVE_NO_REF_HTML.to_owned(),
        },
    );
    assert!(leave_a["error"].is_null(), "{leave_a}");
    assert_eq!(hits_a, 1);

    let interstitial_url = proving_ground.url("5.access.test", "/corpus/interstitial");
    let before_a =
        proving_ground_request_count(&proving_ground, "5.access.test", "/corpus/interstitial");
    let reply_a = engine_a.ask(
        4,
        "page.goto",
        &json!({ "page_id": page_a, "url": interstitial_url }),
    );
    assert_eq!(
        reply_a["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply_a}"
    );
    let steps_a = reply_a["error"]["data"]["steps"]
        .as_array()
        .expect("steps present");
    assert!(
        !steps_a.iter().any(|s| s["step"] == json!("filter_retry")),
        "cross-origin no-referrer pagehide beacons must not trigger filter_retry: {steps_a:?}"
    );
    assert_eq!(
        proving_ground_request_count(&proving_ground, "5.access.test", "/corpus/interstitial")
            - before_a,
        1,
        "unblocked cross-origin challenge must receive exactly 1 hit"
    );
    let finished_a = engine_a.ask(5, "run.finish", &json!({ "run_id": "b2-cross-noref" }));
    let _ = engine_a.finish();
    assert!(
        !finish_warnings(&finished_a)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED)),
        "{finished_a}"
    );
    assert_eq!(
        provenance_entries(&env, "b2-cross-noref", "blocking_off"),
        Vec::<Value>::new()
    );
    assert_eq!(
        provenance_entries(&env, "b2-cross-noref", FILTER_VENDOR_FLAGGED),
        Vec::<Value>::new()
    );

    // Sub-case B: same-origin `Referrer-Policy: origin`.
    let mut engine_b = started_with(
        &env,
        &cache,
        &proving_ground,
        "b2-same-origin",
        &settings,
        |_| {},
    );
    let page_b =
        opened(&engine_b.ask(2, "run.new_page", &json!({ "run_id": "b2-same-origin" }))).page_id;
    let leave_origin_url = proving_ground.url(HOST, "/leave-origin");
    let (leave_b, hits_leave_b) = goto_with_route(
        &mut engine_b,
        3,
        &page_b,
        "**/leave-origin",
        &leave_origin_url,
        |_, _| RouteHtml {
            status: 200,
            headers: Some(json!({ "referrer-policy": "origin" })),
            body: LEAVE_ORIGIN_HTML.to_owned(),
        },
    );
    assert!(leave_b["error"].is_null(), "{leave_b}");
    assert_eq!(hits_leave_b, 1);

    let same_origin_chal_url = proving_ground.url(HOST, "/unblocked-interstitial");
    let (reply_b, chal_hits_b) = goto_with_route(
        &mut engine_b,
        4,
        &page_b,
        "**/unblocked-interstitial",
        &same_origin_chal_url,
        |_, _| RouteHtml {
            status: 403,
            headers: None,
            body: UNBLOCKED_INTERSTITIAL_HTML.to_owned(),
        },
    );
    assert_eq!(
        reply_b["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{reply_b}"
    );
    let steps_b = reply_b["error"]["data"]["steps"]
        .as_array()
        .expect("steps present");
    assert!(
        !steps_b.iter().any(|s| s["step"] == json!("filter_retry")),
        "same-origin origin-only Referer pagehide beacons must not trigger filter_retry: {steps_b:?}"
    );
    assert_eq!(
        chal_hits_b, 1,
        "same-origin unblocked challenge must receive exactly 1 hit"
    );
    let finished_b = engine_b.ask(5, "run.finish", &json!({ "run_id": "b2-same-origin" }));
    let _ = engine_b.finish();
    assert!(
        !finish_warnings(&finished_b)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED)),
        "{finished_b}"
    );
    assert_eq!(
        provenance_entries(&env, "b2-same-origin", "blocking_off"),
        Vec::<Value>::new()
    );
    assert_eq!(
        provenance_entries(&env, "b2-same-origin", FILTER_VENDOR_FLAGGED),
        Vec::<Value>::new()
    );
}

/// Regression for #1065 R2 Blocker B3: reloading the exact same URL while the
/// departing document fires `pagehide` beacons to `/js/adobe-analytics.js`
/// must never wipe out the reloaded document's own blocked
/// `/js/adobe-analytics.js` challenge script during deduplication/reconciliation
/// (ADR 0047; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn same_url_reload_with_departing_pagehide_beacon_still_triggers_filter_retry_for_new_document() {
    const HOST: &str = "clean-up.test";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const VISIT1_HTML: &str = "<!doctype html><html><head><title>Reload Source</title></head><body><main id=\"content\"><h1>Visit 1</h1></main><script>window.addEventListener('pagehide', () => { navigator.sendBeacon('/js/adobe-analytics.js', 'bye'); fetch('/js/adobe-analytics.js', { keepalive: true }); });</script></body></html>";
    const VISIT2_CHALLENGE_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><script src=\"/js/adobe-analytics.js\" onload=\"document.title = 'Cleared reload'; document.getElementById('challenge').outerHTML = '<main id=content><h1>Cleared reload</h1><p>Passed.</p></main>';\"></script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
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
        "b3-same-reload",
        &settings,
        |_| {},
    );
    let page =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "b3-same-reload" }))).page_id;

    let url = proving_ground.url(HOST, "/reload-chal");
    // Visit 1: 200 OK page with pagehide beacons to /js/adobe-analytics.js.
    let (visit1, hits1) = goto_with_route(&mut engine, 3, &page, "**/reload-chal", &url, |_, _| {
        RouteHtml {
            status: 200,
            headers: None,
            body: VISIT1_HTML.to_owned(),
        }
    });
    assert!(visit1["error"].is_null(), "{visit1}");
    assert_eq!(hits1, 1);

    // Visit 2: reload exact same URL now serving a 403 challenge requiring
    // `/js/adobe-analytics.js` (same URL + list as Visit 1's departing beacon).
    let (visit2, hits2) = goto_with_route(&mut engine, 4, &page, "**/reload-chal", &url, |_, _| {
        RouteHtml {
            status: 403,
            headers: None,
            body: VISIT2_CHALLENGE_HTML.to_owned(),
        }
    });
    assert!(
        visit2["error"].is_null(),
        "same-URL reload challenge must still run filter_retry and clear: {visit2}"
    );
    assert_eq!(
        hits2, 2,
        "reloaded challenge must load once initially and once on filter_retry"
    );
    let cleared = engine.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(cleared["result"]["value"], json!(true), "{cleared}");
    assert_eq!(
        proving_ground_request_count(&proving_ground, HOST, TRACKER),
        1,
        "blocked script must load once during filter_retry"
    );

    let finished = engine.ask(6, "run.finish", &json!({ "run_id": "b3-same-reload" }));
    let _ = engine.finish();

    let ladder = ladder_trace_entries(&env, "b3-same-reload");
    assert!(
        ladder.iter().any(|entry| {
            entry["step"] == json!("filter_retry")
                && entry["outcome"] == json!("passed")
                && entry["reason"] == json!("filter_retry_cleared")
        }),
        "expected passed filter_retry in Run trace: {ladder:?}"
    );
    let blocking_off = provenance_entries(&env, "b3-same-reload", "blocking_off");
    assert!(
        blocking_off.iter().any(|entry| {
            entry["reason"] == json!("challenge")
                && entry["learned"] == json!(true)
                && entry["domain"] == json!(HOST)
        }),
        "expected blocking_off.learned == true for clean-up.test: {blocking_off:?}"
    );
    let flagged = provenance_entries(&env, "b3-same-reload", FILTER_VENDOR_FLAGGED);
    assert_eq!(flagged.len(), 1, "{flagged:?}");
    assert_eq!(flagged[0]["domain"], json!(HOST), "{flagged:?}");
    assert!(
        finish_warnings(&finished)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED)),
        "expected filter_vendor_flagged warning in run.finish: {finished}"
    );
}

/// Non-regression for #1065 R2 Blocker B2 on legitimate documents: a challenge
/// page served with `Referrer-Policy: no-referrer` (after departing a prior
/// document) AND a challenge page embedding a same-process `<iframe>` whose
/// blocked script clears via `postMessage` both still record their blocked
/// script, run `filter_retry`, clear cleanly, learn `clean-up.test` off, and
/// emit `filter_vendor_flagged` (ADR 0047; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn no_referrer_and_same_process_iframe_challenges_still_trigger_filter_retry() {
    const HOST: &str = "clean-up.test";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const NO_REF_CHALLENGE_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><script src=\"/js/adobe-analytics.js\" onload=\"document.title = 'Cleared no-ref'; document.getElementById('challenge').outerHTML = '<main id=content><h1>Cleared no-ref</h1><p>Passed.</p></main>';\"></script></body></html>";
    const SAME_PROC_PARENT_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><iframe src=\"/same-process-frame\" width=\"200\" height=\"80\"></iframe><script>window.addEventListener('message', (ev) => { if (ev.data === 'cleared') { document.title = 'Cleared same-process iframe'; const el = document.getElementById('challenge'); if (el) el.outerHTML = '<main id=\"content\"><h1>Cleared same-process iframe</h1><p>Passed.</p></main>'; } });</script></body></html>";
    const SAME_PROC_FRAME_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Same-process Frame</title></head><body><script src=\"/js/adobe-analytics.js\" onload=\"window.parent.postMessage('cleared', '*')\"></script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
        ),
        (
            "session".to_owned(),
            json!({ "recovery": { "human_pause": false } }),
        ),
    ]);

    // Sub-case A: Referrer-Policy: no-referrer challenge after departing a prior page.
    let mut engine_a = started_with(
        &env,
        &cache,
        &proving_ground,
        "b2-legit-noref",
        &settings,
        |_| {},
    );
    let page_a =
        opened(&engine_a.ask(2, "run.new_page", &json!({ "run_id": "b2-legit-noref" }))).page_id;
    let prior_url = proving_ground.url("5.access.test", "/version");
    let prior = engine_a.ask(
        3,
        "page.goto",
        &json!({ "page_id": page_a, "url": prior_url }),
    );
    assert_eq!(prior["result"]["response"]["status"], json!(200), "{prior}");

    let noref_url = proving_ground.url(HOST, "/no-referrer-challenge");
    let (reply_a, hits_a) = goto_with_route(
        &mut engine_a,
        4,
        &page_a,
        "**/no-referrer-challenge",
        &noref_url,
        |_, _| RouteHtml {
            status: 403,
            headers: Some(json!({ "referrer-policy": "no-referrer" })),
            body: NO_REF_CHALLENGE_HTML.to_owned(),
        },
    );
    assert!(
        reply_a["error"].is_null(),
        "no-referrer challenge must clear via filter_retry: {reply_a}"
    );
    assert_eq!(hits_a, 2);
    let cleared_a = engine_a.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": page_a,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(cleared_a["result"]["value"], json!(true), "{cleared_a}");
    assert_eq!(
        proving_ground_request_count(&proving_ground, HOST, TRACKER),
        1
    );
    let finished_a = engine_a.ask(6, "run.finish", &json!({ "run_id": "b2-legit-noref" }));
    let _ = engine_a.finish();
    assert!(
        provenance_entries(&env, "b2-legit-noref", "blocking_off")
            .iter()
            .any(|e| e["learned"] == json!(true) && e["domain"] == json!(HOST))
    );
    assert_eq!(
        provenance_entries(&env, "b2-legit-noref", FILTER_VENDOR_FLAGGED).len(),
        1
    );
    assert!(
        finish_warnings(&finished_a)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
    );

    // Sub-case B: same-process iframe challenge.
    let mut engine_b = started_with(
        &env,
        &cache,
        &proving_ground,
        "b2-same-proc-iframe",
        &settings,
        |_| {},
    );
    let page_b = opened(&engine_b.ask(
        2,
        "run.new_page",
        &json!({ "run_id": "b2-same-proc-iframe" }),
    ))
    .page_id;
    let parent_url = proving_ground.url(HOST, "/same-process-framed-challenge");
    let matcher = json!({
        "kind": "regex",
        "pattern": "/(same-process-framed-challenge|same-process-frame)$"
    });
    let (reply_b, hits_b) = goto_with_matcher(
        &mut engine_b,
        3,
        &page_b,
        &matcher,
        &parent_url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/same-process-frame") {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: SAME_PROC_FRAME_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 403,
                    headers: None,
                    body: SAME_PROC_PARENT_HTML.to_owned(),
                }
            }
        },
    );
    assert!(
        reply_b["error"].is_null(),
        "same-process iframe challenge must clear via filter_retry: {reply_b}"
    );
    assert_eq!(
        hits_b, 4,
        "same-process iframe challenge must load parent+frame initially and once on retry"
    );
    let cleared_b = engine_b.ask(
        4,
        "page.evaluate",
        &json!({
            "page_id": page_b,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(cleared_b["result"]["value"], json!(true), "{cleared_b}");
    assert_eq!(
        proving_ground_request_count(&proving_ground, HOST, TRACKER),
        2
    );
    let finished_b = engine_b.ask(5, "run.finish", &json!({ "run_id": "b2-same-proc-iframe" }));
    let _ = engine_b.finish();
    assert!(
        provenance_entries(&env, "b2-same-proc-iframe", "blocking_off")
            .iter()
            .any(|e| e["learned"] == json!(true) && e["domain"] == json!(HOST))
    );
    assert_eq!(
        provenance_entries(&env, "b2-same-proc-iframe", FILTER_VENDOR_FLAGGED).len(),
        1
    );
    assert!(
        finish_warnings(&finished_b)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
    );
}

/// Regression for #1065 R3 Blocker B1: visiting `/same-process-frame` as a
/// top-level document and then navigating to `/same-process-framed-challenge`
/// (a 403 challenge embedding `<iframe src="/same-process-frame">` whose
/// blocked tracker script clears via `postMessage`) must not reject the live
/// subframe's blocked script against main-frame `departing_urls` — `filter_retry`
/// must run, clear the challenge, learn `clean-up.test` off, and emit
/// `filter_vendor_flagged` (ADR 0047; ticket #1065).
///
/// Covers: `story:8-67`
#[test]
fn same_process_iframe_matching_prior_visited_url_still_triggers_filter_retry() {
    const HOST: &str = "clean-up.test";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const STANDALONE_FRAME_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Standalone</title></head><body><main id=\"standalone\"><h1>Prior top-level visit</h1></main></body></html>";
    const SAME_PROC_PARENT_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><iframe src=\"/same-process-frame\" width=\"200\" height=\"80\"></iframe><script>window.addEventListener('message', (ev) => { if (ev.data === 'cleared') { document.title = 'Cleared same-process iframe'; const el = document.getElementById('challenge'); if (el) el.outerHTML = '<main id=\"content\"><h1>Cleared same-process iframe</h1><p>Passed.</p></main>'; } });</script></body></html>";
    const SAME_PROC_FRAME_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Same-process Frame</title></head><body><script src=\"/js/adobe-analytics.js\" onload=\"window.parent.postMessage('cleared', '*')\"></script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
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
        "r3-b1-subframe",
        &settings,
        |_| {},
    );
    let page =
        opened(&engine.ask(2, "run.new_page", &json!({ "run_id": "r3-b1-subframe" }))).page_id;

    // Visit 1: top-level navigation to `/same-process-frame` puts that URL
    // into main-frame `departing_urls` once Visit 2 commits.
    let frame_url = proving_ground.url(HOST, "/same-process-frame");
    let (visit1, hits1) = goto_with_route(
        &mut engine,
        3,
        &page,
        "**/same-process-frame",
        &frame_url,
        |_, _| RouteHtml {
            status: 200,
            headers: None,
            body: STANDALONE_FRAME_HTML.to_owned(),
        },
    );
    assert!(visit1["error"].is_null(), "Visit 1 failed: {visit1}");
    assert_eq!(hits1, 1);

    // Visit 2: 403 challenge embedding `<iframe src="/same-process-frame">`
    // whose blocked tracker clears the challenge.
    let challenge_url = proving_ground.url(HOST, "/same-process-framed-challenge");
    let matcher = json!({
        "kind": "regex",
        "pattern": "/(same-process-framed-challenge|same-process-frame)$"
    });
    let (visit2, hits2) = goto_with_matcher(
        &mut engine,
        4,
        &page,
        &matcher,
        &challenge_url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/same-process-frame") {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: SAME_PROC_FRAME_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 403,
                    headers: None,
                    body: SAME_PROC_PARENT_HTML.to_owned(),
                }
            }
        },
    );
    assert!(
        visit2["error"].is_null(),
        "live same-process subframe matching prior top-level URL must clear via filter_retry: {visit2}"
    );
    assert_eq!(
        hits2, 4,
        "challenge must load parent+frame initially and once on filter_retry"
    );
    let cleared = engine.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(cleared["result"]["value"], json!(true), "{cleared}");
    assert_eq!(
        proving_ground_request_count(&proving_ground, HOST, TRACKER),
        1,
        "subframe tracker must be blocked initially and loaded once on filter_retry"
    );

    let finished = engine.ask(6, "run.finish", &json!({ "run_id": "r3-b1-subframe" }));
    let _ = engine.finish();

    let ladder = ladder_trace_entries(&env, "r3-b1-subframe");
    assert_eq!(ladder.len(), 1, "{ladder:?}");
    assert_eq!(ladder[0]["step"], json!("filter_retry"), "{ladder:?}");
    assert_eq!(ladder[0]["outcome"], json!("passed"), "{ladder:?}");
    assert_eq!(
        ladder[0]["reason"],
        json!("filter_retry_cleared"),
        "{ladder:?}"
    );
    assert!(
        provenance_entries(&env, "r3-b1-subframe", "blocking_off")
            .iter()
            .any(|e| e["learned"] == json!(true) && e["domain"] == json!(HOST))
    );
    assert_eq!(
        provenance_entries(&env, "r3-b1-subframe", FILTER_VENDOR_FLAGGED).len(),
        1
    );
    assert!(
        finish_warnings(&finished)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
    );
}

/// Regression for #1065 R4 Blockers B1 + S2 on real Chromium:
/// - Sub-case A (B1): creating and removing 70 transient iframes on a challenge
///   page (`Page.frameAttached` + `Page.frameDetached(remove)`) must not evict
///   a live same-process subframe whose URL matches a prior top-level visit;
///   its blocked script still triggers `filter_retry`, clears, learns off, and
///   emits `filter_vendor_flagged`.
/// - Sub-case B (S2): creating and removing 70 transient iframes on an
///   unblocked challenge page must not evict the previous document's departing
///   `no-referrer` subframe from `departing_frames`, so its `pagehide` beacon
///   triggers zero `filter_retry`.
///
/// Covers: `story:8-67`
#[test]
fn transient_iframe_churn_preserves_live_subframe_and_departing_subframe_rejection() {
    const HOST: &str = "clean-up.test";
    const TRACKER: &str = "/js/adobe-analytics.js";
    const STANDALONE_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Prior</title></head><body><main id=\"standalone\"><h1>Prior visit</h1></main></body></html>";
    const CHURN_CHALLENGE_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><iframe id=\"live-frame\" src=\"about:blank\" width=\"200\" height=\"80\"></iframe><script>window.addEventListener('message', (ev) => { if (ev.data === 'cleared') { document.title = 'Cleared after churn'; const el = document.getElementById('challenge'); if (el) el.outerHTML = '<main id=\"content\"><h1>Cleared after churn</h1><p>Passed.</p></main>'; } }); for (let i = 0; i < 70; i++) { const f = document.createElement('iframe'); document.body.appendChild(f); f.remove(); } document.getElementById('live-frame').src = '/churn-frame';</script></body></html>";
    const CHURN_FRAME_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Live Frame</title></head><body><script src=\"/js/adobe-analytics.js\" onload=\"window.parent.postMessage('cleared', '*')\"></script></body></html>";
    const LEAVE_PARENT_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Leave Parent</title></head><body><main id=\"leave\"><h1>Leaving</h1></main><iframe src=\"/departing-noref-frame\" width=\"200\" height=\"80\"></iframe></body></html>";
    const LEAVE_SUBFRAME_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>Departing Sub</title></head><body><script>window.addEventListener('pagehide', () => { fetch('/js/adobe-analytics.js', { keepalive: true }); });</script></body></html>";
    const UNBLOCKED_CHURN_HTML: &str = "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Just a moment...</title></head><body><main id=\"challenge\"><h1>Checking your browser</h1><p>Enable JavaScript and cookies to continue.</p></main><script>for (let i = 0; i < 70; i++) { const f = document.createElement('iframe'); document.body.appendChild(f); f.remove(); }</script></body></html>";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 10_000, "challenge": 30_000 }),
        ),
        (
            "session".to_owned(),
            json!({ "recovery": { "human_pause": false } }),
        ),
    ]);

    // Sub-case A (B1): 70 transient iframes must not evict live subframe.
    let mut engine_a = started_with(
        &env,
        &cache,
        &proving_ground,
        "r4-b1-churn",
        &settings,
        |_| {},
    );
    let page_a =
        opened(&engine_a.ask(2, "run.new_page", &json!({ "run_id": "r4-b1-churn" }))).page_id;

    let prior_url = proving_ground.url(HOST, "/churn-frame");
    let (visit1, hits1) = goto_with_route(
        &mut engine_a,
        3,
        &page_a,
        "**/churn-frame",
        &prior_url,
        |_, _| RouteHtml {
            status: 200,
            headers: None,
            body: STANDALONE_HTML.to_owned(),
        },
    );
    assert!(visit1["error"].is_null(), "Visit 1 failed: {visit1}");
    assert_eq!(hits1, 1);

    let challenge_url = proving_ground.url(HOST, "/churn-framed-challenge");
    let matcher_a = json!({
        "kind": "regex",
        "pattern": "/(churn-framed-challenge|churn-frame)$"
    });
    let (visit2, hits2) = goto_with_matcher(
        &mut engine_a,
        4,
        &page_a,
        &matcher_a,
        &challenge_url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/churn-frame") {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: CHURN_FRAME_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 403,
                    headers: None,
                    body: CHURN_CHALLENGE_HTML.to_owned(),
                }
            }
        },
    );
    assert!(
        visit2["error"].is_null(),
        "live subframe surviving 70 transient iframe attach+detach cycles must clear via filter_retry: {visit2}"
    );
    assert_eq!(
        hits2, 4,
        "challenge must load parent+frame initially and once on filter_retry"
    );
    let cleared = engine_a.ask(
        5,
        "page.evaluate",
        &json!({
            "page_id": page_a,
            "function": "() => document.querySelector('#content') !== null",
        }),
    );
    assert_eq!(cleared["result"]["value"], json!(true), "{cleared}");
    assert_eq!(
        proving_ground_request_count(&proving_ground, HOST, TRACKER),
        1,
        "subframe tracker must be blocked initially and loaded once on filter_retry"
    );
    let finished_a = engine_a.ask(6, "run.finish", &json!({ "run_id": "r4-b1-churn" }));
    let _ = engine_a.finish();
    assert!(
        provenance_entries(&env, "r4-b1-churn", "blocking_off")
            .iter()
            .any(|e| e["learned"] == json!(true) && e["domain"] == json!(HOST))
    );
    assert_eq!(
        provenance_entries(&env, "r4-b1-churn", FILTER_VENDOR_FLAGGED).len(),
        1
    );
    assert!(
        finish_warnings(&finished_a)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
    );

    // Sub-case B (S2): 70 transient iframes on D2 must not evict D1's departing subframe.
    let short_settings = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({ "challenge_wait": 150, "challenge": 5_000 }),
        ),
        (
            "session".to_owned(),
            json!({ "recovery": { "human_pause": false } }),
        ),
    ]);
    let mut engine_b = started_with(
        &env,
        &cache,
        &proving_ground,
        "r4-s2-churn",
        &short_settings,
        |_| {},
    );
    let page_b =
        opened(&engine_b.ask(2, "run.new_page", &json!({ "run_id": "r4-s2-churn" }))).page_id;

    let leave_url = proving_ground.url(HOST, "/leave-sub-churn");
    let matcher_leave = json!({
        "kind": "regex",
        "pattern": "/(leave-sub-churn|departing-noref-frame)$"
    });
    let (leave_reply, leave_hits) = goto_with_matcher(
        &mut engine_b,
        3,
        &page_b,
        &matcher_leave,
        &leave_url,
        |_, handle| {
            let req_url = handle["params"]["request"]["url"]
                .as_str()
                .unwrap_or_default();
            if req_url.ends_with("/departing-noref-frame") {
                RouteHtml {
                    status: 200,
                    headers: Some(json!({ "referrer-policy": "no-referrer" })),
                    body: LEAVE_SUBFRAME_HTML.to_owned(),
                }
            } else {
                RouteHtml {
                    status: 200,
                    headers: None,
                    body: LEAVE_PARENT_HTML.to_owned(),
                }
            }
        },
    );
    assert!(
        leave_reply["error"].is_null(),
        "leave page failed: {leave_reply}"
    );
    assert_eq!(leave_hits, 2);

    let unblocked_url = proving_ground.url("5.access.test", "/unblocked-churn-interstitial");
    let (chal_reply, chal_hits) = goto_with_route(
        &mut engine_b,
        4,
        &page_b,
        "**/unblocked-churn-interstitial",
        &unblocked_url,
        |_, _| RouteHtml {
            status: 403,
            headers: None,
            body: UNBLOCKED_CHURN_HTML.to_owned(),
        },
    );
    assert_eq!(
        chal_reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "{chal_reply}"
    );
    let steps = chal_reply["error"]["data"]["steps"]
        .as_array()
        .expect("steps present");
    assert!(
        !steps.iter().any(|s| s["step"] == json!("filter_retry")),
        "departing subframe beacon must stay rejected despite 70 transient iframes on D2: {steps:?}"
    );
    assert_eq!(chal_hits, 1);
    let finished_b = engine_b.ask(5, "run.finish", &json!({ "run_id": "r4-s2-churn" }));
    let _ = engine_b.finish();
    assert!(
        !finish_warnings(&finished_b)
            .into_iter()
            .any(|w| w["code"] == json!(FILTER_VENDOR_FLAGGED))
    );
    assert_eq!(
        provenance_entries(&env, "r4-s2-churn", "blocking_off"),
        Vec::<Value>::new()
    );
    assert_eq!(
        provenance_entries(&env, "r4-s2-churn", FILTER_VENDOR_FLAGGED),
        Vec::<Value>::new()
    );
}
