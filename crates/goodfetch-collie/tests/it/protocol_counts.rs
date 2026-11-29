//! Counted protocol scenarios for Collie's Rust SDK, CLI and MCP surfaces
//! against the real `goodfetch-collie` binary (ADR 0071; issue 1415).
//!
//! Each surface snapshots its *connect and close* and *drive a page* scenarios:
//! requests sent, answers and events received, and their UTF-8 byte lengths
//! after the shared snapshot redactions (`snapshot-filters.json`, ADR 0062).
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests spawn Collie, run a local wire-counting tap and read daemon files"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test runs a local Unix-socket wire-counting tap across two async tasks"
)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_collie::{Collie, ConnectOptions, EngineChoice};
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_protocol::page::{Asked, FormatsRequest};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::HOME_VARIABLE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    ProvingGround, SnapshotValues, StrictStdout, TestEnv, browser_cache_in_home, cli,
    real_time_runtime, redact,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio_util::task::TaskTracker;

use crate::COLLIE;
use crate::daemon::StopsTheDaemon;

/// Seed for the Proving ground serving the counted page-drive scenarios.
const SEED: u64 = 1415;

/// The catalog product page driven by the counted *drive a page* scenarios.
const TASK: &str = "catalog/2";

/// One recorded wire frame's summary: direction, JSON-RPC kind, method and
/// UTF-8 byte length after the shared snapshot redactions.
#[derive(Clone, Debug)]
struct WireFrame {
    direction: &'static str,
    kind: &'static str,
    method: String,
    bytes: usize,
}

fn url_authority(url: &str) -> &str {
    url.split_once("://")
        .map_or(url, |(_, rest)| rest.split('/').next().unwrap_or(rest))
}

/// Normalizes dynamic runtime-only integers (`browser_time`) on top of the
/// shared `snapshot-filters.json` redactions so real-binary protocol byte
/// counts stay deterministic across runs.
fn redact_wire_line(line: &str, values: &SnapshotValues) -> String {
    let base = redact(line, values);
    let mut out = String::with_capacity(base.len());
    let mut rest = base.as_str();
    while let Some(pos) = rest.find("\"browser_time\":") {
        let prefix_end = pos + "\"browser_time\":".len();
        out.push_str(&rest[..prefix_end]);
        let after = &rest[prefix_end..];
        let trimmed = after.trim_start_matches(' ');
        let spaces = after.len() - trimmed.len();
        out.push_str(&after[..spaces]);
        let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
        if digits > 0 {
            out.push_str("[MS]");
            rest = &trimmed[digits..];
        } else {
            rest = trimmed;
        }
    }
    out.push_str(rest);
    out
}

/// Parses one JSON-RPC line and appends its counted [`WireFrame`].
fn parse_wire_frame(
    direction: &'static str,
    line: &str,
    values: &SnapshotValues,
) -> Option<WireFrame> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let message = serde_json::from_str::<Value>(trimmed).ok()?;
    let method = message["method"].as_str().unwrap_or_default().to_owned();
    let kind = match (method.is_empty(), message.get("id").is_some()) {
        (false, true) => "request",
        (false, false) => "notification",
        (true, _) if message.get("error").is_some() => "error",
        (true, _) => "response",
    };
    let bytes = redact_wire_line(trimmed, values).len();
    Some(WireFrame {
        direction,
        kind,
        method,
        bytes,
    })
}

fn record_jsonrpc_line(
    frames: &Mutex<Vec<WireFrame>>,
    direction: &'static str,
    line: &str,
    values: &SnapshotValues,
) {
    if let Some(frame) = parse_wire_frame(direction, line, values) {
        frames.lock().unwrap().push(frame);
    }
}

