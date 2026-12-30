//! Taking control of a paused Session through Collie's executable (issue #978;
//! ADRs 0031, 0040, 0048, 0092 and 0122):
//! - taking control of a login pause over the Live view channel, refusing to
//!   resume while the Session's Page check fails, logging in via Live view
//!   input and handing back so `page.pause()` returns; and resolving a pause
//!   via its `until` condition while control is held so the lock releases with
//!   `pause_resolved` and the program resumes;
//! - stopping the Consent prompt runner's clicks while a person holds control
//!   and recording the person's own consent click in Provenance and the Audit
//!   log for that Session only without widening `consent.domains`;
//! - sparing a held page from the Resource governor under memory pressure
//!   (shedding, per-page memory cap, and last resort) and on a critical
//!   filesystem, stopping the Run once control is released.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests spawn loopback HTTP fixtures, WebSockets, and wall-clock waits outside the engine (ADR 0060)"
)]

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{DaemonEndpoint, RuntimeFile, TestEnv, browser_cache, cli};
use serde_json::{Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

use super::COLLIE;
use crate::daemon::{StopsTheDaemon, runtime_file};
use crate::daemon_run::{ANY_PORT, Foreground, opened, token};

const MESSAGE_DEADLINE: Duration = Duration::from_secs(30);

fn open_person_client(found: &RuntimeFile) -> DaemonClient {
    let mut client = DaemonClient::connect(&found.endpoint);
    let hello = client.open(
        &Hello::needing(Product::Collie)
            .id("hello-kennel")
            .surface(Surface::Kennel)
            .token(&found.token),
    );
    assert!(hello.get("result").is_some(), "{hello}");
    client
}

pub(crate) fn open_viewer_with_token(
    address: SocketAddr,
    auth_token: &str,
    session: &str,
) -> WebSocket<TcpStream> {
    let mut socket = handshake(address);
    socket
        .send(Message::text(
            json!({
                "kind": "open",
                "token": auth_token,
                "session": session,
                "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
            })
            .to_string(),
        ))
        .unwrap();
    let _ = read_until(&mut socket, "opened", |_| true);
    socket
}

pub(crate) fn live_view_addr(client: &mut DaemonClient) -> SocketAddr {
    let status = client.call(900, "daemon.status", &json!({}));
    let addr = status["result"]["live_view"]
        .as_str()
        .unwrap_or_else(|| panic!("expected `live_view` in daemon.status: {status}"));
    addr.parse()
        .unwrap_or_else(|e| panic!("invalid live_view address `{addr}`: {e}"))
}

fn handshake(address: SocketAddr) -> WebSocket<TcpStream> {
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
    let (socket, _) = tungstenite::client(request, stream).unwrap();
    socket
}

fn open_viewer(env: &TestEnv, address: SocketAddr, session: &str) -> WebSocket<TcpStream> {
    let mut socket = handshake(address);
    socket
        .send(Message::text(
            json!({
                "kind": "open",
                "token": token(env),
                "session": session,
                "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
            })
            .to_string(),
        ))
        .unwrap();
    let _ = read_until(&mut socket, "opened", |_| true);
    socket
}

fn read_ws_json(socket: &mut WebSocket<TcpStream>, context: &str) -> Value {
    loop {
        match socket
            .read()
            .unwrap_or_else(|e| panic!("WebSocket read failed ({context}): {e}"))
        {
            Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
            Message::Ping(payload) => socket.send(Message::Pong(payload)).unwrap(),
            Message::Pong(_) | Message::Frame(_) => {}
            other => panic!("unexpected WebSocket frame ({context}): {other:?}"),
        }
    }
}

fn read_until(
    socket: &mut WebSocket<TcpStream>,
    kind: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + MESSAGE_DEADLINE;
    while Instant::now() < deadline {
        let msg = read_ws_json(socket, kind);
        if msg["kind"] == json!(kind) && predicate(&msg) {
            return msg;
        }
    }
    panic!("timed out waiting for `{kind}` message");
}

fn click_at(socket: &mut WebSocket<TcpStream>, x: f64, y: f64) {
    for press in ["down", "up"] {
        socket
            .send(Message::text(
                json!({
                    "kind": "input",
                    "input": {
                        "device": "pointer",
                        "press": press,
                        "x": x,
                        "y": y,
                        "button": 0,
                        "click": 1,
                        "modifiers": [],
                    }
                })
                .to_string(),
            ))
            .unwrap();
    }
}

pub(crate) fn take_control(socket: &mut WebSocket<TcpStream>) {
    socket
        .send(Message::text(
            json!({ "kind": "control", "act": "take" }).to_string(),
        ))
        .unwrap();
    assert_eq!(
        read_until(socket, "control_result", |_| true)["outcome"]["status"],
        json!("granted")
    );
    assert_eq!(
        read_until(socket, "control", |m| m["holder"] == "you")["holder"],
        json!("you")
    );
}

pub(crate) fn hand_back_expecting(socket: &mut WebSocket<TcpStream>, expected: &str) {
    socket
        .send(Message::text(
            json!({ "kind": "control", "act": "hand_back" }).to_string(),
        ))
        .unwrap();
    assert_eq!(
        read_until(socket, "control", |m| m["holder"] == expected)["holder"],
        json!(expected)
    );
}

fn assert_run_running(client: &mut DaemonClient, run_id: &str) {
    let listed = client.call(3, "run.list", &json!({}));
    let held_row = listed["result"]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["run_id"] == json!(run_id))
        .unwrap_or_else(|| panic!("missing {run_id} in run.list: {listed}"));
    assert_eq!(held_row["lifecycle"], json!("running"), "{listed}");
}

