//! Dual-target CDP conformance suite (spec `#4190`, `#4222`, `D5`): executes
//! the exact same protocol-level CDP test cases against both
//! [`CertifiedFakeCdp`] (`hermetic`, in this module) and pinned real Chrome
//! for Testing (`browser`, in `cdp_conformance_browser`). Any protocol-level
//! behavioral divergence between `CertifiedFakeCdp` and real Chromium fails
//! the suite.
#![expect(
    clippy::disallowed_types,
    reason = "conformance test connects directly to local loopback CDP WebSockets (ADR 0060)"
)]
#![expect(
    clippy::too_many_lines,
    reason = "parameterized dual-target CDP conformance suite exercises the protocol end to end"
)]

use std::collections::BTreeMap;
use std::net::TcpStream;
use std::time::{Duration, Instant};

use goodfetch_test_support::{CertifiedFakeCdp, CertifiedFakeCdpWs};
use serde_json::{Value, json};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

/// Maximum wait for one CDP reply or expected event from either target.
const STEP_DEADLINE: Duration = Duration::from_secs(10);

struct CdpClient {
    ws: WebSocket<MaybeTlsStream<TcpStream>>,
    next_id: u64,
    events: Vec<Value>,
    responses: BTreeMap<u64, Value>,
}

impl CdpClient {
    fn connect(url: &str) -> Self {
        let (ws, _) = tungstenite::connect(url).expect("CDP WebSocket connects");
        if let MaybeTlsStream::Plain(stream) = ws.get_ref() {
            stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .expect("set_read_timeout");
        }
        Self {
            ws,
            next_id: 1,
            events: Vec::new(),
            responses: BTreeMap::new(),
        }
    }

    fn send(&mut self, session_id: Option<&str>, method: &str, params: &Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(session_id) = session_id {
            msg["sessionId"] = json!(session_id);
        }
        self.ws
            .send(Message::Text(msg.to_string().into()))
            .expect("send CDP command");
        id
    }

    fn call(&mut self, session_id: Option<&str>, method: &str, params: &Value) -> Value {
        let id = self.send(session_id, method, params);
        self.await_response(id)
    }

    fn send_raw_text(&mut self, text: &str) {
        self.ws
            .send(Message::Text(text.to_owned().into()))
            .expect("send raw CDP frame");
    }

