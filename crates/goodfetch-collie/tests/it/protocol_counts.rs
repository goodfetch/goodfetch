//! Counted protocol scenarios for Collie's Rust SDK, CLI and MCP surfaces
//! against the real `goodfetch-collie` binary (ADR 0071; issue 1415).
//!
//! Each surface snapshots its *connect and close* and *drive a page* scenarios:
//! requests sent and answers and events received, while asserting wire-byte
//! ceilings on the UTF-8 payloads after the shared snapshot redactions
//! (`snapshot-filters.json`, ADR 0062).
#![cfg_attr(
    unix,
    expect(
        clippy::disallowed_methods,
        reason = "integration tests spawn Collie, run a local wire-counting tap and read daemon files"
    )
)]
#![cfg_attr(
    unix,
    expect(
        clippy::disallowed_types,
        reason = "integration test runs a local Unix-socket wire-counting tap across two async tasks"
    )
)]

use std::fmt::Write as _;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::sync::{Arc, Mutex};

#[cfg(unix)]
use goodfetch_collie::{Collie, ConnectOptions, EngineChoice};
#[cfg(unix)]
use goodfetch_protocol::connection::DaemonEndpoint;
#[cfg(unix)]
use goodfetch_protocol::home::DaemonFile;
#[cfg(unix)]
use goodfetch_protocol::page::{Asked, FormatsRequest};
#[cfg(unix)]
use goodfetch_protocol::run::Lifecycle;
#[cfg(unix)]
use goodfetch_protocol::settings::HOME_VARIABLE;
#[cfg(unix)]
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    ProvingGround, SnapshotValues, TestEnv, browser_cache_in_home, redact,
};
#[cfg(unix)]
use goodfetch_test_support::{cli, real_time_runtime};
use serde_json::{Value, json};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
#[cfg(unix)]
use tokio_util::task::TaskTracker;

#[cfg(unix)]
use crate::COLLIE;
#[cfg(unix)]
use crate::daemon::StopsTheDaemon;
use crate::mcp_stdio::McpStdioSession;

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

#[cfg(unix)]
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

/// Summarized protocol counts for one scenario: exact frame-count snapshot text
/// plus total sent/received UTF-8 byte lengths checked against upper ceilings
/// (ADR 0071).
struct FrameSummary {
    text: String,
    sent_bytes: usize,
    received_bytes: usize,
}

impl FrameSummary {
    fn assert_byte_ceilings(&self, label: &str, max_sent: usize, max_received: usize) {
        assert!(
            self.sent_bytes > 0 && self.sent_bytes <= max_sent,
            "{label}: sent_bytes {} outside (0, {max_sent}]",
            self.sent_bytes
        );
        assert!(
            self.received_bytes > 0 && self.received_bytes <= max_received,
            "{label}: received_bytes {} outside (0, {max_received}]",
            self.received_bytes
        );
    }
}

/// Formats recorded [`WireFrame`]s into the canonical per-surface snapshot form:
/// grouped by `(direction, kind, method)` in first-seen order, plus exact frame
/// totals, while returning wire byte totals separately for ceiling checks.
fn summarize_frames(frames: &[WireFrame]) -> FrameSummary {
    let mut grouped: Vec<(String, usize)> = Vec::new();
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
        match grouped.iter_mut().find(|(seen, _)| *seen == key) {
            Some((_, count)) => {
                *count += 1;
            }
            None => grouped.push((key, 1)),
        }
    }

    let mut out = String::new();
    for (key, count) in grouped {
        let _ = writeln!(out, "{count} x {key}");
    }
    let _ = writeln!(
        out,
        "totals: sent_requests={sent_requests} received_answers={received_answers} received_events={received_events}"
    );
    FrameSummary {
        text: out,
        sent_bytes,
        received_bytes,
    }
}

/// Prepares a test environment with a Proving ground configured for
/// deterministic page navigation. Callers guard Daemon teardown with
/// `StopsTheDaemon::of(&env, COLLIE)`.
#[cfg(unix)]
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

    let proxy_home = env.folder().join(format!("t-{label}"));
    let proxy_layout = HomeLayout::of(&proxy_home);
    std::fs::create_dir_all(proxy_layout.per_major()).unwrap();
    let socket_name = format!("{label}.s");
    let socket_dir = goodfetch_engine::transport::socket_folder("gf-tap-", &socket_name).unwrap();
    let proxy_socket = socket_dir.path().join(&socket_name);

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
        let _socket_dir = socket_dir;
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

        let s1 = summarize_frames(&frames_1.lock().unwrap());
        let s2 = summarize_frames(&frames_2.lock().unwrap());
        (s1, s2)
    });

    connect_summary.assert_byte_ceilings("rust sdk connect and close", 512, 2_500);
    drive_summary.assert_byte_ceilings("rust sdk drive a page", 1_200, 200_000);

    insta::assert_snapshot!(
        "rust_sdk_protocol_counts",
        format!(
            "connect and close\n{}\ndrive a page\n{}",
            connect_summary.text, drive_summary.text
        )
    );
}