/// Formats recorded [`WireFrame`]s into the canonical per-surface snapshot form:
/// grouped by `(direction, kind, method)` in first-seen order, plus totals.
fn format_frames(frames: &[WireFrame]) -> String {
    let mut grouped: Vec<(String, usize, usize)> = Vec::new();
    let mut sent_requests = 0usize;
    let mut received_answers = 0usize;
    let mut received_events = 0usize;
    let mut sent_bytes = 0usize;
    let mut received_bytes = 0usize;

    for frame in frames {
        if frame.direction == "sent" {
            sent_bytes += frame.bytes;
            if frame.kind == "request" || frame.kind == "notification" {
                sent_requests += 1;
            }
        } else {
            received_bytes += frame.bytes;
            if frame.kind == "response" || frame.kind == "error" {
                received_answers += 1;
            } else if frame.kind == "notification" {
                received_events += 1;
            }
        }
        let key = if frame.method.is_empty() {
            format!("{} {}", frame.direction, frame.kind)
        } else {
            format!("{} {} {}", frame.direction, frame.kind, frame.method)
        };
        match grouped.iter_mut().find(|(seen, ..)| *seen == key) {
            Some((_, count, total)) => {
                *count += 1;
                *total += frame.bytes;
            }
            None => grouped.push((key, 1, frame.bytes)),
        }
    }

    let mut out = String::new();
    for (key, count, bytes) in grouped {
        let _ = writeln!(out, "{count} x {key}, {bytes} bytes");
    }
    let _ = writeln!(
        out,
        "totals: sent_requests={sent_requests} received_answers={received_answers} received_events={received_events} sent_bytes={sent_bytes} received_bytes={received_bytes}"
    );
    out
}

/// Parses `goodfetch::cli::wire: message ...` trace records from CLI stderr
/// into the canonical snapshot format (matching Foxhound's `crawl_commands`).
fn cli_wire_counts(stderr: &str) -> String {
    let mut counted: Vec<(String, usize, usize)> = Vec::new();
    for line in stderr.lines() {
        let Some((_, record)) = line.split_once("goodfetch::cli::wire: message ") else {
            continue;
        };
        let field = |name: &str| {
            record
                .split(' ')
                .find_map(|pair| pair.strip_prefix(&format!("{name}=")))
                .unwrap_or_default()
                .trim_matches('"')
                .to_owned()
        };
        let direction = field("direction");
        let kind = field("kind");
        let method = field("method");
        let key = if method.is_empty() {
            format!("{direction} {kind}")
        } else {
            format!("{direction} {kind} {method}")
        };
        let bytes: usize = field("bytes")
            .parse()
            .expect("a wire record names its bytes");
        match counted.iter_mut().find(|(seen, ..)| *seen == key) {
            Some((_, count, total)) => {
                *count += 1;
                *total += bytes;
            }
            None => counted.push((key, 1, bytes)),
        }
    }
    counted
        .iter()
        .fold(String::new(), |mut text, (key, count, bytes)| {
            let _ = writeln!(text, "{count} x {key}, {bytes} bytes");
            text
        })
}

/// Normalizes dynamic response bytes on CLI commands whose engine reply carries
/// wall-clock timing (`run finish` `browser_time`) so the snapshot stays exact.
fn cli_counts_without_timing_response_bytes(stderr: &str) -> String {
    cli_wire_counts(stderr)
        .lines()
        .map(|line| {
            if line.contains("received response, ") {
                let (head, _) = line.rsplit_once(", ").unwrap();
                format!("{head}\n")
            } else {
                format!("{line}\n")
            }
        })
        .collect()
}

/// Prepares a test environment with a Proving ground configured for
/// deterministic page navigation. Callers guard Daemon teardown with
/// `StopsTheDaemon::of(&env, COLLIE)`.
fn setup_daemon_and_proving_ground() -> (TestEnv, ProvingGround, String) {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let config = format!(
        "daemon.idle_timeout = 60000\n{}",
        proving_ground.description().reaching()
    );
    env.user_configuration(&config);
    let url = proving_ground.start_url(TASK).unwrap();
    (env, proving_ground, url)
}

