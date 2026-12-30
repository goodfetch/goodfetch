//! End-to-end Run trace Timeline integration tests for `#1032` (`story:12-66`,
//! `story:12-68`; ADRs 0048, 0079, 0080, 0089, 0099, 0100, 0102, 0104, 0113,
//! 0114, 0121, 0140):
//! - Calls recorded in the form their Client wrote them (`page.waitForURL` from
//!   TypeScript, `page.wait_for_url` from Python, `page wait-for-url` from the
//!   CLI).
//! - All 7 Human pause endings (`condition`, `done`, `hand_back`, `declined`,
//!   `timeout`, program `$/cancel`, and `call_cancelled` with `by` and `closed`),
//!   plus a program-cancelled non-pause call kept strictly apart from
//!   `call_cancelled`, and a failed page route handler showing exception type
//!   and message.
//! - Settings changed on resume with their layer, Lent page attach start/end/
//!   reason, refused CDP commands, ungated requests observed with zero `Fetch`
//!   messages, and seeded Timeline entries (Decision provider consent, Agent
//!   tool failure, Success check failure, `page_navigated_during_call`
//!   navigation, and service worker requests).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests drive real Daemon/CLI processes and poll live Timeline steps"
)]

use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::{Form, Product};
use goodfetch_protocol::connection::Surface;
#[cfg(unix)]
use goodfetch_protocol::home::RUN_TRACE_CDP_COMMANDS;
use goodfetch_protocol::home::{RUN_TRACE_REQUESTS, RUN_TRACE_SEGMENT_PREFIX};
use goodfetch_protocol::run_trace::{TimelineException, TimelineKind};
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    BROWSERS_PATH_VARIABLE, DaemonEndpoint, ProvingGround, RuntimeFile, TestEnv, browser_cache, cli,
};
use serde_json::{Map, Value, json};

use crate::COLLIE;
use crate::daemon::{StopsTheDaemon, runtime_file};
use crate::daemon_run::{ANY_PORT, Foreground, opened as open_daemon, token, took_a_free_port};
use crate::page::{allow_private, opened};

const SEED: u64 = 1032;

fn proving_ground_settings(proving_ground: &ProvingGround, extra: Map<String, Value>) -> Value {
    let mut resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    if let Some(Value::Object(own)) = extra
        .get("network")
        .and_then(|network| network.get("resolve"))
    {
        resolve.extend(own.clone());
    }
    let mut settings = extra;
    allow_private(&mut settings, resolve.keys());
    settings
        .entry("network")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .expect("test `network` settings are an object")
        .insert("resolve".to_owned(), Value::Object(resolve));
    Value::Object(settings)
}

fn open_surface_with_token(
    endpoint: &DaemonEndpoint,
    auth_token: &str,
    surface: Surface,
) -> DaemonClient {
    let hello = Hello::needing(Product::Collie)
        .surface(surface)
        .token(auth_token);
    DaemonClient::opened(endpoint, &hello)
}

fn open_surface(env: &TestEnv, endpoint: &DaemonEndpoint, surface: Surface) -> DaemonClient {
    open_surface_with_token(endpoint, &token(env), surface)
}

