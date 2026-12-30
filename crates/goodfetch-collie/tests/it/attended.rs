//! End-to-end integration tests for Attended Session turn-taking (#1696;
//! parent spec #1957; ADRs 0031, 0092, 0102, 0128, 0151) on Collie's
//! executable against real browsers and the Proving ground:
//! - Taking control while idle refuses Gestures/Gotos with `session_control_held`
//!   naming the holder, while reads, waits, route answers, and dialog answers
//!   continue; handing back lets the same Gesture run.
//! - `session.take_control` returns `granted`, again `granted` to its holder,
//!   and `queued` naming the holder to a second Connection of the same OS user;
//!   `session.hand_back` by a non-holder returns `permission_denied`; model
//!   surfaces are refused `permission_denied` on `take_control`/`hand_back`
//!   and get redacted holder on `session.control` and `session_control_held`.
//! - Concurrent Gestures on two pages run side-by-side while free, transitioning
//!   `acting` `automation` -> `waiting`.
//! - `session.control` answers at once or waits with `after`, and the
//!   `session.control` telemetry event replaces an unsent value for its Session.
//! - CLI `collie session control <session_id>` reads the control state.
//! - Changing `session.attended.enabled` on `run.resume` returns `setting_not_applicable`.
//! - Audit log and Run trace record each take and hand-back with actor and
//!   surface, and never record a Secret canary typed over Live view.
//! - With `trace.keep: "never"`, audit actor, turn change, handback, and
//!   disconnect release work while retaining zero private images, keys, or DOM;
//!   an unattended Session performs no new capture and refuses attended ops.
//! - Works identically on an Attached engine without a Daemon.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests drive real Collie binaries, sockets, and inspect Run/Audit artifacts on disk"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests open real WebSockets and threads against Collie binaries (ADR 0060)"
)]

