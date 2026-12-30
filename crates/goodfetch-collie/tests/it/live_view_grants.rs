//! End-to-end integration tests for short-lived Live view grants (#1014;
//! ADRs 0031, 0048, 0067, 0070, 0092, 0128 and 0149) on Collie's executable:
//! - Listed `Origin` opens the channel, unlisted or missing `Origin` is
//!   refused before any answer (`403`), and an empty-origin grant admits only
//!   a viewer sending no `Origin`.
//! - A grant admits the Live view channel alone, never a protocol Connection.
//! - View-only is enforced by the engine (input dropped, control refused).
//! - A control grant resolves a Human pause only through `until` (never by
//!   "Done" or hand-back), and consent answers made under the grant are
//!   recorded in the Audit log and Provenance with `grant_id`.
//! - `live_view.grant.max_ttl` refuses grants past its ceiling.
//! - Single-use refuses a second open (`used`), expiry bounds an open channel
//!   (`grant_expired`), revocation closes an open channel (`grant_revoked`),
//!   and Session end revokes grants (`revoked`).
//! - `session live <session> --origin <origin>` runs in a pseudo-terminal and
//!   is refused with `person_required` under `--json` and in a pipe.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests use wall-clock polling on real browser and Daemon sockets"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests open real WebSockets to the Daemon executable (ADR 0060)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are not prose (ADR 0072)"
)]

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{DaemonEndpoint, TestEnv, browser_cache, cli, pty};
use serde_json::{Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

use crate::daemon::StopsTheDaemon;
use crate::daemon_run::{ANY_PORT, Foreground, opened};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");
const MESSAGE_DEADLINE: Duration = Duration::from_secs(30);

fn handshake_with_origin(
    address: SocketAddr,
    path: &str,
    origin: Option<&str>,
) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
    let mut builder = tungstenite::http::Request::builder()
        .uri(format!("ws://{address}{path}"))
        .header("Host", address.to_string())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key());
    if let Some(origin) = origin {
        builder = builder.header("Origin", origin);
    }
    let request = builder.body(()).unwrap();
    let stream = TcpStream::connect(address).unwrap();
    stream.set_read_timeout(Some(MESSAGE_DEADLINE)).unwrap();
    tungstenite::client(request, stream)
        .map(|(socket, _)| socket)
        .map_err(|error| match error {
            tungstenite::HandshakeError::Failure(error) => error,
            tungstenite::HandshakeError::Interrupted(_) => {
                panic!("a blocking handshake is never interrupted")
            }
        })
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

fn send_json(socket: &mut WebSocket<TcpStream>, value: &Value) {
    socket.send(Message::text(value.to_string())).unwrap();
}

fn click_at(socket: &mut WebSocket<TcpStream>, x: f64, y: f64) {
    for press in ["down", "up"] {
        send_json(
            socket,
            &json!({
                "kind": "input",
                "input": {
                    "device": "pointer",
                    "press": press,
                    "x": x,
                    "y": y,
                    "button": 0,
                    "click": 1,
                }
            }),
        );
    }
}

fn open_grant_channel(
    address: SocketAddr,
    origin: Option<&str>,
    token: &str,
    session: &str,
) -> WebSocket<TcpStream> {
    let mut socket = handshake_with_origin(address, CHANNEL_PATH, origin).unwrap();
    send_json(
        &mut socket,
        &json!({
            "kind": "open",
            "token": token,
            "session": session,
            "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
        }),
    );
    socket
}

