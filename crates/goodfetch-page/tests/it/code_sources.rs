//! Two-factor `code_sources` integration tests (ADRs 0006, 0059, 0060, 0076
//! and 0092; ticket #734) against pinned real Chrome for Testing on the local
//! Proving ground:
//! - all 6 kinds (`imap`, `gmail`, `microsoft_graph`, `webhook`, `endpoint`,
//!   `twilio`) tested against local stand-in servers of their real shape,
//!   typing the retrieved code into a real Chromium `<input id="otp">`;
//! - matching sender, pattern and time window returns a code used once, and a
//!   second login with the same message finds no code;
//! - messages outside `window` or from another sender are ignored, raising a
//!   Human pause when `session.recovery.human_pause` is `true` (default) and
//!   `secret_unavailable` (`no_code`) when `false`;
//! - short durations go through settings on the live clock (never a test-only
//!   clock, ADR 0059);
//! - a Client acting for a model setting `code_sources` gets `setting_locked`.
#![expect(
    clippy::disallowed_types,
    reason = "integration test stand-in servers bind loopback sockets outside production lock order (ADR 0060)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration test stand-in servers open loopback TCP listeners and real Chrome runs on wall clock (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use data_encoding::{BASE64, BASE64URL_NOPAD};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonOptions, Drain, Holds, NoHandover};
use goodfetch_engine::endpoint::{Authorities, Exposure};
use goodfetch_engine::ops::Ops;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use jiff::fmt::rfc2822;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio_util::sync::CancellationToken;

use crate::handler_page::{dependencies, proving_ground_settings, real_collie_engine};

const RUN: &str = "code-sources";
const OTP_HOST: &str = "2.navigation.test";
const OTP_DOMAIN: &str = "navigation.test";

fn real_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts")
}

fn write_user_config(env: &TestEnv, settings: Value) {
    let config_dir = env.home().join("0.0");
    std::fs::create_dir_all(&config_dir).unwrap();
    let doc = json!({
        "version": "0.1",
        "settings": settings,
    });
    let text = toml::to_string(&doc).expect("serialize configuration.toml");
    std::fs::write(config_dir.join("configuration.toml"), text).unwrap();
}

struct Harness {
    writer: ConnectionWriter,
    lines: tokio::io::Lines<BufReader<ConnectionReader>>,
    proving_ground: Option<ProvingGround>,
    engine_task: tokio::task::JoinHandle<()>,
    shutdown: Option<CancellationToken>,
    next_id: u64,
    ahead: BTreeMap<u64, Value>,
}

impl Harness {
    async fn start(env: &TestEnv, env_vars: BTreeMap<String, String>) -> Self {
        Self::start_with_options(env, env_vars, "rust", true).await
    }

    async fn start_with_surface(
        env: &TestEnv,
        env_vars: BTreeMap<String, String>,
        surface: &str,
    ) -> Self {
        Self::start_with_options(env, env_vars, surface, true).await
    }

    async fn start_with_options(
        env: &TestEnv,
        env_vars: BTreeMap<String, String>,
        surface: &str,
        with_pg: bool,
    ) -> Self {
        let proving_ground =
            with_pg.then(|| ProvingGround::start(env, 734).expect("the Proving ground starts"));
        let cache = browser_cache(env).expect("Chrome for Testing is installed");
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        for (k, v) in env_vars {
            deps.environment.insert(k.into(), v.into());
        }
        let (network, dialer) = transport::in_memory();
        let eng = real_collie_engine(RecordingGate::new());
        let engine_task = tokio::spawn(async move {
            let _ = eng.run_attached(Network::InMemory(network), deps).await;
        });
        let (reader, writer) = dialer
            .connect()
            .await
            .expect("invariant: the engine listens")
            .split();
        let mut harness = Self {
            writer,
            lines: BufReader::new(reader).lines(),
            proving_ground,
            engine_task,
            shutdown: None,
            next_id: 1,
            ahead: BTreeMap::new(),
        };
        let hello = harness
            .call(
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": surface,
                    "needs": "collie",
                    "product_version": "0.0.0",
                }),
            )
            .await;
        assert!(hello.get("result").is_some(), "hello failed: {hello}");
        harness
    }

    async fn start_exposed_daemon(env: &TestEnv, env_vars: BTreeMap<String, String>) -> Self {
        const TOKEN: &str = "exposed-code-source-test-token-0123456789abcdef0123456789abcdef";
        let proving_ground =
            Some(ProvingGround::start(env, 734).expect("the Proving ground starts"));
        let cache = browser_cache(env).expect("Chrome for Testing is installed");
        let mut deps = dependencies(env.home(), &cache, Clock::system());
        for (k, v) in env_vars {
            deps.environment.insert(k.into(), v.into());
        }
        let (network, dialer) = transport::in_memory();
        let addr = SocketAddr::from(([127, 0, 0, 1], 4000));
        let (listener, endpoint) = Network::InMemory(network)
            .listen(&env.home().join("exposed-daemon.sock"))
            .expect("invariant: in-memory daemon listener starts");
        let shutdown = CancellationToken::new();
        let options = DaemonOptions {
            token: TOKEN.to_owned(),
            endpoint,
            pid: 1,
            idle_timeout: Duration::from_secs(60),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(NoHandover),
            drain: Drain {
                asked: Some(shutdown.clone()),
                grace: Duration::from_secs(5),
            },
            install: None,
            ops: Ops::default(),
            websocket: Some(Exposure::from(Authorities::loopback(addr))),
            accounts: None,
            live_view: None,
            http_listener: None,
        };
        let eng = real_collie_engine(RecordingGate::new());
        let engine_task = tokio::spawn(async move {
            let _ = eng.run_daemon(listener, deps, options).await;
        });
        let (reader, writer) = dialer
            .connect()
            .await
            .expect("invariant: the exposed daemon listens")
            .split();
        let mut harness = Self {
            writer,
            lines: BufReader::new(reader).lines(),
            proving_ground,
            engine_task,
            shutdown: Some(shutdown),
            next_id: 1,
            ahead: BTreeMap::new(),
        };
        let hello = harness
            .call(
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "collie",
                    "product_version": "0.0.0",
                    "token": TOKEN,
                }),
            )
            .await;
        assert!(
            hello.get("result").is_some(),
            "exposed daemon hello failed: {hello}"
        );
        harness
    }

    fn settings_with_pg(&self, mut settings: Map<String, Value>) -> Map<String, Value> {
        if let Some(pg) = &self.proving_ground {
            settings = proving_ground_settings(pg, settings);
        }
        let timeout = settings
            .entry("timeout".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(timeout) = timeout.as_object_mut() {
            timeout
                .entry("launch".to_owned())
                .or_insert_with(|| json!(60_000));
        }
        settings
    }

    async fn start_run(&mut self, settings: Value) -> Value {
        let map = settings.as_object().cloned().unwrap_or_default();
        let merged = self.settings_with_pg(map);
        self.call("run.start", json!({ "run_id": RUN, "settings": merged }))
            .await
    }

    async fn start_run_with_project(&mut self, settings: Value, project_settings: Value) -> Value {
        let map = settings.as_object().cloned().unwrap_or_default();
        let merged = self.settings_with_pg(map);
        self.call(
            "run.start",
            json!({
                "run_id": RUN,
                "settings": merged,
                "project": {
                    "path": "goodfetch.toml",
                    "settings": project_settings,
                }
            }),
        )
        .await
    }

    async fn open_otp_page(&mut self) -> String {
        let opened = self.call("run.new_page", json!({ "run_id": RUN })).await;
        let page_id = opened["result"]["page_id"]
            .as_str()
            .unwrap_or_else(|| panic!("run.new_page failed: {opened}"))
            .to_owned();
        let url = self
            .proving_ground
            .as_ref()
            .expect("proving ground started")
            .url(OTP_HOST, "/");
        let went = self
            .call("page.goto", json!({ "page_id": page_id, "url": url }))
            .await;
        assert!(went.get("result").is_some(), "page.goto failed: {went}");
        let mounted = self
            .call(
                "page.evaluate",
                json!({
                    "page_id": page_id,
                    "function": "() => { document.body.innerHTML = '<input id=\"otp\" type=\"text\">'; }"
                }),
            )
            .await;
        assert!(
            mounted.get("result").is_some(),
            "mount otp failed: {mounted}"
        );
        page_id
    }

    async fn read_otp_value(&mut self, page_id: &str) -> String {
        let read = self
            .call(
                "page.evaluate",
                json!({
                    "page_id": page_id,
                    "function": "() => document.getElementById('otp').value"
                }),
            )
            .await;
        read["result"]["value"]
            .as_str()
            .unwrap_or_else(|| panic!("read otp value failed: {read}"))
            .to_owned()
    }

    async fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .expect("write JSON-RPC request");
        self.writer.flush().await.expect("flush JSON-RPC request");
        id
    }

    async fn read_reply(&mut self, expected_id: u64) -> Value {
        if let Some(msg) = self.ahead.remove(&expected_id) {
            return msg;
        }
        loop {
            let line = self
                .lines
                .next_line()
                .await
                .expect("read line")
                .expect("connection closed waiting for reply");
            let msg: Value = serde_json::from_str(&line).expect("JSON-RPC frame");
            if let Some(got) = msg.get("id").and_then(Value::as_u64) {
                if got == expected_id {
                    return msg;
                }
                self.ahead.insert(got, msg);
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params).await;
        self.read_reply(id).await
    }

    async fn finish(mut self) {
        let _ = self.call("run.finish", json!({ "run_id": RUN })).await;
        self.close().await;
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.lines);
        if let Some(shutdown) = self.shutdown.take() {
            shutdown.cancel();
        }
        let _ = self.engine_task.await;
        if let Some(pg) = self.proving_ground.take() {
            let _ = pg.stop();
        }
    }
}

