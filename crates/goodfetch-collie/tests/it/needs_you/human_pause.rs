//! Human pauses through Collie's executable (issue #967; ADRs 0027, 0031,
//! 0048, 0092, 0113 and 0149):
//! - consent-wall pauses answered in a pseudo-terminal (`needs-you answer`):
//!   "Accept for this run" leaves user configuration untouched, while
//!   "Accept always for this domain" writes `consent.domains` to user
//!   configuration;
//! - a paused Session announces its Human pause and `paused: true` tab on the
//!   Live view channel, refuses close attempts, returns
//!   `human_pause_condition_unmet` for `done` while `until` does not hold,
//!   survives a dropped viewer channel without ending the pause or sending a
//!   second Notification, answers `decline` with a note, records the Audit
//!   log, and dispatches `human_pause_waiting` naming the exact CLI command
//!   with no credential;
//! - `human_pause.answer` is absent from every generated agent surface.
#![expect(
    clippy::disallowed_types,
    reason = "integration tests open loopback TCP listeners and WebSockets outside the engine (ADR 0060)"
)]
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use data_encoding::BASE64;
use goodfetch_protocol::catalog::{Product, Reach};
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_protocol::page::pause::HUMAN_PAUSE_ANSWER;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    DaemonEndpoint, ProvingGround, RuntimeFile, TestEnv, browser_cache, cli,
};
use serde_json::{Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

use super::{COLLIE, QUIET, answering, talk};
use crate::daemon::{StopsTheDaemon, runtime_file};
use crate::daemon_client;
use crate::daemon_run::{ANY_PORT, Foreground, opened, token};

const SEED: u64 = 967;
const MESSAGE_DEADLINE: Duration = Duration::from_secs(15);

fn set_in(file: &std::path::Path, key: &str) -> Value {
    let Ok(text) = std::fs::read_to_string(file) else {
        return Value::Null;
    };
    let parsed: toml::Table = text.parse().unwrap();
    let mut value = &toml::Value::Table(parsed);
    for part in ["settings"].into_iter().chain(key.split('.')) {
        match value.get(part) {
            Some(inner) => value = inner,
            None => return Value::Null,
        }
    }
    json!(value)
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

/// Minimal loopback HTTP webhook receiver capturing every delivered JSON body.
struct WebhookCapture {
    url: String,
    bodies: Arc<Mutex<Vec<String>>>,
}

impl WebhookCapture {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&bodies);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut buf = Vec::new();
                let mut chunk = [0_u8; 4096];
                let mut header_end = None;
                let mut content_len = 0_usize;
                while let Ok(n) = stream.read(&mut chunk) {
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((name, val)) = line.split_once(':')
                                && name.eq_ignore_ascii_case("content-length")
                            {
                                content_len = val.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && buf.len() >= end + content_len
                    {
                        let body =
                            String::from_utf8_lossy(&buf[end..end + content_len]).into_owned();
                        captured.lock().unwrap().push(body);
                        break;
                    }
                }
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
        });
        Self {
            url: format!("http://{addr}/hook"),
            bodies,
        }
    }
}