/// Covers: story:12-59, story:12-61, story:12-63, story:12-64, operation:session.grant_live_view, operation:session.revoke_live_view, setting:live_view.grant.max_ttl, error:live_view_grant_invalid
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single Daemon lifecycle covering max_ttl, Origin handshake refusal, view-only input drop, single-use, protocol-Connection rejection, expiry, revocation, and Audit log"
)]
fn grant_origin_view_only_single_use_expiry_revocation_and_max_ttl() {
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\nlive_view.grant.max_ttl = 5000\n"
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
    let mut client = opened(&env, &endpoint);

    let started = client.call(1, "run.start", &json!({ "run_id": "grants-1" }));
    assert!(started.get("result").is_some(), "{started}");
    let created = client.call(2, "run.new_page", &json!({ "run_id": "grants-1" }));
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page = created["result"]["page_id"].as_str().unwrap().to_owned();

    // Put a focused text input on the page to verify view-only input drop.
    let setup = client.call(
        3,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => { const i = document.createElement('input'); i.id = 'box'; document.body.appendChild(i); i.focus(); return true; }",
        }),
    );
    assert!(setup.get("result").is_some(), "{setup}");

    // 1. Grant past `live_view.grant.max_ttl` (5000 ms) is refused.
    let too_long = client.call(
        4,
        "session.grant_live_view",
        &json!({
            "session_id": session,
            "mode": "view",
            "ttl": 10_000,
            "origins": ["http://127.0.0.1:4321"],
        }),
    );
    assert_eq!(
        too_long["error"]["data"]["code"],
        json!("setting_invalid"),
        "grant past max_ttl must be refused: {too_long}"
    );
    assert_eq!(
        too_long["error"]["data"]["key"],
        json!("live_view.grant.max_ttl"),
        "{too_long}"
    );

    // 2. Issue short-lived view-only grant tied to `http://127.0.0.1:4321`.
    let issued = client.call(
        5,
        "session.grant_live_view",
        &json!({
            "session_id": session,
            "mode": "view",
            "ttl": 800,
            "origins": ["http://127.0.0.1:4321"],
        }),
    );
    assert!(issued.get("result").is_some(), "{issued}");
    let grant_id = issued["result"]["id"].as_str().unwrap().to_owned();
    let grant_token = issued["result"]["token"].as_str().unwrap().to_owned();
    let grant_url = issued["result"]["url"].as_str().unwrap().to_owned();
    assert_eq!(grant_url, format!("ws://{address}{CHANNEL_PATH}"));
    assert!(
        !grant_url.contains(&grant_token),
        "grant URL must never carry the token"
    );
    assert!(issued["result"]["expires_at"].is_string(), "{issued}");

    // Unlisted Origin is refused at handshake BEFORE any answer (403).
    let wrong_origin = handshake_with_origin(address, CHANNEL_PATH, Some("http://127.0.0.1:9999"));
    assert!(
        matches!(wrong_origin, Err(tungstenite::Error::Http(resp)) if resp.status().as_u16() == 403),
        "unlisted origin must be refused with 403 before upgrade"
    );

    // Missing Origin is refused at handshake BEFORE any answer (403).
    let no_origin = handshake_with_origin(address, CHANNEL_PATH, None);
    assert!(
        matches!(no_origin, Err(tungstenite::Error::Http(resp)) if resp.status().as_u16() == 403),
        "missing origin must be refused with 403 when grant lists origins"
    );

    // Grant token NEVER opens a protocol Connection (`/`).
    let proto_ws = handshake_with_origin(address, "/", Some("http://127.0.0.1:4321"));
    assert!(
        matches!(proto_ws, Err(tungstenite::Error::Http(resp)) if resp.status().as_u16() == 403),
        "grant origin must never open the protocol WebSocket"
    );
    let mut proto_same_origin =
        handshake_with_origin(address, "/", Some(&format!("http://{address}"))).unwrap();
    send_json(
        &mut proto_same_origin,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol": "0.1",
                "product": "collie",
                "surface": "sdk_typescript",
                "token": grant_token,
            }
        }),
    );
    assert_eq!(
        next_json(&mut proto_same_origin),
        None,
        "grant token must never authenticate a protocol Connection"
    );

    // Listed Origin opens the channel.
    let mut view_ws = open_grant_channel(
        address,
        Some("http://127.0.0.1:4321"),
        &grant_token,
        &session,
    );
    assert_eq!(
        await_kind(&mut view_ws, "opened")["session"],
        json!(session)
    );
    assert_eq!(await_kind(&mut view_ws, "tabs")["kind"], json!("tabs"));

    // Second open with the same single-use token is refused (`used`).
    let mut second_ws = open_grant_channel(
        address,
        Some("http://127.0.0.1:4321"),
        &grant_token,
        &session,
    );
    let dup_err = await_kind(&mut second_ws, "error");
    assert_eq!(
        dup_err["error"]["data"]["code"],
        json!("live_view_grant_invalid"),
        "{dup_err}"
    );
    assert_eq!(
        dup_err["error"]["data"]["reason"],
        json!("used"),
        "{dup_err}"
    );
    assert_eq!(next_json(&mut second_ws), None);

    // View-only mode is enforced by the engine: control refused, input dropped.
    send_json(&mut view_ws, &json!({ "kind": "control", "act": "take" }));
    let take_denied = await_kind(&mut view_ws, "error");
    assert_eq!(
        take_denied["error"]["data"]["code"],
        json!("permission_denied"),
        "{take_denied}"
    );
    send_json(
        &mut view_ws,
        &json!({
            "kind": "input",
            "input": { "device": "composition", "text": "SHOULD_DROP", "ended": true }
        }),
    );
    let box_val = client.call(
        6,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => document.getElementById('box').value",
        }),
    );
    assert_eq!(
        box_val["result"]["value"],
        json!(""),
        "engine must drop view-only input: {box_val}"
    );

    // Expiry bounds the open channel (`grant_expired`).
    let expired_msg = await_kind(&mut view_ws, "ended");
    assert_eq!(
        expired_msg["reason"],
        json!("grant_expired"),
        "{expired_msg}"
    );
    assert_eq!(next_json(&mut view_ws), None);

    // 3. Grant with no origins admits ONLY a viewer sending no `Origin`, and
    //    revocation closes the open channel (`grant_revoked`).
    let empty_origins = client.call(
        7,
        "session.grant_live_view",
        &json!({
            "session_id": session,
            "mode": "control",
            "ttl": 5000,
            "origins": [],
        }),
    );
    assert!(empty_origins.get("result").is_some(), "{empty_origins}");
    let rev_grant_id = empty_origins["result"]["id"].as_str().unwrap().to_owned();
    let rev_token = empty_origins["result"]["token"]
        .as_str()
        .unwrap()
        .to_owned();

    // Sending an Origin header for an empty-origin grant is refused.
    let mut bad_origin_ws =
        open_grant_channel(address, Some("http://127.0.0.1:4321"), &rev_token, &session);
    let origin_err = await_kind(&mut bad_origin_ws, "error");
    assert_eq!(
        origin_err["error"]["data"]["code"],
        json!("live_view_grant_invalid"),
        "{origin_err}"
    );
    assert_eq!(
        origin_err["error"]["data"]["reason"],
        json!("origin"),
        "{origin_err}"
    );

    // No Origin opens cleanly.
    let mut rev_ws = open_grant_channel(address, None, &rev_token, &session);
    assert_eq!(await_kind(&mut rev_ws, "opened")["session"], json!(session));

    // Revoking closes the open channel.
    let revoked = client.call(
        8,
        "session.revoke_live_view",
        &json!({ "session_id": session, "grant_id": rev_grant_id }),
    );
    assert_eq!(revoked["result"]["revoked"], json!(true), "{revoked}");
    let rev_end = await_kind(&mut rev_ws, "ended");
    assert_eq!(rev_end["reason"], json!("grant_revoked"), "{rev_end}");

    // Opening after revocation fails with `live_view_grant_invalid(revoked)`.
    let mut after_rev = open_grant_channel(address, None, &rev_token, &session);
    let rev_err = await_kind(&mut after_rev, "error");
    assert_eq!(
        rev_err["error"]["data"]["code"],
        json!("live_view_grant_invalid"),
        "{rev_err}"
    );
    assert_eq!(
        rev_err["error"]["data"]["reason"],
        json!("revoked"),
        "{rev_err}"
    );

    // Audit log records every grant and never leaks any grant token.
    let audit = client.call(9, "audit.export", &json!({}));
    let audit_str = serde_json::to_string(&audit).unwrap();
    assert!(
        !audit_str.contains(&grant_token),
        "grant token leaked in audit"
    );
    assert!(
        !audit_str.contains(&rev_token),
        "revoked grant token leaked in audit"
    );
    let entries = audit["result"]["entries"].as_array().unwrap();
    assert!(
        entries
            .iter()
            .any(|e| e["kind"] == "live_view_grant_issued" && e["details"]["grant_id"] == grant_id),
        "missing live_view_grant_issued for {grant_id}: {audit}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["kind"] == "live_view_grant_opened" && e["details"]["grant_id"] == grant_id),
        "missing live_view_grant_opened for {grant_id}: {audit}"
    );
    assert!(
        entries
            .iter()
            .any(|e| e["kind"] == "live_view_grant_revoked"
                && e["details"]["grant_id"] == rev_grant_id),
        "missing live_view_grant_revoked for {rev_grant_id}: {audit}"
    );

    let _ = client.call(10, "run.finish", &json!({ "run_id": "grants-1" }));
    drop(client);
    assert!(daemon.terminate());
}