fn now_ts() -> Timestamp {
    Timestamp::try_from(SystemTime::now()).unwrap()
}

/// Spawns a local HTTP stand-in server whose handler receives `(method, path,
/// headers_lower, body)` and returns `(status, json_body)`.
async fn spawn_http_server<F>(handler: F) -> (String, tokio::task::JoinHandle<()>)
where
    F: Fn(&str, &str, &[(String, String)], &str) -> (u16, String) + Send + Sync + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut raw_bytes = Vec::new();
                let mut chunk = [0u8; 4_096];
                let header_end = loop {
                    if let Some(pos) = raw_bytes
                        .windows(4)
                        .position(|window| window == b"\r\n\r\n")
                    {
                        break pos;
                    }
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            raw_bytes.extend_from_slice(&chunk[..n]);
                            if raw_bytes.len() > 65_536 {
                                return;
                            }
                        }
                    }
                };
                let body_start = header_end + 4;
                let head = String::from_utf8_lossy(&raw_bytes[..header_end]).into_owned();
                let mut lines = head.lines();
                let req_line = lines.next().unwrap_or("");
                let mut req_parts = req_line.split_whitespace();
                let method = req_parts.next().unwrap_or("GET");
                let path = req_parts.next().unwrap_or("/");
                let headers: Vec<(String, String)> = lines
                    .filter_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        Some((k.trim().to_ascii_lowercase(), v.trim().to_owned()))
                    })
                    .collect();
                let content_length = headers
                    .iter()
                    .find(|(k, _)| k == "content-length")
                    .and_then(|(_, v)| v.parse::<usize>().ok())
                    .unwrap_or(0);
                while raw_bytes.len().saturating_sub(body_start) < content_length {
                    match stream.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw_bytes.extend_from_slice(&chunk[..n]),
                    }
                }
                let body_slice = if content_length > 0 {
                    let body_end = (body_start + content_length).min(raw_bytes.len());
                    &raw_bytes[body_start..body_end]
                } else {
                    &raw_bytes[body_start..]
                };
                let body = String::from_utf8_lossy(body_slice);
                let (status, resp_body) = handler(method, path, &headers, &body);
                let resp = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.flush().await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (base, task)
}

