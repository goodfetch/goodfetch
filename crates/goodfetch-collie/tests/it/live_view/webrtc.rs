//! End-to-end Live view WebRTC VP8 streaming and JPEG fallback tests on
//! Collie's built executable (`CARGO_BIN_EXE_goodfetch-collie`), each test
//! with its own Goodfetch home and Daemon on port 0 (ADRs 0031, 0043, 0059,
//! 0127, 0130; issues #311, #374, #999).
#![expect(
    clippy::disallowed_methods,
    clippy::disallowed_types,
    reason = "integration tests drive an independent remote str0m viewer and UDP socket outside the engine (ADR 0060)"
)]

use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::Arc;
use std::time::{Duration, Instant};

use data_encoding::BASE64;
use goodfetch_live_view::parse_vp8_keyframe_dimensions;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_client::DaemonClient;
use goodfetch_test_support::{DaemonEndpoint, ProvingGround, TestEnv, browser_cache};
use serde_json::{Value, json};
use str0m::change::SdpAnswer;
use str0m::format::Codec;
use str0m::media::{Direction, MediaKind};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, Input, Output, RtcConfig};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

use crate::daemon_run::{ANY_PORT, Foreground, opened, token};

const COLLIE: &str = env!("CARGO_BIN_EXE_goodfetch-collie");
const RUN: &str = "webrtc-watched";
const MESSAGE_DEADLINE: Duration = Duration::from_secs(60);
const PROVING_GROUND_SEED: u64 = 999;

struct WatchedDaemon {
    daemon: Foreground,
    address: SocketAddr,
    client: DaemonClient,
    session: Value,
    page: Value,
}

impl WatchedDaemon {
    fn start(env: &TestEnv, extra_settings: &str) -> Self {
        env.user_configuration(&format!(
            "daemon.address = \"{ANY_PORT}\"\n{extra_settings}"
        ));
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
        let started = client.call(1, "run.start", &json!({ "run_id": RUN }));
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

    fn animate(&mut self) {
        let animated = self.client.call(
            3,
            "page.evaluate",
            &json!({
                "page_id": self.page,
                "function": "() => { let n = 0; const step = () => { n += 1; document.documentElement.style.background = `hsl(${(n * 7) % 360} 80% 50%)`; requestAnimationFrame(step); }; requestAnimationFrame(step); }",
            }),
        );
        assert!(animated.get("result").is_some(), "{animated}");
    }

    fn stop(mut self) -> bool {
        let _ = self.client.call(9, "run.finish", &json!({ "run_id": RUN }));
        drop(self.client);
        self.daemon.terminate()
    }
}

fn open_channel(
    env: &TestEnv,
    watched: &WatchedDaemon,
    width: u32,
    height: u32,
) -> WebSocket<TcpStream> {
    let request = tungstenite::http::Request::builder()
        .uri(format!("ws://{}{CHANNEL_PATH}", watched.address))
        .header("Host", watched.address.to_string())
        .header("Origin", format!("http://{}", watched.address))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .unwrap();
    let stream = TcpStream::connect(watched.address).unwrap();
    stream.set_read_timeout(Some(MESSAGE_DEADLINE)).unwrap();
    let (mut socket, _) = tungstenite::client(request, stream).unwrap();
    let open = json!({
        "kind": "open",
        "token": token(env),
        "session": watched.session,
        "screen": { "width": width, "height": height, "device_pixel_ratio": 1.0 },
    });
    socket.send(Message::text(open.to_string())).unwrap();
    socket
}

fn read_json(socket: &mut WebSocket<TcpStream>) -> Value {
    loop {
        match socket.read().expect("WebSocket unexpectedly closed") {
            Message::Text(text) => return serde_json::from_str(&text).unwrap(),
            Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
            other => panic!("unexpected WebSocket frame: {other:?}"),
        }
    }
}

fn wait_for_kind(socket: &mut WebSocket<TcpStream>, expected: &str) -> Value {
    loop {
        let msg = read_json(socket);
        assert_ne!(
            msg["kind"],
            json!("error"),
            "viewer must never see a channel error: {msg}"
        );
        if msg["kind"] == json!(expected) {
            return msg;
        }
    }
}

/// Runs a real remote `str0m` WebRTC viewer against `socket`, returning the
/// `(width, height)` parsed from the first received RFC 6386 VP8 keyframe.
fn negotiate_and_receive_vp8(socket: &mut WebSocket<TcpStream>) -> (u16, u16) {
    let udp = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    let viewer_addr = udp.local_addr().unwrap();

    let mut rtc = RtcConfig::new()
        .clear_codecs()
        .enable_vp8(true)
        .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
        .build(Instant::now());
    rtc.add_local_candidate(Candidate::host(viewer_addr, "udp").unwrap());

    let mut changes = rtc.sdp_api();
    let _mid = changes.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, pending) = changes.apply().unwrap();