use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_PAUSES;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_client::{Attached, DaemonClient, Hello, HomeLayout, hello};
use goodfetch_test_support::{
    DaemonEndpoint, ProvingGround, RuntimeFile, TestEnv, browser_cache, cli,
};
use serde_json::{Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

use crate::COLLIE;
use crate::daemon::{StopsTheDaemon, runtime_file};
use crate::daemon_run::{ANY_PORT, Foreground, opened, token};

const MESSAGE_DEADLINE: Duration = Duration::from_secs(30);
const SEED: u64 = 1696;

fn mcp_client(env: &TestEnv, endpoint: &DaemonEndpoint) -> DaemonClient {
    let tok = token(env);
    let hello = Hello::needing(Product::Collie)
        .surface(Surface::Mcp)
        .token(&tok);
    DaemonClient::opened(endpoint, &hello)
}

fn open_channel(address: SocketAddr, tok: &str, session: &str) -> WebSocket<TcpStream> {
    let request = tungstenite::http::Request::builder()
        .uri(format!("ws://{address}{CHANNEL_PATH}"))
        .header("Host", address.to_string())
        .header("Origin", format!("http://{address}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(MESSAGE_DEADLINE)).unwrap();
    let (mut socket, _) = tungstenite::client(request, stream).unwrap();
    send_json(
        &mut socket,
        &json!({
            "kind": "open",
            "token": tok,
            "session": session,
            "screen": { "width": 1024, "height": 768, "device_pixel_ratio": 1.0 },
        }),
    );
    socket
}

fn send_json(socket: &mut WebSocket<TcpStream>, value: &Value) {
    socket.send(Message::text(value.to_string())).unwrap();
}

fn next_json(socket: &mut WebSocket<TcpStream>) -> Option<Value> {
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => return Some(serde_json::from_str(&text).unwrap()),
            Ok(Message::Ping(payload)) => {
                let _ = socket.send(Message::Pong(payload));
            }
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

fn await_kind(socket: &mut WebSocket<TcpStream>, expected: &str) -> Value {
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    while Instant::now() < deadline {
        let msg = next_json(socket)
            .unwrap_or_else(|| panic!("WebSocket closed while waiting for `{expected}`"));
        if msg["kind"] == json!(expected) {
            return msg;
        }
    }
    panic!("timed out waiting for `{expected}`");
}

fn await_control_not_you(socket: &mut WebSocket<TcpStream>) -> Value {
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    while Instant::now() < deadline {
        let msg = next_json(socket)
            .unwrap_or_else(|| panic!("WebSocket closed while waiting for control release"));
        if msg["kind"] == json!("control") && msg["holder"] != json!("you") {
            return msg;
        }
    }
    panic!("timed out waiting for control release");
}

fn send_text_keys(socket: &mut WebSocket<TcpStream>, text: &str) {
    for ch in text.chars() {
        let key = ch.to_string();
        for press in ["down", "up"] {
            send_json(
                socket,
                &json!({
                    "kind": "input",
                    "input": {
                        "device": "key",
                        "press": press,
                        "code": "",
                        "key": key,
                    }
                }),
            );
        }
    }
}

fn export_audit(env: &TestEnv) -> Vec<Value> {
    let out = cli(env, COLLIE)
        .args(["audit", "export", "--attached"])
        .run()
        .unwrap();
    assert_eq!(out.exit, Some(0), "audit export failed: {}", out.stderr);
    out.stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

fn any_file_contains(dir: &Path, needle: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if any_file_contains(&path, needle) {
                return true;
            }
        } else if let Ok(bytes) = std::fs::read(&path)
            && String::from_utf8_lossy(&bytes).contains(needle)
        {
            return true;
        }
    }
    false
}

fn wait_for_id(client: &mut DaemonClient, id: i64) -> Value {
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    while Instant::now() < deadline {
        let message = client
            .next()
            .unwrap_or_else(|| panic!("connection closed while waiting for id {id}"));
        if message["id"] == json!(id) {
            return message;
        }
    }
    panic!("timed out waiting for reply id {id}");
}

/// Core turn-taking lifecycle on Collie Daemon against the Proving ground:
/// - Take while idle -> Gesture fails `session_control_held` naming holder ->
///   hand back -> same Gesture runs.
/// - `take_control` returns `granted`, again `granted` to holder, `queued`
///   naming holder to second Connection of the same OS user; `hand_back` by
///   non-holder returns `permission_denied`.
/// - Model surface (`Surface::Mcp`) refused `permission_denied` on
///   `take_control`/`hand_back` and sees redacted holder on `session.control`
///   and `session_control_held`.
/// - Reads, waits, route answers, and dialog answers run while held.
/// - Concurrent Gestures on two pages run side-by-side while free, and
///   `acting` transitions `automation` -> `waiting`.
/// - `session.control` answers at once and with `after`; `session.control`
///   telemetry event replaces an unsent value for its Session.
/// - Changing `session.attended.enabled` on `run.resume` returns `setting_not_applicable`.
/// - Audit log and Run trace record each take and hand-back with actor and
///   surface, and never record a typed Secret canary.
///
/// Covers: `operation:session.take_control`, `operation:session.hand_back`, `operation:session.control`, `error:session_control_held`, `event:session.control`, `setting:session.attended.enabled`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single Daemon + Proving ground lifecycle covering all core #1696 turn-taking invariants end-to-end"
)]
fn attended_turn_taking_contended_connections_reads_events_resume_audit_and_canary() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n{}",
        proving_ground.description().reaching()
    ));
    let cache = browser_cache(&env).unwrap();
    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("`daemon run` listens on TCP");
    };
    let daemon_tok = token(&env);

    let mut c1 = opened(&env, &endpoint);
    let mut c2 = opened(&env, &endpoint);
    let mut model = mcp_client(&env, &endpoint);

    let run_id = "attended-core-1";
    let started = c1.call(
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": { "session": { "attended": { "enabled": true } } }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let opened_session = c1.call(2, "run.new_session", &json!({ "run_id": run_id }));
    let session = opened_session["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let p1 = c1.call(3, "session.new_page", &json!({ "session_id": session }))["result"]["page_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let p2 = c1.call(4, "session.new_page", &json!({ "session_id": session }))["result"]["page_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let keys_url = proving_ground.url("1.keys.test", "/type");
    assert!(
        c1.call(5, "page.goto", &json!({ "page_id": p1, "url": keys_url }))
            .get("result")
            .is_some()
    );
    assert!(
        c1.call(6, "page.goto", &json!({ "page_id": p2, "url": keys_url }))
            .get("result")
            .is_some()
    );

    // Prepare clickable buttons on both pages so Gestures can run side by side.
    for (idx, page) in [(7, &p1), (8, &p2)] {
        let setup = c1.call(
            idx,
            "page.evaluate",
            &json!({
                "page_id": page,
                "function": "() => { const b = document.createElement('button'); b.id = 'go'; b.textContent = 'Go'; window.__clicks = 0; b.addEventListener('click', () => { window.__clicks += 1; }); document.body.appendChild(b); return true; }"
            }),
        );
        assert_eq!(setup["result"]["value"], json!(true), "{setup}");
    }

    // Initial `session.control` answers at once in `waiting`.
    let initial = c2.call(10, "session.control", &json!({ "session_id": session }));
    assert_eq!(initial["result"]["acting"], json!("waiting"), "{initial}");
    let initial_pos = initial["result"]["position"].as_u64().unwrap();

    // Two Gestures on two pages run side by side while nobody holds control,
    // transitioning `acting` through `automation` then back to `waiting`.
    // Use `delay: 400` on clicks across two pages so both overlap in flight.
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 20,
        "method": "locator.click",
        "params": { "locator": { "page_id": p1, "selector": "#go" }, "delay": 400 }
    }));
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 21,
        "method": "locator.click",
        "params": { "locator": { "page_id": p2, "selector": "#go" }, "delay": 400 }
    }));
    let during_concurrent = c2.call(
        11,
        "session.control",
        &json!({ "session_id": session, "after": initial_pos }),
    );
    assert_eq!(
        during_concurrent["result"]["acting"],
        json!("automation"),
        "concurrent Gestures must show acting=automation: {during_concurrent}"
    );
    let r1 = c1.next().unwrap();
    let r2 = c1.next().unwrap();
    assert!(r1.get("result").is_some(), "{r1}");
    assert!(r2.get("result").is_some(), "{r2}");

    let after_concurrent = c2.call(12, "session.control", &json!({ "session_id": session }));
    assert_eq!(
        after_concurrent["result"]["acting"],
        json!("waiting"),
        "{after_concurrent}"
    );
    assert!(
        after_concurrent["result"]["position"].as_u64().unwrap()
            > during_concurrent["result"]["position"].as_u64().unwrap(),
        "position must advance across automation -> waiting: {after_concurrent}"
    );

    // 1) Take control while idle -> `granted`, again -> `granted`, second Connection
    // of same OS user -> `queued` naming holder, non-holder `hand_back` -> `permission_denied`.
    let taken1 = c1.call(
        30,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(taken1["result"], json!({ "status": "granted" }), "{taken1}");

    let taken_again = c1.call(
        31,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(
        taken_again["result"],
        json!({ "status": "granted" }),
        "{taken_again}"
    );

    let queued = c2.call(
        32,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(queued["result"]["status"], json!("queued"), "{queued}");
    let holder_name = queued["result"]["holder"].as_str().unwrap().to_owned();
    assert!(!holder_name.is_empty(), "holder must be named: {queued}");

    let denied_hand_back = c2.call(33, "session.hand_back", &json!({ "session_id": session }));
    assert_eq!(
        denied_hand_back["error"]["data"]["code"],
        json!("permission_denied"),
        "{denied_hand_back}"
    );

    // Model surface refused on take_control / hand_back, and sees redacted holder.
    let model_take = model.call(
        40,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(
        model_take["error"]["data"]["code"],
        json!("permission_denied"),
        "{model_take}"
    );
    let model_hand_back = model.call(41, "session.hand_back", &json!({ "session_id": session }));
    assert_eq!(
        model_hand_back["error"]["data"]["code"],
        json!("permission_denied"),
        "{model_hand_back}"
    );
    let model_ctrl = model.call(42, "session.control", &json!({ "session_id": session }));
    assert_eq!(
        model_ctrl["result"]["acting"],
        json!("person"),
        "{model_ctrl}"
    );
    assert!(
        model_ctrl["result"].get("holder").is_none(),
        "model surface must not see holder identity: {model_ctrl}"
    );
    assert!(
        model_ctrl["result"].get("pending_request").is_none(),
        "model surface must not see pending requester: {model_ctrl}"
    );

    // 2) Gesture & Goto while held fail immediately with `session_control_held`.
    let held_click = c1.call(
        50,
        "locator.click",
        &json!({ "locator": { "page_id": p1, "selector": "#go" } }),
    );
    assert_eq!(
        held_click["error"]["data"]["code"],
        json!("session_control_held"),
        "{held_click}"
    );
    assert_eq!(
        held_click["error"]["data"]["holder"],
        json!(holder_name),
        "{held_click}"
    );
    assert_eq!(
        held_click["error"]["data"]["setting"],
        json!("session.attended.enabled"),
        "{held_click}"
    );

    let model_held_click = model.call(
        51,
        "locator.click",
        &json!({ "locator": { "page_id": p1, "selector": "#go" } }),
    );
    assert_eq!(
        model_held_click["error"]["data"]["code"],
        json!("session_control_held"),
        "{model_held_click}"
    );
    assert!(
        model_held_click["error"]["data"].get("holder").is_none(),
        "model session_control_held must redact holder: {model_held_click}"
    );

    let usage_before_held_goto = c1.call(515, "run.usage", &json!({ "run_id": run_id }));
    let requests_before_held_goto = usage_before_held_goto["result"]["requests"]
        .as_u64()
        .unwrap_or_else(|| panic!("expected run.usage requests: {usage_before_held_goto}"));
    assert!(
        requests_before_held_goto >= 2,
        "prior page.goto calls should have charged requests: {usage_before_held_goto}"
    );
    let held_goto = c1.call(52, "page.goto", &json!({ "page_id": p1, "url": keys_url }));
    assert_eq!(
        held_goto["error"]["data"]["code"],
        json!("session_control_held"),
        "{held_goto}"
    );
    let usage_after_held_goto = c1.call(525, "run.usage", &json!({ "run_id": run_id }));
    assert_eq!(
        usage_after_held_goto["result"]["requests"]
            .as_u64()
            .unwrap_or_else(|| panic!("expected run.usage requests: {usage_after_held_goto}")),
        requests_before_held_goto,
        "refused page.goto while held must produce zero request reservations (B7)"
    );

    // 3) Reads, waits, route answers, and dialog answers run while control is held.
    let read_while_held = c1.call(
        60,
        "page.evaluate",
        &json!({ "page_id": p1, "function": "() => window.__clicks" }),
    );
    assert_eq!(
        read_while_held["result"]["value"],
        json!(1),
        "{read_while_held}"
    );

    let wait_while_held = c1.call(
        61,
        "page.wait_for_function",
        &json!({ "page_id": p1, "function": "() => window.__clicks === 1" }),
    );
    assert!(wait_while_held.get("result").is_some(), "{wait_while_held}");

    // Route answer while held: arm `page.route` on a separate connection, fetch via evaluate, fulfill.
    let mut route_client = opened(&env, &endpoint);
    let routed_url = proving_ground.url("1.keys.test", "/attended-routed-check");
    route_client.send(&json!({
        "jsonrpc": "2.0",
        "id": 70,
        "method": "page.route",
        "params": {
            "page_id": p1,
            "url": { "kind": "glob", "pattern": "**/attended-routed-check" }
        }
    }));
    // Barrier on `route_client` so `page.route` is armed on the engine before `c1` fetches.
    let _ = route_client.call(701, "engine.info", &json!({}));
    let mut route_seen = false;
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 71,
        "method": "page.evaluate",
        "params": {
            "page_id": p1,
            "function": format!("async () => {{ const r = await fetch({routed_url:?}); return await r.text(); }}")
        }
    }));
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    while Instant::now() < deadline {
        let msg = route_client.next().unwrap();
        if msg["method"] == json!("route.handle") {
            let route_id = msg["params"]["route_id"].clone();
            let req_id = msg["id"].clone();
            // Base64("routed-while-held") == "cm91dGVkLXdoaWxlLWhlbGQ="
            let fulfilled = route_client.call(
                72,
                "route.fulfill",
                &json!({
                    "route_id": route_id,
                    "status": 200,
                    "body": "cm91dGVkLXdoaWxlLWhlbGQ="
                }),
            );
            assert!(fulfilled.get("result").is_some(), "{fulfilled}");
            route_client.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }));
            route_seen = true;
            break;
        }
    }
    assert!(route_seen, "route.handle must fire while control is held");
    let fetch_reply = wait_for_id(&mut c1, 71);
    assert_eq!(
        fetch_reply["result"]["value"],
        json!("routed-while-held"),
        "{fetch_reply}"
    );
    drop(route_client);

    // Dialog answer while held: arm `page.on_dialog`, trigger `alert`, accept via `dialog.accept`.
    let mut dialog_client = opened(&env, &endpoint);
    dialog_client.send(&json!({
        "jsonrpc": "2.0",
        "id": 80,
        "method": "page.on_dialog",
        "params": { "page_id": p1 }
    }));
    // Barrier on `dialog_client` so `page.on_dialog` is armed before `alert()` runs.
    let _ = dialog_client.call(801, "engine.info", &json!({}));
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 81,
        "method": "page.evaluate",
        "params": {
            "page_id": p1,
            "function": "() => { alert('held-dialog'); return 'dialog-ok'; }"
        }
    }));
    let mut dialog_seen = false;
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    while Instant::now() < deadline {
        let msg = dialog_client.next().unwrap();
        if msg["method"] == json!("dialog.handle") {
            let dialog_id = msg["params"]["dialog_id"].clone();
            let req_id = msg["id"].clone();
            let accepted =
                dialog_client.call(82, "dialog.accept", &json!({ "dialog_id": dialog_id }));
            assert!(accepted.get("result").is_some(), "{accepted}");
            dialog_client.send(&json!({ "jsonrpc": "2.0", "id": req_id, "result": {} }));
            dialog_seen = true;
            break;
        }
    }
    assert!(dialog_seen, "dialog.handle must fire while control is held");
    let dialog_eval = wait_for_id(&mut c1, 81);
    assert_eq!(
        dialog_eval["result"]["value"],
        json!("dialog-ok"),
        "{dialog_eval}"
    );
    drop(dialog_client);

    // 4) Subscribe to `events.subscribe` filtered by `run_id` with 0 initial credits,
    // perform multiple control transitions, then grant credits and verify
    // `session.control` matches the `run_id` filter (B2) and coalesced unsent
    // values for this Session (`dropped >= 1`).
    let mut ev_client = opened(&env, &endpoint);
    ev_client.send(&json!({
        "jsonrpc": "2.0",
        "id": "ev-sub",
        "method": "events.subscribe",
        "params": { "run_id": run_id }
    }));
    // Barrier on `ev_client` so `events.subscribe` is registered before transitions fire.
    let _ = ev_client.call(901, "engine.info", &json!({}));
    // Wait a moment for the subscription to register before publishing transitions.
    let held_state = c2.call(90, "session.control", &json!({ "session_id": session }));
    assert_eq!(
        held_state["result"]["acting"],
        json!("person"),
        "{held_state}"
    );
    let held_pos = held_state["result"]["position"].as_u64().unwrap();

    // Arm `session.control(after: held_pos)` before handing back.
    c2.send(&json!({
        "jsonrpc": "2.0",
        "id": 91,
        "method": "session.control",
        "params": { "session_id": session, "after": held_pos }
    }));

    // Hand back -> take again -> hand back so multiple `session.control` events queue unsent.
    let hb1 = c1.call(92, "session.hand_back", &json!({ "session_id": session }));
    assert!(hb1.get("result").is_some(), "{hb1}");
    std::thread::sleep(Duration::from_millis(50));
    let tk2 = c1.call(
        93,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(tk2["result"], json!({ "status": "granted" }), "{tk2}");
    std::thread::sleep(Duration::from_millis(50));
    let hb2 = c1.call(94, "session.hand_back", &json!({ "session_id": session }));
    assert!(hb2.get("result").is_some(), "{hb2}");
    std::thread::sleep(Duration::from_millis(50));

    let next_ctrl = wait_for_id(&mut c2, 91);
    assert!(
        next_ctrl["result"]["position"].as_u64().unwrap() > held_pos,
        "session.control(after) must wake at next change: {next_ctrl}"
    );

    // Grant credits to the event subscriber and verify `session.control` replaced unsent values.
    ev_client.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": "ev-sub", "credits": 32 }
    }));
    let mut saw_control_event = None;
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    while Instant::now() < deadline && saw_control_event.is_none() {
        let msg = ev_client.next().unwrap();
        if msg["method"] == json!("$/events")
            && let Some(events) = msg["params"]["events"].as_array()
        {
            for ev in events {
                if ev["event"] == json!("session.control")
                    && ev["data"]["session_id"] == json!(session)
                {
                    saw_control_event = Some(ev.clone());
                }
            }
        }
    }
    let ctrl_ev = saw_control_event.expect("expected coalesced `session.control` event");
    assert_eq!(ctrl_ev["data"]["acting"], json!("waiting"), "{ctrl_ev}");
    assert!(
        ctrl_ev["dropped"].as_u64().unwrap_or(0) >= 1,
        "expected unsent `session.control` values to be replaced (`dropped >= 1`): {ctrl_ev}"
    );
    drop(ev_client);

    // 5) After hand back, the same Gesture runs!
    let click_after = c1.call(
        95,
        "locator.click",
        &json!({ "locator": { "page_id": p1, "selector": "#go" } }),
    );
    assert!(click_after.get("result").is_some(), "{click_after}");
    let clicks_now = c1.call(
        96,
        "page.evaluate",
        &json!({ "page_id": p1, "function": "() => window.__clicks" }),
    );
    assert_eq!(clicks_now["result"]["value"], json!(2), "{clicks_now}");

    // 6) Type a Secret canary through Live view while holding control, then hand back;
    // verify Audit log & Run trace record actor + surface and ZERO keystrokes!
    let canary = "CANARY-ATTENDED-KEYSTROKE-991";
    let focused = c1.call(
        97,
        "page.evaluate",
        &json!({ "page_id": p2, "function": "() => { document.getElementById('field').focus(); return true; }" }),
    );
    assert_eq!(focused["result"]["value"], json!(true), "{focused}");
    let before_lv_pos =
        c2.call(975, "session.control", &json!({ "session_id": session }))["result"]["position"]
            .as_u64()
            .unwrap();
    c2.send(&json!({
        "jsonrpc": "2.0",
        "id": 976,
        "method": "session.control",
        "params": { "session_id": session, "after": before_lv_pos }
    }));
    let mut lv = open_channel(address, &daemon_tok, &session);
    assert_eq!(await_kind(&mut lv, "opened")["session"], json!(session));
    let with_first_watcher = wait_for_id(&mut c2, 976);
    assert!(
        !with_first_watcher["result"]["watchers"]
            .as_array()
            .unwrap()
            .is_empty(),
        "first Live view viewer must appear in SessionControlState.watchers and wake session.control(after) (B5): {with_first_watcher}"
    );
    send_json(&mut lv, &json!({ "kind": "control", "act": "take" }));
    assert_eq!(
        await_kind(&mut lv, "control_result")["outcome"]["status"],
        json!("granted")
    );
    send_text_keys(&mut lv, canary);
    send_json(&mut lv, &json!({ "kind": "control", "act": "hand_back" }));
    let _ = await_control_not_you(&mut lv);
    drop(lv);

    // 7) Pause Run and verify changing `session.attended.enabled` on `run.resume` returns `setting_not_applicable`.
    let paused = c1.call(98, "run.pause", &json!({ "run_id": run_id }));
    assert!(paused.get("result").is_some(), "{paused}");
    let bad_resume = c1.call(
        99,
        "run.resume",
        &json!({
            "run_id": run_id,
            "settings": { "session": { "attended": { "enabled": false } } }
        }),
    );
    assert_eq!(
        bad_resume["error"]["data"]["code"],
        json!("setting_not_applicable"),
        "{bad_resume}"
    );
    assert_eq!(
        bad_resume["error"]["data"]["key"],
        json!("session.attended.enabled"),
        "{bad_resume}"
    );

    drop(c1);
    drop(c2);
    drop(model);
    assert!(daemon.terminate());

    // Inspect Audit log: every take & hand-back has actor + surface, zero canary!
    let audit_entries = export_audit(&env);
    let taken_entries: Vec<&Value> = audit_entries
        .iter()
        .filter(|e| e["kind"] == json!("live_view_control_taken"))
        .collect();
    let handed_back_entries: Vec<&Value> = audit_entries
        .iter()
        .filter(|e| e["kind"] == json!("live_view_control_handed_back"))
        .collect();
    assert!(
        !taken_entries.is_empty(),
        "expected live_view_control_taken in Audit log: {audit_entries:?}"
    );
    assert!(
        !handed_back_entries.is_empty(),
        "expected live_view_control_handed_back in Audit log: {audit_entries:?}"
    );
    let mut saw_rpc_take = false;
    let mut saw_kennel_take = false;
    for entry in taken_entries.iter().chain(handed_back_entries.iter()) {
        let surface = entry["surface"]
            .as_str()
            .unwrap_or_else(|| panic!("Audit entry must record surface: {entry}"));
        if surface == "kennel" {
            assert_eq!(
                entry["actor"]["kind"],
                json!("person"),
                "Live view Audit entry must name person actor: {entry}"
            );
            if entry["kind"] == json!("live_view_control_taken") {
                saw_kennel_take = true;
            }
        } else {
            // Exposed Daemon TCP TokenHolder (`sdk_typescript`) must never spoof
            // the host OS user as `Actor::Person` (B6, ADR 0149).
            assert_eq!(
                entry["actor"],
                json!({ "kind": "client_surface", "surface": surface }),
                "Exposed Daemon TokenHolder Audit entry must record client_surface actor (B6): {entry}"
            );
            if entry["kind"] == json!("live_view_control_taken") {
                saw_rpc_take = true;
            }
        }
    }
    assert!(
        saw_rpc_take && saw_kennel_take,
        "expected both Exposed Daemon RPC (`client_surface`) and Live view (`person`) control takes in Audit log: {taken_entries:?}"
    );
    let audit_json = serde_json::to_string(&audit_entries).unwrap();
    assert!(
        !audit_json.contains(canary),
        "Secret canary leaked into Audit log!"
    );

    // Inspect Run trace (`trace/pauses.jsonl`): has control take/hand-back, zero canary!
    let pauses_path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PAUSES);
    let pauses_text = std::fs::read_to_string(&pauses_path)
        .unwrap_or_else(|e| panic!("expected {} to exist: {e}", pauses_path.display()));
    assert!(
        pauses_text.contains("live_view_control_taken")
            && pauses_text.contains("live_view_control_handed_back"),
        "expected control take and hand-back in Run trace: {pauses_text}"
    );
    assert!(
        !pauses_text.contains(canary),
        "Secret canary leaked into Run trace!"
    );
}