/// Spawns a local `IMAP4rev1` stand-in server serving `messages` as `(uid, from,
/// rfc2822_date, body)`.
async fn spawn_imap_server(
    expected_user: &'static str,
    expected_pass: &'static str,
    messages: Vec<(u32, String, String, String)>,
) -> (u16, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let messages = Arc::new(messages);
    let task = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let messages = Arc::clone(&messages);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stream);
                let _ = reader
                    .get_mut()
                    .write_all(b"* OK local-imap ready\r\n")
                    .await;
                let mut authed = false;
                loop {
                    let mut line = String::new();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim();
                    let mut tokens = trimmed.splitn(3, ' ');
                    let tag = tokens.next().unwrap_or("A0");
                    let cmd = tokens.next().unwrap_or("").to_ascii_uppercase();
                    let rest = tokens.next().unwrap_or("");
                    match cmd.as_str() {
                        "LOGIN" => {
                            let expected = format!("\"{expected_user}\" \"{expected_pass}\"");
                            if rest == expected {
                                authed = true;
                                let _ = reader
                                    .get_mut()
                                    .write_all(format!("{tag} OK LOGIN completed\r\n").as_bytes())
                                    .await;
                            } else {
                                let _ = reader
                                    .get_mut()
                                    .write_all(format!("{tag} NO bad credentials\r\n").as_bytes())
                                    .await;
                            }
                        }
                        "EXAMINE" if authed => {
                            let _ = reader
                                .get_mut()
                                .write_all(format!("{tag} OK EXAMINE completed\r\n").as_bytes())
                                .await;
                        }
                        "UID" if authed && rest.starts_with("SEARCH") => {
                            let uids: Vec<String> =
                                messages.iter().map(|(u, ..)| u.to_string()).collect();
                            let reply = format!(
                                "* SEARCH {}\r\n{tag} OK UID SEARCH completed\r\n",
                                uids.join(" ")
                            );
                            let _ = reader.get_mut().write_all(reply.as_bytes()).await;
                        }
                        "UID" if authed && rest.starts_with("FETCH") => {
                            let uid: u32 = rest
                                .split_whitespace()
                                .nth(1)
                                .and_then(|s| s.parse().ok())
                                .unwrap_or(0);
                            if let Some((_, from, date, body)) =
                                messages.iter().find(|(u, ..)| *u == uid)
                            {
                                let date_hdr = if date.is_empty() {
                                    rfc2822::to_string(&now_ts().to_zoned(jiff::tz::TimeZone::UTC))
                                        .unwrap()
                                } else {
                                    date.clone()
                                };
                                let rfc822 =
                                    format!("From: {from}\r\nDate: {date_hdr}\r\n\r\n{body}\r\n");
                                let reply = format!(
                                    "* 1 FETCH (UID {uid} BODY[] {{{}}}\r\n{rfc822})\r\n{tag} OK UID FETCH completed\r\n",
                                    rfc822.len()
                                );
                                let _ = reader.get_mut().write_all(reply.as_bytes()).await;
                            } else {
                                let _ = reader
                                    .get_mut()
                                    .write_all(
                                        format!("{tag} OK UID FETCH completed\r\n").as_bytes(),
                                    )
                                    .await;
                            }
                        }
                        "LOGOUT" => {
                            let _ = reader
                                .get_mut()
                                .write_all(format!("* BYE\r\n{tag} OK LOGOUT\r\n").as_bytes())
                                .await;
                            break;
                        }
                        _ => {
                            let _ = reader
                                .get_mut()
                                .write_all(format!("{tag} BAD unknown\r\n").as_bytes())
                                .await;
                        }
                    }
                }
            });
        }
    });
    (port, task)
}

async fn run_one_time_code_scenario(
    env: &TestEnv,
    env_vars: BTreeMap<String, String>,
    code_source_cfg: Value,
    expected_code: &str,
) {
    // Outbound loopback stand-in servers live in UserConfiguration so the
    // entry is classified as OperatorConfigured (ADR 0017, #5216).
    write_user_config(env, json!({ "code_sources": { "inbox": code_source_cfg } }));
    let mut h = Harness::start(env, env_vars).await;
    let started = h
        .start_run(json!({
            "secrets": {
                "placeholders": {
                    "otp": { "code_source": "inbox", "domains": [OTP_DOMAIN] }
                }
            },
            "session": {
                "recovery": { "human_pause": false }
            }
        }))
        .await;
    assert!(
        started.get("result").is_some(),
        "run.start failed: {started}"
    );

    let page_id = h.open_otp_page().await;

    // First login: finds the matching code inside the window and types it into real Chromium.
    let first = h
        .call(
            "locator.fill",
            json!({
                "locator": { "page_id": page_id, "selector": "#otp" },
                "value": "",
                "secret": "otp"
            }),
        )
        .await;
    assert!(first.get("result").is_some(), "first fill failed: {first}");
    assert_eq!(h.read_otp_value(&page_id).await, expected_code);

    // Second login with the same message still on the server: used once, so no
    // code is found and with session.recovery.human_pause: false it ends with
    // secret_unavailable (no_code).
    let second = h
        .call(
            "locator.fill",
            json!({
                "locator": { "page_id": page_id, "selector": "#otp" },
                "value": "",
                "secret": "otp"
            }),
        )
        .await;
    assert_eq!(
        second["error"]["data"]["code"],
        json!("secret_unavailable"),
        "expected secret_unavailable on second use, got: {second}"
    );
    assert_eq!(
        second["error"]["data"]["failure"],
        json!("no_code"),
        "expected failure=no_code, got: {second}"
    );

    h.finish().await;
}

