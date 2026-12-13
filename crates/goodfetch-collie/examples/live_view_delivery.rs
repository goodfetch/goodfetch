//! On-demand end-to-end Live view capture, encode, and frame delivery latency
//! benchmark (Spec #4662 / ticket #4701).
//!
//! Starts a real foreground `goodfetch-collie daemon run` with pinned Chrome
//! for Testing, opens a headless Session and animated page, connects a real
//! WebSocket viewer at `/live-view`, and measures:
//! 1. `time_to_first_frame_ms`: from viewer `open` message to the first valid
//!    JPEG frame delivered over WebSocket (validating SOF dimensions).
//! 2. `inter_frame_delivery_ms`: end-to-end latency from viewer `acknowledge`
//!    to the next captured, JPEG-encoded, base64-framed, and delivered frame.
//! 3. `frame_jpeg_bytes`: decoded JPEG frame payload size distribution and
//!    sustained delivery frame rate (`delivered_fps`).
//!
//! Kept as an `[[example]]` rather than a `[[bench]]` so `xtask perf` never
//! runs live Chromium screencasts under Valgrind and fast PR merge gates stay
//! fast.
#![expect(
    clippy::cast_precision_loss,
    clippy::disallowed_methods,
    clippy::disallowed_types,
    clippy::print_stdout,
    reason = "on-demand live-view benchmark drives a real foreground Daemon and WebSocket viewer with wall-clock timing and prints JSON summary to stdout (ADR 0071)"
)]

#[path = "support/collie_bench.rs"]
mod collie_bench;

use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use collie_bench::{resolve_collie_binary, summarize_unit};
use data_encoding::BASE64;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{DaemonEndpoint, Foreground, TestEnv, browser_cache};
use serde_json::{Value, json};
use tungstenite::handshake::client::generate_key;
use tungstenite::{Message, WebSocket};

const RUN_ID: &str = "live-view-delivery-bench";
const MESSAGE_DEADLINE: Duration = Duration::from_secs(60);
const DEFAULT_FRAMES: usize = 60;
const DEFAULT_WARMUP: usize = 5;

struct Config {
    frames: usize,
    warmup: usize,
    width: u32,
    height: u32,
    bin: Option<PathBuf>,
}

fn parse_args() -> Config {
    let mut frames = DEFAULT_FRAMES;
    let mut warmup = DEFAULT_WARMUP;
    let mut width = 640;
    let mut height = 480;
    let mut bin = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => {
                frames = 8;
                warmup = 2;
            }
            "--frames" => {
                let raw = args.next().expect("--frames requires an integer value");
                frames = raw.parse().expect("--frames must be a positive integer");
            }
            "--warmup" => {
                let raw = args.next().expect("--warmup requires an integer value");
                warmup = raw
                    .parse()
                    .expect("--warmup must be a non-negative integer");
            }
            "--width" => {
                let raw = args.next().expect("--width requires an integer value");
                width = raw.parse().expect("--width must be a positive integer");
            }
            "--height" => {
                let raw = args.next().expect("--height requires an integer value");
                height = raw.parse().expect("--height must be a positive integer");
            }
            "--bin" => {
                let raw = args.next().expect("--bin requires a path");
                bin = Some(PathBuf::from(raw));
            }
            other => panic!("unknown argument: {other}"),
        }
    }
    assert!(frames > 0, "--frames must be > 0");
    assert!(width > 0 && height > 0, "screen dimensions must be > 0");
    Config {
        frames,
        warmup,
        width,
        height,
        bin,
    }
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
        .expect("invariant: valid WebSocket request");
    let stream = TcpStream::connect(address).expect("invariant: Daemon TCP listener accepts");
    stream
        .set_read_timeout(Some(MESSAGE_DEADLINE))
        .expect("invariant: TCP read timeout sets");
    let (socket, _) =
        tungstenite::client(request, stream).expect("invariant: Live view WebSocket upgrades");
    socket
}