/// With `trace.keep: "never"`, audit actor, turn change, handback, and
/// disconnect release all work while retaining zero private images, keys, or
/// DOM (including on disconnect). An unattended Session performs no new
/// capture and refuses attended operations with `setting_not_applicable`.
///
/// Covers: `operation:session.take_control`, `operation:session.hand_back`, `operation:session.control`, `setting:session.attended.enabled`
#[test]
fn attended_with_trace_never_and_disconnect_retains_zero_capture_and_unattended_is_unchanged() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n{}",
        proving_ground.description().reaching()
    ));
    let cache = browser_cache(&env).unwrap();
    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("`daemon run` listens on TCP");
    };
    let daemon_tok = token(&env);

    let mut c1 = opened(&env, &endpoint);
    let mut c2 = opened(&env, &endpoint);
    let run_id = "attended-trace-never";
    let started = c1.call(
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": {
                "session": { "attended": { "enabled": true } },
                "trace": { "keep": "never" }
            }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let session =
        c1.call(2, "run.new_session", &json!({ "run_id": run_id }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let page =
        c1.call(3, "session.new_page", &json!({ "session_id": session }))["result"]["page_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let keys_url = proving_ground.url("1.keys.test", "/type");
    assert!(
        c1.call(4, "page.goto", &json!({ "page_id": page, "url": keys_url }))
            .get("result")
            .is_some()
    );

    // 1) Take via Live view, type private secret canary, verify turn change & handback.
    let private_canary = "PRIVATE-DOM-AND-KEY-CANARY-772";
    let _ = c1.call(
        5,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": format!("() => {{ document.getElementById('field').focus(); document.body.dataset.secret = {private_canary:?}; return true; }}")
        }),
    );
    let before_lv_pos =
        c2.call(975, "session.control", &json!({ "session_id": session }))["result"]["position"]
            .as_u64()
            .unwrap();
    c2.send(&json!({
        "jsonrpc": "2.0",
        "id": 976,
        "method": "session.control",
        "params": { "session_id": session, "after": before_lv_pos }
    }));
    let mut lv = open_channel(address, &daemon_tok, &session);
    assert_eq!(await_kind(&mut lv, "opened")["session"], json!(session));
    let with_first_watcher = wait_for_id(&mut c2, 976);
    assert!(
        !with_first_watcher["result"]["watchers"]
            .as_array()
            .unwrap()
            .is_empty(),
        "first Live view viewer must appear in SessionControlState.watchers and wake session.control(after) (B5): {with_first_watcher}"
    );
    send_json(&mut lv, &json!({ "kind": "control", "act": "take" }));
    assert_eq!(
        await_kind(&mut lv, "control_result")["outcome"]["status"],
        json!("granted")
    );
    send_text_keys(&mut lv, private_canary);
    let ctrl_held = c1.call(6, "session.control", &json!({ "session_id": session }));
    assert_eq!(
        ctrl_held["result"]["acting"],
        json!("person"),
        "{ctrl_held}"
    );
    send_json(&mut lv, &json!({ "kind": "control", "act": "hand_back" }));
    let _ = await_control_not_you(&mut lv);
    drop(lv);

    // 2) Take via RPC on `c2`, then disconnect `c2` without handing back!
    let taken_c2 = c2.call(
        10,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(
        taken_c2["result"],
        json!({ "status": "granted" }),
        "{taken_c2}"
    );
    let pos_held =
        c1.call(11, "session.control", &json!({ "session_id": session }))["result"]["position"]
            .as_u64()
            .unwrap();
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 12,
        "method": "session.control",
        "params": { "session_id": session, "after": pos_held }
    }));
    drop(c2);
    let after_disconnect = wait_for_id(&mut c1, 12);
    assert_eq!(
        after_disconnect["result"]["acting"],
        json!("waiting"),
        "RPC holder disconnect must release control: {after_disconnect}"
    );
    // Automation runs again after disconnect release.
    let goto_after = c1.call(
        13,
        "page.goto",
        &json!({ "page_id": page, "url": keys_url }),
    );
    assert!(goto_after.get("result").is_some(), "{goto_after}");
    let _ = c1.call(14, "run.finish", &json!({ "run_id": run_id }));

    // 3) Ordinary unattended Session performs no new capture and refuses attended ops.
    let plain_run = "unattended-plain-1";
    assert!(
        c1.call(
            20,
            "run.start",
            &json!({
                "run_id": plain_run,
                "settings": { "trace": { "keep": "never" } }
            })
        )
        .get("result")
        .is_some()
    );
    let plain_session =
        c1.call(21, "run.new_session", &json!({ "run_id": plain_run }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let plain_page = c1.call(
        22,
        "session.new_page",
        &json!({ "session_id": plain_session }),
    )["result"]["page_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        c1.call(
            23,
            "page.goto",
            &json!({ "page_id": plain_page, "url": keys_url })
        )
        .get("result")
        .is_some()
    );
    for (idx, method, params) in [
        (
            24,
            "session.take_control",
            json!({ "session_id": plain_session }),
        ),
        (
            25,
            "session.hand_back",
            json!({ "session_id": plain_session }),
        ),
        (
            26,
            "session.control",
            json!({ "session_id": plain_session }),
        ),
    ] {
        let refused = c1.call(idx, method, &params);
        assert_eq!(
            refused["error"]["data"]["code"],
            json!("setting_not_applicable"),
            "{method} on unattended Session must return setting_not_applicable: {refused}"
        );
        assert_eq!(
            refused["error"]["data"]["key"],
            json!("session.attended.enabled"),
            "{refused}"
        );
    }
    let _ = c1.call(27, "run.finish", &json!({ "run_id": plain_run }));
    drop(c1);
    assert!(daemon.terminate());

    // Audit log recorded actor + surface, zero private canary!
    let audit_entries = export_audit(&env);
    assert!(
        audit_entries
            .iter()
            .any(|e| e["kind"] == json!("live_view_control_taken")
                && e["actor"]["kind"] == json!("person")),
        "expected audit actor record under trace.keep=never: {audit_entries:?}"
    );
    assert!(
        !serde_json::to_string(&audit_entries)
            .unwrap()
            .contains(private_canary),
        "private canary leaked into Audit log!"
    );

    // Zero Run trace files, zero images, zero DOM, zero keys retained on disk!
    for rid in [run_id, plain_run] {
        let layout = HomeLayout::of(env.home());
        assert!(
            !layout.run_trace(rid, RUN_TRACE_PAUSES).exists(),
            "{rid} must not create trace/pauses.jsonl when trace.keep=never"
        );
        let trace_dir = layout.run_folder(rid).join("trace");
        if trace_dir.exists() {
            let trace_entries: Vec<String> = std::fs::read_dir(&trace_dir)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert!(
                trace_entries.is_empty(),
                "{rid} must not retain any trace/timeline/image/DOM files under trace.keep=never: {trace_entries:?}"
            );
        }
        assert!(
            !any_file_contains(&layout.run_folder(rid), private_canary),
            "private canary retained on disk in Run folder {rid}!"
        );
    }
}