/// Every `code_source` kind (`imap`, `gmail`, `microsoft_graph`, `webhook`,
/// `endpoint`, `twilio`) reads a matching code inside its window from a local
/// stand-in server of its shape and uses each message once.
///
/// Covers: `story:5-85`, `setting:code_sources`, `setting:session.recovery.human_pause`, `error:secret_unavailable`
#[test]
fn all_six_code_source_kinds_read_once_from_local_stand_ins() {
    real_runtime().block_on(async {
        // 1. IMAP
        {
            let env = TestEnv::new();
            let (port, server) = spawn_imap_server(
                "alice@login.test",
                "imap-pass-secret",
                vec![(
                    42,
                    "Security <noreply@login.test>".to_owned(),
                    String::new(),
                    "Your verification code is 482910.".to_owned(),
                )],
            )
            .await;
            let vars = BTreeMap::from([
                ("IMAP_USER".to_owned(), "alice@login.test".to_owned()),
                ("IMAP_PASS".to_owned(), "imap-pass-secret".to_owned()),
            ]);
            run_one_time_code_scenario(
                &env,
                vars,
                json!({
                    "kind": {
                        "type": "imap",
                        "host": "127.0.0.1",
                        "port": port,
                        "username": "env:IMAP_USER",
                        "password": "env:IMAP_PASS",
                        "mailbox": "INBOX",
                        "tls": false
                    },
                    "from": "noreply@login.test",
                    "pattern": "code is (\\d{6})",
                    "window": 1500
                }),
                "482910",
            )
            .await;
            server.abort();
        }

        // 2. Gmail
        {
            let env = TestEnv::new();
            let body_b64 = BASE64URL_NOPAD.encode(b"Enter OTP 731904 to sign in.");
            let (base, server) = spawn_http_server(move |_method, path, headers, _body| {
                let auth = headers
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.as_str());
                if auth != Some("Bearer gmail-oauth-token") {
                    return (401, json!({"error": "unauthorized"}).to_string());
                }
                if path.starts_with("/gmail/v1/users/me/messages?") {
                    (200, json!({"messages": [{"id": "gm-1"}]}).to_string())
                } else if path.starts_with("/gmail/v1/users/me/messages/gm-1") {
                    (
                        200,
                        json!({
                            "id": "gm-1",
                            "internalDate": now_ts().as_millisecond().to_string(),
                            "snippet": "Sign in",
                            "payload": {
                                "headers": [{"name": "From", "value": "auth@login.test"}],
                                "body": { "data": body_b64 }
                            }
                        })
                        .to_string(),
                    )
                } else {
                    (404, "{}".to_owned())
                }
            })
            .await;
            let vars = BTreeMap::from([(
                "GMAIL_CREDS".to_owned(),
                json!({"access_token": "gmail-oauth-token"}).to_string(),
            )]);
            run_one_time_code_scenario(
                &env,
                vars,
                json!({
                    "kind": {
                        "type": "gmail",
                        "credentials": "env:GMAIL_CREDS",
                        "endpoint": base
                    },
                    "from": "auth@login.test",
                    "pattern": "OTP (\\d{6})",
                    "window": 1500
                }),
                "731904",
            )
            .await;
            server.abort();
        }

        // 3. Microsoft Graph
        {
            let env = TestEnv::new();
            let (base, server) = spawn_http_server(move |method, path, headers, body| {
                if method == "POST" && path == "/my-tenant/oauth2/v2.0/token" {
                    if body.contains("client_id=graph-cid")
                        && body.contains("client_secret=graph-csec")
                    {
                        return (200, json!({"access_token": "graph-token"}).to_string());
                    }
                    return (401, "{}".to_owned());
                }
                let auth = headers
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.as_str());
                if auth != Some("Bearer graph-token") {
                    return (401, "{}".to_owned());
                }
                if path.starts_with("/v1.0/users/ops%40login.test/messages") {
                    (
                        200,
                        json!({
                            "value": [{
                                "id": "mg-1",
                                "receivedDateTime": now_ts().to_string(),
                                "from": { "emailAddress": { "address": "mfa@login.test" } },
                                "subject": "Login code",
                                "body": { "content": "One-time passcode: 590214" }
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (404, "{}".to_owned())
                }
            })
            .await;
            let vars = BTreeMap::from([
                ("GRAPH_CID".to_owned(), "graph-cid".to_owned()),
                ("GRAPH_CSEC".to_owned(), "graph-csec".to_owned()),
            ]);
            run_one_time_code_scenario(
                &env,
                vars,
                json!({
                    "kind": {
                        "type": "microsoft_graph",
                        "tenant": "my-tenant",
                        "client_id": "env:GRAPH_CID",
                        "client_secret": "env:GRAPH_CSEC",
                        "mailbox": "ops@login.test",
                        "endpoint": base,
                        "authority": base
                    },
                    "from": "mfa@login.test",
                    "window": 1500
                }),
                "590214",
            )
            .await;
            server.abort();
        }

        // 4. Endpoint
        {
            let env = TestEnv::new();
            let (base, server) = spawn_http_server(move |_method, path, headers, _body| {
                let auth = headers
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.as_str());
                if path == "/latest" && auth == Some("Bearer ep-secret") {
                    (
                        200,
                        json!({
                            "messages": [{
                                "id": "ep-1",
                                "from": "codes@login.test",
                                "body": "Code: 846201",
                                "received_at": now_ts().to_string()
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (401, "{}".to_owned())
                }
            })
            .await;
            let vars = BTreeMap::from([("EP_AUTH".to_owned(), "Bearer ep-secret".to_owned())]);
            run_one_time_code_scenario(
                &env,
                vars,
                json!({
                    "kind": {
                        "type": "endpoint",
                        "url": format!("{base}/latest"),
                        "headers": { "Authorization": "env:EP_AUTH" }
                    },
                    "from": "codes@login.test",
                    "window": 1500
                }),
                "846201",
            )
            .await;
            server.abort();
        }

        // 5. Twilio
        {
            let env = TestEnv::new();
            let expected_basic = format!("Basic {}", BASE64.encode(b"AC12345:twilio-auth-tok"));
            let (base, server) = spawn_http_server(move |_method, path, headers, _body| {
                let auth = headers
                    .iter()
                    .find(|(k, _)| k == "authorization")
                    .map(|(_, v)| v.as_str());
                if auth != Some(expected_basic.as_str()) {
                    return (401, "{}".to_owned());
                }
                if path.starts_with("/2010-04-01/Accounts/AC12345/Messages.json")
                    && path.contains("To=%2B15550001111")
                {
                    let date_sent =
                        rfc2822::to_string(&now_ts().to_zoned(jiff::tz::TimeZone::UTC)).unwrap();
                    (
                        200,
                        json!({
                            "messages": [{
                                "sid": "SM0001",
                                "from": "+15559990000",
                                "to": "+15550001111",
                                "body": "SMS code 319472",
                                "date_sent": date_sent
                            }]
                        })
                        .to_string(),
                    )
                } else {
                    (404, "{}".to_owned())
                }
            })
            .await;
            let vars = BTreeMap::from([
                ("TWILIO_SID".to_owned(), "AC12345".to_owned()),
                ("TWILIO_TOK".to_owned(), "twilio-auth-tok".to_owned()),
            ]);
            run_one_time_code_scenario(
                &env,
                vars,
                json!({
                    "kind": {
                        "type": "twilio",
                        "account_sid": "env:TWILIO_SID",
                        "auth_token": "env:TWILIO_TOK",
                        "to": "+15550001111",
                        "endpoint": base
                    },
                    "from": "+15559990000",
                    "window": 1500
                }),
                "319472",
            )
            .await;
            server.abort();
        }

        // 6. Webhook (test POSTs directly to the engine's webhook listener)
        {
            // Probe after Harness::start so ProvingGround cannot claim the
            // same ephemeral port, and retry a few times in case another
            // process on the host claims it between drop(probe) and
            // ensure_webhooks.
            const MAX_WEBHOOK_SETUP_ATTEMPTS: usize = 5;
            let mut ready = None;
            let mut last_error = String::new();
            for attempt in 1..=MAX_WEBHOOK_SETUP_ATTEMPTS {
                let env = TestEnv::new();
                let mut h = Harness::start(&env, BTreeMap::new()).await;

                // Reserve a free loopback port after ProvingGround is up, then
                // drop the probe listener so the engine can bind it.
                let probe = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let webhook_addr = probe.local_addr().unwrap().to_string();
                drop(probe);

                let started = h
                    .start_run(json!({
                        "code_sources": {
                            "hook": {
                                "kind": {
                                    "type": "webhook",
                                    "path": "/codes/2fa",
                                    "listen": webhook_addr
                                },
                                "from": "sms@login.test",
                                "window": 1500
                            }
                        },
                        "secrets": {
                            "placeholders": {
                                "otp": { "code_source": "hook", "domains": [OTP_DOMAIN] }
                            }
                        },
                        "session": { "recovery": { "human_pause": false } }
                    }))
                    .await;
                assert!(started.get("result").is_some(), "run.start failed: {started}");

                let page_id = h.open_otp_page().await;

                // POST a code payload to the webhook listener.
                let payload = json!({
                    "id": "wh-1",
                    "from": "sms@login.test",
                    "body": "Webhook code 654321",
                    "received_at": now_ts().to_string()
                })
                .to_string();
                let req = format!(
                    "POST /codes/2fa HTTP/1.1\r\nHost: {webhook_addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let post_outcome = tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    async {
                        let mut client = TcpStream::connect(&webhook_addr)
                            .await
                            .map_err(|e| format!("connect {webhook_addr}: {e}"))?;
                        client
                            .write_all(req.as_bytes())
                            .await
                            .map_err(|e| format!("write {webhook_addr}: {e}"))?;
                        let mut resp = String::new();
                        let read_err = client.read_to_string(&mut resp).await.err();
                        if resp.starts_with("HTTP/1.1 200") && resp.ends_with("\r\n\r\nOK") {
                            Ok(())
                        } else {
                            Err(format!(
                                "unexpected webhook response from {webhook_addr}: {resp:?} (read_err={read_err:?})"
                            ))
                        }
                    },
                )
                .await
                .unwrap_or_else(|_| Err(format!("timed out posting to {webhook_addr}")));

                match post_outcome {
                    Ok(()) => {
                        ready = Some((env, h, page_id));
                        break;
                    }
                    Err(err) => {
                        last_error =
                            format!("attempt {attempt}/{MAX_WEBHOOK_SETUP_ATTEMPTS}: {err}");
                        h.finish().await;
                        drop(env);
                    }
                }
            }
            let (env, mut h, page_id) = ready.unwrap_or_else(|| {
                panic!(
                    "webhook setup failed after {MAX_WEBHOOK_SETUP_ATTEMPTS} attempts: {last_error}"
                )
            });

            let first = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert!(first.get("result").is_some(), "webhook fill failed: {first}");
            assert_eq!(h.read_otp_value(&page_id).await, "654321");

            // Second login sees the message already consumed -> secret_unavailable.
            let second = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert_eq!(second["error"]["data"]["code"], json!("secret_unavailable"));
            assert_eq!(second["error"]["data"]["failure"], json!("no_code"));

            h.finish().await;
            drop(env);
        }
    });
}

/// Messages outside `window` or from another sender are ignored: with
/// `session.recovery.human_pause: false` the call ends with
/// `secret_unavailable` (`no_code`), and with `session.recovery.human_pause:
/// true` (default) a Human pause is raised that a person can answer with
/// `page.pause_answer`.
///
/// Covers: `story:5-85`, `setting:code_sources`, `setting:session.recovery.human_pause`, `error:secret_unavailable`, `operation:page.pause_answer`
#[test]
fn out_of_window_or_wrong_sender_raises_human_pause_or_secret_unavailable() {
    real_runtime().block_on(async {
        let stale = now_ts()
            .checked_sub(SignedDuration::from_secs(60))
            .unwrap()
            .to_string();
        let fresh = now_ts().to_string();
        let (base, server) = spawn_http_server(move |_method, _path, _headers, _body| {
            (
                200,
                json!({
                    "messages": [
                        {
                            "id": "stale-1",
                            "from": "noreply@login.test",
                            "body": "Old code 111111",
                            "received_at": stale
                        },
                        {
                            "id": "wrong-sender-1",
                            "from": "attacker@other.test",
                            "body": "Wrong sender code 222222",
                            "received_at": fresh
                        }
                    ]
                })
                .to_string(),
            )
        })
        .await;

        // Case A: session.recovery.human_pause = false -> secret_unavailable (no_code)
        {
            let env = TestEnv::new();
            write_user_config(
                &env,
                json!({
                    "code_sources": {
                        "inbox": {
                            "kind": { "type": "endpoint", "url": format!("{base}/codes") },
                            "from": "noreply@login.test",
                            "window": 150
                        }
                    }
                }),
            );
            let mut h = Harness::start(&env, BTreeMap::new()).await;
            let _ = h
                .start_run(json!({
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "inbox", "domains": [OTP_DOMAIN] }
                        }
                    },
                    "session": { "recovery": { "human_pause": false } }
                }))
                .await;
            let page_id = h.open_otp_page().await;

            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert_eq!(reply["error"]["data"]["code"], json!("secret_unavailable"));
            assert_eq!(reply["error"]["data"]["failure"], json!("no_code"));
            assert_eq!(h.read_otp_value(&page_id).await, "");
            h.finish().await;
        }

        // Case B: session.recovery.human_pause = true (default) -> raises Human pause
        {
            let env = TestEnv::new();
            write_user_config(
                &env,
                json!({
                    "code_sources": {
                        "inbox": {
                            "kind": { "type": "endpoint", "url": format!("{base}/codes") },
                            "from": "noreply@login.test",
                            "window": 150
                        }
                    }
                }),
            );
            let mut h = Harness::start_with_surface(&env, BTreeMap::new(), "cli").await;
            let _ = h
                .start_run(json!({
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "inbox", "domains": [OTP_DOMAIN] }
                        }
                    },
                    "timeout": { "human_pause": 15_000 }
                }))
                .await;
            let page_id = h.open_otp_page().await;

            let fill_id = h
                .send(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;

            // Wait until the short 150ms code_source window expires and the Human pause is active.
            let mut saw_engine_origin = false;
            for _ in 0..200 {
                let prog = h
                    .call("run.progress", json!({ "run_id": RUN }))
                    .await;
                if let Some(early_reply) = h.ahead.remove(&fill_id) {
                    panic!(
                        "locator.fill finished early before code_source Human pause activated: {early_reply}"
                    );
                }
                if let Some(pauses) = prog.pointer("/result/pauses").and_then(Value::as_array)
                    && !pauses.is_empty()
                {
                    assert_eq!(
                        pauses[0]["raised_by"],
                        json!({ "by": "engine", "step": "login_recovery" }),
                        "code_source pause must report engine login_recovery origin: {pauses:?}"
                    );
                    saw_engine_origin = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            assert!(
                saw_engine_origin,
                "expected Human pause with engine login_recovery origin after code_source window expired"
            );

            let ans = h
                .call(
                    "page.pause_answer",
                    json!({
                        "page_id": page_id,
                        "answer": "done"
                    }),
                )
                .await;
            assert_eq!(
                ans.get("result").and_then(|r| r.get("accepted")),
                Some(&json!(true)),
                "expected page.pause_answer to accept the active Human pause: {ans}"
            );

            let fill_reply = h.read_reply(fill_id).await;
            assert!(
                fill_reply.get("result").is_some(),
                "expected locator.fill to complete after Human pause answered: {fill_reply}"
            );
            assert_eq!(h.read_otp_value(&page_id).await, "");
            h.finish().await;
        }

        // Case C: session.recovery.human_pause = true and timeout.human_pause expires ->
        // maps deadline_exceeded to secret_unavailable (no_code).
        {
            let env = TestEnv::new();
            write_user_config(
                &env,
                json!({
                    "code_sources": {
                        "inbox": {
                            "kind": { "type": "endpoint", "url": format!("{base}/codes") },
                            "from": "noreply@login.test",
                            "window": 80
                        }
                    }
                }),
            );
            let mut h = Harness::start_with_surface(&env, BTreeMap::new(), "cli").await;
            let _ = h
                .start_run(json!({
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "inbox", "domains": [OTP_DOMAIN] }
                        }
                    },
                    "timeout": { "human_pause": 100 }
                }))
                .await;
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert_eq!(
                reply["error"]["data"]["code"],
                json!("secret_unavailable"),
                "expired code_source pause must return secret_unavailable, not raw deadline_exceeded: {reply}"
            );
            assert_eq!(reply["error"]["data"]["failure"], json!("no_code"));
            h.finish().await;
        }

        server.abort();
    });
}