struct GrantConsentServer {
    base_url: String,
    consent_hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl GrantConsentServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let consent_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits = Arc::clone(&consent_hits);
        let stopping = Arc::clone(&stop);

        std::thread::spawn(move || {
            while !stopping.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let mut buf = [0_u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let path = req
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let (status, body) = match path {
                            "/start" => (
                                "200 OK",
                                r#"<!doctype html><html><body style="margin:0"><a id="go" href="/step" style="position:fixed;left:20px;top:20px;width:160px;height:48px;display:block;background:#eee">Start step</a></body></html>"#,
                            ),
                            "/step" => {
                                hits.fetch_add(1, Ordering::AcqRel);
                                (
                                    "200 OK",
                                    r#"<!doctype html><html><body style="margin:0"><main><button id="finish" type="button" style="position:fixed;left:20px;top:20px;width:160px;height:48px" onclick="const d=document.createElement('div'); d.id='done-marker'; d.textContent='Finished'; document.body.appendChild(d);">Complete login</button></main><div id="banner" role="dialog" aria-modal="true" style="position:fixed;inset:0;background:#fff;padding:20px;z-index:9999"><p>We use cookies and similar technologies to improve your experience, personalize content, and analyze site traffic. Please accept or reject cookies.</p><button id="accept" type="button" style="position:fixed;left:20px;top:140px;width:160px;height:48px" onclick="document.cookie='consent_choice=accepted; path=/'; document.getElementById('banner').remove();">Accept all</button><button id="reject" type="button" style="position:fixed;left:220px;top:140px;width:160px;height:48px" onclick="document.cookie='consent_choice=rejected; path=/'; document.getElementById('banner').remove();">Reject all</button></div></body></html>"#,
                                )
                            }
                            "/login" => (
                                "200 OK",
                                r#"<!doctype html><html><body style="margin:0"><a id="sign-in" href="/dashboard" style="position:fixed;left:20px;top:20px;width:160px;height:48px;display:block;background:#eee">Sign in</a></body></html>"#,
                            ),
                            "/dashboard" => (
                                "200 OK",
                                r#"<!doctype html><html><body style="margin:0"><h1>Dashboard</h1></body></html>"#,
                            ),
                            _ => ("404 Not Found", "not found"),
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            base_url: format!("http://{addr}"),
            consent_hits,
            stop,
        }
    }
}

impl Drop for GrantConsentServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn wait_until_eval(
    client: &mut goodfetch_test_client::DaemonClient,
    page: &str,
    poll_id: &mut i64,
    function: &str,
    label: &str,
    predicate: impl Fn(&Value) -> bool,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        *poll_id += 1;
        let reply = client.call(
            *poll_id,
            "page.evaluate",
            &json!({ "page_id": page, "function": function }),
        );
        if predicate(&reply["result"]["value"]) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label}: {reply}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_grant_consent_audit(
    client: &mut goodfetch_test_client::DaemonClient,
    poll_id: &mut i64,
    grant_id: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        *poll_id += 1;
        let audit = client.call(*poll_id, "audit.export", &json!({}));
        let recorded = audit["result"]["entries"]
            .as_array()
            .is_some_and(|entries| {
                entries.iter().any(|e| {
                    e["kind"] == json!("consent_wall_accepted")
                        && e["details"]["grant_id"] == json!(grant_id)
                })
            });
        if recorded {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for consent_wall_accepted under grant `{grant_id}`: {audit}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn drive_control_grant_through_pause_and_consent(
    ws: &mut WebSocket<TcpStream>,
    client: &mut goodfetch_test_client::DaemonClient,
    session: &str,
    page: &str,
    grant_id: &str,
    pause_thread: &std::thread::JoinHandle<Value>,
    server: &GrantConsentServer,
) {
    assert_eq!(await_kind(ws, "opened")["session"], json!(session));
    let pause_msg = await_kind(ws, "pause");
    assert!(pause_msg["pause"].is_string(), "{pause_msg}");

    // Control grant takes control.
    send_json(ws, &json!({ "kind": "control", "act": "take" }));
    assert_eq!(
        await_kind(ws, "control_result")["outcome"]["status"],
        json!("granted")
    );
    assert_eq!(await_kind(ws, "control")["holder"], json!("you"));

    // Control grant CANNOT resolve the pause by "Done" -> permission_denied.
    send_json(
        ws,
        &json!({ "kind": "pause", "answer": { "answer": "done" } }),
    );
    let done_refused = await_kind(ws, "error");
    assert_eq!(
        done_refused["error"]["data"]["code"],
        json!("permission_denied"),
        "control grant must never resolve a pause by Done: {done_refused}"
    );
    assert!(!pause_thread.is_finished(), "pause must still be waiting");

    // Control grant handing back returns control to `waiting`, never resolving pause.
    send_json(ws, &json!({ "kind": "control", "act": "hand_back" }));
    assert_eq!(await_kind(ws, "control")["holder"], json!("waiting"));
    assert!(
        !pause_thread.is_finished(),
        "hand_back from grant must not end pause"
    );

    // Re-take control, navigate to /step, accept consent banner, then click Complete login
    // so `#done-marker` appears and resolves the pause through `until`.
    send_json(ws, &json!({ "kind": "control", "act": "take" }));
    assert_eq!(
        await_kind(ws, "control_result")["outcome"]["status"],
        json!("granted")
    );
    assert_eq!(await_kind(ws, "control")["holder"], json!("you"));

    click_at(ws, 100.0, 44.0);
    let hit_deadline = Instant::now() + Duration::from_secs(15);
    while server.consent_hits.load(Ordering::Acquire) < 1 {
        assert!(
            Instant::now() < hit_deadline,
            "timed out navigating to /step"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let mut poll_id: i64 = 100;
    wait_until_eval(
        client,
        page,
        &mut poll_id,
        "() => document.readyState === 'complete' && document.getElementById('accept') !== null",
        "consent banner button to render",
        |v| *v == json!(true),
    );

    // Click "Accept all" on consent dialog while holding grant control.
    click_at(ws, 100.0, 164.0);
    wait_until_eval(
        client,
        page,
        &mut poll_id,
        "() => ({ banner: document.getElementById('banner') !== null, cookie: document.cookie })",
        "Accept all click to dismiss banner and set cookie",
        |v| {
            v["banner"] == json!(false)
                && v["cookie"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("consent_choice=accepted")
        },
    );
    wait_for_grant_consent_audit(client, &mut poll_id, grant_id);

    // Click "Complete login" to insert `#done-marker` so `until` holds.
    click_at(ws, 100.0, 44.0);
}

fn assert_consent_audited_under_grant(
    env: &TestEnv,
    run_id: &str,
    session: &str,
    grant_id: &str,
    audit: &Value,
) {
    let entries = audit["result"]["entries"].as_array().unwrap();
    let consent_entry = entries
        .iter()
        .find(|e| {
            e["kind"] == json!("consent_wall_accepted")
                && e["details"]["grant_id"] == json!(grant_id)
        })
        .unwrap_or_else(|| {
            panic!("expected consent_wall_accepted under grant `{grant_id}`: {audit}")
        });
    assert_eq!(
        consent_entry["details"]["answer"],
        json!("accepted_by_person")
    );
    assert_eq!(consent_entry["details"]["session_id"], json!(session));

    let provenance_path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let provenance_text = std::fs::read_to_string(&provenance_path).unwrap();
    assert!(
        provenance_text.contains(grant_id),
        "expected grant_id `{grant_id}` in provenance:\n{provenance_text}"
    );
}

/// Covers: story:12-62, story:12-64, operation:session.grant_live_view
#[test]
fn control_grant_resolves_pause_only_through_until_and_audits_consent() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let server = GrantConsentServer::start();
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
    let mut client = opened(&env, &endpoint);
    let run_id = "grant-pause-consent";

    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": { "egress": { "private_ranges": ["127.0.0.0/8"] } }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let created = client.call(2, "run.new_page", &json!({ "run_id": run_id }));
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page = created["result"]["page_id"].as_str().unwrap().to_owned();

    let goto = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": format!("{}/start", server.base_url) }),
    );
    assert!(goto.get("result").is_some(), "{goto}");

    let issued = client.call(
        4,
        "session.grant_live_view",
        &json!({
            "session_id": session,
            "mode": "control",
            "ttl": 60_000,
            "origins": ["http://127.0.0.1:4321"],
        }),
    );
    assert!(issued.get("result").is_some(), "{issued}");
    let grant_id = issued["result"]["id"].as_str().unwrap().to_owned();
    let grant_token = issued["result"]["token"].as_str().unwrap().to_owned();

    let pause_endpoint = endpoint.clone();
    let pause_page = page.clone();
    let pause_token = crate::daemon_run::token(&env);
    let pause_thread = std::thread::spawn(move || {
        let mut c = goodfetch_test_client::DaemonClient::opened(
            &pause_endpoint,
            &crate::daemon_hello(&pause_token),
        );
        c.call(
            1,
            "page.pause",
            &json!({
                "page_id": pause_page,
                "reason": "complete login",
                "until": { "kind": "visible", "locator": { "selector": "#done-marker" } },
            }),
        )
    });

    let mut ws = open_grant_channel(
        address,
        Some("http://127.0.0.1:4321"),
        &grant_token,
        &session,
    );
    drive_control_grant_through_pause_and_consent(
        &mut ws,
        &mut client,
        &session,
        &page,
        &grant_id,
        &pause_thread,
        &server,
    );

    let pause_result = pause_thread.join().unwrap();
    assert_eq!(
        pause_result["result"]["resolved_by"],
        json!("condition"),
        "control grant pause must resolve through `until`: {pause_result}"
    );
    drop(ws);

    let finished = client.call(5, "run.finish", &json!({ "run_id": run_id }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    let audit = client.call(6, "audit.export", &json!({}));
    drop(client);
    assert!(daemon.terminate());

    assert_consent_audited_under_grant(&env, run_id, &session, &grant_id, &audit);
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn assert_session_live_refuses_non_interactive(env: &TestEnv, session: &str) {
    let json_run = cli(env, COLLIE)
        .args([
            "session",
            "live",
            session,
            "--origin",
            "http://127.0.0.1:4321",
            "--json",
        ])
        .run()
        .unwrap();
    assert_eq!(json_run.exit, Some(4), "{json_run}");
    let json_err: Value = serde_json::from_str(&json_run.stdout).unwrap();
    assert_eq!(
        json_err["error"]["code"],
        json!("person_required"),
        "{json_err}"
    );

    let piped_run = cli(env, COLLIE)
        .args([
            "session",
            "live",
            session,
            "--origin",
            "http://127.0.0.1:4321",
        ])
        .stdin("y\n")
        .run()
        .unwrap();
    assert_eq!(piped_run.exit, Some(4), "{piped_run}");
    assert!(
        piped_run.stderr.contains("session live"),
        "piped refusal must name `session live`: {piped_run}"
    );
}

/// Covers: story:12-145, command:session.live
#[test]
fn session_live_cli_runs_in_pty_and_refuses_json_and_pipe() {
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "daemon.idle_timeout = 60000\ndaemon.address = \"{ANY_PORT}\"\n"
    ));
    let cache = browser_cache(&env).unwrap();
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let started_daemon = cli(&env, COLLIE)
        .env("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(started_daemon.exit, Some(0), "{started_daemon}");

    let found =
        goodfetch_test_support::RuntimeFile::read(&crate::daemon::runtime_file(&env)).unwrap();
    let mut client = crate::daemon_client(&found);
    let status = client.call(1, "daemon.status", &json!({}));
    let lv_addr: SocketAddr = status["result"]["live_view"]
        .as_str()
        .expect("live_view address")
        .parse()
        .unwrap();
    let started = client.call(2, "run.start", &json!({ "run_id": "cli-live" }));
    assert!(started.get("result").is_some(), "{started}");
    let created = client.call(3, "run.new_page", &json!({ "run_id": "cli-live" }));
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();

    assert_session_live_refuses_non_interactive(&env, &session);

    let mut term = pty(&env, COLLIE)
        .args([
            "session",
            "live",
            &session,
            "--origin",
            "http://127.0.0.1:4321",
            "--mode",
            "view",
        ])
        .spawn()
        .unwrap();
    term.expect("Issue a view-only Live view grant").unwrap();
    term.send_line("y").unwrap();
    let output = term.finish().unwrap();
    assert_eq!(
        output.exit,
        Some(0),
        "PTY session live failed:\n{}",
        output.text
    );
    assert!(
        output.text.contains("docs/live-view.md"),
        "expected sample page doc reference:\n{}",
        output.text
    );
    let clean_output = strip_ansi(&output.text);
    let printed_token = clean_output
        .lines()
        .find_map(|line| {
            let (_, after) = line.split_once("token:")?;
            let token = after.trim().trim_end_matches('\r');
            (!token.is_empty()).then_some(token)
        })
        .unwrap_or_else(|| panic!("expected `token` in CLI output:\n{clean_output}"));

    let mut ws = open_grant_channel(
        lv_addr,
        Some("http://127.0.0.1:4321"),
        printed_token,
        &session,
    );
    assert_eq!(await_kind(&mut ws, "opened")["session"], json!(session));
    let _ = ws.close(None);

    let _ = client.call(4, "run.finish", &json!({ "run_id": "cli-live" }));
    drop(client);
}

fn take_control_grant(ws: &mut WebSocket<TcpStream>) {
    send_json(ws, &json!({ "kind": "control", "act": "take" }));
    assert_eq!(
        await_kind(ws, "control_result")["outcome"]["status"],
        json!("granted")
    );
    assert_eq!(await_kind(ws, "control")["holder"], json!("you"));
}

fn spawn_grant_pause(
    endpoint: &DaemonEndpoint,
    auth_token: &str,
    page: &str,
    reason: &str,
) -> std::thread::JoinHandle<Value> {
    let bg_endpoint = endpoint.clone();
    let bg_page = page.to_owned();
    let bg_token = auth_token.to_owned();
    let bg_reason = reason.to_owned();
    std::thread::spawn(move || {
        let mut c = goodfetch_test_client::DaemonClient::opened(
            &bg_endpoint,
            &crate::daemon_hello(&bg_token),
        );
        c.call(
            1,
            "page.pause",
            &json!({ "page_id": bg_page, "reason": bg_reason }),
        )
    })
}

fn assert_control_grant_resolves_page_check_pause(
    client: &mut goodfetch_test_client::DaemonClient,
    endpoint: &DaemonEndpoint,
    address: SocketAddr,
    auth_token: &str,
    server: &GrantConsentServer,
) {
    let run_id = "grant-page-check";
    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": {
                "egress": { "private_ranges": ["127.0.0.0/8"] },
                "session": {
                    "page_check": {
                        "login_page": { "kind": "glob", "pattern": "**/login" },
                        "expected_page": { "kind": "glob", "pattern": "**/dashboard" }
                    },
                    "recovery": { "human_pause": false, "agent": false }
                }
            }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let created = client.call(2, "run.new_page", &json!({ "run_id": run_id }));
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page = created["result"]["page_id"].as_str().unwrap().to_owned();

    let goto_login = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": format!("{}/login", server.base_url) }),
    );
    assert_eq!(
        goto_login["error"]["data"]["code"],
        json!("logged_out"),
        "{goto_login}"
    );

    let grant = client.call(
        4,
        "session.grant_live_view",
        &json!({
            "session_id": session,
            "mode": "control",
            "ttl": 60_000,
            "origins": ["http://127.0.0.1:4321"],
        }),
    );
    assert!(grant.get("result").is_some(), "{grant}");
    let grant_token = grant["result"]["token"].as_str().unwrap().to_owned();

    let pause_thread = spawn_grant_pause(endpoint, auth_token, &page, "Sign in via grant");

    let mut ws = open_grant_channel(
        address,
        Some("http://127.0.0.1:4321"),
        &grant_token,
        &session,
    );
    assert_eq!(await_kind(&mut ws, "opened")["session"], json!(session));
    assert!(await_kind(&mut ws, "pause")["pause"].is_string());

    // Hand back before logging in -> Page check still fails -> stays `waiting`.
    take_control_grant(&mut ws);
    send_json(&mut ws, &json!({ "kind": "control", "act": "hand_back" }));
    assert_eq!(await_kind(&mut ws, "control")["holder"], json!("waiting"));
    let listed = client.call(5, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
    assert!(
        listed["result"]["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "pause must remain listed while Page check fails: {listed}"
    );
    assert!(!pause_thread.is_finished());

    // Take control, click Sign in -> /dashboard, then hand back -> resolves!
    take_control_grant(&mut ws);
    click_at(&mut ws, 100.0, 44.0);
    let mut poll_id: i64 = 100;
    wait_until_eval(
        client,
        &page,
        &mut poll_id,
        "() => location.pathname",
        "/dashboard navigation",
        |v| *v == json!("/dashboard"),
    );

    send_json(&mut ws, &json!({ "kind": "control", "act": "hand_back" }));
    assert_eq!(
        await_kind(&mut ws, "control")["holder"],
        json!("automation")
    );
    let pause_result = pause_thread.join().unwrap();
    assert_eq!(
        pause_result["result"]["resolved_by"],
        json!("person"),
        "control grant hand_back must resolve pause when active session.page_check passes: {pause_result}"
    );
    drop(ws);
    let _ = client.call(6, "run.finish", &json!({ "run_id": run_id }));
}

fn assert_control_grant_keeps_bare_pause_waiting(
    client: &mut goodfetch_test_client::DaemonClient,
    endpoint: &DaemonEndpoint,
    address: SocketAddr,
    auth_token: &str,
    server: &GrantConsentServer,
) {
    let run_id = "grant-bare-pause";
    let started = client.call(
        7,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": { "egress": { "private_ranges": ["127.0.0.0/8"] } }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let created = client.call(8, "run.new_page", &json!({ "run_id": run_id }));
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page = created["result"]["page_id"].as_str().unwrap().to_owned();
    let goto_start = client.call(
        9,
        "page.goto",
        &json!({ "page_id": page, "url": format!("{}/start", server.base_url) }),
    );
    assert!(goto_start.get("result").is_some(), "{goto_start}");

    let grant = client.call(
        10,
        "session.grant_live_view",
        &json!({
            "session_id": session,
            "mode": "control",
            "ttl": 60_000,
            "origins": ["http://127.0.0.1:4321"],
        }),
    );
    assert!(grant.get("result").is_some(), "{grant}");
    let grant_token = grant["result"]["token"].as_str().unwrap().to_owned();

    let pause_thread = spawn_grant_pause(endpoint, auth_token, &page, "Bare pause");

    let mut ws = open_grant_channel(
        address,
        Some("http://127.0.0.1:4321"),
        &grant_token,
        &session,
    );
    assert_eq!(await_kind(&mut ws, "opened")["session"], json!(session));
    assert!(await_kind(&mut ws, "pause")["pause"].is_string());

    send_json(&mut ws, &json!({ "kind": "control", "act": "take" }));
    assert_eq!(
        await_kind(&mut ws, "control_result")["outcome"]["status"],
        json!("granted")
    );
    assert_eq!(await_kind(&mut ws, "control")["holder"], json!("you"));
    send_json(&mut ws, &json!({ "kind": "control", "act": "hand_back" }));
    assert_eq!(
        await_kind(&mut ws, "control")["holder"],
        json!("waiting"),
        "control grant hand_back must keep a bare pause waiting"
    );
    let listed = client.call(11, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
    assert!(
        listed["result"]["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "bare pause must remain listed after control grant hand_back: {listed}"
    );
    assert!(!pause_thread.is_finished());

    drop(ws);
    let _ = client.call(12, "run.stop", &json!({ "run_id": run_id }));
    let _ = pause_thread.join().unwrap();
}

/// Covers: story:12-62, operation:session.grant_live_view
#[test]
fn control_grant_resolves_page_check_pause_on_hand_back_and_keeps_bare_pause_waiting() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let server = GrantConsentServer::start();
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
    let mut client = opened(&env, &endpoint);
    let auth_token = crate::daemon_run::token(&env);

    assert_control_grant_resolves_page_check_pause(
        &mut client,
        &endpoint,
        address,
        &auth_token,
        &server,
    );
    assert_control_grant_keeps_bare_pause_waiting(
        &mut client,
        &endpoint,
        address,
        &auth_token,
        &server,
    );

    drop(client);
    assert!(daemon.terminate());
}

fn call_attached(
    attached: &mut goodfetch_test_client::Attached,
    id: i64,
    method: &str,
    params: &Value,
) -> Value {
    attached.send(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    }));
    loop {
        let msg = attached.next().expect("Attached engine answered");
        if msg.get("id") == Some(&json!(id)) {
            return msg;
        }
    }
}

/// Covers: story:11-95, operation:session.grant_live_view, operation:session.revoke_live_view
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single Attached engine lifecycle covering Daemon auto-start, secret-free URL, relayed pause until-only resolution, and revocation"
)]
fn attached_engine_grant_auto_starts_daemon_relays_pause_until_and_revokes() {
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "daemon.idle_timeout = 60000\ndaemon.address = \"{ANY_PORT}\"\n"
    ));
    let cache = browser_cache(&env).unwrap();
    let server = GrantConsentServer::start();
    let secret_canary = "gf-secret-canary-live-view-url-987654";
    let _stops = StopsTheDaemon::of(&env, COLLIE);

    let mut attached =
        goodfetch_test_client::Attached::start_with(&env, COLLIE, MESSAGE_DEADLINE, |command| {
            command
                .env("GOODFETCH_BROWSERS_PATH", &cache)
                .env("LIVE_VIEW_TEST_SECRET", secret_canary);
        });
    attached.send(&goodfetch_test_client::hello(
        goodfetch_protocol::catalog::Product::Collie,
    ));
    let hello_reply = attached.next().unwrap();
    let private_endpoint = hello_reply["result"]["private_endpoint"].clone();
    let private_addr: DaemonEndpoint =
        serde_json::from_value(private_endpoint["address"].clone()).unwrap();
    let private_token =
        std::fs::read_to_string(private_endpoint["token_file"].as_str().unwrap()).unwrap();

    let run_id = "attached-live-view-grant";
    let started = call_attached(
        &mut attached,
        1,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": {
                "egress": { "private_ranges": ["127.0.0.0/8"] },
                "secrets": {
                    "placeholders": {
                        "demo": {
                            "reference": "env:LIVE_VIEW_TEST_SECRET",
                            "domains": ["example.com"]
                        }
                    }
                }
            }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let created = call_attached(
        &mut attached,
        2,
        "run.new_page",
        &json!({ "run_id": run_id }),
    );
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page = created["result"]["page_id"].as_str().unwrap().to_owned();
    let goto = call_attached(
        &mut attached,
        3,
        "page.goto",
        &json!({ "page_id": page, "url": format!("{}/step", server.base_url) }),
    );
    assert!(goto.get("result").is_some(), "{goto}");

    // Before any valid grant, no Daemon is running; invalid params must not start one.
    assert!(
        !crate::daemon::runtime_file(&env).exists(),
        "no Daemon must be running before grantLiveView"
    );
    let invalid_grant = call_attached(
        &mut attached,
        4,
        "session.grant_live_view",
        &json!({
            "session_id": "nonexistent.session-99",
            "mode": "control",
            "ttl": 60_000,
            "origins": ["http://127.0.0.1:4321"],
        }),
    );
    assert!(invalid_grant.get("error").is_some(), "{invalid_grant}");
    assert!(
        !crate::daemon::runtime_file(&env).exists(),
        "invalid grant must not auto-start the Daemon"
    );
    let revoke_before_daemon = call_attached(
        &mut attached,
        40,
        "session.revoke_live_view",
        &json!({ "session_id": session, "grant_id": "lvg_nonexistent" }),
    );
    assert_eq!(
        revoke_before_daemon["result"]["revoked"],
        json!(false),
        "revoke before any Daemon must be idempotent false: {revoke_before_daemon}"
    );
    assert!(
        !crate::daemon::runtime_file(&env).exists(),
        "revoke with no running Daemon must not auto-start one"
    );

    // Valid grant on the Attached engine auto-starts the Daemon its link needs.
    let issued = call_attached(
        &mut attached,
        5,
        "session.grant_live_view",
        &json!({
            "session_id": session,
            "mode": "control",
            "ttl": 60_000,
            "origins": ["http://127.0.0.1:4321"],
        }),
    );
    assert!(issued.get("result").is_some(), "{issued}");
    assert!(
        crate::daemon::runtime_file(&env).exists(),
        "grant on Attached engine must auto-start the Daemon"
    );
    let found_daemon =
        goodfetch_test_support::RuntimeFile::read(&crate::daemon::runtime_file(&env)).unwrap();

    let grant_id = issued["result"]["id"].as_str().unwrap().to_owned();
    let grant_token = issued["result"]["token"].as_str().unwrap().to_owned();
    let grant_url = issued["result"]["url"].as_str().unwrap().to_owned();
    let expires_at = issued["result"]["expires_at"].as_str().unwrap();
    assert!(
        expires_at.ends_with('Z') && expires_at.contains('T'),
        "expires_at must be an RFC 3339 point in time: {expires_at}"
    );
    assert!(
        grant_url.starts_with("ws://") && grant_url.ends_with(CHANNEL_PATH),
        "unexpected grant url: {grant_url}"
    );
    assert!(
        !grant_url.contains(&grant_token),
        "grant url leaked grant token"
    );
    assert!(
        !grant_url.contains(&found_daemon.token),
        "grant url leaked Daemon token"
    );
    assert!(
        !grant_url.contains(&private_token),
        "grant url leaked private token"
    );
    assert!(
        !grant_url.contains(secret_canary),
        "grant url leaked Secret"
    );
    assert!(
        !grant_url.contains('?') && !grant_url.contains('#'),
        "grant url carried query/fragment: {grant_url}"
    );

    let lv_addr: SocketAddr = grant_url
        .strip_prefix("ws://")
        .unwrap()
        .strip_suffix(CHANNEL_PATH)
        .unwrap()
        .parse()
        .unwrap();

    // Start `page.pause` with `until` on the Attached engine via its private endpoint.
    let pause_addr = private_addr.clone();
    let pause_token = private_token.clone();
    let pause_page = page.clone();
    let pause_thread = std::thread::spawn(move || {
        let mut c = goodfetch_test_client::DaemonClient::opened(
            &pause_addr,
            &crate::daemon_hello(&pause_token),
        );
        c.call(
            1,
            "page.pause",
            &json!({
                "page_id": pause_page,
                "reason": "complete attached step",
                "until": { "kind": "visible", "locator": { "selector": "#done-marker" } },
            }),
        )
    });

    // Open the Live view grant link on the auto-started Daemon!
    let mut ws = open_grant_channel(
        lv_addr,
        Some("http://127.0.0.1:4321"),
        &grant_token,
        &session,
    );
    assert_eq!(await_kind(&mut ws, "opened")["session"], json!(session));
    assert!(await_kind(&mut ws, "pause")["pause"].is_string());

    // Take control; Done is refused (`permission_denied`) and hand_back does NOT resolve early.
    take_control_grant(&mut ws);
    send_json(
        &mut ws,
        &json!({ "kind": "pause", "answer": { "answer": "done" } }),
    );
    let done_refused = await_kind(&mut ws, "error");
    assert_eq!(
        done_refused["error"]["data"]["code"],
        json!("permission_denied")
    );
    assert!(!pause_thread.is_finished());

    send_json(&mut ws, &json!({ "kind": "control", "act": "hand_back" }));
    assert_eq!(await_kind(&mut ws, "control")["holder"], json!("waiting"));
    assert!(!pause_thread.is_finished());

    // Re-take control, dismiss consent dialog, wait for it to close, then click "Complete login".
    take_control_grant(&mut ws);
    click_at(&mut ws, 100.0, 164.0);
    let mut poll_id: i64 = 100;
    let banner_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        poll_id += 1;
        let check = call_attached(
            &mut attached,
            poll_id,
            "page.evaluate",
            &json!({ "page_id": page, "function": "() => document.getElementById('banner') === null" }),
        );
        if check["result"]["value"] == json!(true) {
            break;
        }
        assert!(
            Instant::now() < banner_deadline,
            "banner did not close: {check}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    click_at(&mut ws, 100.0, 44.0);

    let pause_result = pause_thread.join().unwrap();
    assert_eq!(
        pause_result["result"]["resolved_by"],
        json!("condition"),
        "pause on Attached engine must resolve only through `until`: {pause_result}"
    );
    let _ = ws.close(None);

    // Revoking a second active grant from the Attached engine closes its open channel.
    let second = call_attached(
        &mut attached,
        6,
        "session.grant_live_view",
        &json!({
            "session_id": session,
            "mode": "view",
            "ttl": 60_000,
            "origins": ["http://127.0.0.1:4321"],
        }),
    );
    assert!(second.get("result").is_some(), "{second}");
    let second_id = second["result"]["id"].as_str().unwrap().to_owned();
    let second_token = second["result"]["token"].as_str().unwrap().to_owned();
    let mut second_ws = open_grant_channel(
        lv_addr,
        Some("http://127.0.0.1:4321"),
        &second_token,
        &session,
    );
    assert_eq!(
        await_kind(&mut second_ws, "opened")["session"],
        json!(session)
    );

    let revoked = call_attached(
        &mut attached,
        7,
        "session.revoke_live_view",
        &json!({ "session_id": session, "grant_id": second_id }),
    );
    assert_eq!(revoked["result"]["id"], json!(second_id));
    assert_eq!(revoked["result"]["revoked"], json!(true));
    let ended = await_kind(&mut second_ws, "ended");
    assert_eq!(ended["reason"], json!("grant_revoked"));

    let revoked_again = call_attached(
        &mut attached,
        8,
        "session.revoke_live_view",
        &json!({ "session_id": session, "grant_id": second_id }),
    );
    assert_eq!(revoked_again["result"]["revoked"], json!(false));

    let _ = call_attached(&mut attached, 9, "run.finish", &json!({ "run_id": run_id }));
    let _ = attached.finish();
    assert_ne!(grant_id, "");
}