/// CLI `collie session control <session_id> --daemon --json` reads the live
/// Attended Session's control state, and Attached engine supports
/// `session.take_control` / `session.hand_back` / `session.control` without a
/// Daemon.
///
/// Covers: `command:session.control`, `operation:session.take_control`, `operation:session.hand_back`, `operation:session.control`, `error:session_control_held`
#[test]
fn cli_session_control_and_attached_engine_attended_session() {
    // Part 1: CLI `session control` against `daemon start`.
    {
        let env = TestEnv::new();
        env.user_configuration("daemon.idle_timeout = 60000\n");
        let _stops = StopsTheDaemon::of(&env, COLLIE);
        let started_daemon = cli(&env, COLLIE)
            .args(["daemon", "start", "--json"])
            .run()
            .unwrap();
        assert_eq!(started_daemon.exit, Some(0), "{}", started_daemon.stderr);
        let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
        let mut client = crate::daemon_client(&found);

        let started = client.call(
            1,
            "run.start",
            &json!({ "run_id": "cli-ctrl-1", "settings": { "session": { "attended": { "enabled": true } } } }),
        );
        assert!(started.get("result").is_some(), "{started}");
        let session = client.call(2, "run.new_session", &json!({ "run_id": "cli-ctrl-1" }))
            ["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let taken = client.call(3, "session.take_control", &json!({ "session_id": session }));
        assert_eq!(taken["result"], json!({ "status": "granted" }), "{taken}");

        let cli_out = cli(&env, COLLIE)
            .args(["session", "control", &session, "--daemon", "--json"])
            .run()
            .unwrap();
        assert_eq!(
            cli_out.exit,
            Some(0),
            "collie session control failed: stdout={} stderr={}",
            cli_out.stdout,
            cli_out.stderr
        );
        let parsed: Value = serde_json::from_str(&cli_out.stdout).unwrap();
        assert_eq!(parsed["session_id"], json!(session), "{parsed}");
        assert_eq!(parsed["acting"], json!("person"), "{parsed}");
        assert!(parsed["holder"].is_string(), "{parsed}");
        assert_eq!(parsed["last"], json!(false), "{parsed}");

        let _ = client.call(4, "session.hand_back", &json!({ "session_id": session }));
        let _ = client.call(5, "run.finish", &json!({ "run_id": "cli-ctrl-1" }));
    }

    // Part 2: Attached engine (stdio, no Daemon) supports attended turn-taking.
    {
        let env = TestEnv::new();
        let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
        env.user_configuration(&proving_ground.description().reaching());
        let cache = browser_cache(&env).unwrap();
        let mut engine = Attached::start_with(&env, COLLIE, MESSAGE_DEADLINE, |cmd| {
            cmd.env("GOODFETCH_BROWSERS_PATH", &cache);
        });
        engine.send(&hello(Product::Collie));
        let _ = engine.next();

        let started = engine.ask(
            1,
            "run.start",
            &json!({ "run_id": "attached-ctrl-1", "settings": { "session": { "attended": { "enabled": true } } } }),
        );
        assert!(started.get("result").is_some(), "{started}");
        let session = engine.ask(
            2,
            "run.new_session",
            &json!({ "run_id": "attached-ctrl-1" }),
        )["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let page = engine.ask(3, "session.new_page", &json!({ "session_id": session }))["result"]
            ["page_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let taken = engine.ask(4, "session.take_control", &json!({ "session_id": session }));
        assert_eq!(taken["result"], json!({ "status": "granted" }), "{taken}");

        let keys_url = proving_ground.url("1.keys.test", "/type");
        let held = engine.ask(5, "page.goto", &json!({ "page_id": page, "url": keys_url }));
        assert_eq!(
            held["error"]["data"]["code"],
            json!("session_control_held"),
            "{held}"
        );

        let hb = engine.ask(6, "session.hand_back", &json!({ "session_id": session }));
        assert!(hb.get("result").is_some(), "{hb}");

        let navigated = engine.ask(7, "page.goto", &json!({ "page_id": page, "url": keys_url }));
        assert!(navigated.get("result").is_some(), "{navigated}");

        let before_finish_pos = engine.ask(
            75,
            "session.control",
            &json!({ "session_id": session }),
        )["result"]["position"]
            .as_u64()
            .unwrap();
        let _ = engine.ask(8, "run.finish", &json!({ "run_id": "attached-ctrl-1" }));
        // Between-poll follower after `run.finish` must still receive terminal `last: true` (B3).
        let terminal_ctrl = engine.ask(
            9,
            "session.control",
            &json!({ "session_id": session, "after": before_finish_pos }),
        );
        assert_eq!(
            terminal_ctrl["result"]["last"],
            json!(true),
            "between-poll session.control(after) after run.finish must return last: true (B3): {terminal_ctrl}"
        );
        let _ = engine.finish();
    }
}

/// Safe-point Gesture stop on an Attended Session (#1960; ADR 0151) on Collie
/// Daemon against a real browser and Proving ground `1.keys.test/type`:
/// - Taking control mid-`pressSequentially` stops between keys with no key
///   left down (releasing any held modifier key first), raises
///   `call_cancelled` (`by: person`, person named, no `closed`), and delivers
///   holder input sent during the stop strictly in order afterwards with
///   nothing dropped or interleaved.
/// - Taking control mid-dwell on a delayed click finishes `mousedown` and
///   `mouseup` as a matched pair.
/// - Taking control while a Gesture is deterministically held in flight
///   reports `session.control` `stopping: 1` until the call ends
///   (`stopping: 0`), and a Gesture retrying on an unready target stops with
///   `call_cancelled` (`by: person`, person named, no `closed`).
/// - A Client's own `$/cancel` on a running Gesture in an Attended Session
///   still raises `call_cancelled` with `by: client`, no `person`, no `closed`.
///
/// Covers: `error:call_cancelled`, `operation:session.control`, `operation:session.take_control`, `operation:session.hand_back`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single Daemon + Chromium + Proving ground lifecycle covering all #1960 safe-point stop and holder-input ordering criteria"
)]
fn attended_take_stops_running_gestures_at_safe_point_and_orders_holder_input() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 1960).unwrap();
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n{}",
        proving_ground.description().reaching()
    ));
    let cache = browser_cache(&env).unwrap();
    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("`daemon run` listens on TCP");
    };
    let daemon_tok = token(&env);

    let mut c1 = opened(&env, &endpoint);
    let mut c2 = opened(&env, &endpoint);

    let run_id = "attended-stop-1960";
    let started = c1.call(
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": { "session": { "attended": { "enabled": true } } }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let session =
        c1.call(2, "run.new_session", &json!({ "run_id": run_id }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let page =
        c1.call(3, "session.new_page", &json!({ "session_id": session }))["result"]["page_id"]
            .as_str()
            .unwrap()
            .to_owned();

    let keys_url = proving_ground.url("1.keys.test", "/type");
    assert!(
        c1.call(4, "page.goto", &json!({ "page_id": page, "url": keys_url }))
            .get("result")
            .is_some()
    );

    // Prepare click target & mouse logger alongside Proving ground's #field and #log.
    let prepared = c1.call(
        5,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => { const b = document.createElement('button'); b.id = 'click-target'; b.textContent = 'Press'; b.style.cssText = 'position:fixed;left:20px;top:20px;width:120px;height:40px;'; window.__mouseLog = []; for (const ev of ['mousedown', 'mouseup', 'click']) { b.addEventListener(ev, () => window.__mouseLog.push(ev)); } document.body.appendChild(b); document.getElementById('field').focus(); return true; }"
        }),
    );
    assert_eq!(prepared["result"]["value"], json!(true), "{prepared}");

    // Open a Live view viewer channel before starting Gestures so `showing.shown` is wired.
    let mut viewer = open_channel(address, &daemon_tok, &session);
    assert_eq!(await_kind(&mut viewer, "opened")["session"], json!(session));
    let _ = await_kind(&mut viewer, "frame");

    // ── Scenario A: `pressSequentially` + held Shift stopped mid-typing;
    //    holder input sent immediately during stop arrives strictly in order after. ──
    assert!(
        c1.call(
            10,
            "page.keyboard.down",
            &json!({ "page_id": page, "key": "Shift" })
        )
        .get("result")
        .is_some()
    );
    // Start slow pressSequentially ("abcdefghij", 150 ms per key) asynchronously on c1.
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 100,
        "method": "locator.press_sequentially",
        "params": {
            "locator": { "page_id": page, "selector": "#field" },
            "text": "abcdefghij",
            "delay": 150
        }
    }));

    // Wait until the page has recorded at least the first automated keydown ('a').
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    let mut eval_id = 200;
    loop {
        eval_id += 1;
        let eval = c2.call(
            eval_id,
            "page.evaluate",
            &json!({
                "page_id": page,
                "function": "() => Array.from(document.querySelectorAll('#log li'), (li) => li.textContent)"
            }),
        );
        let log: Vec<String> = eval["result"]["value"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if log
            .iter()
            .any(|entry| entry.starts_with("keydown key=a ") || entry.starts_with("keydown key=A "))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for pressSequentially to start typing: {log:?}"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    // Take control over Live view AND immediately send holder keys "xyz" during the stop!
    send_json(&mut viewer, &json!({ "kind": "control", "act": "take" }));
    send_text_keys(&mut viewer, "xyz");
    let granted = await_kind(&mut viewer, "control_result");
    assert_eq!(granted["outcome"]["status"], json!("granted"), "{granted}");

    let stopped_typing = wait_for_id(&mut c1, 100);
    assert_eq!(
        stopped_typing["error"]["data"]["code"],
        json!("call_cancelled"),
        "expected call_cancelled when person took control: {stopped_typing}"
    );
    assert_eq!(
        stopped_typing["error"]["data"]["by"],
        json!("person"),
        "{stopped_typing}"
    );
    let holder_name = stopped_typing["error"]["data"]["person"]
        .as_str()
        .unwrap_or_else(|| panic!("expected person on call_cancelled: {stopped_typing}"))
        .to_owned();
    assert!(!holder_name.is_empty(), "{stopped_typing}");
    assert!(
        stopped_typing["error"]["data"].get("closed").is_none(),
        "person stop must not set `closed`: {stopped_typing}"
    );

    // Wait until all 3 holder keys ("xyz") have been recorded on the Proving ground page.
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    let snapshot = loop {
        eval_id += 1;
        let eval = c2.call(
            eval_id,
            "page.evaluate",
            &json!({
                "page_id": page,
                "function": "() => ({ value: document.getElementById('field').value, log: Array.from(document.querySelectorAll('#log li'), (li) => li.textContent) })"
            }),
        );
        let value = eval["result"]["value"].clone();
        let field_val = value["value"].as_str().unwrap_or("");
        if field_val.ends_with("xyz") {
            break value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for holder keys xyz: {value}"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    let field_val = snapshot["value"].as_str().unwrap();
    assert!(
        (field_val.starts_with('a') || field_val.starts_with('A')) && field_val.ends_with("xyz"),
        "field must have automated prefix followed by lowercase holder suffix xyz: {field_val:?}"
    );
    let auto_prefix = field_val.strip_suffix("xyz").unwrap();
    assert!(
        auto_prefix.len() < "abcdefghij".len(),
        "pressSequentially must stop early before typing all 10 chars, got {auto_prefix:?}"
    );

    // Verify keydown/keyup pairing, Shift released before holder input, and zero interleaving!
    let log: Vec<&str> = snapshot["log"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let first_holder_idx = log
        .iter()
        .position(|entry| entry.starts_with("keydown key=x "))
        .unwrap_or_else(|| panic!("holder key x missing from log: {log:?}"));
    let auto_slice = &log[..first_holder_idx];
    let holder_slice = &log[first_holder_idx..];

    // Every keydown in auto_slice (including Shift) must have a matching keyup before holder input.
    let mut held_keys: Vec<String> = Vec::new();
    for entry in auto_slice {
        if let Some(rest) = entry.strip_prefix("keydown key=") {
            let k = rest.split_whitespace().next().unwrap().to_owned();
            held_keys.push(k);
        } else if let Some(rest) = entry.strip_prefix("keyup key=") {
            let k = rest.split_whitespace().next().unwrap();
            if let Some(pos) = held_keys.iter().rposition(|h| h == k) {
                held_keys.remove(pos);
            }
        }
    }
    assert!(
        held_keys.is_empty(),
        "no automated key (including Shift) may remain down before holder input; still held: {held_keys:?}; auto_slice={auto_slice:?}"
    );

    // Holder slice must contain x, y, z strictly in order with ZERO automated keys interleaved!
    let holder_keys: Vec<(&str, &str)> = holder_slice
        .iter()
        .filter_map(|entry| {
            if let Some(rest) = entry.strip_prefix("keydown key=") {
                Some(("down", rest.split_whitespace().next().unwrap()))
            } else if let Some(rest) = entry.strip_prefix("keyup key=") {
                Some(("up", rest.split_whitespace().next().unwrap()))
            } else {
                None
            }
        })
        .collect();
    assert_eq!(
        holder_keys,
        vec![
            ("down", "x"),
            ("up", "x"),
            ("down", "y"),
            ("up", "y"),
            ("down", "z"),
            ("up", "z"),
        ],
        "holder keys must arrive in exact order after stopped call with nothing dropped or interleaved: {holder_slice:?}"
    );

    // Hand back control so Scenario B can run.
    send_json(
        &mut viewer,
        &json!({ "kind": "control", "act": "hand_back" }),
    );
    let _ = await_control_not_you(&mut viewer);

    // ── Scenario B: delayed click stopped mid-dwell finishes mousedown+mouseup as a pair
    //    and disarms `hook.active` so holder clicks land cleanly. ──
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 300,
        "method": "locator.click",
        "params": {
            "locator": { "page_id": page, "selector": "#click-target" },
            "delay": 5000
        }
    }));

    // Wait until `mousedown` lands on #click-target.
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    loop {
        eval_id += 1;
        let eval = c2.call(
            eval_id,
            "page.evaluate",
            &json!({ "page_id": page, "function": "() => window.__mouseLog" }),
        );
        let events: Vec<String> = eval["result"]["value"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        if events.iter().any(|e| e == "mousedown") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for delayed click mousedown: {events:?}"
        );
        std::thread::sleep(Duration::from_millis(15));
    }

    let taken_click = c2.call(
        301,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(
        taken_click["result"],
        json!({ "status": "granted" }),
        "{taken_click}"
    );
    let rpc_holder = c2.call(3015, "session.control", &json!({ "session_id": session }))["result"]
        ["holder"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(rpc_holder, "");

    let click_reply = wait_for_id(&mut c1, 300);
    assert_eq!(
        click_reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "{click_reply}"
    );
    assert_eq!(click_reply["error"]["data"]["by"], json!("person"));
    assert_eq!(
        click_reply["error"]["data"]["person"],
        json!(rpc_holder),
        "{click_reply}"
    );
    assert!(click_reply["error"]["data"].get("closed").is_none());

    eval_id += 1;
    let mouse_log = c2.call(
        eval_id,
        "page.evaluate",
        &json!({ "page_id": page, "function": "() => window.__mouseLog" }),
    )["result"]["value"]
        .clone();
    let mouse_events: Vec<&str> = mouse_log
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        mouse_events.contains(&"mousedown") && mouse_events.contains(&"mouseup"),
        "delayed click press and release must finish as a matched pair: {mouse_events:?}"
    );

    let hb_b = c2.call(302, "session.hand_back", &json!({ "session_id": session }));
    assert!(hb_b.get("result").is_some(), "{hb_b}");

    // ── Scenario C: deterministic `stopping: 1 -> 0` on a held Gesture
    //    (paused on an in-flight JS dialog) plus retrying Gesture stop on
    //    an unready target, with zero wall-clock race or duration assertion. ──
    eval_id += 1;
    let hold_btn = c1.call(
        eval_id,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => { const b = document.createElement('button'); b.id = 'hold-stop'; b.textContent = 'Hold'; b.style.cssText = 'position:fixed;left:160px;top:20px;width:120px;height:40px;'; b.addEventListener('mousedown', () => { if (!window.__heldStopOnce) { window.__heldStopOnce = true; alert('hold-stopping'); } }); document.body.appendChild(b); return true; }"
        }),
    );
    assert_eq!(hold_btn["result"]["value"], json!(true), "{hold_btn}");

    let mut dialog_client = opened(&env, &endpoint);
    dialog_client.send(&json!({
        "jsonrpc": "2.0",
        "id": 390,
        "method": "page.on_dialog",
        "params": { "page_id": page }
    }));
    // Barrier so `page.on_dialog` is armed before the Gesture triggers `alert`.
    let _ = dialog_client.call(391, "engine.info", &json!({}));

    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 392,
        "method": "locator.click",
        "params": {
            "locator": { "page_id": page, "selector": "#hold-stop" },
            "delay": 5000
        }
    }));

    // Wait until Chromium pauses `mousePressed` on the JS dialog: the Gesture
    // is now deterministically held in flight until we call `dialog.accept`.
    let (dialog_req_id, dialog_id) = {
        let deadline = Instant::now() + MESSAGE_DEADLINE;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for dialog.handle to hold Gesture"
            );
            let msg = dialog_client
                .next()
                .expect("dialog_client closed while waiting for dialog.handle");
            if msg["method"] == json!("dialog.handle") {
                break (msg["id"].clone(), msg["params"]["dialog_id"].clone());
            }
        }
    };

    let taken_held = c2.call(
        393,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(
        taken_held["result"],
        json!({ "status": "granted" }),
        "{taken_held}"
    );
    let while_stopping = c2.call(394, "session.control", &json!({ "session_id": session }));
    assert_eq!(
        while_stopping["result"]["acting"],
        json!("person"),
        "{while_stopping}"
    );
    assert_eq!(
        while_stopping["result"]["stopping"],
        json!(1),
        "session.control must report stopping=1 while held Gesture is stopping: {while_stopping}"
    );

    // Release the dialog (Read-class call runs while control is held) so the
    // Gesture finishes its matched mouseReleased and exits with `by: person`.
    let accepted = dialog_client.call(395, "dialog.accept", &json!({ "dialog_id": dialog_id }));
    assert!(accepted.get("result").is_some(), "{accepted}");
    dialog_client.send(&json!({ "jsonrpc": "2.0", "id": dialog_req_id, "result": {} }));
    drop(dialog_client);

    let held_reply = wait_for_id(&mut c1, 392);
    assert_eq!(
        held_reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "{held_reply}"
    );
    assert_eq!(held_reply["error"]["data"]["by"], json!("person"));
    assert_eq!(held_reply["error"]["data"]["person"], json!(rpc_holder));
    assert!(held_reply["error"]["data"].get("closed").is_none());

    let after_held_stopped = c2.call(396, "session.control", &json!({ "session_id": session }));
    assert_eq!(after_held_stopped["result"]["acting"], json!("person"));
    assert_eq!(
        after_held_stopped["result"]["stopping"],
        json!(0),
        "stopping must return to 0 once stopped call ends: {after_held_stopped}"
    );
    let hb_c1 = c2.call(397, "session.hand_back", &json!({ "session_id": session }));
    assert!(hb_c1.get("result").is_some(), "{hb_c1}");

    // Retrying Gesture on an unready target stops with `call_cancelled { by: person }`.
    let pos_before_retry =
        c2.call(400, "session.control", &json!({ "session_id": session }))["result"]["position"]
            .as_u64()
            .unwrap();
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 401,
        "method": "locator.click",
        "params": { "locator": { "page_id": page, "selector": "#never-ready" } }
    }));

    let auto_ctrl = c2.call(
        402,
        "session.control",
        &json!({ "session_id": session, "after": pos_before_retry }),
    );
    assert_eq!(
        auto_ctrl["result"]["acting"],
        json!("automation"),
        "{auto_ctrl}"
    );

    let taken_retry = c2.call(
        403,
        "session.take_control",
        &json!({ "session_id": session }),
    );
    assert_eq!(
        taken_retry["result"],
        json!({ "status": "granted" }),
        "{taken_retry}"
    );

    let retry_reply = wait_for_id(&mut c1, 401);
    assert_eq!(
        retry_reply["error"]["data"]["code"],
        json!("call_cancelled"),
        "{retry_reply}"
    );
    assert_eq!(retry_reply["error"]["data"]["by"], json!("person"));
    assert_eq!(retry_reply["error"]["data"]["person"], json!(rpc_holder));
    assert!(retry_reply["error"]["data"].get("closed").is_none());

    let after_stopped = c2.call(405, "session.control", &json!({ "session_id": session }));
    assert_eq!(after_stopped["result"]["acting"], json!("person"));
    assert_eq!(
        after_stopped["result"]["stopping"],
        json!(0),
        "stopping must return to 0 once stopped call ends: {after_stopped}"
    );

    let hb_c = c2.call(406, "session.hand_back", &json!({ "session_id": session }));
    assert!(hb_c.get("result").is_some(), "{hb_c}");

    // ── Scenario D: Client's own `$/cancel` still reads as `by: client`, no person, no closed. ──
    let pos_before_cancel =
        c2.call(500, "session.control", &json!({ "session_id": session }))["result"]["position"]
            .as_u64()
            .unwrap();
    c1.send(&json!({
        "jsonrpc": "2.0",
        "id": 501,
        "method": "locator.click",
        "params": { "locator": { "page_id": page, "selector": "#never-ready" } }
    }));
    let auto_cancel = c2.call(
        502,
        "session.control",
        &json!({ "session_id": session, "after": pos_before_cancel }),
    );
    assert_eq!(
        auto_cancel["result"]["acting"],
        json!("automation"),
        "{auto_cancel}"
    );
    c1.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/cancel",
        "params": { "id": 501 }
    }));
    let client_cancel = wait_for_id(&mut c1, 501);
    assert_eq!(
        client_cancel["error"]["data"]["code"],
        json!("call_cancelled"),
        "{client_cancel}"
    );
    assert_eq!(
        client_cancel["error"]["data"]["by"],
        json!("client"),
        "Client's own $/cancel must still read as by=client: {client_cancel}"
    );
    assert!(
        client_cancel["error"]["data"].get("person").is_none(),
        "Client $/cancel must carry no person: {client_cancel}"
    );
    assert!(
        client_cancel["error"]["data"].get("closed").is_none(),
        "Client $/cancel must carry no closed: {client_cancel}"
    );
    let after_client_cancel = c2.call(503, "session.control", &json!({ "session_id": session }));
    assert_eq!(
        after_client_cancel["result"]["acting"],
        json!("waiting"),
        "{after_client_cancel}"
    );
    assert_eq!(after_client_cancel["result"]["stopping"], json!(0));

    drop(viewer);
    let _ = c1.call(999, "run.finish", &json!({ "run_id": run_id }));
    drop((c1, c2));
    let _ = daemon.process.stop();
}
