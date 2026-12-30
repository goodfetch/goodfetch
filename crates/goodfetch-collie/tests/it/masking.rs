//! End-to-end masking integration tests on Collie's built executable, each
//! running its own Collie Daemon on loopback port 0 with its own Goodfetch
//! home (`#374`, `#379`, `#1044`; ADRs 0016, 0031, 0092):
//! - Password fields and Secret-filled fields blanked in Live view frames
//!   while the rest of the page stays visible and surroundings stay masked;
//! - Typed input masked by default in Timeline steps, DOM snapshots, and
//!   frames, and lifted when `trace.mask_typed_input` is off (recording a
//!   weakened safeguard on `RunReport.weakened`);
//! - `security.redaction = false` lifts masking only in kept trace and HAR
//!   outputs, never in what a Client receives or in Live view;
//! - Capture-time masking survives Daemon restart and Secret rotation (G03.1,
//!   `#4799`), headers built from `session.http_credentials` and
//!   `proxy.password` read as their setting keys, and unproven capture-time
//!   masking scopes fail closed with `trace_masking_unproven`.
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests run a local loopback HTTP fixture, open WebSockets and SQLite, and inspect exported files"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Cursor, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

use data_encoding::BASE64;
use goodfetch_collie::{Collie, ConnectOptions, TimelineKind};
use goodfetch_engine::frame_mask::decode_jpeg_rgb;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_protocol::run::RunId;
use goodfetch_test_client::{DaemonClient, HomeLayout};
use goodfetch_test_support::{
    Canaries, DaemonEndpoint, Output, ProvingGround, ReceivedRequests, SecretKind, TestEnv,
    browser_cache, chrome_for_testing_files,
};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};
use zip::ZipArchive;

use crate::COLLIE;
use crate::canaries::paths_but;
use crate::daemon_run::{ANY_PORT, Foreground, opened as open_daemon, token, took_a_free_port};
use crate::page::{allow_private, opened};

const SEED: u64 = 1044;
const MESSAGE_DEADLINE: Duration = Duration::from_secs(60);

const FORM_HTML: &str = r#"<!doctype html>
<html>
<head><meta charset="utf-8"><title>Masking Fixture</title></head>
<body style="margin:0;padding:0;background:#ffffff;overflow:hidden;">
  <div id="banner" style="position:fixed;left:0;top:0;width:100vw;height:96px;background:rgb(230,25,25);"></div>
  <input id="pw" type="password" style="position:fixed;left:40px;top:144px;width:320px;height:48px;background:#ffffff;color:#000000;border:none;outline:none;font-size:24px;">
  <input id="sec" type="text" style="position:fixed;left:40px;top:224px;width:320px;height:48px;background:#ffffff;color:#000000;border:none;outline:none;font-size:24px;">
  <input id="note" type="text" style="position:fixed;left:40px;top:304px;width:320px;height:48px;background:#ffffff;color:#000000;border:none;outline:none;font-size:24px;">
  <div id="tick" style="position:fixed;right:0;bottom:0;width:16px;height:16px;background:#00ff00;"></div>
  <script>
    let n = 0;
    function tick() {
      n = (n + 1) % 360;
      document.getElementById("tick").style.background = `hsl(${n} 80% 50%)`;
      requestAnimationFrame(tick);
    }
    requestAnimationFrame(tick);
  </script>
</body>
</html>
"#;

/// Local loopback HTTP fixture serving the deterministic masking page and a
/// header-echo endpoint.
struct MaskSite {
    port: u16,
}

impl MaskSite {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                std::thread::spawn(move || serve_mask_site(stream));
            }
        });
        Self { port }
    }

    fn url(&self, host: &str, path: &str) -> String {
        format!("http://{host}:{}{path}", self.port)
    }
}

fn serve_mask_site(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
    }
    let text = String::from_utf8_lossy(&head);
    let path = text
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");
    let (content_type, body) = if path.starts_with("/api/echo") {
        ("application/json", r#"{"ok":true}"#)
    } else {
        ("text/html; charset=utf-8", FORM_HTML)
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

fn site_settings(host: &str, extra: Map<String, Value>) -> Value {
    let mut settings = extra;
    let hosts = [host.to_owned()];
    allow_private(&mut settings, hosts.iter());
    settings
        .entry("network")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .unwrap()
        .insert("resolve".to_owned(), json!({ host: ["127.0.0.1"] }));
    Value::Object(settings)
}

fn proving_ground_settings(proving_ground: &ProvingGround, extra: Map<String, Value>) -> Value {
    let mut resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, address)| (host.clone(), json!([address])))
        .collect();
    if let Some(Value::Object(own)) = extra
        .get("network")
        .and_then(|network| network.get("resolve"))
    {
        resolve.extend(own.clone());
    }
    let mut settings = extra;
    allow_private(&mut settings, resolve.keys());
    settings
        .entry("network")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .unwrap()
        .insert("resolve".to_owned(), Value::Object(resolve));
    Value::Object(settings)
}

fn open_live_view(
    env: &TestEnv,
    address: SocketAddr,
    session: &Value,
    width: u32,
    height: u32,
) -> WebSocket<TcpStream> {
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
    let open = json!({
        "kind": "open",
        "token": token(env),
        "session": session,
        "screen": { "width": width, "height": height, "device_pixel_ratio": 1.0 },
    });
    socket.send(Message::text(open.to_string())).unwrap();
    socket
}

fn next_ws_message(socket: &mut WebSocket<TcpStream>) -> Value {
    loop {
        match socket.read().unwrap() {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected live-view message: {other:?}"),
        }
    }
}