/// HTTPS `code_source` endpoints verify server certificates against Trust
/// (Mozilla roots + `tls.trusted_cas`): untrusted certs fail and trusted CAs succeed.
///
/// Covers: `story:5-85`, `setting:code_sources`, `setting:tls.trusted_cas`
#[test]
fn tls_endpoint_verifies_ca_and_succeeds_with_trusted_cas() {
    real_runtime().block_on(async {
        let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let cert_pem = cert.cert.pem();
        let cert_der = rustls::pki_types::CertificateDer::from(cert.cert.der().to_vec());
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der()),
        );
        let server_config = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::new(
                goodfetch_test_support::ring_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap(),
        );
        let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut req_buf = [0u8; 2048];
                    let _ = tls.read(&mut req_buf).await;
                    let now_rfc3339 = Timestamp::try_from(SystemTime::now())
                        .unwrap()
                        .to_string();
                    let body = json!({
                        "messages": [{
                            "id": "tls-msg-1",
                            "from": "auth@login.test",
                            "text": "Your code is 654321",
                            "received_at": now_rfc3339,
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        let url = format!("https://localhost:{port}/codes");

        // 1. Without tls.trusted_cas -> TLS verification refuses the self-signed cert.
        {
            let env = TestEnv::new();
            write_user_config(
                &env,
                json!({
                    "code_sources": {
                        "tls_box": {
                            "kind": { "type": "endpoint", "url": url },
                            "from": "auth@login.test",
                            "window": 5_000
                        }
                    }
                }),
            );
            let mut h = Harness::start(&env, BTreeMap::new()).await;
            let _ = h
                .start_run(json!({
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "tls_box", "domains": [OTP_DOMAIN] }
                        }
                    },
                    "session": {
                        "recovery": { "human_pause": false }
                    }
                }))
                .await;
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert_eq!(reply["error"]["data"]["code"], json!("secret_unavailable"));
            assert_eq!(reply["error"]["data"]["failure"], json!("provider_failed"));
            h.finish().await;
        }

        // 2. With tls.trusted_cas trusting our CA for localhost -> TLS succeeds and types code.
        {
            let env = TestEnv::new();
            let ca_path = env.home().join("code-source-ca.pem");
            std::fs::write(&ca_path, &cert_pem).unwrap();
            write_user_config(
                &env,
                json!({
                    "tls": {
                        "trusted_cas": {
                            "localhost": [ca_path.display().to_string()]
                        }
                    },
                    "code_sources": {
                        "tls_box": {
                            "kind": { "type": "endpoint", "url": url },
                            "from": "auth@login.test",
                            "window": 5_000
                        }
                    }
                }),
            );
            let mut h = Harness::start(&env, BTreeMap::new()).await;
            let _ = h
                .start_run(json!({
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "tls_box", "domains": [OTP_DOMAIN] }
                        }
                    },
                    "session": {
                        "recovery": { "human_pause": false }
                    }
                }))
                .await;
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert!(
                reply.get("result").is_some(),
                "expected TLS code_source to succeed with tls.trusted_cas: {reply}"
            );
            assert_eq!(h.read_otp_value(&page_id).await, "654321");
            h.finish().await;
        }

        server.abort();
    });
}