    fn await_response(&mut self, id: u64) -> Value {
        if let Some(msg) = self.responses.remove(&id) {
            return msg;
        }
        let deadline = Instant::now() + STEP_DEADLINE;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for CDP response id={id}; buffered events: {:?}",
                self.events
            );
            let Some(msg) = self.read_json_message() else {
                continue;
            };
            if let Some(msg_id) = msg.get("id").and_then(Value::as_u64) {
                if msg_id == id {
                    return msg;
                }
                self.responses.insert(msg_id, msg);
            } else if msg.get("method").is_some() {
                self.events.push(msg);
            }
        }
    }

    fn await_event(&mut self, predicate: impl Fn(&Value) -> bool, label: &str) -> Value {
        if let Some(pos) = self.events.iter().position(&predicate) {
            return self.events.remove(pos);
        }
        let deadline = Instant::now() + STEP_DEADLINE;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for CDP event {label}; buffered events: {:?}",
                self.events
            );
            let Some(msg) = self.read_json_message() else {
                continue;
            };
            if predicate(&msg) {
                return msg;
            }
            if let Some(msg_id) = msg.get("id").and_then(Value::as_u64) {
                self.responses.insert(msg_id, msg);
            } else if msg.get("method").is_some() {
                self.events.push(msg);
            }
        }
    }

    fn await_error_without_id(&mut self) -> Option<Value> {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match self.ws.read() {
                Ok(Message::Text(text)) => {
                    let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                    if parsed.get("error").is_some() && parsed.get("id").is_none() {
                        return Some(parsed);
                    }
                }
                Ok(Message::Close(_)) => return None,
                Ok(_) => {}
                Err(tungstenite::Error::Io(ref error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return None,
            }
        }
        None
    }

    fn read_json_message(&mut self) -> Option<Value> {
        match self.ws.read() {
            Ok(Message::Text(text)) => Some(serde_json::from_str(text.as_str()).unwrap()),
            Ok(Message::Ping(payload)) => {
                let _ = self.ws.send(Message::Pong(payload));
                None
            }
            Ok(Message::Close(_)) => panic!("unexpected WebSocket close"),
            Ok(_) => None,
            Err(tungstenite::Error::Io(ref error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                None
            }
            Err(error) => panic!("CDP WebSocket read failed: {error}"),
        }
    }

    fn await_closed(&mut self) {
        let deadline = Instant::now() + STEP_DEADLINE;
        loop {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for transport disconnect after Browser.close"
            );
            match self.ws.read() {
                Ok(Message::Close(_)) => return,
                Ok(_) => {}
                Err(tungstenite::Error::Io(ref error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return,
            }
        }
    }
}

/// Runs the full parameterized CDP conformance suite against any CDP endpoint
/// (`CertifiedFakeCdp` or pinned real Chrome for Testing), asserting identical
/// protocol-level observable semantics.
pub(crate) fn run_cdp_conformance_suite(ws_url: &str) {
    let mut client = CdpClient::connect(ws_url);

    // 1. Browser.getVersion returns all five standard string fields.
    let version = client.call(None, "Browser.getVersion", &json!({}));
    assert!(
        version.get("error").is_none(),
        "Browser.getVersion failed: {version}"
    );
    let result = &version["result"];
    for field in [
        "protocolVersion",
        "product",
        "revision",
        "userAgent",
        "jsVersion",
    ] {
        assert!(
            result[field].as_str().is_some_and(|text| !text.is_empty()),
            "Browser.getVersion missing non-empty `{field}`: {result}"
        );
    }
    assert_eq!(result["protocolVersion"], json!("1.3"));

    // 2. Browser context and target lifecycle (Target.createBrowserContext,
    //    Target.getBrowserContexts, Target.createTarget, Target.getTargets).
    let ctx = client.call(None, "Target.createBrowserContext", &json!({}));
    let context_id = ctx["result"]["browserContextId"]
        .as_str()
        .expect("browserContextId string")
        .to_owned();
    let contexts = client.call(None, "Target.getBrowserContexts", &json!({}));
    assert!(
        contexts["result"]["browserContextIds"]
            .as_array()
            .expect("browserContextIds array")
            .iter()
            .any(|id| id.as_str() == Some(context_id.as_str())),
        "created browser context missing from Target.getBrowserContexts: {contexts}"
    );

    let target_a = client.call(
        None,
        "Target.createTarget",
        &json!({ "url": "about:blank", "browserContextId": context_id }),
    )["result"]["targetId"]
        .as_str()
        .expect("target_a targetId")
        .to_owned();
    let target_b = client.call(
        None,
        "Target.createTarget",
        &json!({ "url": "about:blank", "browserContextId": context_id }),
    )["result"]["targetId"]
        .as_str()
        .expect("target_b targetId")
        .to_owned();
    assert_ne!(target_a, target_b);

    let targets = client.call(None, "Target.getTargets", &json!({}));
    let infos = targets["result"]["targetInfos"]
        .as_array()
        .expect("targetInfos array");
    for expected in [&target_a, &target_b] {
        assert!(
            infos
                .iter()
                .any(|info| info["targetId"].as_str() == Some(expected.as_str())),
            "target {expected} missing from Target.getTargets: {targets}"
        );
    }

    // 3. Flat session attach, multiplexing across two targets, and session-scoped
    //    responses carrying matching id + sessionId.
    let attach_a = client.call(
        None,
        "Target.attachToTarget",
        &json!({ "targetId": target_a, "flatten": true }),
    );
    let session_a = attach_a["result"]["sessionId"]
        .as_str()
        .expect("session_a")
        .to_owned();
    let attached_event_a = client.await_event(
        |ev| {
            ev["method"] == json!("Target.attachedToTarget")
                && ev["params"]["sessionId"].as_str() == Some(session_a.as_str())
        },
        "Target.attachedToTarget(session_a)",
    );
    assert_eq!(
        attached_event_a["params"]["targetInfo"]["targetId"],
        json!(target_a)
    );

    let attach_b = client.call(
        None,
        "Target.attachToTarget",
        &json!({ "targetId": target_b, "flatten": true }),
    );
    let session_b = attach_b["result"]["sessionId"]
        .as_str()
        .expect("session_b")
        .to_owned();
    assert_ne!(session_a, session_b);
    let _ = client.await_event(
        |ev| {
            ev["method"] == json!("Target.attachedToTarget")
                && ev["params"]["sessionId"].as_str() == Some(session_b.as_str())
        },
        "Target.attachedToTarget(session_b)",
    );

    // Interleaved commands across both flat sessions return matching sessionId.
    let id_a = client.send(Some(&session_a), "Page.enable", &json!({}));
    let id_b = client.send(Some(&session_b), "Page.enable", &json!({}));
    let resp_a = client.await_response(id_a);
    let resp_b = client.await_response(id_b);
    assert!(
        resp_a.get("error").is_none(),
        "Page.enable A failed: {resp_a}"
    );
    assert!(
        resp_b.get("error").is_none(),
        "Page.enable B failed: {resp_b}"
    );
    assert_eq!(resp_a["sessionId"], json!(session_a));
    assert_eq!(resp_b["sessionId"], json!(session_b));

    // Page.getFrameTree & Page.createIsolatedWorld on session A.
    let frame_tree = client.call(Some(&session_a), "Page.getFrameTree", &json!({}));
    assert_eq!(frame_tree["sessionId"], json!(session_a));
    let frame_id = frame_tree["result"]["frameTree"]["frame"]["id"]
        .as_str()
        .expect("root frame id")
        .to_owned();
    let world = client.call(
        Some(&session_a),
        "Page.createIsolatedWorld",
        &json!({ "frameId": frame_id, "worldName": "goodfetch-conformance" }),
    );
    assert_eq!(world["sessionId"], json!(session_a));
    assert!(
        world["result"]["executionContextId"].as_i64().is_some(),
        "Page.createIsolatedWorld missing executionContextId: {world}"
    );

    // 4. Target.detachFromTarget emits Target.detachedFromTarget, and commands
    //    to the detached session fail with -32001 (Session with given id not found).
    let detached = client.call(
        None,
        "Target.detachFromTarget",
        &json!({ "sessionId": session_a }),
    );
    assert!(
        detached.get("error").is_none(),
        "Target.detachFromTarget failed: {detached}"
    );
    let detach_event = client.await_event(
        |ev| {
            ev["method"] == json!("Target.detachedFromTarget")
                && ev["params"]["sessionId"].as_str() == Some(session_a.as_str())
        },
        "Target.detachedFromTarget(session_a)",
    );
    assert_eq!(detach_event["params"]["sessionId"], json!(session_a));

    let after_detach = client.call(Some(&session_a), "Page.enable", &json!({}));
    assert_eq!(
        after_detach["error"]["code"],
        json!(-32001),
        "expected -32001 for detached session: {after_detach}"
    );
    assert!(
        after_detach["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.starts_with("Session with given id not found")),
        "unexpected detached session error message: {after_detach}"
    );

    // 5. Closing target B detaches session B and invalidates it.
    let closed_b = client.call(None, "Target.closeTarget", &json!({ "targetId": target_b }));
    assert!(
        closed_b.get("error").is_none(),
        "Target.closeTarget failed: {closed_b}"
    );
    assert_eq!(closed_b["result"]["success"], json!(true));
    let _ = client.await_event(
        |ev| {
            ev["method"] == json!("Target.detachedFromTarget")
                && ev["params"]["sessionId"].as_str() == Some(session_b.as_str())
        },
        "Target.detachedFromTarget(session_b)",
    );
    let after_close = client.call(Some(&session_b), "Page.enable", &json!({}));
    assert_eq!(
        after_close["error"]["code"],
        json!(-32001),
        "expected -32001 after Target.closeTarget: {after_close}"
    );

    // 6. Standard JSON-RPC error codes.
    // Unknown method -> -32601
    let unknown_method = client.call(None, "Page.nonExistent", &json!({}));
    assert_eq!(
        unknown_method["error"]["code"],
        json!(-32601),
        "expected -32601 for unknown method: {unknown_method}"
    );

    // Missing required parameter -> -32602
    let invalid_params = client.call(None, "Target.attachToTarget", &json!({}));
    assert_eq!(
        invalid_params["error"]["code"],
        json!(-32602),
        "expected -32602 for missing targetId: {invalid_params}"
    );

    // Unknown target -> -32602 ("No target with given id found")
    let unknown_target = client.call(
        None,
        "Target.attachToTarget",
        &json!({ "targetId": "NON-EXISTENT-TARGET", "flatten": true }),
    );
    assert_eq!(
        unknown_target["error"]["code"],
        json!(-32602),
        "expected -32602 for unknown target: {unknown_target}"
    );
    assert!(
        unknown_target["error"]["message"]
            .as_str()
            .is_some_and(|msg| msg.starts_with("No target with given id found")),
        "unexpected unknown target message: {unknown_target}"
    );

    // Unknown session -> -32001
    let unknown_session = client.call(Some("NON-EXISTENT-SESSION"), "Page.enable", &json!({}));
    assert_eq!(
        unknown_session["error"]["code"],
        json!(-32001),
        "expected -32001 for unknown session: {unknown_session}"
    );

    // Malformed JSON frame -> -32700 parse error without disconnecting
    client.send_raw_text("{not-json");
    let parse_err = client
        .await_error_without_id()
        .expect("malformed JSON produces -32700 error frame");
    assert_eq!(
        parse_err["error"]["code"],
        json!(-32700),
        "expected -32700 parse error: {parse_err}"
    );

    // Clean up browser context.
    let disposed = client.call(
        None,
        "Target.disposeBrowserContext",
        &json!({ "browserContextId": context_id }),
    );
    assert!(
        disposed.get("error").is_none(),
        "Target.disposeBrowserContext failed: {disposed}"
    );

    // 7. Browser.close answers and disconnects the transport.
    let close_resp = client.call(None, "Browser.close", &json!({}));
    assert!(
        close_resp.get("error").is_none(),
        "Browser.close failed: {close_resp}"
    );
    client.await_closed();
}

/// Runs the shared CDP conformance suite against [`CertifiedFakeCdp`]
/// (`hermetic` tier).
#[test]
fn certified_fake_cdp_passes_the_cdp_conformance_suite() {
    let server = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("start CertifiedFakeCdp WebSocket server");
    run_cdp_conformance_suite(server.url());
    assert!(
        !server.received().is_empty(),
        "CertifiedFakeCdp recorded commands"
    );
    server.shutdown();
}