fn next_live_view_frame(socket: &mut WebSocket<TcpStream>, collected: &mut Vec<Value>) -> Value {
    loop {
        let msg = next_ws_message(socket);
        collected.push(msg.clone());
        if msg["kind"] == json!("frame") {
            let ack = json!({ "kind": "acknowledge", "frame": msg["frame"] });
            socket.send(Message::text(ack.to_string())).unwrap();
            return msg;
        }
    }
}

fn daemon_sdk_env(env: &TestEnv, address: SocketAddr) -> BTreeMap<OsString, OsString> {
    let mut vars: BTreeMap<OsString, OsString> = env
        .env()
        .iter()
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    vars.insert("GOODFETCH_URL".into(), format!("ws://{address}").into());
    vars.insert("GOODFETCH_TOKEN".into(), token(env).into());
    vars
}

async fn collect_stream(mut stream: goodfetch_collie_client::EventStream<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.unwrap());
    }
    out
}

fn viewport_size(client: &mut DaemonClient, id: i64, page_id: &str) -> (f64, f64) {
    let res = client.call(
        id,
        "page.evaluate",
        &json!({ "page_id": page_id, "function": "() => [window.innerWidth, window.innerHeight]" }),
    );
    let arr = res["result"]["value"].as_array().expect("viewport array");
    (arr[0].as_f64().unwrap(), arr[1].as_f64().unwrap())
}

fn sample_css_pixel(jpeg: &[u8], css_x: f64, css_y: f64, vw: f64, vh: f64) -> [u8; 3] {
    let img = decode_jpeg_rgb(jpeg).expect("valid baseline JPEG frame");
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped to [0, dim - 1] before cast"
    )]
    let (px, py) = (
        ((css_x / vw) * f64::from(img.width))
            .round()
            .clamp(0.0, f64::from(img.width - 1)) as u32,
        ((css_y / vh) * f64::from(img.height))
            .round()
            .clamp(0.0, f64::from(img.height - 1)) as u32,
    );
    img.pixel(px, py).expect("pixel in bounds")
}

fn is_blanked_charcoal([r, g, b]: [u8; 3]) -> bool {
    r < 60 && g < 60 && b < 60
}

fn is_visible_red([r, g, b]: [u8; 3]) -> bool {
    r > 175 && g < 85 && b < 85
}

fn is_visible_white([r, g, b]: [u8; 3]) -> bool {
    r > 195 && g > 195 && b > 195
}

/// Live view blanks `<input type="password">` and Secret-filled field boxes
/// while keeping the rest of the page visible, and never leaks Secret canaries
/// in frames, surroundings, Client output, or home files (AC2, AC3, AC7, AC8).
///
/// Covers: `story:12-49`, `setting:live_view.enabled`, `setting:secrets.placeholders`, `operation:locator.fill`
#[test]
fn live_view_blanks_password_and_secret_boxes_while_rest_of_page_stays_visible() {
    const SECRET_ENV: &str = "GF_MASK_LV_SECRET";

    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let cache = browser_cache(&env).unwrap();
    let site = MaskSite::start();

    let mut canaries = Canaries::new(env.seed());
    let secret_canary = canaries.plant(SecretKind::TypedPassword).value().to_owned();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[
            ("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap()),
            (SECRET_ENV, &secret_canary),
        ],
    );
    let endpoint = daemon.serving();
    assert!(took_a_free_port(&endpoint), "{endpoint:?}");
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("foreground Daemon listens on TCP");
    };
    let mut client = open_daemon(&env, &endpoint);

    let mut extra = Map::new();
    extra.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "api_secret": { "reference": format!("env:{SECRET_ENV}"), "domains": ["mask.test"] }
            }
        }),
    );
    extra.insert("trace".to_owned(), json!({ "keep": "always" }));
    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": "lv-mask", "settings": site_settings("mask.test", extra) }),
    );
    assert!(started.get("result").is_some(), "{started}");

    let opened_page = client.call(2, "run.new_page", &json!({ "run_id": "lv-mask" }));
    let session = opened_page["result"]["session_id"].clone();
    let page = opened(&opened_page);

    let went = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url("mask.test", "/form") }),
    );
    assert_eq!(went["result"]["response"]["status"], json!(200), "{went}");
    let (vw, vh) = viewport_size(&mut client, 4, &page.page_id.0);

    // Open Live view viewer and read initial frame before fills.
    let mut ws = open_live_view(&env, address, &session, 640, 480);
    let mut ws_messages = Vec::new();
    let _initial_frame = next_live_view_frame(&mut ws, &mut ws_messages);

    // Fill password input (`#pw`) with a literal password and `#sec` with the
    // bound Secret placeholder.
    let fill_pw = client.call(
        5,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "#pw" },
            "value": "plain-password-box-test",
        }),
    );
    assert!(fill_pw.get("result").is_some(), "{fill_pw}");
    let fill_sec = client.call(
        6,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "#sec" },
            "value": "",
            "secret": "api_secret",
        }),
    );
    assert!(fill_sec.get("result").is_some(), "{fill_sec}");

    // Client reading `#sec`'s DOM value receives `%api_secret%`, never raw canary.
    let read_sec = client.call(
        7,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => document.querySelector('#sec').value",
        }),
    );
    assert_eq!(
        read_sec["result"]["value"],
        json!("%api_secret%"),
        "{read_sec}"
    );

    // Wait for a post-fill Live view frame where both boxes are blanked while
    // the bright-red top banner remains visible.
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut observed_blanked = false;
    let mut last_pixels = ([0u8; 3], [0u8; 3], [0u8; 3]);
    while Instant::now() < deadline {
        let frame_msg = next_live_view_frame(&mut ws, &mut ws_messages);
        let jpeg = BASE64
            .decode(frame_msg["data"].as_str().unwrap().as_bytes())
            .unwrap();
        let banner_px = sample_css_pixel(&jpeg, 200.0, 48.0, vw, vh);
        let pw_px = sample_css_pixel(&jpeg, 200.0, 168.0, vw, vh);
        let sec_px = sample_css_pixel(&jpeg, 200.0, 248.0, vw, vh);
        last_pixels = (banner_px, pw_px, sec_px);
        if is_visible_red(banner_px) && is_blanked_charcoal(pw_px) && is_blanked_charcoal(sec_px) {
            observed_blanked = true;
            break;
        }
    }
    assert!(
        observed_blanked,
        "expected banner red and #pw/#sec blanked in Live view frame, last pixels (banner, pw, sec) = {last_pixels:?}"
    );

    let _ = ws.close(None);
    let finished = client.call(8, "run.finish", &json!({ "run_id": "lv-mask" }));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    drop(client);
    assert!(daemon.terminate());

    // Zero Secret canary leaks across Live view messages (frames + surroundings),
    // client replies, and every file under the test's Goodfetch home.
    let ws_bytes = serde_json::to_vec(&ws_messages).unwrap();
    let reply_bytes = serde_json::to_vec(&[
        started,
        opened_page,
        went,
        fill_pw,
        fill_sec,
        read_sec,
        finished,
    ])
    .unwrap();
    let home_files = paths_but(env.folder(), &chrome_for_testing_files(&cache));
    let mut outputs = vec![
        Output::Bytes {
            name: "live_view_messages",
            bytes: &ws_bytes,
        },
        Output::Bytes {
            name: "client_replies",
            bytes: &reply_bytes,
        },
    ];
    outputs.extend(home_files.iter().map(|p| Output::Path(p)));
    assert_eq!(canaries.leaks(&outputs).unwrap(), Vec::new());
}