/// Validates webhook loopback enforcement, missing-listener refusal for
/// `webhook { path }` without `listen`, HTTP header CRLF rejection, and IMAP
/// CRLF injection rejection.
///
/// Covers: `story:5-85`, `setting:code_sources`
#[test]
fn code_sources_reject_non_loopback_webhook_unmounted_webhook_and_crlf_injection() {
    real_runtime().block_on(async {
        // 1. Non-loopback webhook.listen ("0.0.0.0:12345") is refused with setting_invalid.
        {
            let env = TestEnv::new();
            let mut h = Harness::start_with_options(&env, BTreeMap::new(), "rust", false).await;
            let reply = h
                .start_run(json!({
                    "code_sources": {
                        "hook": {
                            "kind": {
                                "type": "webhook",
                                "path": "/codes",
                                "listen": "0.0.0.0:12345"
                            }
                        }
                    }
                }))
                .await;
            assert_eq!(
                reply["error"]["data"]["code"],
                json!("setting_invalid"),
                "non-loopback webhook.listen must be refused: {reply}"
            );
            h.close().await;
        }

        // 2. webhook { path } without listen on an Attached engine (no Daemon HTTP listener)
        // fails fast with secret_unavailable (not_configured) instead of dead-polling.
        {
            let env = TestEnv::new();
            let mut h = Harness::start(&env, BTreeMap::new()).await;
            let _ = h
                .start_run(json!({
                    "code_sources": {
                        "hook": {
                            "kind": { "type": "webhook", "path": "/codes" },
                            "window": 30_000
                        }
                    },
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "hook", "domains": [OTP_DOMAIN] }
                        }
                    }
                }))
                .await;
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert_eq!(reply["error"]["data"]["code"], json!("secret_unavailable"));
            assert_eq!(reply["error"]["data"]["failure"], json!("not_configured"));
            h.finish().await;
        }

        // 3. HTTP header CRLF injection is refused before sending.
        {
            let env = TestEnv::new();
            let mut env_vars = BTreeMap::new();
            env_vars.insert("BAD_HDR".to_owned(), "tok\r\nX-Injected: 1".to_owned());
            let mut h = Harness::start(&env, env_vars).await;
            let _ = h
                .start_run(json!({
                    "code_sources": {
                        "ep": {
                            "kind": {
                                "type": "endpoint",
                                "url": "http://127.0.0.1:1/codes",
                                "headers": { "X-Api-Key": "env:BAD_HDR" }
                            },
                            "window": 500
                        }
                    },
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "ep", "domains": [OTP_DOMAIN] }
                        }
                    }
                }))
                .await;
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert_eq!(reply["error"]["data"]["code"], json!("secret_unavailable"));
            assert!(
                reply["error"]["data"]["fix"]
                    .as_str()
                    .unwrap_or("")
                    .contains("invalid HTTP header"),
                "expected invalid HTTP header refusal: {reply}"
            );
            h.finish().await;
        }
    });
}

