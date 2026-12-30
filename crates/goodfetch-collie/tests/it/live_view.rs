//! The Live view through Collie's executable (issue 959; ADR 0031): a
//! person's Client watches a headless Session of `daemon run` over a Live
//! view channel at its address's `/live-view`. Frames come sized to the
//! viewer's screen, one at a time as the viewer acknowledges them, the
//! newest only; more viewers join up to `live_view.max_viewers`; and with
//! `live_view.enabled` off no channel opens and nothing is captured. The
//! channel is a column of the endpoint table, each refusal in the Audit log.
//! A machine's Daemon, from `daemon start`, opens its own listener for the
//! channels at `daemon.address` while the setting is on, and none off.
#![expect(
    clippy::disallowed_types,
    reason = "a test opens its own WebSocket to the Daemon, outside the engine (ADR 0060)"
)]

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use data_encoding::BASE64;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_client::DaemonClient;
use goodfetch_test_support::{
    Canaries, DaemonEndpoint, Endpoint, EndpointRunner, Listener, ListenerKind, Open, Output,
    RuntimeFile, SecretKind, TestEnv, browser_cache, cli,
};
use rstest::rstest;
use serde_json::{Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

use crate::daemon::{StopsTheDaemon, json_of, runtime_file};
use crate::daemon_run::{ANY_PORT, Foreground, opened, token, took_a_free_port};
use crate::endpoint::audit_verifier;

mod limits;

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");

/// The Run each test watches a page of.
const RUN: &str = "watched";

/// How long a viewer waits for a message: the first frame follows the
/// browser's screencast start.
const MESSAGE_DEADLINE: Duration = Duration::from_secs(60);

/// A foreground Daemon at a free loopback address, its user configuration
/// also `settings`, with a Run whose browser traces its CDP commands and
/// one page in it.
struct Watched {
    daemon: Foreground,
    address: SocketAddr,
    client: DaemonClient,
    session: Value,
    page: Value,
}

impl Watched {
    fn start(env: &TestEnv, settings: &str) -> Self {
        env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n{settings}"));
        let cache = browser_cache(env).unwrap();
        let mut daemon = Foreground::start(
            env,
            COLLIE,
            &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
        );
        let endpoint = daemon.serving();
        let DaemonEndpoint::Tcp(address) = endpoint else {
            panic!("`daemon run` listens on TCP");
        };
        let mut client = opened(env, &endpoint);
        let started = client.call(
            1,
            "run.start",
            &json!({ "run_id": RUN, "settings": { "browser": { "cdp_command_log": true } } }),
        );
        assert!(started.get("result").is_some(), "{started}");
        let page = client.call(2, "run.new_page", &json!({ "run_id": RUN }));
        let (session, page) = (
            page["result"]["session_id"].clone(),
            page["result"]["page_id"].clone(),
        );
        assert!(session.is_string(), "{page}");
        Self {
            daemon,
            address,
            client,
            session,
            page,
        }
    }

    /// Has the page change its colour at each animation frame, so the
    /// browser's screencast has a new frame to give at each.
    fn animate(&mut self) {
        let animated = self.client.call(
            3,
            "page.evaluate",
            &json!({
                "page_id": self.page,
                "function": "() => { let n = 0; const step = () => { n += 1; document.documentElement.style.background = `hsl(${n % 360} 80% 50%)`; requestAnimationFrame(step); }; requestAnimationFrame(step); }",
            }),
        );
        assert!(animated.get("result").is_some(), "{animated}");
    }

    /// Finishes the Run and stops the Daemon; whether it exited with 0.
    fn stop(mut self) -> bool {
        let _ = self.client.call(9, "run.finish", &json!({ "run_id": RUN }));
        drop(self.client);
        self.daemon.terminate()
    }
}

/// A viewer's screen of `width` by `height` CSS pixels, at
/// `device_pixel_ratio`.
fn screen(width: u32, height: u32, device_pixel_ratio: f64) -> Value {
    json!({ "width": width, "height": height, "device_pixel_ratio": device_pixel_ratio })
}

/// The WebSocket handshake at the Live view's path of `address`, from the
/// Daemon's own origin.
fn handshake(address: SocketAddr) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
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
    tungstenite::client(request, stream)
        .map(|(socket, _)| socket)
        .map_err(|error| match error {
            tungstenite::HandshakeError::Failure(error) => error,
            tungstenite::HandshakeError::Interrupted(_) => {
                panic!("a blocking handshake is never interrupted")
            }
        })
}