fn wait_for_run_stopped(client: &mut DaemonClient, run_id: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut req_id = 50_u64;
    loop {
        let check = client.call(req_id, "run.list", &json!({}));
        req_id += 1;
        let lifecycle = check["result"]["runs"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["run_id"] == json!(run_id)))
            .and_then(|r| r["lifecycle"].as_str());
        if lifecycle == Some("stopped") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "Run `{run_id}` did not stop after control was released: {check}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_count(counter: &AtomicUsize, target: usize, label: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while counter.load(Ordering::Acquire) < target {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label} >= {target} (got {})",
            counter.load(Ordering::Acquire)
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Minimal loopback HTTP server for the login and consent integration tests.
struct FixtureServer {
    base_url: String,
    dashboard_hits: Arc<AtomicUsize>,
    consent_hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl FixtureServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let dashboard_hits = Arc::new(AtomicUsize::new(0));
        let consent_hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let d_hits = Arc::clone(&dashboard_hits);
        let c_hits = Arc::clone(&consent_hits);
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
                        let has_auth = req.contains("auth=1");

                        let (status, headers, body) = match path {
                            "/start" => (
                                "200 OK",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                r#"<!doctype html><html><body style="margin:0"><a id="go" href="/consent" style="position:fixed;left:20px;top:20px;width:160px;height:48px;display:block;background:#eee">Go to consent</a></body></html>"#,
                            ),
                            "/login" => (
                                "200 OK",
                                "Content-Type: text/html; charset=utf-8\r\n",
                                r#"<!doctype html><html><body style="margin:0"><form><input id="user" name="user" /><input id="pass" type="password" name="pass" /><button id="submit" type="button" style="position:fixed;left:20px;top:20px;width:160px;height:48px" onclick="document.cookie='auth=1; path=/'; window.location.href='/dashboard';">Sign in</button></form></body></html>"#,
                            ),
                            "/logout" => (
                                "302 Found",
                                "Set-Cookie: auth=; Max-Age=0; path=/\r\nLocation: /login\r\n",
                                "",
                            ),
                            "/dashboard" if has_auth => {
                                d_hits.fetch_add(1, Ordering::AcqRel);
                                (
                                    "200 OK",
                                    "Content-Type: text/html; charset=utf-8\r\n",
                                    r#"<!doctype html><html><body><h1 id="welcome">Welcome to dashboard</h1></body></html>"#,
                                )
                            }
                            "/dashboard" => ("302 Found", "Location: /login\r\n", ""),
                            "/consent" => {
                                c_hits.fetch_add(1, Ordering::AcqRel);
                                (
                                    "200 OK",
                                    "Content-Type: text/html; charset=utf-8\r\n",
                                    r#"<!doctype html><html><body style="margin:0"><main>Article body</main><div id="banner" role="dialog" aria-modal="true" style="position:fixed;inset:0;background:#fff;padding:20px;z-index:9999"><p>We use cookies and similar technologies to improve your experience, personalize content, and analyze site traffic. Please accept or reject cookies.</p><button id="accept" type="button" style="position:fixed;left:20px;top:140px;width:160px;height:48px" onclick="document.cookie='consent_choice=accepted; path=/'; document.getElementById('banner').remove();">Accept all</button><button id="reject" type="button" style="position:fixed;left:220px;top:140px;width:160px;height:48px" onclick="document.cookie='consent_choice=rejected; path=/'; document.getElementById('banner').remove();">Reject all</button></div></body></html>"#,
                                )
                            }
                            _ => ("404 Not Found", "Content-Type: text/plain\r\n", "not found"),
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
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
            dashboard_hits,
            consent_hits,
            stop,
        }
    }
}