/// Reads the real Daemon's runtime file and returns a proxy Goodfetch home
/// whose runtime file points at a local counting tap forwarding to the real
/// Daemon socket.
#[cfg(unix)]
fn start_unix_daemon_tap(
    env: &TestEnv,
    label: &str,
    tracker: &TaskTracker,
    values: SnapshotValues,
) -> (PathBuf, Arc<Mutex<Vec<WireFrame>>>) {
    let real_layout = HomeLayout::of(env.home());
    let runtime_path = real_layout.daemon_file(DaemonFile::RuntimeFile);
    let mut runtime_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&runtime_path).unwrap()).unwrap();
    let real_endpoint: DaemonEndpoint =
        serde_json::from_value(runtime_json["endpoint"].clone()).unwrap();
    let DaemonEndpoint::Unix(real_socket) = real_endpoint else {
        panic!("expected Unix daemon socket on Unix, got {real_endpoint:?}");
    };

    let proxy_home = env.folder().join(format!("tap-home-{label}"));
    let proxy_layout = HomeLayout::of(&proxy_home);
    std::fs::create_dir_all(proxy_layout.per_major()).unwrap();
    let proxy_socket = proxy_layout.per_major().join("tap.sock");
    let _ = std::fs::remove_file(&proxy_socket);

    std::os::unix::fs::symlink(
        real_layout.daemon_file(DaemonFile::ServingLock),
        proxy_layout.daemon_file(DaemonFile::ServingLock),
    )
    .unwrap();
    runtime_json["endpoint"] =
        serde_json::to_value(DaemonEndpoint::Unix(proxy_socket.clone())).unwrap();
    let proxy_runtime = proxy_layout.daemon_file(DaemonFile::RuntimeFile);
    std::fs::write(&proxy_runtime, serde_json::to_vec(&runtime_json).unwrap()).unwrap();
    std::fs::set_permissions(
        &proxy_runtime,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )
    .unwrap();

    let listener = tokio::net::UnixListener::bind(&proxy_socket).unwrap();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&frames);
    let values = Arc::new(values);

    tracker.spawn(async move {
        let Ok((client, _)) = listener.accept().await else {
            return;
        };
        let Ok(daemon) = tokio::net::UnixStream::connect(&real_socket).await else {
            return;
        };
        let (client_r, mut client_w) = client.into_split();
        let (daemon_r, mut daemon_w) = daemon.into_split();

        let frames_c2d = Arc::clone(&recorded);
        let values_c2d = Arc::clone(&values);
        let c2d = async move {
            let mut reader = BufReader::new(client_r);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                record_jsonrpc_line(&frames_c2d, "sent", &line, &values_c2d);
                if daemon_w.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = daemon_w.flush().await;
                line.clear();
            }
            let _ = daemon_w.shutdown().await;
        };

        let frames_d2c = Arc::clone(&recorded);
        let values_d2c = Arc::clone(&values);
        let d2c = async move {
            let mut reader = BufReader::new(daemon_r);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                record_jsonrpc_line(&frames_d2c, "received", &line, &values_d2c);
                if client_w.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = client_w.flush().await;
                line.clear();
            }
            let _ = client_w.shutdown().await;
        };

        tokio::join!(c2d, d2c);
    });

    (proxy_home, frames)
}

/// Rust SDK protocol counts against the real `goodfetch-collie` binary
/// (ADR 0071; issue 1415): *connect and close* (`hello`, `config.explain`,
/// `close()`) and *drive a page* (Run, Session, Page, `goto`, `formats(text)`,
/// `finish()`, `close()`).
///
/// Covers: story:11-12
#[cfg(unix)]
#[test]
fn rust_sdk_protocol_counts_connect_and_close_and_drive_a_page() {
    let (env, _proving_ground, url) = setup_daemon_and_proving_ground();
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let started = cli(&env, COLLIE)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "{started}");
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&url), "2.catalog.test:[PORT]");

    let runtime = real_time_runtime();
    let (connect_summary, drive_summary) = runtime.block_on(async {
        let tracker = TaskTracker::new();

        // Scenario 1: connect and close
        let (tap_home_1, frames_1) =
            start_unix_daemon_tap(&env, "connect", &tracker, values.clone());
        let mut env_1 = env.env_os();
        env_1.insert(HOME_VARIABLE.into(), tap_home_1.into_os_string());
        let collie_1 = Collie::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(env_1),
        )
        .await
        .unwrap();
        let explained = collie_1
            .explain_settings()
            .keys(["timeout.wait"])
            .await
            .unwrap();
        assert_eq!(explained.settings[0].key, "timeout.wait");
        collie_1.close().await.unwrap();

        // Scenario 2: drive a page
        let (tap_home_2, frames_2) = start_unix_daemon_tap(&env, "drive", &tracker, values.clone());
        let mut env_2 = env.env_os();
        env_2.insert(HOME_VARIABLE.into(), tap_home_2.into_os_string());
        let collie_2 = Collie::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(env_2),
        )
        .await
        .unwrap();
        let run = collie_2.start().await.unwrap();
        let session = run.new_session().await.unwrap();
        let page = session.new_page().await.unwrap();
        let response = page.goto(&url).await.unwrap().expect("navigation response");
        assert_eq!(response.status(), 200);
        let formats = page
            .formats(FormatsRequest {
                text: Some(Asked),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(
            formats.text.as_deref().is_some_and(|t| !t.is_empty()),
            "expected page text"
        );
        let report = run.finish().await.unwrap();
        assert_eq!(report.lifecycle, Lifecycle::Finished);
        collie_2.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        let s1 = format_frames(&frames_1.lock().unwrap());
        let s2 = format_frames(&frames_2.lock().unwrap());
        (s1, s2)
    });

    insta::assert_snapshot!(
        "rust_sdk_protocol_counts",
        format!("connect and close\n{connect_summary}\ndrive a page\n{drive_summary}")
    );
}