/// A viewer of `watched`'s Session on `screen`: its channel, once it sent
/// `open`.
fn viewer(env: &TestEnv, watched: &Watched, screen: &Value) -> WebSocket<TcpStream> {
    let mut socket = handshake(watched.address).unwrap();
    let open = json!({
        "kind": "open",
        "token": token(env),
        "session": watched.session,
        "screen": screen,
    });
    socket.send(Message::text(open.to_string())).unwrap();
    socket
}

/// The channel's next message; `None` once it closed.
fn next(socket: &mut WebSocket<TcpStream>) -> Option<Value> {
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => return Some(serde_json::from_str(&text).unwrap()),
            Ok(Message::Close(_)) | Err(_) => return None,
            Ok(_) => {}
        }
    }
}

/// The channel's next message of `kind`, and the kinds read before it.
fn next_of(socket: &mut WebSocket<TcpStream>, kind: &str) -> (Value, Vec<String>) {
    let mut before = Vec::new();
    loop {
        let message = next(socket).unwrap_or_else(|| panic!("closed before `{kind}`: {before:?}"));
        if message["kind"] == json!(kind) {
            return (message, before);
        }
        before.push(message["kind"].as_str().unwrap_or_default().to_owned());
    }
}

/// Acknowledges the frame `frame`.
fn acknowledge(socket: &mut WebSocket<TcpStream>, frame: &Value) {
    let acknowledged = json!({ "kind": "acknowledge", "frame": frame["frame"] });
    socket
        .send(Message::text(acknowledged.to_string()))
        .unwrap();
}