/// Runs one CLI command against the real Daemon through a dedicated Unix-socket
/// wire-counting tap and returns `(stdout, FrameSummary)`.
#[cfg(unix)]
async fn run_tapped_cli(
    env: &TestEnv,
    label: &str,
    args: &[&str],
    values: &SnapshotValues,
) -> (String, FrameSummary) {
    let tracker = TaskTracker::new();
    let (tap_home, frames) = start_unix_daemon_tap(env, label, &tracker, values.clone());
    let mut env_os = env.env_os();
    env_os.insert(HOME_VARIABLE.into(), tap_home.into_os_string());
    let owned_args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let output = tracker
        .spawn_blocking(move || {
            let mut command = std::process::Command::new(COLLIE);
            command.env_clear().envs(env_os).args(&owned_args);
            command.output().expect("collie CLI runs")
        })
        .await
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "{label} failed ({:?}):\nstdout: {stdout}\nstderr: {stderr}",
        output.status
    );
    tracker.close();
    tracker.wait().await;
    let summary = summarize_frames(&frames.lock().unwrap());
    (stdout, summary)
}

/// CLI protocol counts against the real `goodfetch-collie` Daemon
/// (ADR 0071; issue 1415): *connect and close* (`config explain`) and *drive a
/// page* (`run start`, `run new-session`, `session new-page`, `page goto`,
/// `page formats` for text, `run finish`), counting every request, answer and
/// event and their redacted UTF-8 byte lengths over the shared Unix-socket tap.
///
/// Covers: story:11-12
#[cfg(unix)]
#[test]
fn cli_protocol_counts_connect_and_close_and_drive_a_page() {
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

    let snapshot = real_time_runtime().block_on(async {
        let (_out, explain) = run_tapped_cli(
            &env,
            "c1",
            &["config", "explain", "timeout.wait", "--daemon", "--json"],
            &values,
        )
        .await;
        let (_out, start) = run_tapped_cli(
            &env,
            "c2",
            &["run", "start", "--run-id", "counted", "--json"],
            &values,
        )
        .await;
        let (session_stdout, session) = run_tapped_cli(
            &env,
            "c3",
            &["run", "new-session", "counted", "--json"],
            &values,
        )
        .await;
        let session_json: Value = serde_json::from_str(&session_stdout).unwrap();
        let session_id = session_json["session_id"].as_str().unwrap().to_owned();

        let (page_stdout, page) = run_tapped_cli(
            &env,
            "c4",
            &["session", "new-page", &session_id, "--json"],
            &values,
        )
        .await;
        let page_json: Value = serde_json::from_str(&page_stdout).unwrap();
        let page_id = page_json["page_id"].as_str().unwrap().to_owned();

        let (_out, goto) = run_tapped_cli(
            &env,
            "c5",
            &["page", "goto", &page_id, "--url", &url, "--json"],
            &values,
        )
        .await;
        let (_out, formats) = run_tapped_cli(
            &env,
            "c6",
            &[
                "page",
                "formats",
                &page_id,
                "--formats",
                r#"{"text":true}"#,
                "--json",
            ],
            &values,
        )
        .await;
        let (_out, finish) = run_tapped_cli(
            &env,
            "c7",
            &["run", "finish", "counted", "--json"],
            &values,
        )
        .await;

        explain.assert_byte_ceilings("cli config explain", 512, 2_500);
        start.assert_byte_ceilings("cli run start", 512, 2_500);
        session.assert_byte_ceilings("cli run new-session", 512, 2_500);
        page.assert_byte_ceilings("cli session new-page", 512, 2_500);
        goto.assert_byte_ceilings("cli page goto", 512, 2_500);
        formats.assert_byte_ceilings("cli page formats", 512, 2_500);
        finish.assert_byte_ceilings("cli run finish", 512, 200_000);

        format!(
            "config explain\n{}\nrun start\n{}\nrun new-session\n{}\nsession new-page\n{}\npage goto\n{}\npage formats (text)\n{}\nrun finish\n{}",
            explain.text,
            start.text,
            session.text,
            page.text,
            goto.text,
            formats.text,
            finish.text
        )
    });

    insta::assert_snapshot!("cli_protocol_counts", snapshot);
}

fn run_counted_mcp_session(
    env: &TestEnv,
    url: &str,
    values: &SnapshotValues,
    drive_page: bool,
) -> FrameSummary {
    let mut frames = Vec::new();
    {
        let mut observe = |direction: &'static str, line: &str| {
            if let Some(frame) = parse_wire_frame(direction, line, values) {
                frames.push(frame);
            }
        };
        let mut session = McpStdioSession::start(env, "counted-mcp", Some(&mut observe));
        if drive_page {
            session.drive_browser_page(url);
        } else {
            session.send(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            }));
            assert_eq!(session.recv()["id"], 2);
        }
        session.finish();
    }
    summarize_frames(&frames)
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

    connect.assert_byte_ceilings("mcp connect and close", 512, 140_000);
    drive.assert_byte_ceilings("mcp drive a page", 1_500, 420_000);

    insta::assert_snapshot!(
        "mcp_browser_profile_protocol_counts",
        format!(
            "connect and close\n{}\ndrive a page\n{}",
            connect.text, drive.text
        )
    );
}