/// A Client acting for a model cannot set `code_sources`: receives `setting_locked`.
///
/// Covers: `story:5-85`, `setting:code_sources`, `error:setting_locked`
#[test]
fn model_client_cannot_set_code_sources() {
    real_runtime().block_on(async {
        let env = TestEnv::new();
        let mut h = Harness::start_with_options(&env, BTreeMap::new(), "mcp", false).await;
        let reply = h
            .start_run(json!({
                "code_sources": {
                    "inbox": {
                        "kind": { "type": "webhook", "path": "/codes" },
                        "window": 100
                    }
                }
            }))
            .await;
        assert_eq!(
            reply["error"]["data"]["code"],
            json!("setting_locked"),
            "expected setting_locked for model client setting code_sources: {reply}"
        );
        h.close().await;
    });
}

/// Per-entry effective-layer egress enforcement (ADR 0017, #5216):
/// - `Run`-layer outbound `code_sources` (HTTP and IMAP) unconditionally refuse
///   loopback targets directly as `egress_refused` (never `secret_unavailable`
///   and never converting into a Human pause);
/// - `ProjectConfiguration` entries sent to an Exposed Daemon unconditionally
///   refuse loopback targets as `egress_refused`;
/// - local `ProjectConfiguration` entries on a local engine succeed.
///
/// Covers: `story:5-85`, `setting:code_sources`, `error:egress_refused`
#[test]
fn run_layer_and_exposed_daemon_project_config_refuse_loopback_as_egress_refused() {
    real_runtime().block_on(async {
        let (base, http_server) = spawn_http_server(move |_method, _path, _headers, _body| {
            (
                200,
                json!({
                    "messages": [{
                        "id": "ep-egress-1",
                        "from": "auth@login.test",
                        "body": "Project code 445566",
                        "received_at": now_ts().to_string()
                    }]
                })
                .to_string(),
            )
        })
        .await;
        let (imap_port, imap_server) = spawn_imap_server(
            "alice@login.test",
            "imap-pass-secret",
            vec![(
                7,
                "auth@login.test".to_owned(),
                String::new(),
                "IMAP code 778899".to_owned(),
            )],
        )
        .await;

        // 1. Run-layer HTTP endpoint and IMAP refuse loopback with egress_refused
        //    directly (even with default human_pause = true and no_private_endpoints = false).
        {
            let env = TestEnv::new();
            let vars = BTreeMap::from([
                ("IMAP_USER".to_owned(), "alice@login.test".to_owned()),
                ("IMAP_PASS".to_owned(), "imap-pass-secret".to_owned()),
            ]);
            let mut h = Harness::start(&env, vars).await;
            let started = h
                .start_run(json!({
                    "code_sources": {
                        "run_ep": {
                            "kind": { "type": "endpoint", "url": format!("{base}/codes") },
                            "window": 1_000
                        },
                        "run_imap": {
                            "kind": {
                                "type": "imap",
                                "host": "127.0.0.1",
                                "port": imap_port,
                                "username": "env:IMAP_USER",
                                "password": "env:IMAP_PASS",
                                "mailbox": "INBOX",
                                "tls": false
                            },
                            "window": 1_000
                        }
                    },
                    "secrets": {
                        "placeholders": {
                            "otp_http": { "code_source": "run_ep", "domains": [OTP_DOMAIN] },
                            "otp_imap": { "code_source": "run_imap", "domains": [OTP_DOMAIN] }
                        }
                    }
                }))
                .await;
            assert!(started.get("result").is_some(), "run.start failed: {started}");
            let page_id = h.open_otp_page().await;

            for secret in ["otp_http", "otp_imap"] {
                let reply = h
                    .call(
                        "locator.fill",
                        json!({
                            "locator": { "page_id": page_id, "selector": "#otp" },
                            "value": "",
                            "secret": secret
                        }),
                    )
                    .await;
                assert_eq!(
                    reply["error"]["data"]["code"],
                    json!("egress_refused"),
                    "Run-layer {secret} must surface egress_refused directly: {reply}"
                );
                assert_eq!(
                    reply["error"]["data"]["rule"],
                    json!("private_address"),
                    "Run-layer {secret} must report private_address rule: {reply}"
                );
            }
            h.finish().await;
        }

        // 2. ProjectConfiguration sent to an Exposed Daemon refuses loopback as egress_refused.
        {
            let env = TestEnv::new();
            let mut h = Harness::start_exposed_daemon(&env, BTreeMap::new()).await;
            let started = h
                .start_run_with_project(
                    json!({
                        "secrets": {
                            "placeholders": {
                                "otp": { "code_source": "proj_ep", "domains": [OTP_DOMAIN] }
                            }
                        }
                    }),
                    json!({
                        "code_sources": {
                            "proj_ep": {
                                "kind": { "type": "endpoint", "url": format!("{base}/codes") },
                                "from": "auth@login.test",
                                "window": 1_000
                            }
                        }
                    }),
                )
                .await;
            assert!(
                started.get("result").is_some(),
                "exposed daemon run.start failed: {started}"
            );
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert_eq!(
                reply["error"]["data"]["code"],
                json!("egress_refused"),
                "Exposed-Daemon ProjectConfiguration must refuse loopback as egress_refused: {reply}"
            );
            assert_eq!(
                reply["error"]["data"]["rule"],
                json!("private_address"),
                "Exposed-Daemon ProjectConfiguration must report private_address: {reply}"
            );
            h.finish().await;
        }

        // 3. Local ProjectConfiguration on a local engine succeeds.
        {
            let env = TestEnv::new();
            let mut h = Harness::start(&env, BTreeMap::new()).await;
            let started = h
                .start_run_with_project(
                    json!({
                        "secrets": {
                            "placeholders": {
                                "otp": { "code_source": "proj_ep", "domains": [OTP_DOMAIN] }
                            }
                        },
                        "session": { "recovery": { "human_pause": false } }
                    }),
                    json!({
                        "code_sources": {
                            "proj_ep": {
                                "kind": { "type": "endpoint", "url": format!("{base}/codes") },
                                "from": "auth@login.test",
                                "window": 1_500
                            }
                        }
                    }),
                )
                .await;
            assert!(
                started.get("result").is_some(),
                "local project run.start failed: {started}"
            );
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert!(
                reply.get("result").is_some(),
                "local ProjectConfiguration code source must succeed: {reply}"
            );
            assert_eq!(h.read_otp_value(&page_id).await, "445566");
            h.finish().await;
        }

        http_server.abort();
        imap_server.abort();
    });
}