/// Typed input is masked by default in Timeline steps, DOM snapshots, and
/// visual frames; turning `trace.mask_typed_input` off exposes ordinary typed
/// input in the trace while marking `RunReport.weakened` and keeping password
/// fields masked (AC4, AC7, AC8).
///
/// Covers: `story:12-73`, `setting:trace.mask_typed_input`, `operation:run.timeline`, `operation:trace.step_artifact`
#[test]
fn typed_input_masked_by_default_and_unmasked_when_setting_off_marking_weakened() {
    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let cache = browser_cache(&env).unwrap();
    let site = MaskSite::start();

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap())],
    );
    let endpoint = daemon.serving();
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("foreground Daemon listens on TCP");
    };
    let mut client = open_daemon(&env, &endpoint);

    // Run 1: default `trace.mask_typed_input = true`.
    let mut extra_on = Map::new();
    extra_on.insert("trace".to_owned(), json!({ "keep": "always" }));
    let start_on = client.call(
        1,
        "run.start",
        &json!({ "run_id": "typed-on", "settings": site_settings("mask.test", extra_on) }),
    );
    assert!(start_on.get("result").is_some(), "{start_on}");
    let p1 = opened(&client.call(2, "run.new_page", &json!({ "run_id": "typed-on" })));
    let _ = client.call(
        3,
        "page.goto",
        &json!({ "page_id": p1.page_id, "url": site.url("mask.test", "/form") }),
    );
    let (vw1, vh1) = viewport_size(&mut client, 4, &p1.page_id.0);
    let _ = client.call(
        5,
        "locator.fill",
        &json!({
            "locator": { "page_id": p1.page_id, "selector": "#pw" },
            "value": "pw-default-canary-4411",
        }),
    );
    let _ = client.call(
        6,
        "locator.fill",
        &json!({
            "locator": { "page_id": p1.page_id, "selector": "#note" },
            "value": "typed-default-canary-9922",
        }),
    );
    let finish_on = client.call(7, "run.finish", &json!({ "run_id": "typed-on" }));
    let weakened_on = finish_on["result"]["weakened"].as_array().unwrap();
    assert!(
        !weakened_on
            .iter()
            .any(|w| w["key"] == json!("trace.mask_typed_input")),
        "default trace.mask_typed_input=true must not mark weakened: {weakened_on:?}"
    );

    // Run 2: `trace.mask_typed_input = false` -> marks weakened safeguard.
    let mut extra_off = Map::new();
    extra_off.insert(
        "trace".to_owned(),
        json!({ "keep": "always", "mask_typed_input": false }),
    );
    let start_off = client.call(
        11,
        "run.start",
        &json!({ "run_id": "typed-off", "settings": site_settings("mask.test", extra_off) }),
    );
    assert!(start_off.get("result").is_some(), "{start_off}");
    let p2 = opened(&client.call(12, "run.new_page", &json!({ "run_id": "typed-off" })));
    let _ = client.call(
        13,
        "page.goto",
        &json!({ "page_id": p2.page_id, "url": site.url("mask.test", "/form") }),
    );
    let (vw2, vh2) = viewport_size(&mut client, 14, &p2.page_id.0);
    let _ = client.call(
        15,
        "locator.fill",
        &json!({
            "locator": { "page_id": p2.page_id, "selector": "#pw" },
            "value": "pw-still-masked-5533",
        }),
    );
    let _ = client.call(
        16,
        "locator.fill",
        &json!({
            "locator": { "page_id": p2.page_id, "selector": "#note" },
            "value": "typed-visible-canary-7744",
        }),
    );
    let finish_off = client.call(17, "run.finish", &json!({ "run_id": "typed-off" }));
    let weakened_off = finish_off["result"]["weakened"].as_array().unwrap();
    assert!(
        weakened_off
            .iter()
            .any(|w| w["key"] == json!("trace.mask_typed_input") && w["value"] == json!(false)),
        "turning trace.mask_typed_input off must mark weakened on RunReport: {weakened_off:?}"
    );
    drop(client);

    // Inspect both Runs' Timelines, DOM snapshots, and trace frames via Rust SDK.
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let collie =
            Collie::connect(ConnectOptions::default().environment(daemon_sdk_env(&env, address)))
                .await
                .unwrap();

        // Run 1 (`trace.mask_typed_input = true`): typed input + password masked everywhere.
        let v1 = collie.open_run(&RunId::parse("typed-on").unwrap()).unwrap();
        let tl1 = v1.timeline().limit(500).await.unwrap().into_inner();
        let fill_steps_1: Vec<_> = tl1
            .steps
            .iter()
            .filter(|s| s.kind == TimelineKind::Action && s.name.as_deref() == Some("locator.fill"))
            .collect();
        assert_eq!(fill_steps_1.len(), 2, "{fill_steps_1:?}");
        assert_eq!(fill_steps_1[0].message.as_deref(), Some("%password%"));
        assert_eq!(fill_steps_1[1].message.as_deref(), Some("%typed_input%"));

        let trace1 = v1.trace().await.unwrap().expect("trace1");
        let dom_h1 = fill_steps_1[1].dom_snapshot.as_ref().unwrap();
        let dom1_text = String::from_utf8(
            collect_stream(trace1.step_artifact(dom_h1.handle_id.clone(), dom_h1.digest.clone()))
                .await,
        )
        .unwrap();
        assert!(
            !dom1_text.contains("typed-default-canary-9922"),
            "{dom1_text}"
        );
        assert!(!dom1_text.contains("pw-default-canary-4411"), "{dom1_text}");
        assert!(dom1_text.contains("%typed_input%"), "{dom1_text}");
        assert!(dom1_text.contains("%password%"), "{dom1_text}");

        let frame_h1 = fill_steps_1[1].frame.as_ref().unwrap();
        let frame1_jpeg = collect_stream(
            trace1.step_artifact(frame_h1.handle_id.clone(), frame_h1.digest.clone()),
        )
        .await;
        assert!(is_visible_red(sample_css_pixel(
            &frame1_jpeg,
            200.0,
            48.0,
            vw1,
            vh1
        )));
        assert!(is_blanked_charcoal(sample_css_pixel(
            &frame1_jpeg,
            200.0,
            168.0,
            vw1,
            vh1
        )));
        assert!(
            is_blanked_charcoal(sample_css_pixel(&frame1_jpeg, 200.0, 328.0, vw1, vh1)),
            "typed #note box must be blanked in trace frame by default"
        );
        v1.close();

        // Run 2 (`trace.mask_typed_input = false`): typed input visible, password still masked!
        let v2 = collie
            .open_run(&RunId::parse("typed-off").unwrap())
            .unwrap();
        let tl2 = v2.timeline().limit(500).await.unwrap().into_inner();
        let fill_steps_2: Vec<_> = tl2
            .steps
            .iter()
            .filter(|s| s.kind == TimelineKind::Action && s.name.as_deref() == Some("locator.fill"))
            .collect();
        assert_eq!(fill_steps_2.len(), 2, "{fill_steps_2:?}");
        assert_eq!(fill_steps_2[0].message.as_deref(), Some("%password%"));
        assert_eq!(
            fill_steps_2[1].message.as_deref(),
            Some("typed-visible-canary-7744")
        );

        let trace2 = v2.trace().await.unwrap().expect("trace2");
        let dom_h2 = fill_steps_2[1].dom_snapshot.as_ref().unwrap();
        let dom2_text = String::from_utf8(
            collect_stream(trace2.step_artifact(dom_h2.handle_id.clone(), dom_h2.digest.clone()))
                .await,
        )
        .unwrap();
        assert!(
            dom2_text.contains("typed-visible-canary-7744"),
            "{dom2_text}"
        );
        assert!(!dom2_text.contains("pw-still-masked-5533"), "{dom2_text}");

        let frame_h2 = fill_steps_2[1].frame.as_ref().unwrap();
        let frame2_jpeg = collect_stream(
            trace2.step_artifact(frame_h2.handle_id.clone(), frame_h2.digest.clone()),
        )
        .await;
        assert!(is_visible_red(sample_css_pixel(
            &frame2_jpeg,
            200.0,
            48.0,
            vw2,
            vh2
        )));
        assert!(
            is_blanked_charcoal(sample_css_pixel(&frame2_jpeg, 200.0, 168.0, vw2, vh2)),
            "#pw box must stay blanked even with trace.mask_typed_input=false"
        );
        // Check a background spot inside `#note` near its right edge (away from text glyphs):
        assert!(
            is_visible_white(sample_css_pixel(&frame2_jpeg, 340.0, 328.0, vw2, vh2)),
            "#note box should stay visible in trace frame when trace.mask_typed_input=false"
        );
        v2.close();
        collie.close().await.unwrap();
    });

    assert!(daemon.terminate());
}