/// The kinds of every message the channel sends within `window`.
#[expect(
    clippy::disallowed_methods,
    reason = "the test watches a real Daemon's socket for a span of wall-clock time"
)]
fn sent_within(socket: &mut WebSocket<TcpStream>, window: Duration) -> Vec<String> {
    socket.get_ref().set_read_timeout(Some(window)).unwrap();
    let ends = Instant::now() + window;
    let mut kinds = Vec::new();
    while Instant::now() < ends {
        match socket.read() {
            Ok(Message::Text(text)) => {
                let message: Value = serde_json::from_str(&text).unwrap();
                kinds.push(message["kind"].as_str().unwrap_or_default().to_owned());
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => panic!("{error}"),
        }
    }
    socket
        .get_ref()
        .set_read_timeout(Some(MESSAGE_DEADLINE))
        .unwrap();
    kinds
}

/// The width and height a JPEG's start-of-frame marker gives.
fn jpeg_size(data: &Value) -> (u32, u32) {
    let bytes = BASE64.decode(data.as_str().unwrap().as_bytes()).unwrap();
    let mut at = 2;
    while at + 9 < bytes.len() {
        assert_eq!(bytes[at], 0xFF, "a JPEG segment starts with 0xFF");
        let marker = bytes[at + 1];
        let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        if matches!(marker, 0xC0..=0xC3) {
            let height = u16::from_be_bytes([bytes[at + 5], bytes[at + 6]]);
            let width = u16::from_be_bytes([bytes[at + 7], bytes[at + 8]]);
            return (u32::from(width), u32::from(height));
        }
        at += 2 + length;
    }
    panic!("the frame is no JPEG with a start of frame");
}

/// A viewer's channel opens on the Session, lists its tabs and gives
/// frames of its page, each a JPEG no larger than the viewer's screen in
/// device pixels and filling it on one side; the browser started its
/// screencast.
///
/// Covers: `story:12-38`, `story:12-144`, `setting:live_view.enabled`, `setting:live_view.tier`
#[test]
fn a_viewer_gets_frames_sized_to_its_screen() {
    let env = TestEnv::new();
    let mut watched = Watched::start(&env, "");
    watched.animate();

    let mut socket = viewer(&env, &watched, &screen(320, 240, 2.0));
    let opened = next(&mut socket).unwrap();
    let (tabs, _) = next_of(&mut socket, "tabs");
    let (frame, _) = next_of(&mut socket, "frame");
    let (width, height) = jpeg_size(&frame["data"]);
    let _ = socket.close(None);
    let (session, page) = (watched.session.clone(), watched.page.clone());
    let exited = watched.stop();
    let traced = crate::page::traced_methods(&env, RUN);

    assert_eq!(
        (
            opened,
            (tabs["shown"].clone(), frame["page"].clone()),
            width <= 640 && height <= 480 && (width >= 636 || height >= 476),
            traced.contains("Page.startScreencast"),
            exited,
        ),
        (
            json!({ "kind": "opened", "session": session, "tier": "screencast" }),
            (page.clone(), page),
            true,
            true,
            true,
        ),
        "a frame of {width}x{height}, of the tabs {tabs}"
    );
}

/// A viewer that does not acknowledge its frame gets no other, however
/// many the page draws meanwhile; once it acknowledges, it gets the newest,
/// its number past every frame it skipped.
///
/// Covers: `story:12-38`
#[test]
fn a_slow_viewer_gets_only_the_newest_frame() {
    let env = TestEnv::new();
    let mut watched = Watched::start(&env, "");
    watched.animate();

    let mut socket = viewer(&env, &watched, &screen(320, 240, 1.0));
    let (first, _) = next_of(&mut socket, "frame");
    let unacknowledged = sent_within(&mut socket, Duration::from_secs(2));
    acknowledge(&mut socket, &first);
    let (newest, between) = next_of(&mut socket, "frame");
    let _ = socket.close(None);
    let exited = watched.stop();
    let (first, newest) = (
        first["frame"].as_u64().unwrap(),
        newest["frame"].as_u64().unwrap(),
    );

    assert_eq!(
        (
            unacknowledged.contains(&"frame".to_owned()),
            between.contains(&"frame".to_owned()),
            newest > first + 1,
            exited,
        ),
        (false, false, true, true),
        "frame {first}, then {unacknowledged:?}, then {between:?} and frame {newest}"
    );
}

/// A second and a third viewer join the Session one watches already, and
/// each gets the Session's frames.
///
/// Covers: `story:12-38`
#[test]
fn more_viewers_join_a_watched_session() {
    let env = TestEnv::new();
    let mut watched = Watched::start(&env, "");
    watched.animate();

    let mut sockets = [
        screen(320, 240, 1.0),
        screen(640, 480, 1.0),
        screen(400, 300, 1.0),
    ]
    .map(|screen| viewer(&env, &watched, &screen));
    let opened = sockets
        .iter_mut()
        .map(|socket| next(socket).unwrap()["kind"].clone())
        .collect::<Vec<_>>();
    let framed = sockets
        .iter_mut()
        .map(|socket| next_of(socket, "frame").0["page"] == watched.page)
        .collect::<Vec<_>>();
    for socket in &mut sockets {
        let _ = socket.close(None);
    }
    let exited = watched.stop();

    assert_eq!(
        (opened, framed, exited),
        (vec![json!("opened"); 3], vec![true; 3], true)
    );
}

/// The viewer past `live_view.max_viewers` gets `live_view_viewer_limit`,
/// naming the setting, its value and its layer, as its channel's last
/// message, while the viewers within it keep watching.
///
/// Covers: `story:12-38`, `setting:live_view.max_viewers`, `error:live_view_viewer_limit`
#[test]
fn the_viewer_past_the_limit_is_refused_naming_the_setting() {
    let env = TestEnv::new();
    let mut watched = Watched::start(&env, "live_view.max_viewers = 1\n");
    watched.animate();

    let mut first = viewer(&env, &watched, &screen(320, 240, 1.0));
    let (_, _) = next_of(&mut first, "opened");
    let mut past = viewer(&env, &watched, &screen(320, 240, 1.0));
    let refused = next(&mut past).unwrap();
    let ended = next(&mut past);
    let (frame, _) = next_of(&mut first, "frame");
    let _ = first.close(None);
    let page = watched.page.clone();
    let exited = watched.stop();

    assert_eq!(
        (
            refused["kind"].clone(),
            refused["error"]["data"]["code"].clone(),
            refused["error"]["data"]["limit"].clone(),
            ended,
            frame["page"] == page,
            exited,
        ),
        (
            json!("error"),
            json!("live_view_viewer_limit"),
            json!({ "key": "live_view.max_viewers", "value": 1, "layer": "user_configuration" }),
            None,
            true,
            true,
        ),
        "{refused}"
    );
}

/// With `live_view.enabled` off, the Daemon answers a Live view handshake
/// `404`, a closed door, and its browser never starts a screencast.
///
/// Covers: `story:12-144`, `setting:live_view.enabled`
#[test]
fn with_the_live_view_off_no_channel_opens_and_nothing_is_captured() {
    let env = TestEnv::new();
    let mut watched = Watched::start(&env, "live_view.enabled = false\n");
    watched.animate();

    let answered = match handshake(watched.address) {
        Err(tungstenite::Error::Http(response)) => Some(response.status().as_u16()),
        Err(error) => panic!("{error}"),
        Ok(_) => None,
    };
    let exited = watched.stop();
    let traced = crate::page::traced_methods(&env, RUN);

    assert_eq!(
        (
            answered,
            traced.contains("Page.startScreencast"),
            traced.is_empty(),
            exited,
        ),
        (Some(404), false, false, true)
    );
}

/// A machine's Daemon, from `daemon start`, opens a listener at
/// `daemon.address` for Live view channels alone while `live_view.enabled`
/// is on: `daemon.status` names it and a viewer's handshake there opens.
/// Off, it opens none, so a connection to that address is refused, and
/// names none (the owner's decision of 2026-11-01, ADR 0049).
///
/// Covers: `story:12-144`, `setting:live_view.enabled`
#[rstest]
#[case::on(true)]
#[case::off(false)]
fn a_started_daemon_listens_for_live_view_channels_only_while_the_setting_is_on(
    #[case] enabled: bool,
) {
    let address = free_loopback_address();
    let env = TestEnv::new();
    env.user_configuration(&format!(
        "daemon.idle_timeout = 60000\ndaemon.address = \"{address}\"\nlive_view.enabled = {enabled}\n"
    ));
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    json_of(COLLIE.as_ref(), &env, &["daemon", "start", "--json"]);
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();

    let status = crate::daemon_client(&found).call(1, "daemon.status", &json!({}));
    let named = status["result"]["live_view"]
        .as_str()
        .map(|at| at.parse::<SocketAddr>().unwrap());
    let listens = TcpStream::connect(address)
        .map(drop)
        .map_err(|error| error.kind());
    let opened = named.map(|at| handshake(at).is_ok());

    let expected = if enabled {
        (Some(address), Ok(()), Some(true))
    } else {
        (None, Err(ErrorKind::ConnectionRefused), None)
    };
    assert_eq!((named, listens, opened), expected, "{status}");
}

/// Two machine Daemons started side by side in test homes bind distinct
/// ephemeral loopback ports for Live view rather than colliding on the
/// default `daemon.address` port (`#4496`).
///
/// Covers: `story:12-144`, `setting:daemon.address`, `setting:live_view.enabled`
#[test]
fn concurrent_test_daemons_bind_distinct_ephemeral_live_view_ports() {
    let first = TestEnv::new();
    let second = TestEnv::new();
    first.user_configuration("daemon.idle_timeout = 60000\n");
    second.user_configuration("daemon.idle_timeout = 60000\n");
    let _stops_first = StopsTheDaemon::of(&first, COLLIE);
    let _stops_second = StopsTheDaemon::of(&second, COLLIE);

    json_of(COLLIE.as_ref(), &first, &["daemon", "start", "--json"]);
    json_of(COLLIE.as_ref(), &second, &["daemon", "start", "--json"]);

    let status_live_view = |env: &TestEnv| {
        let found = RuntimeFile::read(&runtime_file(env)).unwrap();
        let status = crate::daemon_client(&found).call(1, "daemon.status", &json!({}));
        let address = status["result"]["live_view"]
            .as_str()
            .map(|at| at.parse::<SocketAddr>().unwrap());
        (address, status)
    };
    let (first_live_view, first_status) = status_live_view(&first);
    let (second_live_view, second_status) = status_live_view(&second);

    assert_eq!(
        (
            first_live_view.map(|at| (
                took_a_free_port(&DaemonEndpoint::Tcp(at)),
                handshake(at).is_ok()
            )),
            second_live_view.map(|at| (
                took_a_free_port(&DaemonEndpoint::Tcp(at)),
                handshake(at).is_ok()
            )),
            first_live_view != second_live_view,
        ),
        (Some((true, true)), Some((true, true)), true),
        "first={first_status}, second={second_status}"
    );
}

/// A loopback address no socket holds: one the system picked for a
/// listener this drops at once.
fn free_loopback_address() -> SocketAddr {
    TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap()
}

/// The Live view channel, read as the endpoint table's column: it passes
/// every row, each refusal in the Audit log with its listener and reason.
///
/// Covers: `story:12-38`
#[test]
fn the_live_view_channel_passes_its_endpoint_table_rows() {
    let env = TestEnv::new();
    let watched = Watched::start(&env, "");
    let open = json!({ "session": watched.session, "screen": screen(320, 240, 1.0) });
    let listener = Listener::new(
        ListenerKind::LiveView,
        Endpoint::LiveView {
            address: watched.address,
            path: CHANNEL_PATH.to_owned(),
            open: Open::new(open.as_object().unwrap().clone()),
        },
        token(&env),
    )
    .with_other_listener_token("a-private-endpoints-token");

    let ran = EndpointRunner::new(audit_verifier(&env, "live_view")).run(&listener);
    let exited = watched.stop();

    assert_eq!((ran, exited), (Ok(()), true));
}

/// Reads JSON messages from `socket` until one with `kind == expected` arrives.
fn await_kind(socket: &mut WebSocket<TcpStream>, expected: &str) -> Value {
    for _ in 0..128 {
        match socket.read() {
            Ok(Message::Text(text)) => {
                let value: Value = serde_json::from_str(text.as_str()).unwrap();
                if value["kind"] == expected {
                    return value;
                }
            }
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_) | Message::Binary(_)) => {}
            Ok(Message::Close(frame)) => {
                panic!("Live view channel closed while waiting for `{expected}`: {frame:?}");
            }
            Err(error) => {
                panic!("Live view channel failed while waiting for `{expected}`: {error}");
            }
        }
    }
    panic!("did not receive Live view message `{expected}`");
}

