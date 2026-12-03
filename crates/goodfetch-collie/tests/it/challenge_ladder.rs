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
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests read Run trace files and poll on the test thread, never an async worker (ADR 0060)"
)]

use std::time::Duration;

use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use serde_json::{Map, Value, json};

use crate::page::{opened, started_with};

const SEED: u64 = 1058;

/// Reads all `challenge_ladder` Provenance entries written to `run_id`'s Run trace.
fn ladder_trace_entries(env: &TestEnv, run_id: &str) -> Vec<Value> {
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
/// Covers: story:8-66, story:8-68, story:8-95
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
/// Covers: story:8-74, story:8-75, story:8-95, error:challenge_unsolved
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
/// Covers: story:8-77
#[test]
fn challenge_timeout_bounds_the_ladder_without_expiring_navigation_timeout() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    // 1. `timeout.navigation` (400 ms) is shorter than `timeout.challenge_wait`
    // (900 ms): the ladder completes its timed wait and raises
    // `challenge_unsolved` (not `deadline_exceeded` on `timeout.navigation`).
    let nav_short = Map::from_iter([
        ("egress".to_owned(), json!({ "offline": true })),
        (
            "timeout".to_owned(),
            json!({
                "navigation": 2_000,
                "challenge_wait": 600,
                "challenge": 5_000,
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
    let url = proving_ground.url("5.access.test", "/corpus/interstitial");
    // Pass per-call `timeout` shorter than `timeout.challenge_wait` once loaded.
    let reply = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": url, "timeout": 1_500 }),
    );
    assert_eq!(
        reply["error"]["data"]["code"],
        json!("challenge_unsolved"),
        "expected challenge_unsolved rather than navigation deadline_exceeded: {reply}"
    );
    let _ = engine.ask(4, "run.finish", &json!({ "run_id": "nav-excl" }));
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
/// Covers: story:8-95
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
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 3,
        "method": "page.goto",
        "params": { "page_id": page, "url": url },
    }));
    // Wait until the challenge page is loaded and the ladder is waiting (the
    // engine stays quiet while `waiting` sleeps).
    assert!(
        engine.is_quiet_for(Duration::from_millis(600)),
        "ladder should be waiting quietly on the challenge page"
    );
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
/// Covers: story:8-77, setting:timeout.challenge_wait, setting:timeout.challenge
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