impl Drop for FixtureServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn wait_until_eval(
    client: &mut DaemonClient,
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

fn wait_for_person_consent_audit(client: &mut DaemonClient, poll_id: &mut i64) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        *poll_id += 1;
        let audit_check = client.call(*poll_id, "audit.export", &json!({}));
        let recorded = audit_check["result"]["entries"]
            .as_array()
            .is_some_and(|entries| {
                entries.iter().any(|entry| {
                    entry["kind"] == json!("consent_wall_accepted")
                        && entry["details"]["answer"] == json!("accepted_by_person")
                })
            });
        if recorded {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for consent_wall_accepted audit entry: {audit_check}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn assert_human_pause_still_waiting(client: &mut DaemonClient, pause_done: &AtomicBool) {
    let listed = client.call(100, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
    let still_paused = listed["result"]["items"]
        .as_array()
        .is_some_and(|items| !items.is_empty());
    assert!(
        still_paused && !pause_done.load(Ordering::Acquire),
        "page.pause() must not resume when Page check still fails on hand_back: {listed}"
    );
}

/// Taking control of a login Human pause through the Live view channel:
/// - handing back while the Session's declared Page check still fails returns
///   control to `waiting` without resuming `page.pause()`;
/// - logging in via Live view input and handing back passes the Page check and
///   returns `page.pause()` with `resolved_by: "person"`;
/// - resolving a second pause via its `until` condition while control is held
///   releases the control lock (`reason: "pause_resolved"`) and returns
///   `page.pause()` with `resolved_by: "condition"`.
///
/// Covers: story:12-51
#[test]
fn taking_control_of_a_login_pause_logs_in_hands_back_and_resolves_by_until() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let server = FixtureServer::start();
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
    let run_id = "login-control-pause";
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

    // Navigate to /login (Page check reports logged_out; page remains at /login).
    let goto = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page, "url": format!("{}/login", server.base_url) }),
    );
    assert_eq!(
        goto["error"]["data"]["code"],
        json!("logged_out"),
        "expected logged_out on /login: {goto}"
    );

    // Start page.pause() on a background client thread.
    let mut pause_client = opened(&env, &endpoint);
    let pause_page = page.clone();
    let pause_done = Arc::new(AtomicBool::new(false));
    let pause_done_flag = Arc::clone(&pause_done);
    let pause_handle = std::thread::spawn(move || {
        let reply = pause_client.call(
            10,
            "page.pause",
            &json!({ "page_id": pause_page, "reason": "Sign in to continue" }),
        );
        pause_done_flag.store(true, Ordering::Release);
        reply
    });

    // Watch Session on Live view channel until the pause appears.
    let mut viewer = open_viewer(&env, address, &session);
    let paused = read_until(&mut viewer, "pause", |m| m["pause"].is_string());
    assert_eq!(paused["reason"], json!("Sign in to continue"));

    // Take control, then hand back BEFORE logging in -> Page check fails,
    // control returns to `waiting`, and `page.pause()` keeps waiting.
    take_control(&mut viewer);
    hand_back_expecting(&mut viewer, "waiting");
    assert_human_pause_still_waiting(&mut client, &pause_done);

    // Take control again, click Sign in via Live view input -> navigates to /dashboard.
    take_control(&mut viewer);
    click_at(&mut viewer, 100.0, 44.0);
    wait_for_count(&server.dashboard_hits, 1, "dashboard login hit");
    let mut poll_id: i64 = 101;
    wait_until_eval(
        &mut client,
        &page,
        &mut poll_id,
        "() => location.pathname",
        "/dashboard navigation to commit",
        |v| *v == json!("/dashboard"),
    );

    // Hand back now that Page check passes -> automation resumes and page.pause() returns!
    hand_back_expecting(&mut viewer, "automation");
    let pause_reply = pause_handle.join().unwrap();
    assert_eq!(
        pause_reply["result"]["resolved_by"],
        json!("person"),
        "{pause_reply}"
    );

    // Part 2: a pause resolved by its `until` while control is held releases
    // the control lock (`pause_resolved`) and resumes the program.
    assert_until_pause_resolves_while_controlled(
        &env,
        &endpoint,
        &server,
        &mut client,
        &mut viewer,
        &page,
    );

    drop(viewer);
    let _ = client.call(99, "run.finish", &json!({ "run_id": run_id }));
    drop(client);
    assert!(daemon.terminate());
}