/// `security.redaction = false` lifts masking in kept trace and HAR outputs
/// only, never in what a Client receives (`page.evaluate`, `page.read`,
/// `page.aria_snapshot`, short secrets) or in Live view frames (AC5, AC7).
///
/// Covers: `story:12-49`, `setting:security.redaction`, `operation:run.trace`, `operation:page.evaluate`, `operation:page.read`
#[test]
fn security_redaction_off_lifts_masking_in_trace_and_har_only_never_in_client_or_live_view() {
    const SECRET_ENV: &str = "GF_MASK_REDACT_OFF_SECRET";
    const SHORT_ENV: &str = "GF_MASK_REDACT_OFF_SHORT";

    let env = TestEnv::new();
    env.user_configuration(&format!("daemon.address = \"{ANY_PORT}\"\n"));
    let cache = browser_cache(&env).unwrap();
    let site = MaskSite::start();

    let mut canaries = Canaries::new(env.seed());
    let secret_canary = canaries.plant(SecretKind::HeaderValue).value().to_owned();
    let short_secret = "61942";

    let mut daemon = Foreground::start(
        &env,
        COLLIE,
        &[
            ("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap()),
            (SECRET_ENV, &secret_canary),
            (SHORT_ENV, short_secret),
        ],
    );
    let endpoint = daemon.serving();
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("foreground Daemon listens on TCP");
    };
    let mut client = open_daemon(&env, &endpoint);

    let mut extra = Map::new();
    extra.insert("security".to_owned(), json!({ "redaction": false }));
    extra.insert("trace".to_owned(), json!({ "keep": "always" }));
    extra.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "api_token": { "reference": format!("env:{SECRET_ENV}"), "domains": ["mask.test"] },
                "short_pin": { "reference": format!("env:{SHORT_ENV}"), "domains": ["mask.test"] }
            }
        }),
    );
    let started = client.call(
        1,
        "run.start",
        &json!({ "run_id": "redact-off", "settings": site_settings("mask.test", extra) }),
    );
    assert!(started.get("result").is_some(), "{started}");
    let opened_page = client.call(2, "run.new_page", &json!({ "run_id": "redact-off" }));
    let session = opened_page["result"]["session_id"].clone();
    let page = opened(&opened_page);

    let _ = client.call(
        3,
        "page.goto",
        &json!({ "page_id": page.page_id, "url": site.url("mask.test", "/form") }),
    );
    let (vw, vh) = viewport_size(&mut client, 4, &page.page_id.0);

    let mut ws = open_live_view(&env, address, &session, 640, 480);
    let mut ws_messages = Vec::new();
    let _ = next_live_view_frame(&mut ws, &mut ws_messages);

    // Fill `#sec` with the long Secret canary and `#note` with the short Secret.
    let fill_sec = client.call(
        5,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "#sec" },
            "value": "",
            "secret": "api_token",
        }),
    );
    assert!(fill_sec.get("result").is_some(), "{fill_sec}");
    let fill_short = client.call(
        6,
        "locator.fill",
        &json!({
            "locator": { "page_id": page.page_id, "selector": "#note" },
            "value": "",
            "secret": "short_pin",
        }),
    );
    assert!(fill_short.get("result").is_some(), "{fill_short}");

    // Navigate to a URL carrying the Secret in the query via page JS so HAR records it,
    // while Client reads MUST still mask BOTH long and typed short secrets!
    let eval_long = client.call(
        7,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => document.querySelector('#sec').value",
        }),
    );
    assert_eq!(
        eval_long["result"]["value"],
        json!("%api_token%"),
        "{eval_long}"
    );

    let eval_short = client.call(
        8,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "() => document.querySelector('#note').value",
        }),
    );
    assert_eq!(
        eval_short["result"]["value"],
        json!("%short_pin%"),
        "{eval_short}"
    );

    // Fire a fetch with the secret value from `#sec` so browser network/HAR logs it,
    // and copy both values to attributes so `page.read` exercises Client masking too.
    let fetch_res = client.call(
        9,
        "page.evaluate",
        &json!({
            "page_id": page.page_id,
            "function": "async () => { const v = document.querySelector('#sec').value; const p = document.querySelector('#note').value; const b = document.getElementById('banner'); b.setAttribute('data-sec', v); b.setAttribute('data-pin', p); await fetch('/api/echo?token=' + encodeURIComponent(v), { headers: { 'X-Token': v } }); return v; }",
        }),
    );
    assert_eq!(
        fetch_res["result"]["value"],
        json!("%api_token%"),
        "{fetch_res}"
    );

    let read_res = client.call(
        11,
        "page.read",
        &json!({
            "page_id": page.page_id,
            "fields": {
                "sec": { "locator": { "kind": "css", "selector": "#banner" }, "attribute": "data-sec" },
                "pin": { "locator": { "kind": "css", "selector": "#banner" }, "attribute": "data-pin" },
            },
        }),
    );
    assert_eq!(
        read_res["result"]["values"]["sec"],
        json!("%api_token%"),
        "{read_res}"
    );
    assert_eq!(
        read_res["result"]["values"]["pin"],
        json!("%short_pin%"),
        "{read_res}"
    );

    // Live view frame STILL blanks `#sec` even with `security.redaction = false`!
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut lv_blanked = false;
    while Instant::now() < deadline {
        let frame_msg = next_live_view_frame(&mut ws, &mut ws_messages);
        let jpeg = BASE64
            .decode(frame_msg["data"].as_str().unwrap().as_bytes())
            .unwrap();
        let banner_px = sample_css_pixel(&jpeg, 200.0, 48.0, vw, vh);
        let sec_px = sample_css_pixel(&jpeg, 200.0, 248.0, vw, vh);
        if is_visible_red(banner_px) && is_blanked_charcoal(sec_px) {
            lv_blanked = true;
            break;
        }
    }
    assert!(
        lv_blanked,
        "Live view must STILL blank Secret-filled box when security.redaction=false"
    );
    let _ = ws.close(None);

    let finished = client.call(10, "run.finish", &json!({ "run_id": "redact-off" }));
    assert!(
        finished["result"]["weakened"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["key"] == json!("security.redaction") && w["value"] == json!(false)),
        "{finished}"
    );
    drop(client);

    // Client outputs contain ZERO Secret canaries!
    let client_bytes =
        serde_json::to_vec(&[eval_long, eval_short, fetch_res, read_res, finished]).unwrap();
    let ws_bytes = serde_json::to_vec(&ws_messages).unwrap();
    assert_eq!(
        canaries
            .leaks(&[
                Output::Bytes {
                    name: "client_outputs",
                    bytes: &client_bytes
                },
                Output::Bytes {
                    name: "live_view",
                    bytes: &ws_bytes
                },
            ])
            .unwrap(),
        Vec::new()
    );
    assert!(
        !String::from_utf8_lossy(&client_bytes).contains(short_secret),
        "short secret must never leak to Client"
    );

    // Kept output trace & HAR DO contain the unmasked canary because `security.redaction = false`!
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let collie = Collie::connect(ConnectOptions::default().environment(daemon_sdk_env(&env, address)))
            .await
            .unwrap();
        let view = collie.open_run(&RunId::parse("redact-off").unwrap()).unwrap();
        let trace = view.trace().await.unwrap().expect("trace copy");
        let zip_bytes = collect_stream(trace.stream()).await;
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes)).unwrap();
        let mut har_text = String::new();
        archive
            .by_name("trace.har")
            .expect("trace.har in ZIP")
            .read_to_string(&mut har_text)
            .unwrap();
        let har: Value = serde_json::from_str(&har_text).expect("valid HAR JSON");
        let entries = har["log"]["entries"].as_array().expect("HAR entries");
        let echo_entry = entries
            .iter()
            .find(|e| {
                e["request"]["url"]
                    .as_str()
                    .is_some_and(|u| u.contains("/api/echo"))
            })
            .expect("expected /api/echo entry in trace.har");
        let has_unmasked_header = echo_entry["request"]["headers"]
            .as_array()
            .is_some_and(|hs| {
                hs.iter().any(|h| {
                    h["name"]
                        .as_str()
                        .is_some_and(|n| n.eq_ignore_ascii_case("x-token"))
                        && h["value"].as_str() == Some(secret_canary.as_str())
                })
            });
        assert!(
            has_unmasked_header,
            "expected security.redaction=false to lift masking in trace.har x-token header: {echo_entry}"
        );
        // Internal loopback egress-relay credentials must never leak into trace.har.
        assert!(
            !har_text.contains("Z29vZGZldGNoOg"),
            "internal loopback egress relay proxy-authorization leaked into trace.har: {har_text}"
        );
        view.close();
        collie.close().await.unwrap();
    });

    assert!(daemon.terminate());
}