    socket
        .send(Message::text(
            json!({
                "kind": "signal",
                "signal": {
                    "step": "offer",
                    "sdp": offer.to_sdp_string(),
                }
            })
            .to_string(),
        ))
        .unwrap();

    let signal_msg = wait_for_kind(socket, "signal");
    assert_eq!(
        signal_msg["signal"]["step"],
        json!("answer"),
        "{signal_msg}"
    );
    let answer_sdp = signal_msg["signal"]["sdp"].as_str().unwrap();
    let answer = SdpAnswer::from_sdp_string(answer_sdp).unwrap();
    rtc.sdp_api().accept_answer(pending, answer).unwrap();

    let mut buf = vec![0_u8; 65_536];
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let next_timeout = loop {
            match rtc.poll_output().unwrap() {
                Output::Timeout(at) => break at,
                Output::Transmit(tx) => {
                    udp.send_to(&tx.contents, tx.destination).unwrap();
                }
                Output::Event(Event::MediaData(data)) => {
                    assert_eq!(
                        data.params.spec().codec,
                        Codec::Vp8,
                        "Live view WebRTC video must use VP8 (ADR 0130)"
                    );
                    if let Some(dims) = parse_vp8_keyframe_dimensions(&data.data) {
                        return dims;
                    }
                }
                Output::Event(_) => {}
            }
        };
        let now = Instant::now();
        assert!(
            now < deadline,
            "timed out waiting for VP8 keyframe from Collie Daemon"
        );
        let wait = next_timeout
            .min(deadline)
            .saturating_duration_since(now)
            .clamp(Duration::from_millis(1), Duration::from_millis(100));
        udp.set_read_timeout(Some(wait)).unwrap();
        match udp.recv_from(&mut buf) {
            Ok((len, src)) => {
                let rx = Receive::new(Protocol::Udp, src, viewer_addr, &buf[..len]).unwrap();
                rtc.handle_input(Input::Receive(Instant::now(), rx))
                    .unwrap();
            }
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                rtc.handle_input(Input::Timeout(Instant::now())).unwrap();
            }
            Err(err) => panic!("viewer UDP recv failed: {err}"),
        }
    }
}

/// A remote viewer negotiating WebRTC over Collie Daemon's `/live-view`
/// channel receives genuine RFC 6386 VP8 video matching the screencast.
///
/// Covers: `story:12-39`
#[test]
fn remote_viewer_receives_vp8_video_from_collie_daemon() {
    let env = TestEnv::new();
    let mut watched = WatchedDaemon::start(&env, "");
    watched.animate();

    let mut channel = open_channel(&env, &watched, 640, 480);
    let opened = wait_for_kind(&mut channel, "opened");
    assert_eq!(opened["tier"], json!("screencast"));
    let _tabs = wait_for_kind(&mut channel, "tabs");

    let (width, height) = negotiate_and_receive_vp8(&mut channel);
    assert!(
        width > 0 && width <= 640 && height > 0 && height <= 480,
        "expected VP8 keyframe dimensions within 640x480, got {width}x{height}"
    );

    drop(channel);
    assert!(watched.stop(), "Collie Daemon must exit cleanly");
}

/// With WebRTC refused from the viewer's side (a refused ICE exchange where
/// the viewer advertises an unreachable candidate and never answers ICE
/// checks), the driver falls back to JPEG frames over the channel and the
/// viewer sees the page with zero error messages.
///
/// Covers: `story:12-39`
#[test]
fn refused_webrtc_ice_exchange_falls_back_to_jpeg_frames_without_error() {
    let env = TestEnv::new();
    // Derived `live_view_webrtc_connect_timeout` scales from `timeout.hello`
    // (ADR 0059), keeping ICE refusal fallback snappy in tests.
    let mut watched = WatchedDaemon::start(&env, "timeout.hello = 1000\n");
    watched.animate();

    let mut channel = open_channel(&env, &watched, 640, 480);
    let _opened = wait_for_kind(&mut channel, "opened");
    let _tabs = wait_for_kind(&mut channel, "tabs");

    // Build a valid VP8 offer pointing at an unreachable UDP port (discard
    // port 9) and never respond to ICE checks.
    let mut viewer_rtc = RtcConfig::new()
        .clear_codecs()
        .enable_vp8(true)
        .set_crypto_provider(Arc::new(str0m::crypto::from_feature_flags()))
        .build(Instant::now());
    viewer_rtc.add_local_candidate(
        Candidate::host(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9), "udp").unwrap(),
    );
    let mut changes = viewer_rtc.sdp_api();
    let _mid = changes.add_media(MediaKind::Video, Direction::RecvOnly, None, None, None);
    let (offer, _pending) = changes.apply().unwrap();

    channel
        .send(Message::text(
            json!({
                "kind": "signal",
                "signal": {
                    "step": "offer",
                    "sdp": offer.to_sdp_string(),
                }
            })
            .to_string(),
        ))
        .unwrap();

    let answer = wait_for_kind(&mut channel, "signal");
    assert_eq!(answer["signal"]["step"], json!("answer"), "{answer}");

    // Wait for JPEG fallback frame after the refused ICE exchange times out;
    // `wait_for_kind` asserts zero `error` messages arrive.
    let frame_one = wait_for_kind(&mut channel, "frame");
    let jpeg_one = BASE64
        .decode(frame_one["data"].as_str().unwrap().as_bytes())
        .expect("fallback frame must be valid base64");
    assert!(
        jpeg_one.starts_with(&[0xff, 0xd8]),
        "fallback frame must carry a JPEG SOI header"
    );

    // Acknowledge frame 1 and verify live JPEG frames continue flowing.
    channel
        .send(Message::text(
            json!({ "kind": "acknowledge", "frame": frame_one["frame"] }).to_string(),
        ))
        .unwrap();
    let frame_two = wait_for_kind(&mut channel, "frame");
    assert!(
        frame_two["frame"].as_u64().unwrap() > frame_one["frame"].as_u64().unwrap(),
        "expected newer JPEG frame after acknowledge"
    );

    drop(channel);
    assert!(watched.stop(), "Collie Daemon must exit cleanly");
}