/// CLI protocol counts against the real `goodfetch-collie` Daemon
/// (ADR 0071; issue 1415): *connect and close* (`config explain`) and *drive a
/// page* (`run start`, `run new-session`, `session new-page`, `page goto`,
/// `page formats` for text, `run finish`).
///
/// Covers: story:11-12
#[test]
fn cli_protocol_counts_connect_and_close_and_drive_a_page() {
    let (env, _proving_ground, url) = setup_daemon_and_proving_ground();
    let _stops = StopsTheDaemon::of(&env, COLLIE);
    let started = cli(&env, COLLIE)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "{started}");
    env.log_level("trace");

    let explain = cli(&env, COLLIE)
        .args(["config", "explain", "timeout.wait", "--json"])
        .run()
        .unwrap();
    assert_eq!(explain.exit, Some(0), "{explain}");

    let started = cli(&env, COLLIE)
        .args(["run", "start", "--run-id", "counted", "--json"])
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "{started}");

    let session_out = cli(&env, COLLIE)
        .args(["run", "new-session", "counted", "--json"])
        .run()
        .unwrap();
    assert_eq!(session_out.exit, Some(0), "{session_out}");
    let session_json: Value = serde_json::from_str(&session_out.stdout).unwrap();
    let session_id = session_json["session_id"].as_str().unwrap();

    let page_out = cli(&env, COLLIE)
        .args(["session", "new-page", session_id, "--json"])
        .run()
        .unwrap();
    assert_eq!(page_out.exit, Some(0), "{page_out}");
    let page_json: Value = serde_json::from_str(&page_out.stdout).unwrap();
    let page_id = page_json["page_id"].as_str().unwrap();

    let goto = cli(&env, COLLIE)
        .args(["page", "goto", page_id, "--url", &url, "--json"])
        .run()
        .unwrap();
    assert_eq!(goto.exit, Some(0), "{goto}");

    let text = cli(&env, COLLIE)
        .args([
            "page",
            "formats",
            page_id,
            "--formats",
            r#"{"text":true}"#,
            "--json",
        ])
        .run()
        .unwrap();
    assert_eq!(text.exit, Some(0), "{text}");

    let finished = cli(&env, COLLIE)
        .args(["run", "finish", "counted", "--json"])
        .run()
        .unwrap();
    assert_eq!(finished.exit, Some(0), "{finished}");

    insta::assert_snapshot!(
        "cli_protocol_counts",
        format!(
            "config explain\n{}\nrun start\n{}\nrun new-session\n{}\nsession new-page\n{}\npage goto\n{}\npage formats (text)\n{}\nrun finish\n{}",
            cli_counts_without_timing_response_bytes(&explain.stderr),
            cli_wire_counts(&started.stderr),
            cli_wire_counts(&session_out.stderr),
            cli_wire_counts(&page_out.stderr),
            cli_counts_without_timing_response_bytes(&goto.stderr),
            cli_counts_without_timing_response_bytes(&text.stderr),
            cli_counts_without_timing_response_bytes(&finished.stderr),
        )
    );
}