fn assert_until_pause_resolves_while_controlled(
    env: &TestEnv,
    endpoint: &DaemonEndpoint,
    server: &FixtureServer,
    client: &mut DaemonClient,
    viewer: &mut WebSocket<TcpStream>,
    page: &str,
) {
    let logout = client.call(
        4,
        "page.goto",
        &json!({ "page_id": page, "url": format!("{}/logout", server.base_url) }),
    );
    assert_eq!(
        logout["error"]["data"]["code"],
        json!("logged_out"),
        "{logout}"
    );

    let mut until_client = opened(env, endpoint);
    let until_page = page.to_owned();
    let until_handle = std::thread::spawn(move || {
        until_client.call(
            11,
            "page.pause",
            &json!({
                "page_id": until_page,
                "reason": "Sign in until dashboard",
                "until": { "kind": "url", "url": { "kind": "glob", "pattern": "**/dashboard" } }
            }),
        )
    });

    let _ = read_until(viewer, "pause", |m| m["pause"].is_string());
    take_control(viewer);

    click_at(viewer, 100.0, 44.0);
    wait_for_count(&server.dashboard_hits, 2, "second dashboard login hit");
    let released = read_until(viewer, "released", |_| true);
    assert_eq!(released["reason"], json!("pause_resolved"), "{released}");
    assert_eq!(
        read_until(viewer, "control", |m| m["holder"] == "automation")["holder"],
        json!("automation")
    );
    let until_reply = until_handle.join().unwrap();
    assert_eq!(
        until_reply["result"]["resolved_by"],
        json!("condition"),
        "{until_reply}"
    );
}

fn assert_person_consent_recorded(env: &TestEnv, audit: &Value, run_id: &str, session: &str) {
    let audit_entries: Vec<&Value> = audit["result"]["entries"]
        .as_array()
        .unwrap_or_else(|| panic!("expected audit entries: {audit}"))
        .iter()
        .filter(|entry| {
            entry["kind"] == json!("consent_wall_accepted")
                && entry["details"]["answer"] == json!("accepted_by_person")
        })
        .collect();
    assert!(
        !audit_entries.is_empty(),
        "expected person consent_wall_accepted audit entry, got: {audit}"
    );
    assert_eq!(audit_entries[0]["actor"]["kind"], json!("person"));
    assert_eq!(audit_entries[0]["details"]["scope"], json!("session"));
    assert_eq!(audit_entries[0]["details"]["session_id"], json!(session));

    let provenance_path = HomeLayout::of(env.home()).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let provenance_text = std::fs::read_to_string(&provenance_path)
        .unwrap_or_else(|e| panic!("missing provenance at {}: {e}", provenance_path.display()));
    let consent_entries: Vec<Value> = provenance_text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| {
            entry["action"] == json!("consent") && entry["answer"] == json!("accepted_by_person")
        })
        .collect();
    assert!(
        !consent_entries.is_empty(),
        "expected accepted_by_person in Provenance, got:\n{provenance_text}"
    );
    assert_eq!(consent_entries[0]["scope"], json!("session"));
    assert_eq!(consent_entries[0]["session_id"], json!(session));
    assert!(consent_entries[0]["person"].is_string());

    let config_text = std::fs::read_to_string(HomeLayout::of(env.home()).user_configuration())
        .unwrap_or_default();
    assert!(
        !config_text.contains("consent.domains"),
        "person's consent answer must never widen consent.domains: {config_text}"
    );
}