/// Wait until `needs_you.list` on `client` returns a `human_pause` item.
fn wait_for_human_pause_on(
    client: &mut goodfetch_test_client::DaemonClient,
    deadline: Instant,
) -> Value {
    let mut id = 1;
    loop {
        let reply = client.call(id, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
        id += 1;
        if let Some(item) = reply["result"]["items"]
            .as_array()
            .and_then(|arr| arr.first())
        {
            return item.clone();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for human_pause item in needs_you.list: {reply}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Wait until `needs_you.list` returns a `human_pause` item on a foreground Daemon.
fn wait_for_human_pause_item(env: &TestEnv, endpoint: &DaemonEndpoint, deadline: Instant) -> Value {
    let mut client = opened(env, endpoint);
    wait_for_human_pause_on(&mut client, deadline)
}

#[cfg(unix)]
fn start_consent_wall_goto(
    found: &RuntimeFile,
    run_id: &str,
    run_settings: &Value,
    wall_url: &str,
) -> std::thread::JoinHandle<Value> {
    let mut client = daemon_client(found);
    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": run_id, "settings": run_settings }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let created = client.call(2, "run.new_page", &json!({ "run_id": run_id }));
    let page_id = created["result"]["page_id"].as_str().unwrap().to_owned();
    let url = wall_url.to_owned();
    let run = run_id.to_owned();
    std::thread::spawn(move || {
        let resp = client.call(3, "page.goto", &json!({ "page_id": page_id, "url": url }));
        let _ = client.call(4, "run.finish", &json!({ "run_id": run }));
        resp
    })
}

/// In a pseudo-terminal, a consent-wall Human pause is answered "for this run"
/// (writing no user configuration) and then "always for this domain" (writing
/// `consent.domains` to user configuration).
///
/// Covers: story:12-33, story:12-139, operation:human_pause.answer
#[cfg(unix)]
#[test]
fn consent_wall_pause_in_pty_writes_user_configuration_only_for_always() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let reaching = proving_ground.description().reaching();
    env.user_configuration(&format!("{QUIET}{reaching}\n"));

    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let started = cli(&env, COLLIE)
        .args(["daemon", "start", "--json"])
        .env("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "{started}");
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();

    let wall_url = proving_ground.url("consent.test", "/wall");
    let description = proving_ground.description();
    let resolve_addr = description
        .resolve
        .get("consent.test")
        .or_else(|| description.resolve.get("clean-up.test"))
        .cloned()
        .unwrap_or_else(|| "127.0.0.1".to_owned());
    let run_settings = json!({
        "consent": { "on_wall": "ask" },
        "network": { "resolve": { "consent.test": [resolve_addr] } },
    });
    let user_cfg = HomeLayout::of(env.home()).user_configuration();

    let goto1 = start_consent_wall_goto(&found, "consent-this-run", &run_settings, &wall_url);
    let item1 = wait_for_human_pause_on(
        &mut daemon_client(&found),
        Instant::now() + MESSAGE_DEADLINE,
    );
    assert_eq!(item1["details"]["consent_domain"], json!("consent.test"));
    let pause_id1 = item1["id"].as_str().unwrap().to_owned();
    let mut pty1 = answering(&env, &[&pause_id1, "--daemon"]);
    talk(
        &mut pty1,
        &[
            ("Which answer? Its number, or Enter to end:", "1"),
            (
                "Accept consent on consent.test for this run only? [y/N]",
                "y",
            ),
        ],
    );
    let ended1 = pty1.finish().unwrap();
    assert_eq!(ended1.exit, Some(0), "{}", ended1.stripped());
    let goto1_reply = goto1.join().unwrap();
    assert_eq!(
        goto1_reply["result"]["response"]["status"],
        json!(200),
        "{goto1_reply}"
    );
    assert_eq!(set_in(&user_cfg, "consent.domains"), Value::Null);

    let goto2 = start_consent_wall_goto(&found, "consent-always", &run_settings, &wall_url);
    let item2 = wait_for_human_pause_on(
        &mut daemon_client(&found),
        Instant::now() + MESSAGE_DEADLINE,
    );
    assert_eq!(item2["details"]["consent_domain"], json!("consent.test"));
    let pause_id2 = item2["id"].as_str().unwrap().to_owned();
    let mut pty2 = answering(&env, &[&pause_id2, "--daemon"]);
    talk(
        &mut pty2,
        &[("Which answer? Its number, or Enter to end:", "2")],
    );
    pty2.expect("Accepting the consent walls of consent.test gives consent in your name")
        .unwrap();
    talk(
        &mut pty2,
        &[(
            "Accept consent on consent.test for this run and every later run? [y/N]",
            "y",
        )],
    );
    let ended2 = pty2.finish().unwrap();
    assert_eq!(ended2.exit, Some(0), "{}", ended2.stripped());
    let goto2_reply = goto2.join().unwrap();
    assert_eq!(
        goto2_reply["result"]["response"]["status"],
        json!(200),
        "{goto2_reply}"
    );
    assert_eq!(
        set_in(&user_cfg, "consent.domains"),
        json!(["consent.test"])
    );
}

fn assert_human_pause_absent_from_mcp() {
    assert_eq!(HUMAN_PAUSE_ANSWER.reach, Reach::PersonOnly);
    for profile in [
        goodfetch_mcp::profiles::ProfileName::Browser,
        goodfetch_mcp::profiles::ProfileName::Agent,
        goodfetch_mcp::profiles::ProfileName::Run,
        goodfetch_mcp::profiles::ProfileName::Code,
        goodfetch_mcp::profiles::ProfileName::Full,
    ] {
        let tools = goodfetch_mcp::profiles::ResolvedProfile::for_product(Product::Collie, profile)
            .list_tools();
        assert!(
            tools.iter().all(|t| {
                t.name.as_ref() != HUMAN_PAUSE_ANSWER.name && !t.name.contains("human_pause")
            }),
            "human_pause.answer must be absent from MCP profile {profile:?}"
        );
    }
}

fn open_live_view(
    address: SocketAddr,
    daemon_token: &str,
    session_id: &str,
) -> WebSocket<TcpStream> {
    let mut ws = handshake(address);
    ws.send(Message::text(
        json!({
            "kind": "open",
            "token": daemon_token,
            "session": session_id,
            "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
        })
        .to_string(),
    ))
    .unwrap();
    ws
}

fn wait_for_webhook_body(hook: &WebhookCapture) -> String {
    let wait_until = Instant::now() + MESSAGE_DEADLINE;
    loop {
        if let Some(body) = hook.bodies.lock().unwrap().first() {
            return body.clone();
        }
        assert!(
            Instant::now() < wait_until,
            "expected human_pause_waiting webhook notification"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn verify_first_viewer_refusals(ws: &mut WebSocket<TcpStream>, pause_id: &str, page_id: &str) {
    let (mut saw_paused_tab, mut saw_pause_msg) = (false, false);
    let mut initial_msgs = Vec::new();
    for _ in 0..8 {
        let msg = read_ws_json(ws, &format!("ws1 initial (seen: {initial_msgs:?})"));
        initial_msgs.push(msg.clone());
        if msg["kind"] == "tabs"
            && msg["tabs"]
                .as_array()
                .is_some_and(|t| t.iter().any(|tab| tab["paused"] == json!(true)))
        {
            saw_paused_tab = true;
        }
        if msg["kind"] == "pause" && msg["pause"] == json!(pause_id) {
            assert_eq!(msg["reason"], json!("finish login"));
            saw_pause_msg = true;
        }
        if saw_paused_tab && saw_pause_msg {
            break;
        }
    }
    assert!(saw_paused_tab && saw_pause_msg, "{initial_msgs:?}");

    ws.send(Message::text(
        json!({ "kind": "close", "page": page_id }).to_string(),
    ))
    .unwrap();
    let close_err = loop {
        let msg = read_ws_json(ws, "ws1 close_err");
        if msg["kind"] == "error" {
            break msg;
        }
    };
    assert!(close_err.get("error").is_some());

    ws.send(Message::text(
        json!({ "kind": "pause", "answer": { "answer": "done" } }).to_string(),
    ))
    .unwrap();
    let unmet_err = loop {
        let msg = read_ws_json(ws, "ws1 unmet_err");
        if msg["kind"] == "error" {
            break msg;
        }
    };
    assert_eq!(
        unmet_err["error"]["data"]["code"],
        json!("human_pause_condition_unmet"),
        "{unmet_err}"
    );
}

fn decline_on_second_viewer_and_check_audit(
    address: SocketAddr,
    daemon_token: &str,
    session_id: &str,
    pause_id: &str,
    pause_thread: std::thread::JoinHandle<Value>,
    checker: &mut goodfetch_test_client::DaemonClient,
) {
    let mut ws2 = open_live_view(address, daemon_token, session_id);
    loop {
        let msg = read_ws_json(&mut ws2, "ws2 initial");
        if msg["kind"] == "pause" && msg["pause"] == json!(pause_id) {
            break;
        }
    }
    ws2.send(Message::text(
        json!({ "kind": "pause", "answer": { "answer": "decline", "note": "wrong account" } })
            .to_string(),
    ))
    .unwrap();

    let pause_reply = pause_thread.join().unwrap();
    assert_eq!(
        pause_reply["error"]["data"]["code"],
        json!("human_pause_declined"),
        "{pause_reply}"
    );
    assert_eq!(pause_reply["error"]["data"]["note"], json!("wrong account"));
    drop(ws2);

    assert_eq!(
        checker.call(2, "needs_you.list", &json!({ "kinds": ["human_pause"] }))["result"]["items"],
        json!([])
    );
    let audit = checker.call(3, "audit.export", &json!({}));
    let entries = audit["result"]["entries"].as_array().unwrap();
    assert!(
        entries.iter().any(|entry| {
            entry["kind"] == json!("human_pause_ended")
                && entry["actor"]["kind"] == json!("person")
                && entry["details"]["ended"] == json!("declined")
                && entry["details"]["note"] == json!("wrong account")
        }),
        "expected person-declined human_pause_ended with note in Audit log: {entries:#?}"
    );
}

/// On Collie's executable Daemon, a waiting Human pause dispatches a
/// `human_pause_waiting` Notification naming the exact CLI command with no
/// credential, announces itself over the Live view channel, refuses close and
/// unmet `done`, survives a dropped channel without ending the pause or sending
/// a second Notification, and ends with `human_pause_declined` when declined
/// over the channel; `human_pause.answer` is absent from every agent surface.
///
/// Covers: story:12-33, story:12-34, story:12-35, story:12-36, story:12-141, operation:human_pause.answer
#[test]
fn live_view_channel_answers_human_pause_survives_drop_and_notification_has_no_credential() {
    assert_human_pause_absent_from_mcp();

    let env = TestEnv::new();
    let cache = browser_cache(&env).unwrap();
    let hook = WebhookCapture::start();
    let hook_secret = format!("whsec_{}", BASE64.encode(&[0x42_u8; 32]));
    env.user_configuration(&format!(
        "{QUIET}\
         daemon.address = \"{ANY_PORT}\"\n\
         [settings.notifications.channels.ops]\n\
         type = \"webhook\"\n\
         url = \"env:GF_PAUSE_HOOK_URL\"\n\
         events = [\"human_pause_waiting\"]\n\
         [settings.notifications.channels.ops.webhook]\n\
         secret = \"env:GF_PAUSE_HOOK_SECRET\"\n"
    ));

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[
            ("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap()),
            ("GF_PAUSE_HOOK_URL", hook.url.as_str()),
            ("GF_PAUSE_HOOK_SECRET", hook_secret.as_str()),
        ],
    );
    let endpoint = daemon.serving();
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("daemon run listens on TCP");
    };
    let daemon_token = token(&env);

    let mut program = opened(&env, &endpoint);
    assert!(
        program
            .call(1, "run.start", &json!({ "run_id": "lv-pause" }))
            .get("result")
            .is_some()
    );
    let created = program.call(2, "run.new_page", &json!({ "run_id": "lv-pause" }));
    let session_id = created["result"]["session_id"].as_str().unwrap().to_owned();
    let page_id = created["result"]["page_id"].as_str().unwrap().to_owned();
    let page_for_pause = page_id.clone();
    let pause_thread = std::thread::spawn(move || {
        let reply = program.call(
            3,
            "page.pause",
            &json!({
                "page_id": page_for_pause,
                "reason": "finish login",
                "until": { "kind": "url", "url": { "kind": "glob", "pattern": "**/signed-in" } },
            }),
        );
        let _ = program.call(4, "run.finish", &json!({ "run_id": "lv-pause" }));
        reply
    });

    let item = wait_for_human_pause_item(&env, &endpoint, Instant::now() + MESSAGE_DEADLINE);
    let pause_id = item["id"].as_str().unwrap().to_owned();
    assert_eq!(item["details"]["session"], json!(session_id));
    assert_eq!(item["details"]["page"], json!(page_id));
    assert_eq!(item["details"]["reason"], json!("finish login"));

    let notified = wait_for_webhook_body(&hook);
    assert!(
        notified.contains(&format!("goodfetch-collie needs-you answer {pause_id}")),
        "{notified}"
    );
    assert!(!notified.contains(&daemon_token), "{notified}");

    let mut ws1 = open_live_view(address, &daemon_token, &session_id);
    verify_first_viewer_refusals(&mut ws1, &pause_id, &page_id);
    drop(ws1);
    std::thread::sleep(Duration::from_millis(200));

    let mut checker = opened(&env, &endpoint);
    let still_listed = checker.call(1, "needs_you.list", &json!({ "kinds": ["human_pause"] }));
    assert_eq!(
        still_listed["result"]["items"].as_array().map(Vec::len),
        Some(1)
    );
    assert_eq!(hook.bodies.lock().unwrap().len(), 1);

    decline_on_second_viewer_and_check_audit(
        address,
        &daemon_token,
        &session_id,
        &pause_id,
        pause_thread,
        &mut checker,
    );
    drop(checker);
    assert!(daemon.terminate());
}