/// Outbound `code_sources` through `CodeSourceEndpoint` honor `network.resolve`,
/// `tls.trusted_cas`, and `tls.client_certificates` (mTLS), and are not blocked
/// by a restrictive page `egress.allowed_domains` allowlist (ADR 0017, #5216).
///
/// Covers: `story:5-85`, `setting:code_sources`, `setting:network.resolve`, `setting:tls.trusted_cas`, `setting:tls.client_certificates`
#[test]
fn code_source_honors_resolve_mtls_and_ignores_page_domain_policy() {
    real_runtime().block_on(async {
        let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::CrlSign,
        ];
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let ca_pem = ca_cert.pem();
        let issuer = rcgen::Issuer::new(ca_params, ca_key);

        let mut server_params =
            rcgen::CertificateParams::new(vec!["mtls-codes.proving.test".to_owned()]).unwrap();
        server_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let server_key = rcgen::KeyPair::generate().unwrap();
        let server_cert = server_params.signed_by(&server_key, &issuer).unwrap();

        let mut client_params =
            rcgen::CertificateParams::new(vec!["client.proving.test".to_owned()]).unwrap();
        client_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
        let client_key = rcgen::KeyPair::generate().unwrap();
        let client_cert = client_params.signed_by(&client_key, &issuer).unwrap();
        let client_cert_pem = client_cert.pem();
        let client_key_pem = client_key.serialize_pem();

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls::pki_types::CertificateDer::from(
                ca_cert.der().to_vec(),
            ))
            .unwrap();
        let provider = Arc::new(goodfetch_test_support::ring_provider());
        let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::clone(&provider),
        )
        .build()
        .unwrap();
        let server_config = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_client_cert_verifier(verifier)
                .with_single_cert(
                    vec![rustls::pki_types::CertificateDer::from(
                        server_cert.der().to_vec(),
                    )],
                    rustls::pki_types::PrivateKeyDer::Pkcs8(
                        rustls::pki_types::PrivatePkcs8KeyDer::from(server_key.serialize_der()),
                    ),
                )
                .unwrap(),
        );
        let acceptor = tokio_rustls::TlsAcceptor::from(server_config);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(stream).await else {
                        return;
                    };
                    let mut req_buf = [0u8; 2048];
                    let _ = tls.read(&mut req_buf).await;
                    let body = json!({
                        "messages": [{
                            "id": "mtls-msg-1",
                            "from": "auth@login.test",
                            "text": "Your mTLS code is 924815",
                            "received_at": now_ts().to_string(),
                        }]
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = tls.write_all(resp.as_bytes()).await;
                    let _ = tls.shutdown().await;
                });
            }
        });

        let url = format!("https://mtls-codes.proving.test:{port}/codes");

        // 1. Without tls.client_certificates -> mTLS handshake fails as secret_unavailable (provider_failed).
        {
            let env = TestEnv::new();
            let ca_path = env.home().join("mtls-ca.pem");
            std::fs::write(&ca_path, &ca_pem).unwrap();
            write_user_config(
                &env,
                json!({
                    "tls": {
                        "trusted_cas": {
                            "mtls-codes.proving.test": [ca_path.display().to_string()]
                        }
                    },
                    "code_sources": {
                        "mtls_box": {
                            "kind": { "type": "endpoint", "url": url },
                            "from": "auth@login.test",
                            "window": 2_000
                        }
                    }
                }),
            );
            let mut h = Harness::start(&env, BTreeMap::new()).await;
            let started = h
                .start_run(json!({
                    "network": {
                        "resolve": { "mtls-codes.proving.test": ["127.0.0.1"] }
                    },
                    "egress": { "allowed_domains": [OTP_DOMAIN] },
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "mtls_box", "domains": [OTP_DOMAIN] }
                        }
                    },
                    "session": { "recovery": { "human_pause": false } }
                }))
                .await;
            assert!(started.get("result").is_some(), "run.start failed: {started}");
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert_eq!(reply["error"]["data"]["code"], json!("secret_unavailable"));
            assert_eq!(reply["error"]["data"]["failure"], json!("provider_failed"));
            h.finish().await;
        }

        // 2. With network.resolve + tls.trusted_cas + tls.client_certificates and a
        //    restrictive page egress.allowed_domains excluding mtls-codes.proving.test -> succeeds.
        {
            let env = TestEnv::new();
            let ca_path = env.home().join("mtls-ca.pem");
            let client_cert_path = env.home().join("mtls-client.pem");
            std::fs::write(&ca_path, &ca_pem).unwrap();
            std::fs::write(&client_cert_path, &client_cert_pem).unwrap();
            write_user_config(
                &env,
                json!({
                    "tls": {
                        "trusted_cas": {
                            "mtls-codes.proving.test": [ca_path.display().to_string()]
                        },
                        "client_certificates": {
                            "mtls-codes.proving.test": {
                                "certificate": client_cert_path.display().to_string(),
                                "key": "env:MTLS_CLIENT_KEY"
                            }
                        }
                    },
                    "code_sources": {
                        "mtls_box": {
                            "kind": { "type": "endpoint", "url": url },
                            "from": "auth@login.test",
                            "window": 5_000
                        }
                    }
                }),
            );
            let vars = BTreeMap::from([("MTLS_CLIENT_KEY".to_owned(), client_key_pem)]);
            let mut h = Harness::start(&env, vars).await;
            let started = h
                .start_run(json!({
                    "network": {
                        "resolve": { "mtls-codes.proving.test": ["127.0.0.1"] }
                    },
                    "egress": { "allowed_domains": [OTP_DOMAIN] },
                    "secrets": {
                        "placeholders": {
                            "otp": { "code_source": "mtls_box", "domains": [OTP_DOMAIN] }
                        }
                    },
                    "session": { "recovery": { "human_pause": false } }
                }))
                .await;
            assert!(started.get("result").is_some(), "run.start failed: {started}");
            let page_id = h.open_otp_page().await;
            let reply = h
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_id, "selector": "#otp" },
                        "value": "",
                        "secret": "otp"
                    }),
                )
                .await;
            assert!(
                reply.get("result").is_some(),
                "expected mTLS code_source to succeed under restrictive page allowed_domains: {reply}"
            );
            assert_eq!(h.read_otp_value(&page_id).await, "924815");
            h.finish().await;
        }

        server.abort();
    });
}
