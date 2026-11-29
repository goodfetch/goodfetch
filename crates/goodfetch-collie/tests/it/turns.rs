//! Turn-taking on a Lent page: a library's CDP command passes immediately
//! while a Collie call is in flight and is never queued behind it (ADR 0114;
//! ticket #752).
#![expect(
    clippy::disallowed_methods,
    reason = "integration test measures wall-clock latency to prove library CDP call does not queue behind an in-flight Collie call"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test opens its own WebSocket to the lending endpoint (ADR 0060)"
)]

use std::net::TcpStream;
use std::time::{Duration, Instant};

use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use serde_json::{Map, Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, WebSocket};

use crate::page::{opened, started_with};

const SEED: u64 = 752;

fn connect_lend(url: &str, auth_header: &str) -> WebSocket<TcpStream> {
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("Authorization", HeaderValue::from_str(auth_header).unwrap());
    let authority = request.uri().authority().unwrap().as_str().to_owned();
    let stream = TcpStream::connect(&authority).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let (ws, _) = tungstenite::client(request, stream).unwrap();
    ws
}

fn cdp_call(
    ws: &mut WebSocket<TcpStream>,
    id: u64,
    session_id: Option<&str>,
    method: &str,
    params: &Value,
) -> Value {
    let mut frame = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        frame["sessionId"] = Value::String(sid.to_owned());
    }
    ws.send(Message::Text(frame.to_string().into())).unwrap();
    loop {
        let msg = ws.read().unwrap();
        let Message::Text(text) = msg else {
            continue;
        };
        let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
        if parsed.get("id").and_then(Value::as_u64) == Some(id) {
            return parsed;
        }
    }
}

/// Covers: story:5-107
#[test]
fn lent_library_command_passes_while_collie_call_is_in_flight() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let mut engine = started_with(
        &env,
        &cache,
        &proving_ground,
        "turns-run",
        &Map::new(),
        |_| {},
    );

    let session_id = engine.ask(1, "run.new_session", &json!({ "run_id": "turns-run" }))["result"]
        ["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page = opened(&engine.ask(2, "session.new_page", &json!({ "session_id": session_id })));
    let url_a = proving_ground.url("scope.test", "/storage?mark=turns");
    let nav = engine.ask(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": url_a }),
    );
    assert!(nav["error"].is_null(), "initial goto failed: {nav}");

    let lent = engine.ask(4, "page.lend", &json!({ "page_id": page.page_id }));
    assert!(lent["error"].is_null(), "page.lend failed: {lent}");
    let ws_url = lent["result"]["url"].as_str().unwrap().to_owned();
    let auth = lent["result"]["headers"]["Authorization"]
        .as_str()
        .unwrap()
        .to_owned();

    let mut ws = connect_lend(&ws_url, &auth);
    let targets = cdp_call(&mut ws, 1, None, "Target.getTargets", &json!({}));
    let lent_tid = targets["result"]["targetInfos"][0]["targetId"]
        .as_str()
        .unwrap()
        .to_owned();
    let attached = cdp_call(
        &mut ws,
        2,
        None,
        "Target.attachToTarget",
        &json!({ "targetId": lent_tid, "flatten": true }),
    );
    assert!(
        attached["error"].is_null(),
        "attachToTarget failed: {attached}"
    );
    let client_sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

    // Start a slow Collie page.evaluate (1.5s) WITHOUT waiting for its answer yet.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": 5,
        "method": "page.evaluate",
        "params": {
            "page_id": page.page_id,
            "function": "() => new Promise(r => setTimeout(() => r('collie-done'), 1500))"
        }
    }));

    // While Collie's call is in flight, the library's CDP command must pass
    // immediately (well under 1.5s) without queuing behind Collie.
    let started = Instant::now();
    let lib_eval = cdp_call(
        &mut ws,
        3,
        Some(&client_sid),
        "Runtime.evaluate",
        &json!({ "expression": "1 + 41" }),
    );
    let elapsed = started.elapsed();
    assert_eq!(
        lib_eval["result"]["result"]["value"],
        json!(42),
        "library Runtime.evaluate failed: {lib_eval}"
    );
    assert!(
        elapsed < Duration::from_millis(1000),
        "library command must not queue behind in-flight Collie call (took {elapsed:?})"
    );

    // Wait for Collie's in-flight call to complete cleanly.
    let collie_reply = loop {
        let msg = engine.next().expect("engine reply for slow evaluate");
        if msg.get("id") == Some(&json!(5)) {
            break msg;
        }
    };
    assert_eq!(
        collie_reply["result"]["value"],
        json!("collie-done"),
        "Collie call should finish cleanly: {collie_reply}"
    );

    let _ = cdp_call(&mut ws, 4, None, "Browser.close", &json!({}));
    drop(ws);
    let _ = engine.ask(6, "run.finish", &json!({ "run_id": "turns-run" }));
    engine.finish();
}