struct McpSession<'a> {
    stdin: std::process::ChildStdin,
    stdout: StrictStdout,
    frames: Vec<WireFrame>,
    values: &'a SnapshotValues,
}

impl McpSession<'_> {
    fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).unwrap();
        if let Some(frame) = parse_wire_frame("sent", &line, self.values) {
            self.frames.push(frame);
        }
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
    }

    fn recv(&mut self) -> Value {
        let reply = self
            .stdout
            .try_next()
            .expect("strict JSON-RPC line on stdout")
            .expect("MCP reply");
        let line = serde_json::to_string(&reply).unwrap();
        if let Some(frame) = parse_wire_frame("received", &line, self.values) {
            self.frames.push(frame);
        }
        reply
    }

    fn call_tool(&mut self, id: i64, name: &str, arguments: &Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        }));
        let reply = self.recv();
        assert_eq!(reply["id"], id, "{name}: {reply}");
        assert_ne!(reply["result"]["isError"], json!(true), "{name}: {reply}");
        reply["result"]["structuredContent"].clone()
    }
}

fn run_counted_mcp_session(
    env: &TestEnv,
    url: &str,
    values: &SnapshotValues,
    drive_page: bool,
) -> String {
    let mut command = std::process::Command::new(COLLIE);
    command
        .env_clear()
        .envs(env.env_os())
        .args(["mcp", "--profile", "browser", "--attached"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let process = env.spawn(&mut command).unwrap();
    let stdout = StrictStdout::of(&process)
        .unwrap()
        .within(Duration::from_secs(30));
    let stdin = process.child().stdin.take().unwrap();
    let mut session = McpSession {
        stdin,
        stdout,
        frames: Vec::new(),
        values,
    };

    session.send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "counted-mcp", "version": "1.0.0" }
        }
    }));
    assert_eq!(session.recv()["id"], 1);
    session.send(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));

    if drive_page {
        let run = session.call_tool(2, "run_start", &json!({}));
        let run_id = run["run_id"].as_str().unwrap().to_owned();
        let opened = session.call_tool(3, "run_new_session", &json!({ "run_id": run_id }));
        let session_id = opened["session_id"].as_str().unwrap().to_owned();
        let page = session.call_tool(4, "session_new_page", &json!({ "session_id": session_id }));
        let page_id = page["page_id"].as_str().unwrap().to_owned();
        let _goto = session.call_tool(5, "page_goto", &json!({ "page_id": page_id, "url": url }));
        let formats = session.call_tool(
            6,
            "page_formats",
            &json!({ "page_id": page_id, "formats": { "text": true } }),
        );
        assert!(
            formats["text"].as_str().is_some_and(|t| !t.is_empty()),
            "expected page text: {formats}"
        );
        let finished = session.call_tool(7, "run_finish", &json!({ "run_id": run_id }));
        assert_eq!(finished["lifecycle"], "finished");
    } else {
        session.send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list",
            "params": {}
        }));
        assert_eq!(session.recv()["id"], 2);
    }

    let summary = format_frames(&session.frames);
    drop(session);
    let status = process.child().wait().unwrap();
    assert!(status.success(), "mcp exited with {status:?}");
    summary
}

/// MCP `browser` profile protocol counts against the real `goodfetch-collie
/// mcp --profile browser` server over stdio (ADR 0071; issue 1415):
/// *connect and close* (`initialize`, `notifications/initialized`,
/// `tools/list`) and *drive a page* (`run_start`, `run_new_session`,
/// `session_new_page`, `page_goto`, `page_formats` for text, `run_finish`).
///
/// Covers: story:11-12
#[test]
fn mcp_browser_profile_protocol_counts() {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&proving_ground.description().reaching());
    let url = proving_ground.start_url(TASK).unwrap();
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&url), "2.catalog.test:[PORT]");

    let connect = run_counted_mcp_session(&env, &url, &values, false);
    let drive = run_counted_mcp_session(&env, &url, &values, true);

    insta::assert_snapshot!(
        "mcp_browser_profile_protocol_counts",
        format!("connect and close\n{connect}\ndrive a page\n{drive}")
    );
}