fn next_message(socket: &mut WebSocket<TcpStream>) -> Value {
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => {
                return serde_json::from_str(&text)
                    .expect("invariant: Live view message is valid JSON");
            }
            Ok(Message::Close(frame)) => panic!("Live view channel closed unexpectedly: {frame:?}"),
            Ok(_) => {}
            Err(error) => panic!("Live view channel read failed: {error}"),
        }
    }
}

fn next_frame(socket: &mut WebSocket<TcpStream>) -> Value {
    loop {
        let msg = next_message(socket);
        if msg["kind"] == json!("frame") {
            return msg;
        }
    }
}

fn acknowledge(socket: &mut WebSocket<TcpStream>, frame: &Value) {
    let ack = json!({ "kind": "acknowledge", "frame": frame["frame"] });
    socket
        .send(Message::text(ack.to_string()))
        .expect("invariant: Live view acknowledge sends");
}

fn decode_jpeg_meta(data: &Value) -> (usize, u32, u32) {
    let encoded = data
        .as_str()
        .expect("invariant: frame data is base64 string");
    let bytes = BASE64
        .decode(encoded.as_bytes())
        .expect("invariant: frame data is valid base64");
    let mut at = 2;
    while at + 9 < bytes.len() {
        assert_eq!(bytes[at], 0xFF, "JPEG marker must start with 0xFF");
        let marker = bytes[at + 1];
        let length = usize::from(u16::from_be_bytes([bytes[at + 2], bytes[at + 3]]));
        if matches!(marker, 0xC0..=0xC3) {
            let height = u16::from_be_bytes([bytes[at + 5], bytes[at + 6]]);
            let width = u16::from_be_bytes([bytes[at + 7], bytes[at + 8]]);
            return (bytes.len(), u32::from(width), u32::from(height));
        }
        at += 2 + length;
    }
    panic!("delivered Live view frame contains no JPEG start-of-frame marker");
}

fn measure_live_stream(
    address: SocketAddr,
    token: &str,
    session_id: &Value,
    config: &Config,
) -> Value {
    let mut socket = handshake(address);
    let open_started = Instant::now();
    let open = json!({
        "kind": "open",
        "token": token,
        "session": session_id,
        "screen": {
            "width": config.width,
            "height": config.height,
            "device_pixel_ratio": 1.0,
        }
    });
    socket
        .send(Message::text(open.to_string()))
        .expect("invariant: Live view open sends");
    let opened = next_message(&mut socket);
    assert_eq!(
        opened["kind"],
        json!("opened"),
        "unexpected open reply: {opened}"
    );
    let tier = opened["tier"].as_str().unwrap_or("unknown").to_owned();

    let first_frame = next_frame(&mut socket);
    let time_to_first_frame_ms = open_started.elapsed().as_secs_f64() * 1_000.0;
    let (first_bytes, frame_width, frame_height) = decode_jpeg_meta(&first_frame["data"]);
    assert!(
        frame_width <= config.width && frame_height <= config.height,
        "first frame {frame_width}x{frame_height} exceeded screen {}x{}",
        config.width,
        config.height
    );
    let mut current = first_frame;
    for _ in 0..config.warmup {
        acknowledge(&mut socket, &current);
        current = next_frame(&mut socket);
    }

    let mut delivery_ms = Vec::with_capacity(config.frames);
    let mut payload_bytes = Vec::with_capacity(config.frames);
    let mut first_seq = current["frame"].as_u64().unwrap_or(0);
    let mut last_seq = first_seq;
    let stream_started = Instant::now();

    for idx in 0..config.frames {
        let t_ack = Instant::now();
        acknowledge(&mut socket, &current);
        let frame = next_frame(&mut socket);
        delivery_ms.push(t_ack.elapsed().as_secs_f64() * 1_000.0);

        let (bytes, w, h) = decode_jpeg_meta(&frame["data"]);
        assert!(
            w <= config.width && h <= config.height,
            "frame {idx} ({w}x{h}) exceeded screen {}x{}",
            config.width,
            config.height
        );
        payload_bytes.push(bytes as f64);
        let seq = frame["frame"].as_u64().unwrap_or(0);
        if idx == 0 {
            first_seq = seq;
        }
        last_seq = seq;
        current = frame;
    }
    let stream_elapsed_s = stream_started.elapsed().as_secs_f64().max(1e-9);
    let delivered_fps = (config.frames as f64) / stream_elapsed_s;
    let _ = socket.close(None);

    json!({
        "benchmark": "live-view-delivery",
        "tier": tier,
        "screen": { "width": config.width, "height": config.height },
        "observed_frame_dimensions": { "width": frame_width, "height": frame_height },
        "first_frame_bytes": first_bytes,
        "time_to_first_frame_ms": time_to_first_frame_ms,
        "warmup_frames": config.warmup,
        "measured_frames": config.frames,
        "frame_seq_span": last_seq.saturating_sub(first_seq),
        "delivered_fps": delivered_fps,
        "inter_frame_delivery": summarize_unit(delivery_ms, "ms"),
        "frame_jpeg_payload": summarize_unit(payload_bytes, "bytes"),
    })
}

