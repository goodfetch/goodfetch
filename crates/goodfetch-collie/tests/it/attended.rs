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

/// Polls `run.report` until `lifecycle` equals `expected`, or panics past
/// `deadline`.
fn wait_for_run_lifecycle(
    client: &mut DaemonClient,
    id_counter: &mut i64,
    run_id: &str,
    expected: &str,
    deadline: Duration,
) -> Value {
    let until = Instant::now() + deadline;
    loop {
        *id_counter += 1;
        let report = client.call(*id_counter, "run.report", &json!({ "run_id": run_id }));
        if report["result"]["lifecycle"] == json!(expected) {
            return report;
        }
        assert!(
            Instant::now() < until,
            "timed out waiting for `{run_id}` lifecycle `{expected}`; last report: {report}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Attended Session outliving a dropped SDK Connection (#1964; ADRs 0078 and
/// 0151) end-to-end on Collie Daemon against real browsers and the Proving
/// ground:
/// - Dropping the owning SDK Connection leaves an Attended Session and its
///   page open without reloading; `daemon.status` counts it as live; a new
///   Connection reads `session.control`, takes control, and observes the
///   unchanged JS context.
/// - An Attended Run with an armed `page.route` handler stops immediately
///   with its Connection (ADR 0078).
/// - An unattended Run (without `session.attended.enabled`) stops immediately
///   with its Connection as before.
/// - A Live view viewer or Control lock holder keeps an outliving Attended
///   Run alive past `session.attended.unwatched_stop`; once unwatched and
///   unheld past `unwatched_stop`, it stops `stopped` (`pause`), writes its
///   Checkpoint, and resumes cleanly via `run.resume`.
/// - `session.attended.unwatched_stop: null` never stops an outliving
///   Attended Run.
///
/// Covers: `setting:session.attended.unwatched_stop`, `setting:session.attended.enabled`, `operation:session.control`, `operation:session.take_control`, `operation:session.hand_back`, `operation:page.route`, `operation:daemon.status`, `operation:run.resume`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single Daemon + Proving ground lifecycle covering all #1964 outliving and unwatched_stop invariants end-to-end"
)]
fn attended_dropped_connection_preserves_page_route_handler_stops_and_unwatched_stop_resumes() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 10).unwrap();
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
    let keys_url = proving_ground.url("1.keys.test", "/type");
    let mut req_id: i64 = 100;

    // 1) Dropped SDK Connection leaves Attended Session & page open without reloading;
    //    `daemon.status` counts it; holding control and Live view watching keep it alive
    //    past `unwatched_stop`; once unwatched and unheld it checkpoints & stops resumably.
    let mut c1 = opened(&env, &endpoint);
    let run_outlive = "attended-outlive-1964";
    let started = c1.call(
        1,
        "run.start",
        &json!({
            "run_id": run_outlive,
            "settings": {
                "session": {
                    "attended": {
                        "enabled": true,
                        "unwatched_stop": 1000
                    }
                }
            }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let s1 =
        c1.call(2, "run.new_session", &json!({ "run_id": run_outlive }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let p1 = c1.call(3, "session.new_page", &json!({ "session_id": s1 }))["result"]["page_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(
        c1.call(4, "page.goto", &json!({ "page_id": p1, "url": keys_url }))
            .get("result")
            .is_some()
    );
    let marked = c1.call(
        5,
        "page.evaluate",
        &json!({
            "page_id": p1,
            "function": "() => { window.__marker_1964 = 'never-reloaded'; return window.__marker_1964; }"
        }),
    );
    assert_eq!(
        marked["result"]["value"],
        json!("never-reloaded"),
        "{marked}"
    );

    // Drop owning SDK Connection without finishing the Run.
    drop(c1);

    // New SDK Connection checks daemon status, reads session.control, takes control,
    // and proves the page never reloaded.
    let mut c2 = opened(&env, &endpoint);
    let status = c2.call(10, "daemon.status", &json!({}));
    assert_eq!(status["result"]["live_runs"], json!(1), "{status}");
    let ctrl = c2.call(11, "session.control", &json!({ "session_id": s1 }));
    assert_eq!(ctrl["result"]["acting"], json!("waiting"), "{ctrl}");
    assert_eq!(ctrl["result"]["last"], json!(false), "{ctrl}");
    let taken = c2.call(12, "session.take_control", &json!({ "session_id": s1 }));
    assert_eq!(taken["result"], json!({ "status": "granted" }), "{taken}");
    let still_there = c2.call(
        13,
        "page.evaluate",
        &json!({
            "page_id": p1,
            "function": "() => window.__marker_1964"
        }),
    );
    assert_eq!(
        still_there["result"]["value"],
        json!("never-reloaded"),
        "page must never have reloaded after Connection drop: {still_there}"
    );

    // Holding control keeps the Run alive past 1000ms `unwatched_stop`.
    std::thread::sleep(Duration::from_millis(1250));
    let status_held = c2.call(14, "daemon.status", &json!({}));
    assert_eq!(
        status_held["result"]["live_runs"],
        json!(1),
        "{status_held}"
    );

    // Live view watcher keeps the Run alive past 1000ms even after hand_back.
    let mut lv = open_channel(address, &daemon_tok, &s1);
    assert_eq!(await_kind(&mut lv, "opened")["session"], json!(s1));
    assert!(
        c2.call(15, "session.hand_back", &json!({ "session_id": s1 }))
            .get("result")
            .is_some()
    );
    std::thread::sleep(Duration::from_millis(1250));
    let status_lv = c2.call(16, "daemon.status", &json!({}));
    assert_eq!(status_lv["result"]["live_runs"], json!(1), "{status_lv}");

    // Drop Live view -> nobody watching or holding -> checkpoints & stops resumably.
    drop(lv);
    let stopped_report = wait_for_run_lifecycle(
        &mut c2,
        &mut req_id,
        run_outlive,
        "stopped",
        MESSAGE_DEADLINE,
    );
    assert_eq!(
        stopped_report["result"]["stop_reason"]["kind"],
        json!("pause"),
        "unwatched stop must stop as pause: {stopped_report}"
    );
    let checkpoint_location = stopped_report["result"]["checkpoint"]["location"]
        .as_str()
        .unwrap_or_else(|| panic!("unwatched stop must write a Checkpoint: {stopped_report}"));
    assert!(
        Path::new(checkpoint_location).exists(),
        "Checkpoint file must exist on disk at {checkpoint_location}"
    );
    req_id += 1;
    let resumed = c2.call(req_id, "run.resume", &json!({ "run_id": run_outlive }));
    assert_eq!(
        resumed["result"]["started_as"],
        json!("resumed"),
        "{resumed}"
    );
    req_id += 1;
    let finished = c2.call(req_id, "run.finish", &json!({ "run_id": run_outlive }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );

    // 2) Attended Run with an armed `page.route` stops with its Connection (ADR 0078).
    let mut c_route = opened(&env, &endpoint);
    let run_route = "attended-route-stop-1964";
    assert!(
        c_route
            .call(
                1,
                "run.start",
                &json!({
                    "run_id": run_route,
                    "settings": { "session": { "attended": { "enabled": true } } }
                }),
            )
            .get("result")
            .is_some()
    );
    let s_route =
        c_route.call(2, "run.new_session", &json!({ "run_id": run_route }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    let p_route = c_route.call(3, "session.new_page", &json!({ "session_id": s_route }))["result"]
        ["page_id"]
        .as_str()
        .unwrap()
        .to_owned();
    c_route.send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "page.route",
        "params": {
            "page_id": p_route,
            "url": { "kind": "glob", "pattern": "**/*" }
        }
    }));
    // Follow-up round-trip guarantees `page.route` arrived and armed synchronously (and did not fail).
    let barrier = c_route.call(5, "engine.info", &json!({}));
    assert_eq!(
        barrier["id"],
        json!(5),
        "page.route must remain armed without returning an error: {barrier}"
    );
    drop(c_route);

    let route_report =
        wait_for_run_lifecycle(&mut c2, &mut req_id, run_route, "stopped", MESSAGE_DEADLINE);
    assert_eq!(
        route_report["result"]["stop_reason"]["kind"],
        json!("abort"),
        "route-handler Run must stop as client abort: {route_report}"
    );
    assert_eq!(
        route_report["result"]["stop_reason"]["by"],
        json!("client"),
        "{route_report}"
    );

    // 3) Without `session.attended.enabled`, a Run ends with its Connection as before.
    let mut c_plain = opened(&env, &endpoint);
    let run_plain = "unattended-drop-1964";
    assert!(
        c_plain
            .call(1, "run.start", &json!({ "run_id": run_plain }))
            .get("result")
            .is_some()
    );
    let _ = c_plain.call(2, "run.new_session", &json!({ "run_id": run_plain }));
    drop(c_plain);

    let plain_report =
        wait_for_run_lifecycle(&mut c2, &mut req_id, run_plain, "stopped", MESSAGE_DEADLINE);
    assert_eq!(
        plain_report["result"]["stop_reason"]["kind"],
        json!("abort"),
        "{plain_report}"
    );

    // 4) `session.attended.unwatched_stop: null` never stops the outliving Run.
    let mut c_null = opened(&env, &endpoint);
    let run_null = "attended-null-stop-1964";
    assert!(
        c_null
            .call(
                1,
                "run.start",
                &json!({
                    "run_id": run_null,
                    "settings": {
                        "session": {
                            "attended": {
                                "enabled": true,
                                "unwatched_stop": null
                            }
                        }
                    }
                }),
            )
            .get("result")
            .is_some()
    );
    let s_null =
        c_null.call(2, "run.new_session", &json!({ "run_id": run_null }))["result"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
    drop(c_null);
    std::thread::sleep(Duration::from_millis(250));
    req_id += 1;
    let null_ctrl = c2.call(req_id, "session.control", &json!({ "session_id": s_null }));
    assert_eq!(null_ctrl["result"]["last"], json!(false), "{null_ctrl}");
    req_id += 1;
    let _ = c2.call(req_id, "run.finish", &json!({ "run_id": run_null }));

    drop(c2);
    assert!(daemon.terminate());
}