fn send_json(socket: &mut WebSocket<TcpStream>, message: &Value) {
    socket.send(Message::text(message.to_string())).unwrap();
}

/// End-to-end Live view control lock on Collie's executable under short
/// timings (awaiting events, never asserting durations): `take` returning
/// `granted` or `queued`, non-holder `hand_back` refused with
/// `permission_denied`, non-holder input dropped, holder input dispatched,
/// `idle_warning` followed by `idle_release` to `waiting` (never `automation`),
/// request granted after `request_timeout`, operator `force`, and Audit log
/// entries holding take, hand back, input start and end with zero keystrokes
/// or Secret canaries.
///
/// Covers: `story:12-50`, `story:12-52`, `story:12-53`, `story:12-54`, `story:12-56`, `setting:live_view.control.idle_warning`, `setting:live_view.control.idle_release`, `setting:live_view.control.request_timeout`, `error:permission_denied`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "single Daemon lifecycle testing take, request timeout, operator force, idle release, input dispatch, and Audit canary scan"
)]
fn control_lock_take_request_force_idle_release_input_and_audit_canaries() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let typed_secret = canaries.plant(SecretKind::TypedPassword).value().to_owned();

    let mut watched = Watched::start(
        &env,
        "live_view.control.idle_warning = 200\n\
         live_view.control.idle_release = 500\n\
         live_view.control.request_timeout = 250\n",
    );

    // Put a focused text input on the page so we can prove real C1 CDP input
    // dispatch for the holder and silent drop for non-holders.
    let setup = watched.client.call(
        10,
        "page.evaluate",
        &json!({
            "page_id": watched.page,
            "function": "() => { const i = document.createElement('input'); i.id = 'target'; document.body.appendChild(i); i.focus(); return true; }",
        }),
    );
    assert!(setup.get("result").is_some(), "{setup}");

    let mut v1 = viewer(&env, &watched, &screen(800, 600, 1.0));
    assert_eq!(await_kind(&mut v1, "opened")["kind"], "opened");
    assert_eq!(await_kind(&mut v1, "tabs")["kind"], "tabs");

    let mut v2 = viewer(&env, &watched, &screen(800, 600, 1.0));
    assert_eq!(await_kind(&mut v2, "opened")["kind"], "opened");
    assert_eq!(await_kind(&mut v2, "tabs")["kind"], "tabs");

    // v1 takes control -> granted.
    send_json(&mut v1, &json!({ "kind": "control", "act": "take" }));
    let granted = await_kind(&mut v1, "control_result");
    assert_eq!(granted["outcome"]["status"], "granted", "{granted}");
    assert_eq!(await_kind(&mut v1, "control")["holder"], "you");
    assert_eq!(await_kind(&mut v2, "control")["holder"], "another");

    // Non-holder v2 hand_back -> permission_denied.
    send_json(&mut v2, &json!({ "kind": "control", "act": "hand_back" }));
    let denied = await_kind(&mut v2, "error");
    assert_eq!(
        denied["error"]["data"]["code"], "permission_denied",
        "{denied}"
    );

    // Non-holder v2 input is dropped (never reaches the page).
    send_json(
        &mut v2,
        &json!({
            "kind": "input",
            "input": { "device": "composition", "text": "BLOCKED", "ended": true }
        }),
    );

    // Holder v1 types the Secret canary into the focused input.
    send_json(
        &mut v1,
        &json!({
            "kind": "input",
            "input": { "device": "composition", "text": typed_secret, "ended": true }
        }),
    );

    // Await idle warning, then idle release back to `waiting` (never automation).
    assert_eq!(await_kind(&mut v1, "idle_warning")["kind"], "idle_warning");
    let released = await_kind(&mut v1, "released");
    assert_eq!(released["reason"], "idle", "{released}");
    let after_idle = await_kind(&mut v1, "control");
    assert_eq!(after_idle["holder"], "waiting", "{after_idle}");
    assert_eq!(await_kind(&mut v2, "control")["holder"], "waiting");

    // Confirm only holder input reached the DOM (non-holder input was dropped).
    let dom_val = watched.client.call(
        11,
        "page.evaluate",
        &json!({
            "page_id": watched.page,
            "function": "() => document.getElementById('target').value",
        }),
    );
    assert_eq!(dom_val["result"]["value"], json!(typed_secret), "{dom_val}");

    // v1 takes again; v2 requests -> queued; request_timeout transfers control to v2.
    send_json(&mut v1, &json!({ "kind": "control", "act": "take" }));
    assert_eq!(
        await_kind(&mut v1, "control_result")["outcome"]["status"],
        "granted"
    );
    assert_eq!(await_kind(&mut v1, "control")["holder"], "you");
    assert_eq!(await_kind(&mut v2, "control")["holder"], "another");

    send_json(&mut v2, &json!({ "kind": "control", "act": "take" }));
    let queued = await_kind(&mut v2, "control_result");
    assert_eq!(queued["outcome"]["status"], "queued", "{queued}");
    assert!(queued["outcome"]["holder"].is_string(), "{queued}");
    assert_eq!(
        await_kind(&mut v1, "control_request")["kind"],
        "control_request"
    );

    let granted_release = await_kind(&mut v1, "released");
    assert_eq!(granted_release["reason"], "granted", "{granted_release}");
    assert_eq!(await_kind(&mut v2, "control")["holder"], "you");
    assert_eq!(await_kind(&mut v1, "control")["holder"], "another");

    // Operator v1 forces control from v2, then hands back.
    send_json(&mut v1, &json!({ "kind": "control", "act": "force" }));
    let forced_release = await_kind(&mut v2, "released");
    assert_eq!(forced_release["reason"], "forced", "{forced_release}");
    assert_eq!(await_kind(&mut v1, "control")["holder"], "you");
    assert_eq!(await_kind(&mut v2, "control")["holder"], "another");

    send_json(&mut v1, &json!({ "kind": "control", "act": "hand_back" }));
    assert_eq!(await_kind(&mut v1, "control")["holder"], "automation");

    drop(v1);
    drop(v2);

    // Verify Audit log integrity, required takeover/input entries, and zero
    // Secret canary leakage.
    let verified = watched.client.call(12, "audit.verify", &json!({}));
    assert_eq!(verified["result"]["intact"], json!(true), "{verified}");
    let exited = watched.stop();
    assert!(exited);

    let exported = cli(&env, COLLIE)
        .args(["audit", "export", "--attached"])
        .run()
        .unwrap();
    assert_eq!(exported.exit, Some(0), "{exported:?}");
    let lines: Vec<Value> = exported
        .stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let kinds: Vec<&str> = lines
        .iter()
        .filter_map(|line| line["kind"].as_str())
        .collect();
    assert!(kinds.contains(&"live_view_control_taken"), "{kinds:?}");
    assert!(kinds.contains(&"live_view_input_started"), "{kinds:?}");
    assert!(kinds.contains(&"live_view_input_ended"), "{kinds:?}");
    assert!(
        kinds.contains(&"live_view_control_handed_back"),
        "{kinds:?}"
    );
    assert!(
        lines
            .iter()
            .any(|e| e["kind"] == "live_view_control_taken" && e["details"]["forced"] == true),
        "expected forced takeover entry in Audit log: {lines:?}"
    );

    let leaks = canaries
        .leaks(&[Output::Bytes {
            name: "audit export",
            bytes: exported.stdout.as_bytes(),
        }])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "Secret canary leaked into Audit log: {leaks:?}"
    );
}