fn read_all_steps(client: &mut DaemonClient, call_id: &mut i64, run_id: &str) -> Vec<Value> {
    let id = *call_id;
    *call_id += 1;
    let reply = client.call(
        id,
        "run.timeline",
        &json!({ "run_id": run_id, "limit": 500 }),
    );
    reply["result"]["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("expected steps array: {reply}"))
        .clone()
}

fn wait_for_reply(client: &mut DaemonClient, id: i64) -> Value {
    loop {
        let message = client
            .next()
            .unwrap_or_else(|| panic!("connection closed waiting for reply {id}"));
        if message.get("id") == Some(&json!(id)) {
            return message;
        }
    }
}

fn wait_for_pause_active(person: &mut DaemonClient, call_id: &mut i64, page_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let id = *call_id;
        *call_id += 1;
        let needs = person.call(id, "needs_you.list", &json!({}));
        let active = needs["result"]["items"].as_array().is_some_and(|items| {
            items.iter().any(|item| {
                item["kind"] == json!("human_pause") && item["details"]["page"] == json!(page_id)
            })
        });
        if active {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("timed out waiting for active Human pause on {page_id}");
}

/// Calls made from the TypeScript SDK, the Python SDK, and the CLI appear on
/// the Timeline in each Client's own form (`page.waitForURL`,
/// `page.wait_for_url`, and `page wait-for-url`; ADR 0099).
///
/// Covers: `story:12-66`, `operation:run.timeline`
#[test]
fn calls_from_typescript_python_and_cli_appear_in_each_clients_form_on_timeline() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("foreground Daemon listens on TCP");
    };

    let mut ts_client = open_surface(&env, &endpoint, Surface::SdkTypescript);
    let mut py_client = open_surface(&env, &endpoint, Surface::SdkPython);
    let mut cli_client = open_surface(&env, &endpoint, Surface::Cli);

    let mut extra = Map::new();
    extra.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "frame_interval": 0 }),
    );
    let started = ts_client.call(
        1,
        "run.start",
        &json!({
            "run_id": "forms-run",
            "settings": proving_ground_settings(&proving_ground, extra),
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let page = opened(&ts_client.call(2, "run.new_page", &json!({ "run_id": "forms-run" })));
    let events_url = proving_ground.url("access.test", "/page-events");
    let went = ts_client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": events_url }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");

    let url_matcher = json!({ "kind": "glob", "pattern": "**/page-events" });

    // 1. TypeScript SDK form -> `page.waitForURL`.
    let ts_wait = ts_client.call(
        4,
        "page.wait_for_url",
        &json!({ "page_id": page.page_id, "url": url_matcher }),
    );
    assert!(ts_wait.get("result").is_some(), "{ts_wait}");

    // 2. Python SDK form -> `page.wait_for_url`.
    let py_wait = py_client.call(
        1,
        "page.wait_for_url",
        &json!({ "page_id": page.page_id, "url": url_matcher }),
    );
    assert!(py_wait.get("result").is_some(), "{py_wait}");

    // 3. CLI surface form -> `page wait-for-url`, plus a real CLI subprocess call
    //    (`page aria-snapshot`) proving the CLI binary sets the CLI form end-to-end.
    let cli_wait = cli_client.call(
        1,
        "page.wait_for_url",
        &json!({ "page_id": page.page_id, "url": url_matcher }),
    );
    assert!(cli_wait.get("result").is_some(), "{cli_wait}");

    let cli_out = cli(&env, COLLIE)
        .args([
            "page",
            "aria-snapshot",
            &page.page_id.0,
            "--daemon",
            "--json",
        ])
        .env("GOODFETCH_URL", format!("ws://{address}"))
        .env("GOODFETCH_TOKEN", token(&env))
        .run()
        .unwrap();
    assert_eq!(cli_out.exit, Some(0), "{cli_out}");

    let mut call_id = 10;
    let steps = read_all_steps(&mut ts_client, &mut call_id, "forms-run");

    assert!(
        steps.iter().any(|step| {
            step["kind"] == json!("call")
                && step["operation"] == json!("page.wait_for_url")
                && step["client_form"] == json!("typescript")
                && step["name"] == json!("page.waitForURL")
        }),
        "expected TypeScript `page.waitForURL` step on Timeline: {steps:?}"
    );
    assert!(
        steps.iter().any(|step| {
            step["kind"] == json!("call")
                && step["operation"] == json!("page.wait_for_url")
                && step["client_form"] == json!("python")
                && step["name"] == json!("page.wait_for_url")
        }),
        "expected Python `page.wait_for_url` step on Timeline: {steps:?}"
    );
    assert!(
        steps.iter().any(|step| {
            step["kind"] == json!("call")
                && step["operation"] == json!("page.wait_for_url")
                && step["client_form"] == json!("cli")
                && step["name"] == json!("page wait-for-url")
        }),
        "expected CLI `page wait-for-url` step on Timeline: {steps:?}"
    );
    assert!(
        steps.iter().any(|step| {
            step["kind"] == json!("call")
                && step["operation"] == json!("page.aria_snapshot")
                && step["client_form"] == json!("cli")
                && step["name"] == json!("page aria-snapshot")
        }),
        "expected CLI `page aria-snapshot` step on Timeline: {steps:?}"
    );

    let finished = ts_client.call(call_id, "run.finish", &json!({ "run_id": "forms-run" }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    drop(cli_client);
    drop(py_client);
    drop(ts_client);
    assert!(daemon.terminate());
}

/// Every Human pause ending (`condition`, `done`, `hand_back`, `declined`,
/// `timeout`, program `$/cancel`, and `call_cancelled` with `by` and `closed`),
/// a non-pause call cancelled by the program (`cancelled: true`, strictly apart
/// from `call_cancelled`), and a failed page route handler showing its
/// exception type and message all appear on the Timeline.
///
/// Covers: `story:12-68`, `operation:run.timeline`
#[test]
fn human_pauses_program_cancel_and_failed_page_handler_appear_on_timeline() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let cache = browser_cache(&env).unwrap();

    env.user_configuration(&proving_ground.description().reaching());
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let started_daemon = cli(&env, COLLIE)
        .env(BROWSERS_PATH_VARIABLE, &cache)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(started_daemon.exit, Some(0), "{started_daemon}");
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
    let endpoint = found.endpoint;
    let auth_token = found.token;

    let mut client = open_surface_with_token(&endpoint, &auth_token, Surface::SdkTypescript);
    let mut person = open_surface_with_token(&endpoint, &auth_token, Surface::Cli);
    let mut person_id = 1_i64;

    let mut extra = Map::new();
    extra.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "frame_interval": 0 }),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "pauses-run",
            "settings": proving_ground_settings(&proving_ground, extra),
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let page = opened(&client.call(2, "run.new_page", &json!({ "run_id": "pauses-run" })));
    let events_url = proving_ground.url("access.test", "/page-events");
    let went = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": events_url }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");

    // 1. Condition ending (`until` already holds on `/page-events`).
    let cond = client.call(
        10,
        "page.pause",
        &json!({
            "page_id": page.page_id,
            "reason": "wait-condition",
            "until": {
                "kind": "url",
                "url": { "kind": "glob", "pattern": "**/page-events" },
            },
        }),
    );
    assert_eq!(cond["result"]["resolved_by"], json!("condition"), "{cond}");

    // 2. "Done" ending by a person.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "page.pause",
        "params": { "page_id": page.page_id, "reason": "wait-done" },
    }));
    wait_for_pause_active(&mut person, &mut person_id, &page.page_id.0);
    let ans = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page.page_id, "answer": "done" }),
    );
    person_id += 1;
    assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
    let done_reply = wait_for_reply(&mut client, 11);
    assert_eq!(
        done_reply["result"]["resolved_by"],
        json!("person"),
        "{done_reply}"
    );

    // 3. "Hand back" ending by a person.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "page.pause",
        "params": { "page_id": page.page_id, "reason": "wait-hand-back" },
    }));
    wait_for_pause_active(&mut person, &mut person_id, &page.page_id.0);
    let ans = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page.page_id, "answer": "hand_back" }),
    );
    person_id += 1;
    assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
    let hb_reply = wait_for_reply(&mut client, 12);
    assert_eq!(
        hb_reply["result"]["resolved_by"],
        json!("person"),
        "{hb_reply}"
    );

    // 4. "Decline" ending by a person.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 13,
        "method": "page.pause",
        "params": { "page_id": page.page_id, "reason": "wait-decline" },
    }));
    wait_for_pause_active(&mut person, &mut person_id, &page.page_id.0);
    let ans = person.call(
        person_id,
        "page.pause_answer",
        &json!({ "page_id": page.page_id, "answer": "decline", "note": "skip login" }),
    );
    person_id += 1;
    assert_eq!(ans["result"]["accepted"], json!(true), "{ans}");
    let decl_reply = wait_for_reply(&mut client, 13);
    assert_eq!(
        decl_reply["error"]["data"]["code"],
        json!("human_pause_declined"),
        "{decl_reply}"
    );

    // 5. Timeout ending.
    let timed_out = client.call(
        14,
        "page.pause",
        &json!({ "page_id": page.page_id, "reason": "wait-timeout", "timeout": 50 }),
    );
    assert_eq!(
        timed_out["error"]["data"]["code"],
        json!("deadline_exceeded"),
        "{timed_out}"
    );

    // 6. Program cancel (`$/cancel`) of a Human pause.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 15,
        "method": "page.pause",
        "params": { "page_id": page.page_id, "reason": "wait-cancel" },
    }));
    wait_for_pause_active(&mut person, &mut person_id, &page.page_id.0);
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": 15 },
    }));
    let cancel_pause_reply = wait_for_reply(&mut client, 15);
    assert_eq!(
        cancel_pause_reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "{cancel_pause_reply}"
    );

    // 7. Non-pause call cancelled by the program (`$/cancel`), strictly apart from `call_cancelled`.
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 16,
        "method": "page.wait_for_url",
        "params": {
            "page_id": page.page_id,
            "url": { "kind": "glob", "pattern": "**/never-matches-1032" },
            "timeout": 30000,
        },
    }));
    std::thread::sleep(Duration::from_millis(80));
    client.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": 16 },
    }));
    let cancel_call_reply = wait_for_reply(&mut client, 16);
    assert_eq!(
        cancel_call_reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "{cancel_call_reply}"
    );

    // 8. `call_cancelled` ending of a Human pause with `by` and `closed` (page closed under it).
    let page2 = opened(&client.call(17, "run.new_page", &json!({ "run_id": "pauses-run" })));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 18,
        "method": "page.pause",
        "params": { "page_id": page2.page_id, "reason": "wait-closed" },
    }));
    wait_for_pause_active(&mut person, &mut person_id, &page2.page_id.0);
    let closed = person.call(
        person_id,
        "page.close",
        &json!({ "page_id": page2.page_id }),
    );
    assert!(closed.get("result").is_some(), "{closed}");
    let closed_pause_reply = wait_for_reply(&mut client, 18);
    assert_eq!(
        closed_pause_reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "{closed_pause_reply}"
    );

    // 9. Failed page route handler showing exception type and message on the Timeline.
    let mut route_client = open_surface_with_token(&endpoint, &auth_token, Surface::SdkTypescript);
    route_client.send(&json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "page.route",
        "params": {
            "page_id": page.page_id,
            "url": { "kind": "glob", "pattern": "**/page-events/forms" },
        },
    }));
    std::thread::sleep(Duration::from_millis(120));
    let forms_url = proving_ground.url("access.test", "/page-events/forms");
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 21,
        "method": "page.goto",
        "params": { "page_id": page.page_id, "url": forms_url },
    }));
    // Answer the incoming `route.handle` request with a `page_handler_failed` exception.
    loop {
        let msg = route_client.next().expect("expected route.handle request");
        if msg.get("method") == Some(&json!("route.handle")) {
            let req_id = msg["id"].clone();
            route_client.send(&json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32000,
                    "message": "route handler boom",
                    "data": {
                        "code": "page_handler_failed",
                        "retryable": false,
                        "exception_type": "TypeError",
                        "exception_message": "route handler boom",
                    }
                }
            }));
            break;
        }
    }
    let route_sub_ended = wait_for_reply(&mut route_client, 20);
    assert_eq!(
        route_sub_ended["error"]["data"]["code"],
        json!("page_handler_failed"),
        "{route_sub_ended}"
    );
    let _ = wait_for_reply(&mut client, 21);
    drop(route_client);

    let mut call_id = 30;
    let steps = read_all_steps(&mut client, &mut call_id, "pauses-run");

    // Verify all 7 Human pause endings on the Timeline.
    let find_pause = |reason: &str| {
        steps
            .iter()
            .find(|s| s["kind"] == json!("human_pause") && s["reason"] == json!(reason))
            .unwrap_or_else(|| panic!("missing human_pause for reason `{reason}`: {steps:?}"))
    };
    assert_eq!(
        find_pause("wait-condition")["pause_ended"],
        json!("condition")
    );
    assert_eq!(find_pause("wait-done")["pause_ended"], json!("done"));
    assert_eq!(
        find_pause("wait-hand-back")["pause_ended"],
        json!("hand_back")
    );
    let decl_step = find_pause("wait-decline");
    assert_eq!(decl_step["pause_ended"], json!("declined"));
    assert_eq!(decl_step["outcome"], json!("human_pause_declined"));
    let timeout_step = find_pause("wait-timeout");
    assert_eq!(timeout_step["pause_ended"], json!("timeout"));
    assert_eq!(timeout_step["outcome"], json!("deadline_exceeded"));

    let cancel_pause_step = find_pause("wait-cancel");
    assert_eq!(cancel_pause_step["pause_ended"], json!("cancelled"));
    assert_eq!(cancel_pause_step["cancelled"], json!(true));
    assert!(cancel_pause_step["call_cancelled"].is_null());

    let closed_pause_step = find_pause("wait-closed");
    assert_eq!(closed_pause_step["pause_ended"], json!("call_cancelled"));
    assert!(closed_pause_step["cancelled"].is_null());
    assert_eq!(closed_pause_step["call_cancelled"]["by"], json!("program"));
    assert_eq!(closed_pause_step["call_cancelled"]["closed"], json!("page"));

    // Verify program-cancelled non-pause call is shown as cancelled apart from `call_cancelled`.
    let cancelled_call = steps
        .iter()
        .find(|s| {
            s["kind"] == json!("call")
                && s["operation"] == json!("page.wait_for_url")
                && s["name"] == json!("page.waitForURL")
                && s["cancelled"] == json!(true)
        })
        .unwrap_or_else(|| panic!("missing program-cancelled page.waitForURL step: {steps:?}"));
    assert_eq!(cancelled_call["outcome"], json!("cancelled"));
    assert!(cancelled_call["call_cancelled"].is_null());

    // Verify failed page route handler carries exception type and message.
    let handler_step = steps
        .iter()
        .find(|s| {
            s["kind"] == json!("handler")
                && s["outcome"] == json!("page_handler_failed")
                && s["exception"]["exception_type"] == json!("TypeError")
                && s["exception"]["message"] == json!("route handler boom")
        })
        .unwrap_or_else(|| panic!("missing failed page handler Timeline step: {steps:?}"));
    assert_eq!(handler_step["operation"], json!("route.handle"));

    let finished = client.call(call_id, "run.finish", &json!({ "run_id": "pauses-run" }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    drop(person);
    drop(client);
}

/// Resumed setting changes with their layer, Lent page attach start/end/reason,
/// refused CDP commands, ungated requests (observed from Network events with
/// zero `Fetch` messages), and seeded Timeline entries (Decision provider
/// consent, Agent tool failure, Success check failure,
/// `page_navigated_during_call` navigation, and service worker requests) all
/// surface through `run.timeline`.
///
/// Covers: `story:12-66`, `story:12-68`, `operation:run.timeline`
#[cfg(unix)]
#[test]
fn timeline_records_resumed_settings_lent_page_refused_ungated_and_seeded_entries() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");

    let mut client = open_daemon(&env, &endpoint);

    // 1. Start with `timeout.action = 10000`, pause, resume with `timeout.action = 12000`.
    let clean_filters = json!({
        "ads": false,
        "trackers": false,
        "annoyances": false,
        "first_party_scripts": false,
    });
    let clean_browser = json!({
        "cdp_command_log": true,
        "block_resources": [],
        "service_workers": "block",
    });
    let mut initial = Map::new();
    initial.insert("filter_lists".to_owned(), clean_filters.clone());
    initial.insert("browser".to_owned(), clean_browser.clone());
    initial.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "frame_interval": 0 }),
    );
    initial.insert("timeout".to_owned(), json!({ "action": 10000 }));
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "rich-run",
            "settings": proving_ground_settings(&proving_ground, initial),
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let paused = client.call(2, "run.pause", &json!({ "run_id": "rich-run" }));
    assert!(paused.get("result").is_some(), "{paused}");

    let mut resumed_extra = Map::new();
    resumed_extra.insert("filter_lists".to_owned(), clean_filters);
    resumed_extra.insert("browser".to_owned(), clean_browser);
    resumed_extra.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "frame_interval": 0 }),
    );
    resumed_extra.insert("timeout".to_owned(), json!({ "action": 12000 }));
    let resumed = client.call(
        3,
        "run.resume",
        &json!({
            "run_id": "rich-run",
            "settings": proving_ground_settings(&proving_ground, resumed_extra),
        }),
    );
    assert!(resumed.get("result").is_some(), "{resumed}");

    // 2. Open a clean page (zero Fetch rules) and lend it.
    let page = opened(&client.call(4, "run.new_page", &json!({ "run_id": "rich-run" })));
    let start_url = proving_ground.url("access.test", "/page-events");
    let went = client.call(
        5,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": start_url }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");

    let lent = client.call(6, "page.lend", &json!({ "page_id": page.page_id }));
    assert!(lent.get("result").is_some(), "{lent}");
    let lend_url = lent["result"]["url"].as_str().unwrap().to_owned();
    let lend_auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();
    let endpoint_id = lent["result"]["cdp_endpoint_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Connect to the lent endpoint, send a refused CDP command, and trigger an ungated request.
    let mut ws = crate::lending::connect_lend(&lend_url, &lend_auth).unwrap();
    let cdp_sid = crate::lending::attach_lent_page_session(&mut ws, 100);
    let refused = crate::lending::cdp_call(
        &mut ws,
        110,
        None,
        "Target.createBrowserContext",
        &json!({}),
    );
    assert!(
        refused.get("error").is_some(),
        "expected Target.createBrowserContext refused: {refused}"
    );

    let ungated_url = proving_ground.url("access.test", "/page-events/data.json");
    let _ = crate::lending::cdp_call(
        &mut ws,
        111,
        Some(&cdp_sid),
        "Page.navigate",
        &json!({ "url": ungated_url }),
    );
    std::thread::sleep(Duration::from_millis(300));
    drop(ws);

    let closed_lend = client.call(
        7,
        "cdp_endpoint.close",
        &json!({ "cdp_endpoint_id": endpoint_id }),
    );
    assert!(closed_lend.get("result").is_some(), "{closed_lend}");

    let finished = client.call(8, "run.finish", &json!({ "run_id": "rich-run" }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );

    // Verify ZERO Fetch commands were sent for the lent page's ungated navigation
    // (one-time relay auth priming runs before the first page opens; `C5.fetch_messages_no_rule == 0`).
    let cdp_log_path = HomeLayout::of(env.home()).run_trace("rich-run", RUN_TRACE_CDP_COMMANDS);
    let cdp_methods: Vec<String> = std::fs::read_to_string(&cdp_log_path)
        .unwrap_or_else(|error| panic!("{}: {error}", cdp_log_path.display()))
        .lines()
        .map(|line| {
            serde_json::from_str::<Value>(line).unwrap()["method"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    let last_nav = cdp_methods
        .iter()
        .rposition(|method| method == "Page.navigate")
        .expect("expected Page.navigate for lent page ungated request");
    assert!(
        !cdp_methods[last_nav..]
            .iter()
            .any(|method| method.starts_with("Fetch.")),
        "ungated request on clean lent page must send zero Fetch commands after Page.navigate: {:?}",
        &cdp_methods[last_nav..]
    );

    // Seed remaining trace entries (Decision provider consent, Agent tool failure,
    // Success check failure, `page_navigated_during_call` navigation, and a
    // service worker request) into the finished Run's trace files so `run.timeline`
    // exposes every entry kind end-to-end.
    let run_folder = HomeLayout::of(env.home()).run_folder("rich-run");
    let seg_path = run_folder.join(format!("{RUN_TRACE_SEGMENT_PREFIX}000099.jsonl"));
    let seeded_records = [
        goodfetch_engine::run_trace::TimelineRecord {
            seq: 9001,
            timestamp: "2026-12-29T12:00:01Z".to_owned(),
            page_id: Some(page.page_id.0.clone()),
            name: Some("reject".to_owned()),
            outcome: Some("reject".to_owned()),
            actor: Some("acme-decision-provider".to_owned()),
            reason: Some("policy denies non-essential cookies".to_owned()),
            message: Some("access.test".to_owned()),
            ..goodfetch_engine::run_trace::TimelineRecord::new(TimelineKind::Consent)
        },
        goodfetch_engine::run_trace::TimelineRecord {
            seq: 9002,
            timestamp: "2026-12-29T12:00:02Z".to_owned(),
            page_id: Some(page.page_id.0.clone()),
            name: Some("lookup_invoice".to_owned()),
            outcome: Some("agent_tool_failed".to_owned()),
            exception: Some(TimelineException {
                exception_type: "LookupError".to_owned(),
                message: "invoice not found".to_owned(),
            }),
            ..goodfetch_engine::run_trace::TimelineRecord::new(TimelineKind::AgentTool)
        },
        goodfetch_engine::run_trace::TimelineRecord {
            seq: 9003,
            timestamp: "2026-12-29T12:00:03Z".to_owned(),
            page_id: Some(page.page_id.0.clone()),
            name: Some("checkout_done".to_owned()),
            outcome: Some("success_check_threw".to_owned()),
            exception: Some(TimelineException {
                exception_type: "AssertionError".to_owned(),
                message: "confirmation banner missing".to_owned(),
            }),
            ..goodfetch_engine::run_trace::TimelineRecord::new(TimelineKind::SuccessCheck)
        },
        goodfetch_engine::run_trace::TimelineRecord {
            seq: 9004,
            timestamp: "2026-12-29T12:00:04Z".to_owned(),
            page_id: Some(page.page_id.0.clone()),
            name: Some("page.extract".to_owned()),
            operation: Some("page.extract".to_owned()),
            client_form: Some(Form::Typescript),
            url: Some("https://access.test/before".to_owned()),
            navigated_to: Some("https://access.test/after".to_owned()),
            outcome: Some("page_navigated_during_call".to_owned()),
            ..goodfetch_engine::run_trace::TimelineRecord::new(TimelineKind::Navigation)
        },
    ];
    let mut seg_bytes = String::new();
    for rec in &seeded_records {
        seg_bytes.push_str(&serde_json::to_string(rec).unwrap());
        seg_bytes.push('\n');
    }
    std::fs::write(&seg_path, seg_bytes).unwrap();
    let sw_line = json!({
        "seq": 9005,
        "timestamp": "2026-12-29T12:00:05Z",
        "event": "service_worker.request",
        "data": {
            "session_id": "sess-sw-1032",
            "url": "https://access.test/sw-bg-sync",
            "method": "POST",
            "resource_type": "fetch",
        }
    });
    std::fs::write(run_folder.join(RUN_TRACE_REQUESTS), format!("{sw_line}\n")).unwrap();

    let mut call_id = 20;
    let steps = read_all_steps(&mut client, &mut call_id, "rich-run");

    // Settings changed on resume with layer.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("setting_changed")
                && s["name"] == json!("timeout.action")
                && s["layer"] == json!("run")
        }),
        "expected setting_changed for timeout.action with layer run: {steps:?}"
    );
    // Lent page start and end with reason.
    assert!(
        steps
            .iter()
            .any(|s| { s["kind"] == json!("lent_page") && s["outcome"] == json!("started") }),
        "expected lent_page started step: {steps:?}"
    );
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("lent_page")
                && s["outcome"] == json!("ended")
                && s["reason"].as_str().is_some_and(|r| !r.is_empty())
        }),
        "expected lent_page ended step with reason: {steps:?}"
    );
    // Refused CDP command.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("refused_command")
                && s["name"] == json!("Target.createBrowserContext")
                && s["outcome"] == json!("cdp_command_refused")
        }),
        "expected refused_command Target.createBrowserContext step: {steps:?}"
    );
    // Ungated request observed purely from Network events.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("network")
                && s["ungated"] == json!(true)
                && s["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with("/page-events/data.json"))
        }),
        "expected ungated network request step: {steps:?}"
    );
    // Decision provider consent answer.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("consent")
                && s["actor"] == json!("acme-decision-provider")
                && s["outcome"] == json!("reject")
        }),
        "expected Decision provider consent step: {steps:?}"
    );
    // Failed Agent tool showing exception type and message.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("agent_tool")
                && s["name"] == json!("lookup_invoice")
                && s["exception"]["exception_type"] == json!("LookupError")
                && s["exception"]["message"] == json!("invoice not found")
        }),
        "expected failed agent_tool step: {steps:?}"
    );
    // Failed Success check showing exception type and message.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("success_check")
                && s["name"] == json!("checkout_done")
                && s["exception"]["exception_type"] == json!("AssertionError")
                && s["exception"]["message"] == json!("confirmation banner missing")
        }),
        "expected failed success_check step: {steps:?}"
    );
    // Navigation beside `page_navigated_during_call`.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("navigation")
                && s["outcome"] == json!("page_navigated_during_call")
                && s["url"] == json!("https://access.test/before")
                && s["navigated_to"] == json!("https://access.test/after")
        }),
        "expected navigation step beside page_navigated_during_call: {steps:?}"
    );
    // Service worker's own request.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("network")
                && s["service_worker"] == json!(true)
                && s["url"] == json!("https://access.test/sw-bg-sync")
        }),
        "expected service worker network request step: {steps:?}"
    );

    drop(client);
    assert!(daemon.terminate());
}