fn main() {
    let config = parse_args();
    let bin = resolve_collie_binary(config.bin.clone());
    let bin_str = bin
        .to_str()
        .expect("invariant: Collie executable path is valid UTF-8");

    let env = TestEnv::new();
    env.user_configuration("daemon.address = \"127.0.0.1:0\"\n");
    let cache = browser_cache(&env)
        .expect("pinned Chrome for Testing must be installed in the Browser cache");
    let cache_str = cache
        .to_str()
        .expect("invariant: Browser cache path is valid UTF-8");

    let mut daemon = Foreground::start(&env, bin_str, &[("GOODFETCH_BROWSERS_PATH", cache_str)]);
    let endpoint = daemon.serving();
    let DaemonEndpoint::Tcp(address) = endpoint else {
        panic!("foreground Daemon must listen on TCP");
    };
    let token = std::fs::read_to_string(HomeLayout::of(env.home()).daemon_file(DaemonFile::Token))
        .expect("invariant: Daemon writes token file");

    let mut client =
        DaemonClient::opened(&endpoint, &Hello::needing(Product::Collie).token(&token));
    let started = client.call(1, "run.start", &json!({ "run_id": RUN_ID }));
    assert!(
        started.get("result").is_some(),
        "run.start failed: {started}"
    );
    let page_reply = client.call(2, "run.new_page", &json!({ "run_id": RUN_ID }));
    let session_id = page_reply["result"]["session_id"].clone();
    let page_id = page_reply["result"]["page_id"].clone();
    assert!(session_id.is_string(), "run.new_page failed: {page_reply}");

    let animated = client.call(
        3,
        "page.evaluate",
        &json!({
            "page_id": page_id,
            "function": r"() => {
                document.body.style.margin = '0';
                const box = document.createElement('div');
                box.id = 'frame-counter';
                box.style.cssText = 'font: 700 48px monospace; padding: 32px; color: #fff;';
                document.body.appendChild(box);
                let n = 0;
                const step = () => {
                    n += 1;
                    document.documentElement.style.background = `hsl(${(n * 7) % 360} 75% 45%)`;
                    box.textContent = `FRAME ${n}`;
                    requestAnimationFrame(step);
                };
                requestAnimationFrame(step);
            }",
        }),
    );
    assert!(
        animated.get("result").is_some(),
        "page animation setup failed: {animated}"
    );

    let report = measure_live_stream(address, &token, &session_id, &config);

    let _ = client.call(9, "run.finish", &json!({ "run_id": RUN_ID }));
    drop(client);
    assert!(daemon.terminate(), "foreground Daemon did not exit 0");

    println!(
        "{}",
        serde_json::to_string_pretty(&report).expect("invariant: JSON report serializes")
    );
}