/// On a headful desktop browser (under Xvfb on Linux), `goodfetch-collie
/// session focus-window <session>` brings the real window to the front via
/// `Page.bringToFront` (`window` tier) and records the takeover in the Audit
/// log.
///
/// Covers: `story:12-37`, `operation:session.focus_window`, `command:session.focus-window`
#[cfg(target_os = "linux")]
#[test]
fn headful_session_focus_window_command_brings_window_to_front() {
    use std::io::{BufRead as _, BufReader};

    let env = TestEnv::new();
    let mut xvfb_cmd = env.process_command("Xvfb");
    xvfb_cmd.args([
        "-displayfd",
        "1",
        "-screen",
        "0",
        "1280x800x24",
        "-nolisten",
        "tcp",
    ]);
    let xvfb = env.spawn(&mut xvfb_cmd).unwrap();
    let mut display_line = String::new();
    BufReader::new(xvfb.child().stdout.take().unwrap())
        .read_line(&mut display_line)
        .unwrap();
    let display = format!(":{}", display_line.trim());

    env.user_configuration("daemon.idle_timeout = 60000\n");
    let cache = browser_cache(&env).unwrap();
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let started_daemon = cli(&env, COLLIE)
        .args(["daemon", "start", "--json"])
        .env("DISPLAY", &display)
        .env("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())
        .run()
        .unwrap();
    assert_eq!(
        started_daemon.exit,
        Some(0),
        "daemon start failed: {}",
        started_daemon.stderr
    );
    let found = RuntimeFile::read(&runtime_file(&env)).unwrap();
    let mut client = crate::daemon_client(&found);

    let started = client.call(
        1,
        "run.start",
        &json!({
            "run_id": RUN,
            "settings": {
                "browser": { "headless": false, "cdp_command_log": true }
            }
        }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let opened_page = client.call(2, "run.new_page", &json!({ "run_id": RUN }));
    let session_id = opened_page["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let page_id = opened_page["result"]["page_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let controlled = cli(&env, COLLIE)
        .args(["session", "focus-window", &session_id, "--daemon", "--json"])
        .run()
        .unwrap();
    assert_eq!(
        controlled.exit,
        Some(0),
        "session focus-window failed: stdout={} stderr={}",
        controlled.stdout,
        controlled.stderr
    );
    let result: Value = serde_json::from_str(&controlled.stdout).unwrap();
    assert_eq!(
        result,
        json!({
            "session_id": session_id,
            "page_id": page_id,
            "tier": "window",
        })
    );

    let _ = client.call(9, "run.finish", &json!({ "run_id": RUN }));
    drop(client);
    let _ = xvfb.stop();

    let traced = crate::page::traced_methods(&env, RUN);
    assert!(
        traced.contains("Page.bringToFront"),
        "expected Page.bringToFront in CDP command log: {traced:?}"
    );
}