/// While a person holds Live view control, the Consent prompt runner's clicks
/// stop so the engine never fights them; the person's own click on the consent
/// prompt is recorded in Provenance and the Audit log as theirs for that
/// Session only, never widening `consent.domains` in user configuration.
///
/// Covers: story:12-55
#[test]
fn person_consent_answer_during_control_stops_runner_and_records_for_session_only() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let server = FixtureServer::start();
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
    let run_id = "consent-control";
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

    // Take control BEFORE navigating to the consent page.
    let mut viewer = open_viewer(&env, address, &session);
    take_control(&mut viewer);

    // Click the link to /consent via Live view input while in control.
    click_at(&mut viewer, 100.0, 44.0);
    wait_for_count(&server.consent_hits, 1, "consent page hit");
    let mut poll_id: i64 = 100;
    wait_until_eval(
        &mut client,
        &page,
        &mut poll_id,
        "async () => { if (document.readyState !== 'complete' || !document.getElementById('banner')) return false; await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve))); return true; }",
        "/consent banner to render",
        |v| *v == json!(true),
    );

    let before_click = client.call(
        4,
        "page.evaluate",
        &json!({
            "page_id": page,
            "function": "() => ({ banner: document.getElementById('banner') !== null, cookie: document.cookie })"
        }),
    );
    assert_eq!(
        before_click["result"]["value"]["banner"],
        json!(true),
        "Consent prompt runner must stop clicking while a person holds control: {before_click}"
    );
    assert!(
        !before_click["result"]["value"]["cookie"]
            .as_str()
            .unwrap_or_default()
            .contains("rejected"),
        "runner must not click Reject while controlled: {before_click}"
    );

    // Person clicks "Accept all" via Live view input.
    click_at(&mut viewer, 100.0, 164.0);
    wait_until_eval(
        &mut client,
        &page,
        &mut poll_id,
        "() => ({ banner: document.getElementById('banner') !== null, cookie: document.cookie })",
        "person's Accept all click to take effect",
        |v| {
            v["banner"] == json!(false)
                && v["cookie"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("consent_choice=accepted")
        },
    );
    wait_for_person_consent_audit(&mut client, &mut poll_id);

    hand_back_expecting(&mut viewer, "automation");
    drop(viewer);

    let finished = client.call(6, "run.finish", &json!({ "run_id": run_id }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    let audit = client.call(7, "audit.export", &json!({}));
    drop(client);
    assert!(daemon.terminate());

    assert_person_consent_recorded(&env, &audit, run_id, &session);
}

fn assert_governor_spares_held_page_until_release(
    run_id: &str,
    run_settings: &Value,
    config_changes: &Value,
    wait_while_held: Duration,
    expected_resource: &str,
) {
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\ngovernor.sample_interval = 100\nstorage.low_free = 0\nstorage.critical_free = 0\n"
    ));
    let cache = browser_cache(&env).unwrap();
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let started_daemon = cli(&env, COLLIE)
        .args(["daemon", "start", "--json"])
        .env("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())
        .run()
        .unwrap();
    assert_eq!(started_daemon.exit, Some(0), "{started_daemon}");
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
    let mut client = crate::daemon_client(&found);
    let address = live_view_addr(&mut client);

    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": run_id, "settings": run_settings }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let created = client.call(2, "run.new_page", &json!({ "run_id": run_id }));
    let session = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page = created["result"]["page_id"].as_str().unwrap().to_owned();

    let mut viewer = open_viewer_with_token(address, &found.token, &session);
    take_control(&mut viewer);

    let mut person = open_person_client(&found);
    let written = person.call(
        20,
        "config.user_write",
        &json!({ "changes": config_changes }),
    );
    assert!(
        written.get("result").is_some(),
        "config.user_write failed: {written}"
    );
    drop(person);
    std::thread::sleep(wait_while_held);

    assert_run_running(&mut client, run_id);
    let eval = client.call(
        4,
        "page.evaluate",
        &json!({ "page_id": page, "function": "() => 1 + 1" }),
    );
    assert_eq!(eval["result"]["value"], json!(2), "{eval}");

    hand_back_expecting(&mut viewer, "automation");
    drop(viewer);

    wait_for_run_stopped(&mut client, run_id);
    let finished = client.call(5, "run.finish", &json!({ "run_id": run_id }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("stopped"),
        "{finished}"
    );
    assert_eq!(
        finished["result"]["stop_reason"]["resource"],
        json!(expected_resource),
        "{finished}"
    );
    drop(client);
}

/// The Resource governor never ends a page a person controls in the Live view
/// — neither on a critical filesystem (ADR 0122) nor under critical memory
/// pressure / per-page memory cap / last resort (ADR 0040) — and stops the Run
/// once the person hands back control.
///
/// Covers: story:12-57
#[test]
fn governor_spares_held_page_under_memory_pressure_and_critical_storage_until_release() {
    assert_governor_spares_held_page_until_release(
        "held-disk-critical",
        &json!({}),
        &json!([{ "key": "storage.critical_free", "value": 9_007_199_254_740_991_u64 }]),
        Duration::from_millis(500),
        "storage",
    );
    assert_governor_spares_held_page_until_release(
        "held-memory-critical",
        &json!({ "governor": { "browser": { "page_memory_cap": 1 } } }),
        &json!([
            { "key": "governor.memory_allowance", "value": 1 },
            { "key": "governor.pressure", "value": 1 },
            { "key": "governor.critical", "value": 1 },
            { "key": "governor.last_resort_after", "value": 200 }
        ]),
        Duration::from_millis(700),
        "memory",
    );
}