/// End-to-end regression test for R2 blockers:
/// - Guarded `locator.click` whose dialog handler throws does NOT log `outcome: "ok"`,
///   and the dialog handler failure awaits and records `TimelineKind::Handler`.
/// - Secondary handle IDs (`cdp_session_id`, `dialog_id`) resolve their Run on the
///   Timeline, while read-only `run.progress` / `run.usage` / `run.list` never mutate it.
/// - Closing a `cdp_session` clears `fetch_expected` so subsequent normal Collie
///   navigations do NOT leak `ungated: true`.
///
/// Covers: `story:12-66`, `story:12-68`, `operation:run.timeline`
#[test]
fn timeline_dialog_failure_no_ok_action_post_detach_ungated_and_secondary_ids() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let proving_ground = ProvingGround::start(&env, SEED + 3).unwrap();
    let cache = browser_cache(&env).unwrap();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");

    let mut client = open_surface(&env, &endpoint, Surface::SdkTypescript);

    let mut extra = Map::new();
    extra.insert(
        "filter_lists".to_owned(),
        json!({
            "ads": false,
            "trackers": false,
            "annoyances": false,
            "first_party_scripts": false,
        }),
    );
    extra.insert(
        "browser".to_owned(),
        json!({
            "block_resources": [],
            "service_workers": "block",
        }),
    );
    extra.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "frame_interval": 0 }),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": "r2-run",
            "settings": proving_ground_settings(&proving_ground, extra),
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let page = opened(&client.call(2, "run.new_page", &json!({ "run_id": "r2-run" })));
    let events_url = proving_ground.url("access.test", "/page-events");
    let went = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": events_url }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");

    // Inject a button that triggers a JS alert on click.
    let eval = client.call(
        4,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => { const b = document.createElement('button'); b.id = 'dlg-trigger'; b.textContent = 'Trigger'; b.onclick = () => window.alert('r2-dialog'); document.body.appendChild(b); return true; }",
        }),
    );
    assert!(eval.get("result").is_some(), "{eval}");

    // Arm `page.on_dialog` and trigger the alert on the same Connection
    // (ADR 0080 arrival-order arming: `page.on_dialog` arms the dialog handler
    // synchronously inside `start_call` before the Connection reads id=11).
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 10,
        "method": "page.on_dialog",
        "params": { "page_id": page.page_id },
    }));
    client.send(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "locator.click",
        "params": { "locator": { "page_id": page.page_id, "selector": "#dlg-trigger" } },
    }));
    loop {
        let msg = client.next().expect("expected dialog.handle request");
        assert_ne!(
            msg.get("id"),
            Some(&json!(10)),
            "page.on_dialog ended before dialog.handle: {msg}"
        );
        assert_ne!(
            msg.get("id"),
            Some(&json!(11)),
            "locator.click ended before dialog.handle: {msg}"
        );
        if msg.get("method") == Some(&json!("dialog.handle")) {
            let req_id = msg["id"].clone();
            client.send(&json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": {
                    "code": -32000,
                    "message": "dialog handler boom",
                    "data": {
                        "code": "page_handler_failed",
                        "retryable": false,
                        "exception_type": "TypeError",
                        "exception_message": "dialog handler boom",
                    }
                }
            }));
            break;
        }
    }
    let mut on_dialog_reply = None;
    let mut click_reply = None;
    while on_dialog_reply.is_none() || click_reply.is_none() {
        let msg = client
            .next()
            .expect("expected replies for page.on_dialog (10) and locator.click (11)");
        if msg.get("id") == Some(&json!(10)) {
            on_dialog_reply = Some(msg);
        } else if msg.get("id") == Some(&json!(11)) {
            click_reply = Some(msg);
        }
    }
    let click_reply = click_reply.expect("locator.click reply");
    assert_eq!(
        click_reply["error"]["data"]["code"],
        json!("page_handler_failed"),
        "{click_reply}"
    );
    let _ = on_dialog_reply.expect("page.on_dialog reply");

    // Open and close a raw CDP session (secondary handle `cdp_session_id`),
    // then navigate again to prove `fetch_expected` cleared on detach.
    let opened_cdp = client.call(
        12,
        "page.new_cdp_session",
        &json!({ "page_id": page.page_id }),
    );
    let cdp_session_id = opened_cdp["result"]["cdp_session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("expected cdp_session_id: {opened_cdp}"))
        .to_owned();
    let cdp_send = client.call(
        13,
        "cdp_session.send",
        &json!({
            "cdp_session_id": cdp_session_id,
            "method": "Page.getLayoutMetrics",
            "params": {},
        }),
    );
    assert!(cdp_send.get("result").is_some(), "{cdp_send}");
    let cdp_close = client.call(
        14,
        "cdp_session.close",
        &json!({ "cdp_session_id": cdp_session_id }),
    );
    assert!(cdp_close.get("result").is_some(), "{cdp_close}");

    let post_detach_url = proving_ground.url("access.test", "/page-events/data.json");
    let post_went = client.call(
        15,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": post_detach_url }),
    );
    assert_eq!(
        post_went["result"]["response"]["status"],
        json!(200),
        "{post_went}"
    );

    // Read-only inspection calls must not mutate the Timeline.
    let progress = client.call(16, "run.progress", &json!({ "run_id": "r2-run" }));
    assert!(progress.get("result").is_some(), "{progress}");
    let usage = client.call(17, "run.usage", &json!({ "run_id": "r2-run" }));
    assert!(usage.get("result").is_some(), "{usage}");
    let listed = client.call(18, "run.list", &json!({}));
    assert!(listed.get("result").is_some(), "{listed}");

    let mut call_id = 30;
    let steps = read_all_steps(&mut client, &mut call_id, "r2-run");

    // 1. `locator.click` must NOT be recorded with `outcome: "ok"`.
    assert!(
        !steps.iter().any(|s| {
            s["kind"] == json!("action")
                && s["operation"] == json!("locator.click")
                && s["outcome"] == json!("ok")
        }),
        "failed dialog click must NOT record outcome:ok: {steps:?}"
    );
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("action")
                && s["operation"] == json!("locator.click")
                && s["outcome"] == json!("page_handler_failed")
        }),
        "expected action step with outcome:page_handler_failed: {steps:?}"
    );

    // 2. Dialog handler failure recorded `TimelineKind::Handler`.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("handler")
                && s["operation"] == json!("dialog.handle")
                && s["exception"]["exception_type"] == json!("TypeError")
                && s["exception"]["message"] == json!("dialog handler boom")
        }),
        "expected dialog.handle TimelineKind::Handler step: {steps:?}"
    );

    // 3. `cdp_session.send` and `cdp_session.close` resolved the Run and page_id.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("call")
                && s["operation"] == json!("cdp_session.send")
                && s["page_id"] == json!(page.page_id.0)
        }),
        "expected cdp_session.send call resolved via cdp_session_id: {steps:?}"
    );
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("call")
                && s["operation"] == json!("cdp_session.close")
                && s["page_id"] == json!(page.page_id.0)
        }),
        "expected cdp_session.close call resolved via cdp_session_id: {steps:?}"
    );

    // 4. Post-detach navigation must NOT carry `ungated: true`.
    let post_detach_net = steps
        .iter()
        .find(|s| {
            s["kind"] == json!("network")
                && s["url"]
                    .as_str()
                    .is_some_and(|u| u.ends_with("/page-events/data.json"))
        })
        .unwrap_or_else(|| panic!("expected post-detach network step: {steps:?}"));
    assert!(
        post_detach_net["ungated"].is_null(),
        "post-detach Collie navigation must not leak ungated:true: {post_detach_net}"
    );

    // 5. Read-only `run.progress` / `run.usage` / `run.list` / `run.timeline` must not appear on the Timeline.
    assert!(
        steps.iter().all(|s| {
            !matches!(
                s["operation"].as_str(),
                Some("run.progress" | "run.usage" | "run.list" | "run.timeline")
            )
        }),
        "read-only run inspection calls must not appear on Timeline: {steps:?}"
    );

    let finished = client.call(call_id, "run.finish", &json!({ "run_id": "r2-run" }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    drop(client);
    assert!(daemon.terminate());
}