/// With `live_view.webrtc.ice_servers` empty (the default), WebRTC uses host
/// candidates only and makes zero external connections, relays, DNS queries,
/// or UDP datagrams to Proving ground's connection-recording fixture (#311).
///
/// Covers: `story:12-39`, `setting:live_view.webrtc.ice_servers`
#[test]
fn empty_ice_servers_makes_zero_external_connections_recorded_by_proving_ground() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, PROVING_GROUND_SEED).unwrap();
    let udp_fixture: SocketAddr = proving_ground.description().fixtures.udp.parse().unwrap();

    // Control probe proving Proving ground's UDP connection recorder is live
    // before Collie runs.
    let probe = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
    probe.send_to(b"control-probe", udp_fixture).unwrap();
    let control_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let obs = proving_ground.observations().unwrap();
        if obs["udp_datagrams"].as_array().unwrap().len() == 1 {
            break;
        }
        assert!(
            Instant::now() < control_deadline,
            "control UDP probe was not recorded by Proving ground"
        );
        std::thread::sleep(Duration::from_millis(25));
    }

    let mut watched = WatchedDaemon::start(&env, "live_view.webrtc.ice_servers = []\n");
    watched.animate();

    let mut channel = open_channel(&env, &watched, 480, 360);
    let _opened = wait_for_kind(&mut channel, "opened");
    let _tabs = wait_for_kind(&mut channel, "tabs");

    let (width, height) = negotiate_and_receive_vp8(&mut channel);
    assert!(width > 0 && height > 0);

    drop(channel);
    assert!(watched.stop(), "Collie Daemon must exit cleanly");

    let observations = proving_ground.observations().unwrap();
    let non_control_connections: Vec<&Value> = observations["connections"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|connection| connection["listener"] != json!("site"))
        .collect();
    assert!(
        non_control_connections.is_empty(),
        "empty ice_servers must open zero non-control TCP connections: {non_control_connections:?}"
    );
    assert_eq!(
        observations["udp_datagrams"].as_array().unwrap().len(),
        1,
        "empty ice_servers must emit zero UDP datagrams beyond the test control probe: {}",
        observations["udp_datagrams"]
    );
    assert!(
        observations["dns_queries"].as_array().unwrap().is_empty(),
        "empty ice_servers must trigger zero DNS queries: {}",
        observations["dns_queries"]
    );
    assert!(
        observations["relays"].as_array().unwrap().is_empty(),
        "empty ice_servers must open zero proxy relays: {}",
        observations["relays"]
    );

    // Positive control: configuring `live_view.webrtc.ice_servers` with the
    // Proving ground's UDP fixture causes Collie's WebRTC peer to emit a STUN
    // Binding request that Proving ground records, proving the fixture catches
    // ICE traffic whenever `ice_servers` is non-empty.
    let configured_env = TestEnv::new();
    let mut configured = WatchedDaemon::start(
        &configured_env,
        &format!(
            "timeout.hello = 1000\nlive_view.webrtc.ice_servers = [{{ urls = [\"stun:{udp_fixture}\"] }}]\n"
        ),
    );
    configured.animate();
    let mut configured_channel = open_channel(&configured_env, &configured, 480, 360);
    let _opened = wait_for_kind(&mut configured_channel, "opened");
    let _tabs = wait_for_kind(&mut configured_channel, "tabs");
    let (cw, ch) = negotiate_and_receive_vp8(&mut configured_channel);
    assert!(cw > 0 && ch > 0);
    drop(configured_channel);
    assert!(configured.stop(), "Collie Daemon must exit cleanly");

    let configured_observations = proving_ground.observations().unwrap();
    assert!(
        configured_observations["udp_datagrams"]
            .as_array()
            .unwrap()
            .len()
            >= 2,
        "configured stun server must be contacted and recorded by Proving ground: {}",
        configured_observations["udp_datagrams"]
    );
}
