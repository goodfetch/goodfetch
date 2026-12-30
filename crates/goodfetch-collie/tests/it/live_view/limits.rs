//! Live view seconds and waiting Human pause Usage under Limits on Collie's
//! executable (issue #1009; ADRs 0031, 0041, 0092 and 0140):
//! - `live_view` viewer seconds are counted on the Run and every Limit scope
//!   over it, with `must_understand = true` persisted in `usage-ledger.sqlite`,
//!   and reaching a `live_view` Limit while a Human pause waits stops the Run
//!   and replaces `human_pause` in "Needs you" with `run_stopped_by_limit`,
//!   which can be raised to resume.
//! - `browser_time` and `proxy_bytes` spent while a Human pause waits count as
//!   Usage, and reaching a Limit during the waiting pause stops the Run and
//!   replaces `human_pause` in "Needs you" with `run_stopped_by_limit`, which
//!   can be raised.
//! - A Limit row flagged *must understand* that an engine does not understand
//!   is refused with `limit_not_understood`.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests use wall-clock polling and inspect usage-ledger.sqlite outside the engine (ADR 0140)"
)]

use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_client::DaemonClient;
use goodfetch_test_support::{DaemonEndpoint, TestEnv, browser_cache, pty};
use rusqlite::Connection;
use serde_json::{Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

use crate::daemon_run::{ANY_PORT, Foreground, opened, token};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// Storage levels off so host disk state never pollutes "Needs you", and a
/// fast governor sample interval so cross-process Usage ledger raises appear
/// promptly on the live foreground Daemon.
const QUIET: &str =
    "storage.low_free = 0\nstorage.critical_free = 0\ngovernor.sample_interval = 100\n";

const DEADLINE: Duration = Duration::from_secs(30);

/// Minimal loopback HTTP forward proxy answering `proxy-pause.test` directly
/// so the Session's provider relay counts real `proxy_bytes` without external
/// fixtures.
struct ForwardProxy {
    address: SocketAddr,
}

impl ForwardProxy {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                std::thread::spawn(move || serve_proxy_connection(stream));
            }
        });
        Self { address }
    }
}

fn serve_proxy_connection(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut buf = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
        let request_line = header_text.lines().next().unwrap_or_default();
        let content_length = header_text
            .lines()
            .skip(1)
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while buf.len() < header_end + content_length {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        buf.drain(..header_end + content_length);

        let is_post = request_line.starts_with("POST ");
        let response = if is_post {
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok"
        } else {
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 27\r\nConnection: close\r\n\r\n<!doctype html><p>ready</p>"
        };
        if stream.write_all(response.as_bytes()).is_err() || !is_post {
            return;
        }
    }
}

/// Raises an install Limit interactively as a person in a pseudo-terminal
/// (`usage raise --attached`), writing to the home's shared `usage-ledger.sqlite`.
fn raise_install_limit_in_pty(env: &TestEnv, usage_kind: &str, amount: u64) {
    let amount_str = amount.to_string();
    let mut prompt = pty(env, COLLIE)
        .args([
            "usage",
            "raise",
            "--attached",
            "--scope",
            "install",
            "--usage-kind",
            usage_kind,
            "--amount",
            &amount_str,
        ])
        .spawn()
        .unwrap();
    prompt
        .expect(&format!(
            "Raise the install Limit on {usage_kind} to {amount}? [y/N]"
        ))
        .unwrap();
    prompt.send_line("y").unwrap();
    let finished = prompt.finish().unwrap();
    assert_eq!(finished.exit, Some(0), "{}", finished.stripped());
}

fn handshake_live_view(address: SocketAddr) -> WebSocket<TcpStream> {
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
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    let (socket, _) = tungstenite::client(request, stream).unwrap();
    socket
}