/// Capture-time masking proves headers (`session.http_credentials`,
/// `proxy.password`), DOM snapshots, and frames are masked at capture time,
/// survive Daemon restart and Secret rotation (G03.1 / `#4799`), and refuse
/// outputs with `trace_masking_unproven` when capture-time masking cannot be
/// proven (AC1, AC2, AC7, AC8).
///
/// Covers: `story:12-49`, `story:12-73`, `error:trace_masking_unproven`, `operation:run.trace`, `operation:run.timeline`, `operation:trace.step_artifact`, `setting:session.http_credentials`, `setting:proxy.password`
#[test]
fn capture_time_masking_survives_restart_and_secret_rotation_and_refuses_unproven_outputs() {
    const SECRET_ENV: &str = "GF_G031_FIELD_SECRET";
    const HTTP_PW_ENV: &str = "GF_G031_HTTP_PW";
    const PROXY_PW_ENV: &str = "GF_G031_PROXY_PW";

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let cache = browser_cache(&env).unwrap();
    let site = MaskSite::start();

    let ca = json!(proving_ground.description().ca.display().to_string());
    env.user_configuration(&format!(
        "daemon.address = \"{ANY_PORT}\"\n{}tls.trusted_cas = {{ \"statuses.test\" = [{ca}] }}\n",
        proving_ground.description().reaching()
    ));

    let proxy_addr = proving_ground.description().fixtures.proxies["residential"].clone();
    let proxy_user = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .username
        .clone();
    let proxy_pass_v1 = proving_ground
        .description()
        .fixtures
        .proxy_credentials
        .password
        .clone();

    let mut canaries = Canaries::new(env.seed());
    let field_canary_v1 = canaries.plant(SecretKind::TypedPassword).value().to_owned();
    let http_pw_v1 = canaries
        .plant(SecretKind::HttpAuthenticationPassword)
        .value()
        .to_owned();

    // Phase 1: Daemon #1 runs with v1 secrets, records masked frames, DOM
    // snapshots, HTTP auth headers, and proxied traffic, then stops cleanly.
    let (vw, vh) = {
        let mut daemon1 = Foreground::start(
            &env,
            COLLIE,
            &[
                ("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap()),
                (SECRET_ENV, &field_canary_v1),
                (HTTP_PW_ENV, &http_pw_v1),
                (PROXY_PW_ENV, &proxy_pass_v1),
            ],
        );
        let endpoint1 = daemon1.serving();
        assert!(took_a_free_port(&endpoint1), "{endpoint1:?}");
        let mut client1 = open_daemon(&env, &endpoint1);

        let mut extra = Map::new();
        extra.insert("trace".to_owned(), json!({ "keep": "always" }));
        extra.insert(
            "network".to_owned(),
            json!({ "resolve": { "mask.test": ["127.0.0.1"] } }),
        );
        extra.insert(
            "secrets".to_owned(),
            json!({
                "placeholders": {
                    "field_secret": { "reference": format!("env:{SECRET_ENV}"), "domains": ["mask.test"] }
                }
            }),
        );
        let started = client1.call(
            1,
            "run.start",
            &json!({
                "run_id": "g031-rotate",
                "settings": proving_ground_settings(&proving_ground, extra),
            }),
        );
        assert!(started.get("result").is_some(), "{started}");

        // Session 1: fill password & Secret field on local masking page.
        let p1 = opened(&client1.call(2, "run.new_page", &json!({ "run_id": "g031-rotate" })));
        let _ = client1.call(
            3,
            "page.goto",
            &json!({ "page_id": p1.page_id, "url": site.url("mask.test", "/form") }),
        );
        let vp = viewport_size(&mut client1, 4, &p1.page_id.0);
        let _ = client1.call(
            5,
            "locator.fill",
            &json!({
                "locator": { "page_id": p1.page_id, "selector": "#sec" },
                "value": "",
                "secret": "field_secret",
            }),
        );
        // Send a request carrying the Secret in an HTTP header so the captured
        // HAR proves capture-time request-header masking across restart & rotation.
        let _ = client1.call(
            13,
            "page.evaluate",
            &json!({
                "page_id": p1.page_id,
                "function": "async () => { const v = document.querySelector('#sec').value; await fetch('/api/echo', { headers: { 'X-Api-Key': v } }); }",
            }),
        );

        // Session 2: HTTPS Basic Auth with `session.http_credentials` -> builds `Authorization`.
        let s_auth = client1.call(
            6,
            "run.new_session",
            &json!({
                "run_id": "g031-rotate",
                "settings": {
                    "session": {
                        "http_credentials": [{
                            "username": "user1",
                            "password": format!("env:{HTTP_PW_ENV}"),
                            "domains": ["statuses.test"]
                        }]
                    }
                }
            }),
        );
        assert!(s_auth.get("result").is_some(), "{s_auth}");
        let p_auth = opened(&client1.call(
            7,
            "session.new_page",
            &json!({ "session_id": s_auth["result"]["session_id"] }),
        ));
        let auth_url =
            crate::page::secure(&proving_ground, "statuses.test", "/errors/401?case=g031");
        let _ = client1.call(
            8,
            "page.goto",
            &json!({ "page_id": p_auth.page_id, "url": auth_url }),
        );

        // Session 3: Authenticated proxy with `proxy.password` -> builds `Proxy-Authorization`.
        let s_proxy = client1.call(
            9,
            "run.new_session",
            &json!({
                "run_id": "g031-rotate",
                "settings": {
                    "proxy": {
                        "server": format!("http://{proxy_addr}"),
                        "username": proxy_user,
                        "password": format!("env:{PROXY_PW_ENV}"),
                    }
                }
            }),
        );
        assert!(s_proxy.get("result").is_some(), "{s_proxy}");
        let p_proxy = opened(&client1.call(
            10,
            "session.new_page",
            &json!({ "session_id": s_proxy["result"]["session_id"] }),
        ));
        let _ = client1.call(
            11,
            "page.goto",
            &json!({ "page_id": p_proxy.page_id, "url": proving_ground.url("catalog.test", "/") }),
        );

        let finished = client1.call(12, "run.finish", &json!({ "run_id": "g031-rotate" }));
        assert_eq!(
            finished["result"]["lifecycle"],
            json!("finished"),
            "{finished}"
        );
        drop(client1);
        assert!(daemon1.terminate());
        vp
    };

    // Phase 2: Restart a fresh Daemon #2 on port 0 against the SAME home with
    // ROTATED secret values (v2 != v1) and export the masked trace!
    let mut daemon2 = Foreground::start(
        &env,
        COLLIE,
        &[
            ("GOODFETCH_BROWSERS_PATH", cache.to_str().unwrap()),
            (SECRET_ENV, "rotated-field-secret-v2-xxxx"),
            (HTTP_PW_ENV, "rotated-http-pw-v2-yyyy"),
            (PROXY_PW_ENV, "rotated-proxy-pw-v2-zzzz"),
        ],
    );
    let endpoint2 = daemon2.serving();
    assert!(took_a_free_port(&endpoint2), "{endpoint2:?}");
    let DaemonEndpoint::Tcp(address2) = endpoint2 else {
        panic!("foreground Daemon listens on TCP");
    };

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (step_frame_handle, step_frame_digest, exported_zip, exported_har, dom_bytes) = runtime
        .block_on(async {
            let collie = Collie::connect(
                ConnectOptions::default().environment(daemon_sdk_env(&env, address2)),
            )
            .await
            .unwrap();
            let view = collie
                .open_run(&RunId::parse("g031-rotate").unwrap())
                .unwrap();

            let tl = view.timeline().limit(500).await.unwrap().into_inner();
            let fill_step = tl
                .steps
                .iter()
                .find(|s| {
                    s.kind == TimelineKind::Action && s.name.as_deref() == Some("locator.fill")
                })
                .expect("expected locator.fill step after restart")
                .clone();
            let fh = fill_step.frame.expect("frame handle");
            let dh = fill_step.dom_snapshot.expect("dom handle");

            let trace = view
                .trace()
                .await
                .unwrap()
                .expect("trace copy after restart");
            let frame_bytes =
                collect_stream(trace.step_artifact(fh.handle_id.clone(), fh.digest.clone())).await;
            let dom_bytes =
                collect_stream(trace.step_artifact(dh.handle_id.clone(), dh.digest.clone())).await;
            let zip_bytes = collect_stream(trace.stream()).await;

            // Verify blanked frame persisted at capture time.
            assert!(is_visible_red(sample_css_pixel(
                &frame_bytes,
                200.0,
                48.0,
                vw,
                vh
            )));
            assert!(
                is_blanked_charcoal(sample_css_pixel(&frame_bytes, 200.0, 248.0, vw, vh)),
                "Secret-filled box must stay blanked in exported frame after restart"
            );

            let mut archive = ZipArchive::new(Cursor::new(zip_bytes.clone())).unwrap();
            let mut har_text = String::new();
            archive
                .by_name("trace.har")
                .expect("trace.har in exported ZIP")
                .read_to_string(&mut har_text)
                .unwrap();

            view.close();
            collie.close().await.unwrap();
            (fh.handle_id, fh.digest, zip_bytes, har_text, dom_bytes)
        });

    // Verify both `session.http_credentials` and `proxy.password` genuinely
    // transmitted credentials over the wire to the Proving ground in Phase 1.
    let observations = proving_ground.observations().unwrap();
    let http_basic_b64 = BASE64.encode(format!("user1:{http_pw_v1}").as_bytes());
    let expected_auth = format!("Basic {http_basic_b64}");
    let requests = ReceivedRequests::of(&observations);
    assert!(
        requests
            .every()
            .filter(|req| {
                req.host.split(':').next() == Some("statuses.test")
                    && req.target == "/errors/401?case=g031"
            })
            .any(|req| {
                req.headers.iter().any(|(name, value)| {
                    name.eq_ignore_ascii_case("authorization") && value == &expected_auth
                })
            }),
        "expected statuses.test to receive Basic auth header from session.http_credentials"
    );
    let relays = observations["relays"].as_array().unwrap();
    assert!(
        relays.iter().any(|relay| {
            relay["proxy"].as_str() == Some("residential")
                && relay["target"]
                    .as_str()
                    .is_some_and(|target| target.contains("catalog.test"))
        }),
        "expected catalog.test to be relayed through authenticated `residential` proxy: {relays:?}"
    );

    // Zero leaks of v1 secrets (raw or in any encoding) across exported ZIP,
    // HAR, DOM snapshot, and every file on disk after restart & rotation!
    let dom_text = String::from_utf8_lossy(&dom_bytes);
    assert!(
        dom_text.contains("%field_secret%"),
        "expected Secret-filled field in DOM snapshot to read %field_secret%: {dom_text}"
    );
    assert!(
        exported_har.contains("%field_secret%"),
        "expected X-Api-Key request header in exported HAR to read %field_secret%: {exported_har}"
    );
    let proxy_basic_b64 = BASE64.encode(format!("{proxy_user}:{proxy_pass_v1}").as_bytes());
    assert!(
        !exported_har.contains(&http_basic_b64),
        "base64 HTTP Basic auth credentials leaked in HAR"
    );
    assert!(
        !exported_har.contains(&proxy_basic_b64),
        "base64 proxy Basic auth credentials leaked in HAR"
    );
    assert!(
        !exported_har.contains(&proxy_pass_v1),
        "proxy password leaked in HAR"
    );
    let home_files = paths_but(env.folder(), &chrome_for_testing_files(&cache));
    let mut outputs = vec![
        Output::Bytes {
            name: "exported_zip",
            bytes: &exported_zip,
        },
        Output::Bytes {
            name: "exported_har",
            bytes: exported_har.as_bytes(),
        },
        Output::Bytes {
            name: "dom_snapshot",
            bytes: &dom_bytes,
        },
    ];
    outputs.extend(home_files.iter().map(|p| Output::Path(p)));
    assert_eq!(canaries.leaks(&outputs).unwrap(), Vec::new());

    // Phase 3: Tamper capture-time proof and verify fail-closed refusal
    // (`trace_masking_unproven`) across `run.timeline`, `trace.step_artifact`,
    // and `run.trace`.
    let mut client2 = open_daemon(&env, &endpoint2);
    let seg_path = HomeLayout::of(env.home())
        .run_folder("g031-rotate")
        .join("trace/segment-000001.jsonl");
    let orig_seg = std::fs::read_to_string(&seg_path).unwrap();
    let tampered_lines: Vec<String> = orig_seg
        .lines()
        .enumerate()
        .map(|(idx, line)| {
            if idx == 0 {
                let mut val: Value = serde_json::from_str(line).unwrap();
                val.as_object_mut().unwrap().remove("masking_scope");
                serde_json::to_string(&val).unwrap()
            } else {
                line.to_owned()
            }
        })
        .collect();
    std::fs::write(&seg_path, format!("{}\n", tampered_lines.join("\n"))).unwrap();

    let refused_tl = client2.call(
        20,
        "run.timeline",
        &json!({ "run_id": "g031-rotate", "limit": 100 }),
    );
    assert_eq!(
        refused_tl["error"]["data"]["code"],
        json!("trace_masking_unproven"),
        "{refused_tl}"
    );
    let refused_art = client2.call(
        21,
        "trace.step_artifact",
        &json!({
            "run_id": "g031-rotate",
            "handle_id": step_frame_handle,
            "digest": step_frame_digest,
        }),
    );
    assert_eq!(
        refused_art["error"]["data"]["code"],
        json!("trace_masking_unproven"),
        "{refused_art}"
    );
    let refused_trace = client2.call(22, "run.trace", &json!({ "run_id": "g031-rotate" }));
    assert_eq!(
        refused_trace["error"]["data"]["code"],
        json!("trace_masking_unproven"),
        "{refused_trace}"
    );

    // Restore segment, then strip `trace_meta.masking_scope` in SQLite -> still refused!
    std::fs::write(&seg_path, &orig_seg).unwrap();
    let run_db = Connection::open(HomeLayout::of(env.home()).run_file("g031-rotate")).unwrap();
    run_db
        .execute(
            "UPDATE trace_meta SET masking_scope = NULL WHERE id = 1",
            [],
        )
        .unwrap();
    drop(run_db);
    let refused_meta = client2.call(23, "run.trace", &json!({ "run_id": "g031-rotate" }));
    assert_eq!(
        refused_meta["error"]["data"]["code"],
        json!("trace_masking_unproven"),
        "{refused_meta}"
    );

    // Tampering `trace_meta.masking_scope` to `'redaction_off'` on a Run that
    // never weakened `security.redaction` is ALSO refused!
    let run_db = Connection::open(HomeLayout::of(env.home()).run_file("g031-rotate")).unwrap();
    run_db
        .execute(
            "UPDATE trace_meta SET masking_scope = 'redaction_off' WHERE id = 1",
            [],
        )
        .unwrap();
    drop(run_db);
    let refused_contradiction =
        client2.call(24, "run.timeline", &json!({ "run_id": "g031-rotate" }));
    assert_eq!(
        refused_contradiction["error"]["data"]["code"],
        json!("trace_masking_unproven"),
        "{refused_contradiction}"
    );

    drop(client2);
    assert!(daemon2.terminate());
}
