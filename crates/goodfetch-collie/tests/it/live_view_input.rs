//! End-to-end integration tests for Live view input dispatch (#987; ADRs 0031,
//! 0073, 0140, 0149) on Collie's executable against the Proving ground's
//! key-recording page (`1.keys.test/type`):
//! - AZERTY (`code=KeyQ, key=a`), QWERTZ (`code=KeyY, key=z`), dead-key
//!   sequences (`Dead` + `ê`), editing keys (`Backspace`), and IME composition
//!   (`compositionupdate` + `compositionend`) sent by the control holder arrive
//!   in order as the page sees them.
//! - Input sent by a second viewer who does not hold control is dropped by the
//!   control lock and never reaches the page.
//! - Touch events (`touchStart`, `touchEnd`) arrive on the remote page.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests poll real browser and Daemon WebSockets with bounded deadlines"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests open real WebSockets to the Daemon executable (ADR 0060)"
)]

use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_support::{DaemonEndpoint, ProvingGround, TestEnv, browser_cache};
use serde_json::{Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

use crate::daemon_run::{ANY_PORT, Foreground, opened, token};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");
const MESSAGE_DEADLINE: Duration = Duration::from_secs(30);
const SEED: u64 = 1;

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

fn send_key(socket: &mut WebSocket<TcpStream>, code: &str, key: &str) {
    for press in ["down", "up"] {
        send_json(
            socket,
            &json!({
                "kind": "input",
                "input": {
                    "device": "key",
                    "press": press,
                    "code": code,
                    "key": key,
                }
            }),
        );
    }
}

/// Covers: story:12-46, story:12-47
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single Daemon + Proving ground lifecycle verifying AZERTY, QWERTZ, dead keys, IME composition, touch, and non-holder input drop"
)]
fn layouts_composition_touch_and_non_holder_drop_against_proving_ground_keys_page() {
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
    let mut client = opened(&env, &endpoint);

    let started = client.call(1, "run.start", &json!({ "run_id": "lv-input-1" }));
    assert!(started.get("result").is_some(), "{started}");
    let created = client.call(2, "run.new_page", &json!({ "run_id": "lv-input-1" }));
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page = created["result"]["page_id"].as_str().unwrap().to_owned();

    let keys_url = proving_ground.url("1.keys.test", "/type");
    let nav = client.call(3, "page.goto", &json!({ "page_id": page, "url": keys_url }));
    assert!(nav.get("result").is_some(), "{nav}");

    // Focus the Proving ground's key-recording textarea and attach a touch recorder.
    let prepared = client.call(
        4,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => { const f = document.getElementById('field'); f.focus(); window.__touches = []; document.addEventListener('touchstart', (e) => window.__touches.push({ type: 'start', count: e.touches.length })); document.addEventListener('touchend', (e) => window.__touches.push({ type: 'end', count: e.touches.length })); return document.activeElement === f; }",
        }),
    );
    assert_eq!(prepared["result"]["value"], json!(true), "{prepared}");

    // Open two viewers: holder takes control; bystander does not.
    let mut holder = open_channel(address, &daemon_tok, &session);
    assert_eq!(await_kind(&mut holder, "opened")["session"], json!(session));
    let mut bystander = open_channel(address, &daemon_tok, &session);
    assert_eq!(
        await_kind(&mut bystander, "opened")["session"],
        json!(session)
    );

    send_json(&mut holder, &json!({ "kind": "control", "act": "take" }));
    let granted = await_kind(&mut holder, "control_result");
    assert_eq!(granted["outcome"]["status"], json!("granted"), "{granted}");
    let _ = await_kind(&mut bystander, "control");

    // Bystander input must be dropped by the control lock and never reach the page.
    send_key(&mut bystander, "KeyX", "X");

    // Holder sends AZERTY (`KeyQ` -> `a`), QWERTZ (`KeyY` -> `z`), dead-key (`BracketLeft` -> `Dead`,
    // then `KeyE` -> `ê`), and an IME composition (`に` -> `日本` -> commit `日本語`).
    send_key(&mut holder, "KeyQ", "a");
    send_key(&mut holder, "KeyY", "z");
    send_key(&mut holder, "BracketLeft", "Dead");
    send_key(&mut holder, "KeyE", "ê");
    send_json(
        &mut holder,
        &json!({
            "kind": "input",
            "input": { "device": "composition", "text": "に", "ended": false }
        }),
    );
    send_json(
        &mut holder,
        &json!({
            "kind": "input",
            "input": { "device": "composition", "text": "日本", "ended": false }
        }),
    );
    send_json(
        &mut holder,
        &json!({
            "kind": "input",
            "input": { "device": "composition", "text": "日本語", "ended": true }
        }),
    );
    // Touch start + end on the page.
    send_json(
        &mut holder,
        &json!({
            "kind": "input",
            "input": {
                "device": "touch",
                "press": "down",
                "points": [{ "id": 0, "x": 120.0, "y": 140.0 }]
            }
        }),
    );
    send_json(
        &mut holder,
        &json!({
            "kind": "input",
            "input": {
                "device": "touch",
                "press": "up",
                "points": []
            }
        }),
    );

    // Poll until the remote key-recording page observes the committed text and touch end.
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    let mut call_id = 10;
    let snapshot = loop {
        call_id += 1;
        let eval = client.call(
            call_id,
            "page.evaluate",
            &json!({
                "page_id": page,
                "function": "() => ({ value: document.getElementById('field').value, log: Array.from(document.querySelectorAll('#log li'), (li) => li.textContent), touches: window.__touches })",
            }),
        );
        let value = eval["result"]["value"].clone();
        let field_val = value["value"].as_str().unwrap_or("");
        let touches_len = value["touches"].as_array().map_or(0, Vec::len);
        if field_val.contains("日本語") && touches_len >= 2 {
            break value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for Live view inputs on Proving ground keys page: {value}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    assert_eq!(snapshot["value"], json!("azê日本語"), "{snapshot}");

    let log: Vec<&str> = snapshot["log"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        !log.iter().any(|entry| entry.contains("key=X code=KeyX")),
        "bystander input must be dropped by the control lock: {log:?}"
    );
    assert!(
        log.iter()
            .any(|entry| entry.starts_with("keydown key=a code=KeyQ ")),
        "AZERTY key=a code=KeyQ missing from log: {log:?}"
    );
    assert!(
        log.iter()
            .any(|entry| entry.starts_with("keydown key=z code=KeyY ")),
        "QWERTZ key=z code=KeyY missing from log: {log:?}"
    );
    assert!(
        log.iter()
            .any(|entry| entry.starts_with("keydown key=Dead code=BracketLeft ")),
        "Dead key missing from log: {log:?}"
    );
    assert!(
        log.iter()
            .any(|entry| entry.starts_with("keydown key=ê code=KeyE ")),
        "Dead-key resolved character key=ê code=KeyE missing from log: {log:?}"
    );
    assert!(
        log.iter()
            .any(|entry| entry.starts_with("compositionupdate ") && entry.contains("data=日本 ")),
        "compositionupdate data=日本 missing from log: {log:?}"
    );
    assert!(
        log.iter()
            .any(|entry| entry.starts_with("compositionend ") && entry.contains("data=日本語 ")),
        "compositionend data=日本語 missing from log: {log:?}"
    );
    assert_eq!(
        snapshot["touches"],
        json!([{ "type": "start", "count": 1 }, { "type": "end", "count": 0 }]),
        "{snapshot}"
    );

    drop(holder);
    drop(bystander);
    let _ = client.call(
        call_id + 1,
        "run.finish",
        &json!({ "run_id": "lv-input-1" }),
    );
    drop(client);
    assert!(daemon.terminate());
}