fn next_ws_json(socket: &mut WebSocket<TcpStream>) -> Option<Value> {
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => return Some(serde_json::from_str(text.as_str()).unwrap()),
            Ok(Message::Ping(payload)) => {
                let _ = socket.send(Message::Pong(payload));
            }
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

fn wait_for_human_pause(client: &mut DaemonClient, next_id: &mut u64, run_id: &str) -> Value {
    let deadline = Instant::now() + DEADLINE;
    loop {
        *next_id += 1;
        let reply = client.call(
            *next_id,
            "needs_you.list",
            &json!({ "kinds": ["human_pause"] }),
        );
        if let Some(item) = reply["result"]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|item| item["run"] == json!(run_id))
        {
            return item.clone();
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for human_pause of {run_id}: {reply}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn wait_for_pause_replaced_by_limit(
    client: &mut DaemonClient,
    next_id: &mut u64,
    run_id: &str,
) -> Value {
    let deadline = Instant::now() + DEADLINE;
    loop {
        *next_id += 1;
        let reply = client.call(
            *next_id,
            "needs_you.list",
            &json!({ "kinds": ["human_pause", "run_stopped_by_limit"] }),
        );
        let items = reply["result"]["items"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let has_pause = items
            .iter()
            .any(|item| item["kind"] == json!("human_pause") && item["run"] == json!(run_id));
        let stopped = items
            .iter()
            .find(|item| {
                item["kind"] == json!("run_stopped_by_limit") && item["run"] == json!(run_id)
            })
            .cloned();
        if !has_pause && let Some(item) = stopped {
            return item;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for human_pause of {run_id} to be replaced by run_stopped_by_limit: {reply}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn assert_live_view_scope_charged(listed_limits: &Value, scope_kind: &str, min_seconds: u64) {
    let limits = listed_limits["result"]["limits"]
        .as_array()
        .expect("limits array");
    let entry = limits
        .iter()
        .find(|l| {
            l["limit"]["usage_kind"] == json!("live_view")
                && l["limit"]["scope"]["kind"] == json!(scope_kind)
        })
        .unwrap_or_else(|| panic!("missing {scope_kind} live_view limit in {listed_limits}"));
    assert_eq!(entry["limit"]["must_understand"], json!(true), "{entry}");
    assert!(
        entry["charged"].as_u64().unwrap_or(0) >= min_seconds,
        "expected >= {min_seconds} live_view seconds charged on {scope_kind} scope: {entry}"
    );
}

fn assert_usage_kind_charged(listed_limits: &Value, usage_kind: &str) {
    let limits = listed_limits["result"]["limits"]
        .as_array()
        .expect("limits array");
    let entry = limits
        .iter()
        .find(|l| l["limit"]["usage_kind"] == json!(usage_kind))
        .unwrap_or_else(|| panic!("missing {usage_kind} limit in {listed_limits}"));
    assert!(
        entry["charged"].as_u64().unwrap_or(0) > 0,
        "expected positive charged Usage on {usage_kind} limit: {entry}"
    );
}

fn wait_for_stopped_item_cleared(client: &mut DaemonClient, next_id: &mut u64, run_id: &str) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        *next_id += 1;
        let reply = client.call(
            *next_id,
            "needs_you.list",
            &json!({ "kinds": ["run_stopped_by_limit"] }),
        );
        let still = reply["result"]["items"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|item| item["run"] == json!(run_id));
        if !still {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for run_stopped_by_limit of {run_id} to clear: {reply}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Viewer seconds on a Live view channel count as `live_view` Usage under the
/// Run and every Limit scope over it, persist `must_understand = true`, and
/// hitting a `live_view` Limit during a waiting Human pause stops the Run and
/// replaces `human_pause` in "Needs you" with `run_stopped_by_limit` until
/// raised (ADRs 0031, 0041, 0092; issue #1009).
///
/// Covers: `story:12-58`
#[test]
fn live_view_seconds_count_as_usage_and_limit_stops_paused_run_until_raised() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n{QUIET}"));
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
    let mut id = 0_u64;

    id += 1;
    let set_install = client.call(
        id,
        "usage.set",
        &json!({ "scope": "install", "usage_kind": "live_view", "amount": 2 }),
    );
    assert_eq!(
        set_install["result"]["limit"]["must_understand"],
        json!(true),
        "{set_install}"
    );
    id += 1;
    let set_person = client.call(
        id,
        "usage.set",
        &json!({ "scope": "person", "usage_kind": "live_view", "amount": 100 }),
    );
    assert_eq!(
        set_person["result"]["limit"]["must_understand"],
        json!(true),
        "{set_person}"
    );

    // Every `live_view` row in `usage-ledger.sqlite` carries `must_understand = 1`.
    let ledger = Connection::open(env.home().join("usage-ledger.sqlite")).unwrap();
    let flags: Vec<i64> = ledger
        .prepare("SELECT must_understand FROM limits WHERE usage_kind = 'live_view'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        flags,
        vec![1, 1],
        "live_view Limit rows must be flagged must_understand"
    );
    drop(ledger);

    let run_id = "lv-pause";
    id += 1;
    let started = client.call(
        id,
        "run.start",
        &json!({
            "run_id": run_id,
            "limits": [{ "usage_kind": "live_view", "amount": 100 }],
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    id += 1;
    let opened_page = client.call(id, "run.new_page", &json!({ "run_id": run_id }));
    let session_id = opened_page["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page_id = opened_page["result"]["page_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Start a Human pause on a second client connection so we can watch it
    // wait and be stopped by the `live_view` Limit.
    let mut pauser = opened(&env, &endpoint);
    let pause_thread = std::thread::spawn(move || {
        pauser.call(
            1,
            "page.pause",
            &json!({
                "page_id": page_id,
                "reason": "watch until live_view limit",
                "timeout": 20_000,
            }),
        )
    });

    let _pause_item = wait_for_human_pause(&mut client, &mut id, run_id);

    // Connect a Live view viewer while the pause waits; after 2 viewer seconds
    // the 3rd second exceeds the install Limit of 2 and stops the Run.
    let mut viewer = handshake_live_view(address);
    viewer
        .send(Message::text(
            json!({
                "kind": "open",
                "token": token(&env),
                "session": session_id,
                "screen": { "width": 800, "height": 600, "device_pixel_ratio": 1.0 },
            })
            .to_string(),
        ))
        .unwrap();
    let mut saw_tabs = false;
    let viewer_deadline = Instant::now() + DEADLINE;
    while Instant::now() < viewer_deadline {
        let Some(msg) = next_ws_json(&mut viewer) else {
            break;
        };
        if msg["kind"] == json!("tabs") {
            saw_tabs = true;
        }
        if msg["kind"] == json!("ended") {
            break;
        }
    }
    assert!(
        saw_tabs,
        "viewer should receive Live view tabs before Limit stop"
    );

    let pause_reply = pause_thread.join().unwrap();
    assert_eq!(
        pause_reply["error"]["data"]["code"],
        json!("limit_reached"),
        "waiting pause should end with limit_reached: {pause_reply}"
    );
    assert_eq!(
        pause_reply["error"]["data"]["usage_kind"],
        json!("live_view"),
        "{pause_reply}"
    );

    let stopped_item = wait_for_pause_replaced_by_limit(&mut client, &mut id, run_id);
    assert_eq!(
        stopped_item["details"]["limit"]["usage_kind"],
        json!("live_view"),
        "{stopped_item}"
    );
    assert!(
        stopped_item["actions"]
            .as_array()
            .is_some_and(|actions| actions.contains(&json!("usage.raise"))),
        "run_stopped_by_limit should offer usage.raise: {stopped_item}"
    );

    // Usage appears under the Run (`other` entry `live_view`) and under each scope.
    id += 1;
    let run_usage = client.call(id, "run.usage", &json!({ "run_id": run_id }));
    let live_view_used = run_usage["result"]["other"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|entry| entry["usage_kind"] == json!("live_view"))
        .and_then(|entry| entry["amount"].as_u64())
        .unwrap_or(0);
    assert!(
        live_view_used >= 2,
        "expected >= 2 live_view seconds on Run usage: {run_usage}"
    );
    assert!(
        run_usage["result"]["browser_time"].as_u64().unwrap_or(0) > 0,
        "expected browser_time counted on Run usage: {run_usage}"
    );

    id += 1;
    let listed_limits = client.call(id, "usage.list", &json!({}));
    assert_live_view_scope_charged(&listed_limits, "install", 2);
    assert_live_view_scope_charged(&listed_limits, "person", 2);
    assert_live_view_scope_charged(&listed_limits, "run", 2);

    // Raising the Limit as a person in a terminal clears `run_stopped_by_limit`
    // and allows resuming the Run.
    raise_install_limit_in_pty(&env, "live_view", 60);
    wait_for_stopped_item_cleared(&mut client, &mut id, run_id);

    id += 1;
    let resumed = client.call(id, "run.start", &json!({ "run_id": run_id }));
    assert!(
        resumed.get("result").is_some(),
        "Run should resume after raise: {resumed}"
    );
    id += 1;
    let finished = client.call(id, "run.finish", &json!({ "run_id": run_id }));
    assert!(finished.get("result").is_some(), "{finished}");

    drop(client);
    assert!(daemon.terminate(), "Daemon exited cleanly");
}

/// Browser time (`browser_time`) and proxy bytes (`proxy_bytes`) spent while a
/// Human pause waits count as Usage; reaching a Limit while the pause waits
/// stops the Run and replaces `human_pause` in "Needs you" with
/// `run_stopped_by_limit`, which can be raised (ADRs 0031, 0041, 0092;
/// issue #1009).
///
/// Covers: `story:12-58`
#[test]
fn browser_time_and_proxy_bytes_during_waiting_pause_count_and_limit_replaces_pause_until_raised() {
    let env = TestEnv::new();
    let proxy = ForwardProxy::start();
    let cache = browser_cache(&env).unwrap();
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n{QUIET}egress.private_ranges = [\"proxy-pause.test\"]\nnetwork.resolve = {{ \"proxy-pause.test\" = [\"127.0.0.1\"] }}\n[settings.proxy.providers.list]\nservers = [{{ server = \"http://{}\", kind = \"datacenter\" }}]\n",
        proxy.address
    ));

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();

    let mut client = opened(&env, &endpoint);
    let mut id = 0_u64;

    id += 1;
    let set_bt = client.call(
        id,
        "usage.set",
        &json!({ "scope": "install", "usage_kind": "browser_time", "amount": 600_000 }),
    );
    assert!(set_bt.get("result").is_some(), "{set_bt}");
    id += 1;
    let set_proxy = client.call(
        id,
        "usage.set",
        &json!({ "scope": "install", "usage_kind": "proxy_bytes", "amount": 32_768 }),
    );
    assert!(set_proxy.get("result").is_some(), "{set_proxy}");

    let run_id = "pause-proxy";
    id += 1;
    let started = client.call(
        id,
        "run.start",
        &json!({
            "run_id": run_id,
            "settings": {
                "proxy": { "provider": "list", "kind": "datacenter" },
                "site_preferences": { "read_robots_txt_for_navigation": false },
            },
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    id += 1;
    let opened_page = client.call(id, "run.new_page", &json!({ "run_id": run_id }));
    let page_id = opened_page["result"]["page_id"]
        .as_str()
        .unwrap()
        .to_owned();

    id += 1;
    let navigated = client.call(
        id,
        "page.goto",
        &json!({
            "page_id": page_id,
            "url": "http://proxy-pause.test/quiet",
        }),
    );
    assert!(navigated.get("result").is_some(), "{navigated}");

    // Wait briefly for the closed `GET /quiet` proxy connection's allowance to
    // settle so `before_proxy_bytes` reflects only the pre-pause navigation.
    let settle_deadline = Instant::now() + Duration::from_secs(5);
    let (before, before_browser_time, before_proxy_bytes) = loop {
        id += 1;
        let usage = client.call(id, "run.usage", &json!({ "run_id": run_id }));
        let bt = usage["result"]["browser_time"].as_u64().unwrap_or(0);
        let pb = usage["result"]["proxy_bytes"].as_u64().unwrap_or(0);
        if (pb > 0 && pb < 4_096) || Instant::now() >= settle_deadline {
            break (usage, bt, pb);
        }
        std::thread::sleep(Duration::from_millis(50));
    };

    // Schedule background proxy traffic from the page starting after 1.5s so
    // `human_pause` is actively waiting (and accumulating `browser_time`) when
    // proxy traffic exhausts `proxy_bytes`.
    id += 1;
    let armed = client.call(
        id,
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": "() => { const body = 'A'.repeat(8192); setTimeout(() => { const send = () => fetch('/upload', { method: 'POST', body }).catch(() => {}); send(); setInterval(send, 150); }, 1500); }",
        }),
    );
    assert!(armed.get("result").is_some(), "{armed}");

    let mut pauser = opened(&env, &endpoint);
    let pause_thread = std::thread::spawn(move || {
        pauser.call(
            1,
            "page.pause",
            &json!({
                "page_id": page_id,
                "reason": "wait while browser_time and proxy_bytes accumulate",
                "timeout": 20_000,
            }),
        )
    });

    let _pause_item = wait_for_human_pause(&mut client, &mut id, run_id);

    let pause_reply = pause_thread.join().unwrap();
    assert_eq!(
        pause_reply["error"]["data"]["code"],
        json!("limit_reached"),
        "waiting pause should stop on proxy_bytes limit_reached: {pause_reply}"
    );
    assert_eq!(
        pause_reply["error"]["data"]["usage_kind"],
        json!("proxy_bytes"),
        "{pause_reply}"
    );

    let stopped_item = wait_for_pause_replaced_by_limit(&mut client, &mut id, run_id);
    assert_eq!(
        stopped_item["details"]["limit"]["usage_kind"],
        json!("proxy_bytes"),
        "{stopped_item}"
    );

    // Both `browser_time` and `proxy_bytes` increased while the pause waited.
    id += 1;
    let after = client.call(id, "run.usage", &json!({ "run_id": run_id }));
    let after_browser_time = after["result"]["browser_time"].as_u64().unwrap_or(0);
    let after_proxy_bytes = after["result"]["proxy_bytes"].as_u64().unwrap_or(0);
    assert!(
        after_browser_time > before_browser_time,
        "expected browser_time to increase during waiting pause: before={before} after={after}"
    );
    assert!(
        after_proxy_bytes > before_proxy_bytes,
        "expected proxy_bytes to increase during waiting pause: before={before} after={after}"
    );

    id += 1;
    let listed_limits = client.call(id, "usage.list", &json!({}));
    assert_usage_kind_charged(&listed_limits, "browser_time");
    assert_usage_kind_charged(&listed_limits, "proxy_bytes");

    // Raising the Limit as a person clears `run_stopped_by_limit` from "Needs you".
    raise_install_limit_in_pty(&env, "proxy_bytes", 10_000_000);
    wait_for_stopped_item_cleared(&mut client, &mut id, run_id);

    drop(client);
    assert!(daemon.terminate(), "Daemon exited cleanly");
}

/// A `must_understand` Limit row naming a Usage kind the running Collie Daemon
/// does not understand refuses a Run with `limit_not_understood` (ADR 0041;
/// issue #1009).
///
/// Covers: `story:12-58`
#[test]
fn must_understand_limit_row_is_refused_by_engine_that_does_not_understand_it() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n{QUIET}"));
    let mut daemon = Foreground::start(&env, COLLIE, &[]);
    let endpoint = daemon.serving();

    let mut client = opened(&env, &endpoint);
    let set = client.call(
        1,
        "usage.set",
        &json!({ "scope": "install", "usage_kind": "live_view", "amount": 60 }),
    );
    assert_eq!(
        set["result"]["limit"]["must_understand"],
        json!(true),
        "{set}"
    );

    // Plant a must-understand Limit row from a newer Goodfetch version so this
    // Daemon cannot evaluate it and must fail closed with `limit_not_understood`.
    let ledger = Connection::open(env.home().join("usage-ledger.sqlite")).unwrap();
    ledger
        .execute(
            "INSERT INTO limits (scope_kind, scope_id, usage_kind, amount, must_understand, set_by, set_at)
             VALUES ('install', '', 'future_live_view_kind', 10, 1, 'person', '2026-10-24T10:00:00Z')",
            [],
        )
        .unwrap();
    drop(ledger);

    let refused = client.call(2, "run.start", &json!({ "run_id": "refused-mu" }));
    assert_eq!(
        refused["error"]["data"]["code"],
        json!("limit_not_understood"),
        "must-understand unknown Limit must refuse run.start: {refused}"
    );
    assert_eq!(
        refused["error"]["data"]["limit"]["usage_kind"],
        json!("future_live_view_kind"),
        "{refused}"
    );

    drop(client);
    assert!(daemon.terminate(), "Daemon exited cleanly");
}
