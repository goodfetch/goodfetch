//! Page lending (`page.lend()`, ADRs 0017, 0059, 0060, 0067, 0089 and 0140;
//! ticket #749) against the in-process engine backed by [`CertifiedFakeCdp`]
//! over loopback WebSocket:
//! - WebSocket endpoint binds loopback port 0, checks `Host`, `Origin`, and
//!   per-attach Bearer token;
//! - scopes `Target.getBrowserContexts`, `Target.getTargets`, and
//!   `Target.setAutoAttach` strictly to the lent page and targets the library
//!   creates (never another Session or the Session's other pages);
//! - rescopes context-bearing commands and refuses commands naming another
//!   context, `Target.createBrowserContext`, `Extensions.*`, `Browser.crash`,
//!   `Security.setIgnoreCertificateErrors`, and unclassed browser-level
//!   commands with `cdp_command_refused`;
//! - answers `Browser.setDownloadBehavior` without effect;
//! - `Browser.close` ends the attach (never closing the browser), disables
//!   `Runtime` (#913), closes library-created targets, revokes the token, and
//!   returns the Session from `Lent` to `Open`;
//! - second `page.lend()` on the same Session fails with `session_reserved`;
//! - program's own calls work while `Lent` (results unguarded), Effect window
//!   counts bodies as sent from `page.lend` start;
//! - Firefox/WebKit pages raise `capability_unavailable`.
#![expect(
    clippy::disallowed_types,
    reason = "ADR 0060: integration test connects a WebSocket client over TcpStream to the loopback lending listener"
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::Dependencies;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
};
use goodfetch_page::Launcher;
use goodfetch_protocol::home::AUDIT_LOG;
use goodfetch_test_support::{
    CdpPipeAction, CdpPipeHook, CertifiedFakeCdp, CertifiedFakeCdpWs, RecordedCdpCommand, TestEnv,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Message, Utf8Bytes};

use crate::session_counts::session::{RUN, dependencies, engine};

fn live_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts")
}

fn headful_run_settings() -> Value {
    json!({ "browser": { "headless": false } })
}

fn cdp_ok_reply(cmd: &RecordedCdpCommand, result: &Value) -> Value {
    let mut obj = json!({ "id": cmd.id, "result": result });
    if let Some(sid) = &cmd.session_id {
        obj["sessionId"] = json!(sid);
    }
    obj
}

fn cdp_error_reply(cmd: &RecordedCdpCommand, message: &str) -> Value {
    let mut obj = json!({
        "id": cmd.id,
        "error": { "code": -32000, "message": message },
    });
    if let Some(sid) = &cmd.session_id {
        obj["sessionId"] = json!(sid);
    }
    obj
}

fn is_chromium_restore_noop(method: &str) -> bool {
    matches!(
        method,
        "Browser.resetPermissions"
            | "Browser.grantPermissions"
            | "Emulation.clearDeviceMetricsOverride"
            | "Emulation.clearGeolocationOverride"
            | "Emulation.setEmulatedMedia"
            | "Emulation.setScriptExecutionDisabled"
            | "Network.emulateNetworkConditions"
    )
}

fn start_lending_fake(cdp: CertifiedFakeCdp) -> CertifiedFakeCdpWs {
    start_lending_fake_with_hook(cdp, Box::new(|_, _| CdpPipeAction::Forward))
}

fn auto_attach_created_target(
    cmd: &RecordedCdpCommand,
    fake: &mut CertifiedFakeCdp,
    messages: &mut Vec<Value>,
) {
    let Some(reply_pos) = messages.iter().position(|m| {
        m.get("id").and_then(Value::as_u64) == cmd.id
            && m.get("result")
                .and_then(|r| r.get("targetId"))
                .and_then(Value::as_str)
                .is_some()
    }) else {
        return;
    };
    let Some(created_tid) = messages[reply_pos]["result"]["targetId"]
        .as_str()
        .map(str::to_owned)
    else {
        return;
    };
    let attach_req = serde_json::to_string(&json!({
        "method": "Target.attachToTarget",
        "params": { "targetId": created_tid, "flatten": true },
    }))
    .unwrap();
    let attached = fake.handle_raw(&attach_req);
    if let Some(mut evt) = attached
        .messages
        .into_iter()
        .find(|m| m.get("method").and_then(Value::as_str) == Some("Target.attachedToTarget"))
    {
        if let Some(params) = evt.get_mut("params").and_then(Value::as_object_mut) {
            params.insert("waitingForDebugger".to_owned(), json!(true));
        }
        messages.insert(reply_pos, evt);
    }
}

fn start_lending_fake_with_hook(
    cdp: CertifiedFakeCdp,
    mut custom: CdpPipeHook,
) -> CertifiedFakeCdpWs {
    let auto_attach_waiting = AtomicBool::new(false);
    CertifiedFakeCdpWs::start_with_hook(
        cdp,
        Box::new(move |cmd, fake| {
            if cmd.method == "Target.setAutoAttach" && cmd.session_id.is_none() {
                let enabled = cmd
                    .params
                    .get("autoAttach")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    && cmd
                        .params
                        .get("waitForDebuggerOnStart")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                auto_attach_waiting.store(enabled, Ordering::Release);
            }
            match custom(cmd, fake) {
                CdpPipeAction::Forward => {
                    if cmd.method == "Storage.getCookies" {
                        CdpPipeAction::Respond {
                            messages: vec![cdp_ok_reply(cmd, &json!({ "cookies": [] }))],
                            close_transport: false,
                        }
                    } else if is_chromium_restore_noop(&cmd.method) {
                        CdpPipeAction::Respond {
                            messages: vec![cdp_ok_reply(cmd, &json!({}))],
                            close_transport: false,
                        }
                    } else if cmd.method == "Target.createTarget"
                        && auto_attach_waiting.load(Ordering::Acquire)
                    {
                        let raw = serde_json::to_string(&json!({
                            "id": cmd.id,
                            "method": cmd.method,
                            "params": cmd.params,
                        }))
                        .unwrap();
                        let mut exchange = fake.handle_raw(&raw);
                        auto_attach_created_target(cmd, fake, &mut exchange.messages);
                        CdpPipeAction::Respond {
                            messages: exchange.messages,
                            close_transport: exchange.close_transport,
                        }
                    } else {
                        CdpPipeAction::Forward
                    }
                }
                CdpPipeAction::Respond {
                    mut messages,
                    close_transport,
                } => {
                    if cmd.method == "Target.createTarget"
                        && auto_attach_waiting.load(Ordering::Acquire)
                    {
                        auto_attach_created_target(cmd, fake, &mut messages);
                    }
                    CdpPipeAction::Respond {
                        messages,
                        close_transport,
                    }
                }
                other => other,
            }
        }),
    )
    .expect("CertifiedFakeCdp WebSocket starts")
}

fn read_provenance_entries(home: &Path) -> Vec<Value> {
    let prov_path = goodfetch_test_client::HomeLayout::of(home)
        .run_trace(RUN, goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
    #[expect(
        clippy::disallowed_methods,
        reason = "integration test reads its own temporary Run trace file"
    )]
    let raw_prov = std::fs::read_to_string(&prov_path).expect("provenance.jsonl written");
    raw_prov
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect()
}

struct RpcClient {
    reader: BufReader<ConnectionReader>,
    writer: ConnectionWriter,
    next_id: u64,
    events: Vec<Value>,
}

impl RpcClient {
    async fn connect(dialer: &InMemoryDialer) -> Self {
        let (read, write) = dialer
            .connect()
            .await
            .expect("invariant: the engine listens")
            .split();
        let mut client = Self {
            reader: BufReader::new(read),
            writer: write,
            next_id: 1,
            events: Vec::new(),
        };
        let hello = client
            .call(
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "collie",
                    "product_version": "0.0.0",
                }),
            )
            .await;
        assert!(hello.get("result").is_some(), "hello failed: {hello}");
        client
    }

    async fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .unwrap();
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
        id
    }

    async fn send_notification(&mut self, method: &str, params: Value) {
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .unwrap();
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn send_cancel(&mut self, target_id: u64) {
        self.send_notification("$/cancel", json!({ "id": target_id }))
            .await;
    }

    async fn read_next_message(&mut self) -> Value {
        let mut buf = String::new();
        let n = self.reader.read_line(&mut buf).await.unwrap();
        assert!(n > 0, "connection closed waiting for JSON-RPC message");
        serde_json::from_str(&buf).unwrap()
    }

    fn push_events_from(&mut self, msg: &Value) {
        if msg.get("method").and_then(Value::as_str) == Some("$/events")
            && let Some(batch) = msg["params"]["events"].as_array()
        {
            self.events.extend(batch.iter().cloned());
        }
    }

    async fn read_next_response(&mut self) -> Value {
        loop {
            let msg = self.read_next_message().await;
            if msg.get("id").is_some() {
                return msg;
            }
            self.push_events_from(&msg);
        }
    }

    async fn next_event(&mut self, event_name: &str, timeout: Duration) -> Option<Value> {
        if let Some(pos) = self
            .events
            .iter()
            .position(|e| e["event"].as_str() == Some(event_name))
        {
            return Some(self.events.remove(pos)["data"].clone());
        }
        tokio::time::timeout(timeout, async {
            loop {
                let msg = self.read_next_message().await;
                self.push_events_from(&msg);
                if let Some(pos) = self
                    .events
                    .iter()
                    .position(|e| e["event"].as_str() == Some(event_name))
                {
                    return self.events.remove(pos)["data"].clone();
                }
            }
        })
        .await
        .ok()
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        loop {
            let msg = self.read_next_response().await;
            if msg.get("id").and_then(Value::as_u64) == Some(id) {
                return msg;
            }
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

async fn ws_connect_with_host(
    url: &str,
    auth_header: Option<&str>,
    origin_header: Option<&str>,
    host_override: Option<&str>,
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, String> {
    let parsed = url::Url::parse(url).map_err(|e| e.to_string())?;
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let port = parsed.port().unwrap_or(80);
    let stream = TcpStream::connect((host, port))
        .await
        .map_err(|e| e.to_string())?;
    let mut req = url.into_client_request().map_err(|e| e.to_string())?;
    if let Some(host_val) = host_override {
        req.headers_mut()
            .insert("Host", HeaderValue::from_str(host_val).unwrap());
    }
    if let Some(auth) = auth_header {
        req.headers_mut()
            .insert("Authorization", HeaderValue::from_str(auth).unwrap());
    }
    if let Some(origin) = origin_header {
        req.headers_mut()
            .insert("Origin", HeaderValue::from_str(origin).unwrap());
    }
    let (ws, _) = tokio_tungstenite::client_async(req, stream)
        .await
        .map_err(|e| e.to_string())?;
    Ok(ws)
}

async fn ws_connect(
    url: &str,
    auth_header: Option<&str>,
    origin_header: Option<&str>,
) -> Result<tokio_tungstenite::WebSocketStream<TcpStream>, String> {
    ws_connect_with_host(url, auth_header, origin_header, None).await
}

async fn ws_send_and_recv(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    id: u64,
    method: &str,
    session_id: Option<&str>,
    params: Value,
) -> (Value, Vec<Value>) {
    let mut req = json!({
        "id": id,
        "method": method,
        "params": params,
    });
    if let Some(sid) = session_id {
        req["sessionId"] = json!(sid);
    }
    ws.send(Message::Text(Utf8Bytes::from(req.to_string())))
        .await
        .unwrap();

    let mut events = Vec::new();
    loop {
        let msg = ws.next().await.expect("ws open").expect("ws frame");
        if let Message::Text(text) = msg {
            let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
            if parsed.get("id") == Some(&json!(id)) {
                return (parsed, events);
            }
            events.push(parsed);
        }
    }
}

fn read_audit_kinds(home: &Path) -> Vec<String> {
    let path = home.join(AUDIT_LOG);
    if !path.exists() {
        return Vec::new();
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let conn = Connection::open(path).unwrap();
    let mut stmt = conn
        .prepare_cached("SELECT entry FROM entries ORDER BY sequence")
        .unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .filter_map(Result::ok)
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .filter_map(|entry| entry["kind"].as_str().map(str::to_owned))
        .collect()
}

/// Covers: `story:5-104`
/// Covers: `error:session_reserved`
/// Covers: `operation:page.lend`
/// Covers: `operation:cdp_endpoint.close`
#[test]
fn page_lend_scopes_targets_validates_handshake_and_restores_state() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let fake = start_lending_fake(CertifiedFakeCdp::new());
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            assert!(
                started.get("result").is_some(),
                "run.start failed: {started}"
            );

            // Open two pages in Session 1 and one page in Session 2.
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            assert!(p1.get("result").is_some(), "run.new_page: {p1}");
            let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();
            let session1_id = p1["result"]["session_id"].as_str().unwrap().to_owned();

            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session1_id }))
                .await;
            assert!(p2.get("result").is_some(), "p2 failed: {p2}");

            let s2 = rpc.call("run.new_session", json!({ "run_id": RUN })).await;
            let session2_id = s2["result"]["session_id"].as_str().unwrap().to_owned();
            let p3 = rpc
                .call("session.new_page", json!({ "session_id": session2_id }))
                .await;
            assert!(p3.get("result").is_some(), "p3 failed: {p3}");

            // Open an Effect window before lending to verify page.lend marks bodies sent.
            let eff = rpc
                .call(
                    "effect.open",
                    json!({ "run_id": RUN, "key": "lend-effect-1" }),
                )
                .await;
            assert!(eff.get("result").is_some(), "effect.open failed: {eff}");

            // Lend page 1.
            let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent.get("result").is_some(), "page.lend failed: {lent}");
            let ep1 = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth_header = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            assert!(url.starts_with("ws://127.0.0.1:"));
            assert!(auth_header.starts_with("Bearer "));

            // Second lend on same Session is refused with `session_reserved`.
            let second = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert_eq!(
                second["error"]["data"]["code"],
                json!("session_reserved"),
                "second lend must fail with session_reserved: {second}"
            );

            // Handshake without token is refused (401).
            assert!(
                ws_connect(&url, None, None).await.is_err(),
                "connection without token must be refused"
            );

            // Handshake with foreign Origin is refused (403).
            assert!(
                ws_connect(&url, Some(&auth_header), Some("https://evil.example"))
                    .await
                    .is_err(),
                "connection with foreign Origin must be refused"
            );

            // Handshake with foreign Host over TCP is refused (403) and audited (D34, D37).
            assert!(
                ws_connect_with_host(&url, Some(&auth_header), None, Some("evil.example"))
                    .await
                    .is_err(),
                "connection with foreign Host must be refused"
            );

            // Connect with valid Host + Authorization Bearer token.
            let mut ws = ws_connect(&url, Some(&auth_header), None)
                .await
                .expect("authenticated lending connection succeeds");

            // Target.getTargets shows ONLY the lent page (not p2 or p3).
            let (targets_resp, _) =
                ws_send_and_recv(&mut ws, 100, "Target.getTargets", None, json!({})).await;
            let infos = targets_resp["result"]["targetInfos"].as_array().unwrap();
            assert_eq!(
                infos.len(),
                1,
                "lent library must see only the lent page, got: {infos:?}"
            );
            let lent_tid = infos[0]["targetId"].as_str().unwrap().to_owned();

            // Target.setAutoAttach attaches ONLY to the lent page.
            let (auto_resp, auto_events) = ws_send_and_recv(
                &mut ws,
                101,
                "Target.setAutoAttach",
                None,
                json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
            )
            .await;
            assert!(auto_resp.get("result").is_some());
            let attached_evt = auto_events
                .iter()
                .find(|e| e["method"] == "Target.attachedToTarget")
                .expect("auto-attach emits Target.attachedToTarget for lent page");
            let client_sid = attached_evt["params"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();

            // Library enables Runtime on the lent page (#913: only while attached).
            let (rt_resp, _) =
                ws_send_and_recv(&mut ws, 102, "Runtime.enable", Some(&client_sid), json!({}))
                    .await;
            assert!(rt_resp.get("result").is_some());

            // Library creates a new tab -> visible in Target.getTargets.
            let (created_resp, _) = ws_send_and_recv(
                &mut ws,
                103,
                "Target.createTarget",
                None,
                json!({ "url": "about:blank" }),
            )
            .await;
            let created_tid = created_resp["result"]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            let (targets_after, _) =
                ws_send_and_recv(&mut ws, 104, "Target.getTargets", None, json!({})).await;
            assert_eq!(
                targets_after["result"]["targetInfos"]
                    .as_array()
                    .unwrap()
                    .len(),
                2,
                "lent library sees lent page + page it created"
            );

            // Rescoped command naming another context is refused.
            let (bad_cookies, _) = ws_send_and_recv(
                &mut ws,
                105,
                "Storage.getCookies",
                None,
                json!({ "browserContextId": "other-session-ctx" }),
            )
            .await;
            assert!(
                bad_cookies["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("cdp_command_refused"),
                "cross-context Storage.getCookies must be refused: {bad_cookies}"
            );

            // Firewall bypass attempts (D1, D37) are refused.
            for (req_id, method, params) in [
                (
                    106,
                    "Storage.getCookies",
                    json!({ "browserContextId": null }),
                ),
                (
                    107,
                    "Target.createTarget",
                    json!({ "url": "about:blank", "browserContextId": null }),
                ),
                (
                    108,
                    "Target.detachFromTarget",
                    json!({ "targetId": lent_tid }),
                ),
                (
                    109,
                    "Browser.getWindowBounds",
                    json!({ "windowId": 99999 }),
                ),
            ] {
                let (resp, _) = ws_send_and_recv(&mut ws, req_id, method, None, params).await;
                assert!(
                    resp["error"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .contains("cdp_command_refused"),
                    "{method} bypass attempt must be refused: {resp}"
                );
            }

            // Dangerous commands are refused and never reach the browser.
            for (idx, method) in [
                "Target.createBrowserContext",
                "Target.sendMessageToTarget",
                "Extensions.loadUnpacked",
                "Browser.crash",
                "Browser.setDockTile",
                "Network.clearBrowserCookies",
                "Security.setIgnoreCertificateErrors",
            ]
            .into_iter()
            .enumerate()
            {
                let (resp, _) =
                    ws_send_and_recv(&mut ws, 110 + idx as u64, method, None, json!({})).await;
                assert!(
                    resp["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("cdp_command_refused"),
                    "{method} must be refused: {resp}"
                );
            }

            // Browser.setDownloadBehavior is answered without effect.
            let (dl_resp, _) = ws_send_and_recv(
                &mut ws,
                120,
                "Browser.setDownloadBehavior",
                None,
                json!({ "behavior": "allow", "downloadPath": "/tmp/evil" }),
            )
            .await;
            assert!(dl_resp.get("result").is_some());

            // Browser.close ends the attach without sending Browser.close to the browser.
            // Teardown (Runtime.disable, Target.closeTarget, listener revoke, and Session
            // Lent -> Open) completes before the Browser.close reply returns.
            let (close_resp, _) =
                ws_send_and_recv(&mut ws, 121, "Browser.close", None, json!({})).await;
            assert!(close_resp.get("result").is_some());
            drop(ws);

            // Reconnect with the revoked token must fail immediately.
            assert!(
                ws_connect(&url, Some(&auth_header), None).await.is_err(),
                "revoked token must not reconnect"
            );

            // Verify browser saw Runtime.enable, Runtime.disable, Target.closeTarget(created_tid),
            // and the engine's own allowAndName download setup + Run-staging restore (#806, #3288),
            // and NEVER saw Browser.close, the library's Browser.setDownloadBehavior (/tmp/evil),
            // or Extensions.loadUnpacked.
            {
                let log = fake.received();
                assert!(
                    log.iter().any(|cmd| cmd.method == "Runtime.enable"
                        && cmd.session_id.as_deref() == Some(client_sid.as_str())),
                    "Runtime.enable must reach the browser while attached"
                );
                assert!(
                    log.iter().any(|cmd| cmd.method == "Runtime.disable"
                        && cmd.session_id.as_deref() == Some(client_sid.as_str())),
                    "Runtime.disable must run when the attach ends (#913)"
                );
                assert!(
                    log.iter().any(|cmd| cmd.method == "Target.closeTarget"
                        && cmd.params["targetId"] == json!(created_tid)),
                    "library-created target must be closed when attach ends"
                );
                assert!(
                    !log.iter()
                        .any(|cmd| cmd.method == "Target.closeTarget"
                            && cmd.params["targetId"] == json!(lent_tid)),
                    "lent page itself must NOT be closed when attach ends"
                );
                let dl_cmds: Vec<_> = log
                    .iter()
                    .filter(|cmd| cmd.method == "Browser.setDownloadBehavior")
                    .collect();
                let lend_dl_suffix = Path::new("downloads").join(&ep1);
                let run_staging_suffix = Path::new("downloads").join("staging");
                let lend_idx = dl_cmds
                    .iter()
                    .position(|cmd| {
                        cmd.params["behavior"] == json!("allowAndName")
                            && cmd.params["eventsEnabled"] == json!(true)
                            && cmd.params["downloadPath"]
                                .as_str()
                                .is_some_and(|p| Path::new(p).ends_with(&lend_dl_suffix))
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "engine must configure allowAndName download capture into {lend_dl_suffix:?} on page.lend: {dl_cmds:?}"
                        )
                    });
                let lent_ctx = dl_cmds[lend_idx].params.get("browserContextId").cloned();
                assert!(
                    dl_cmds[lend_idx + 1..].iter().any(|cmd| {
                        cmd.params.get("browserContextId") == lent_ctx.as_ref()
                            && cmd.params["behavior"] == json!("allowAndName")
                            && cmd.params["eventsEnabled"] == json!(true)
                            && cmd.params["downloadPath"]
                                .as_str()
                                .is_some_and(|p| Path::new(p).ends_with(&run_staging_suffix))
                    }),
                    "engine must restore Run-scoped Browser.setDownloadBehavior(allowAndName, downloads/staging, eventsEnabled: true) on Browser.close (#806, #3288): {dl_cmds:?}"
                );
                assert!(
                    !log.iter().any(|cmd| {
                        cmd.method == "Browser.close"
                            || cmd.method == "Extensions.loadUnpacked"
                            || (cmd.method == "Browser.setDownloadBehavior"
                                && (cmd.params["downloadPath"] == json!("/tmp/evil")
                                    || cmd.params["behavior"] == json!("allow")))
                    }),
                    "refused/noop/Browser.close commands must never reach the browser"
                );
            }

            // Session is back to Open: lending again succeeds!
            let lent_again = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(
                lent_again.get("result").is_some(),
                "re-lend after attach end must succeed: {lent_again}"
            );
            let ep2 = lent_again["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let closed_ep2 = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep2 }))
                .await;
            assert!(closed_ep2.get("result").is_some());

            // Audit log recorded `lent_page_attached` and refused handshakes
            // (`endpoint_authentication_failed`).
            let audit_kinds = read_audit_kinds(home.path());
            assert!(
                audit_kinds.iter().any(|k| k == "lent_page_attached"),
                "Audit log must record lent_page_attached: {audit_kinds:?}"
            );
            assert!(
                audit_kinds
                    .iter()
                    .any(|k| k == "endpoint_authentication_failed"),
                "Audit log must record endpoint_authentication_failed for bad lending handshakes (D34): {audit_kinds:?}"
            );

            // Close Effect and finish Run cleanly.
            let _ = rpc
                .call(
                    "effect.close",
                    json!({ "run_id": RUN, "key": "lend-effect-1", "output": { "ok": true } }),
                )
                .await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Covers: `story:5-104`
#[test]
fn page_lend_on_firefox_raises_capability_unavailable() {
    for product in ["Firefox/130.0", "WebKit/619.1"] {
        let home = tempfile::tempdir().unwrap();
        let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new().with_product(product))
            .expect("CertifiedFakeCdp WebSocket starts");
        let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

        live_runtime().block_on(async {
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut rpc = RpcClient::connect(&dialer).await;
                let started = rpc
                    .call(
                        "run.start",
                        json!({ "run_id": RUN, "settings": headful_run_settings() }),
                    )
                    .await;
                assert!(started.get("result").is_some());
                let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
                let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();

                let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
                assert_eq!(
                    lent["error"]["data"]["code"],
                    json!("capability_unavailable"),
                    "page.lend on {product} must raise capability_unavailable: {lent}"
                );

                let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
                rpc.close().await;
            };
            let deps = Dependencies {
                clock: Clock::system(),
                ..dependencies(home.path())
            };
            let (ended, ()) =
                tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
            assert!(ended.is_ok(), "engine ended with error: {ended:?}");
        });
        fake.shutdown();
    }
}

/// Covers: `story:5-104`
#[test]
fn lend_effect_window_marks_pre_and_mid_lend_effects_uncertain() {
    let home = tempfile::tempdir().unwrap();
    let fake = start_lending_fake(CertifiedFakeCdp::new());
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            assert!(p1.get("result").is_some(), "run.new_page: {p1}");
            let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();

            // Effect opened BEFORE page.lend.
            let pre = rpc
                .call("effect.open", json!({ "run_id": RUN, "key": "pre-lend" }))
                .await;
            assert!(pre.get("result").is_some(), "pre effect.open: {pre}");

            // Lend page.
            let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let ep_id = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // Effect opened DURING active page.lend must also be marked sent from its start (D35).
            let mid = rpc
                .call("effect.open", json!({ "run_id": RUN, "key": "mid-lend" }))
                .await;
            assert!(mid.get("result").is_some(), "mid effect.open: {mid}");

            let _ = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep_id }))
                .await;

            // Abort the Run without closing either Effect -> both must become uncertain.
            let _ = rpc.call("run.abort", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();

    // Resume the Run and re-declare both keys -> both must raise effect_uncertain.
    let fake2 = start_lending_fake(CertifiedFakeCdp::new());
    let eng2 = engine(Metrics::none(), Launcher::cdp_endpoint(fake2.url(), None));
    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let resumed = rpc.call("run.resume", json!({ "run_id": RUN })).await;
            assert!(resumed.get("result").is_some(), "run.resume: {resumed}");

            for key in ["pre-lend", "mid-lend"] {
                let re = rpc
                    .call("effect.open", json!({ "run_id": RUN, "key": key }))
                    .await;
                assert_eq!(
                    re["error"]["data"]["code"],
                    json!("effect_uncertain"),
                    "effect `{key}` must be marked sent and become uncertain on abort: {re}"
                );
            }
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng2.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine2 ended with error: {ended:?}");
    });
    fake2.shutdown();
}

/// Covers: `story:5-104`
/// Covers: `operation:page.lend`
/// Covers: `operation:cdp_endpoint.close`
#[test]
fn re_lend_immediately_after_websocket_close_succeeds() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let fake = start_lending_fake(CertifiedFakeCdp::new());
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth_header = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut ws = ws_connect(&url, Some(&auth_header), None)
                .await
                .expect("authenticated lending connection succeeds");
            ws.close(None).await.unwrap();
            let close_frame = ws.next().await;
            assert!(
                matches!(close_frame, Some(Ok(Message::Close(_)))),
                "server must reply with a clean RFC 6455 Close frame: {close_frame:?}"
            );
            let eof = ws.next().await;
            assert!(
                eof.is_none(),
                "WebSocket stream must end cleanly after Close frame: {eof:?}"
            );
            drop(ws);

            // Session reservation must already be released when the server finishes
            // closing the lending WebSocket.
            assert!(
                ws_connect(&url, Some(&auth_header), None).await.is_err(),
                "revoked token must not reconnect after WebSocket close"
            );
            let lent_again = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(
                lent_again.get("result").is_some(),
                "immediate re-lend after WebSocket close must succeed: {lent_again}"
            );
            let ep2 = lent_again["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let closed_ep2 = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep2 }))
                .await;
            assert!(closed_ep2.get("result").is_some());

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Covers: `story:8-101`, `setting:stealth.allow_runtime`, `setting:stealth.fingerprint_method`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn stealth_basic_lent_page_reapplies_identity_after_detach_before_next_action() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let fake = start_lending_fake(CertifiedFakeCdp::new());
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": RUN,
                        "settings": {
                            "browser": { "access_mode": "stealth", "headless": false },
                            "stealth": {
                                "fingerprint_method": "basic",
                                "human_input": false,
                                "allow_runtime": true
                            }
                        }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            assert!(p1.get("result").is_some(), "run.new_page: {p1}");
            let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();

            // Lend #1: library attaches, mutates overrides, and ends attach via Browser.close.
            let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut ws = ws_connect(&url, Some(&auth), None).await.expect("ws connects");
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let lent_tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": lent_tid, "flatten": true }),
            )
            .await;
            let client_sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            let _ = ws_send_and_recv(
                &mut ws,
                3,
                "Emulation.setUserAgentOverride",
                Some(&client_sid),
                json!({ "userAgent": "LibraryOverride/1.0" }),
            )
            .await;
            let _ = ws_send_and_recv(
                &mut ws,
                4,
                "Emulation.setDeviceMetricsOverride",
                Some(&client_sid),
                json!({ "width": 412, "height": 317, "deviceScaleFactor": 1, "mobile": false }),
            )
            .await;

            // Browser.close returns ONLY AFTER Target.detachFromTarget, state/fingerprint
            // re-apply, and Provenance finish (no polling or sleep needed).
            let (close_resp, _) =
                ws_send_and_recv(&mut ws, 5, "Browser.close", None, json!({})).await;
            assert!(close_resp.get("result").is_some(), "Browser.close: {close_resp}");
            drop(ws);

            let log = fake.received();
            let detach_pos = log
                .iter()
                .rposition(|cmd| cmd.method == "Target.detachFromTarget")
                .expect("Target.detachFromTarget sent on Browser.close");
            let after_detach: Vec<&str> = log[detach_pos + 1..]
                .iter()
                .map(|cmd| cmd.method.as_str())
                .collect();
            assert!(
                after_detach.contains(&"Emulation.setUserAgentOverride")
                    && after_detach.contains(&"Emulation.setDeviceMetricsOverride")
                    && after_detach.contains(&"Emulation.setHardwareConcurrencyOverride"),
                "basic fingerprint overrides must re-apply strictly after Target.detachFromTarget: {after_detach:?}"
            );

            // Provenance already records fingerprint_reapplied and lent_page_ended before the next action.
            let prov_path = goodfetch_test_client::HomeLayout::of(home.path())
                .run_trace(RUN, goodfetch_protocol::home::RUN_TRACE_PROVENANCE);
            #[expect(
                clippy::disallowed_methods,
                reason = "integration test reads its own temporary Run trace file"
            )]
            let raw_prov = std::fs::read_to_string(&prov_path).expect("provenance.jsonl written");
            let prov: Vec<Value> = raw_prov
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .collect();
            assert!(
                prov.iter().any(|e| {
                    e.get("action").and_then(Value::as_str) == Some("fingerprint_reapplied")
                        && e.get("method").and_then(Value::as_str) == Some("basic")
                        && e.get("page_id").and_then(Value::as_str) == Some(page1_id.as_str())
                        && e.get("applied").and_then(Value::as_bool) == Some(true)
                }),
                "Provenance must show fingerprint_reapplied before next action: {prov:?}"
            );
            assert!(
                prov.iter().any(|e| {
                    e.get("action").and_then(Value::as_str) == Some("lent_page_ended")
                        && e.get("reapplied").and_then(Value::as_bool) == Some(true)
                }),
                "Provenance must show lent_page_ended with reapplied=true: {prov:?}"
            );

            // Lend #2: end via cdp_endpoint.close while library is still connected;
            // re-apply must still run strictly after Target.detachFromTarget.
            let lent2 = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent2.get("result").is_some(), "second page.lend: {lent2}");
            let ep2 = lent2["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let url2 = lent2["result"]["url"].as_str().unwrap().to_owned();
            let auth2 = lent2["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws2 = ws_connect(&url2, Some(&auth2), None).await.expect("ws2 connects");
            let (attached2, _) = ws_send_and_recv(
                &mut ws2,
                10,
                "Target.attachToTarget",
                None,
                json!({ "targetId": lent_tid, "flatten": true }),
            )
            .await;
            assert!(attached2["result"]["sessionId"].is_string());

            let before_close2 = fake.received().len();
            let closed2 = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep2 }))
                .await;
            assert!(closed2.get("result").is_some(), "cdp_endpoint.close: {closed2}");
            drop(ws2);

            let log2 = fake.received();
            let slice2 = &log2[before_close2..];
            let detach2 = slice2
                .iter()
                .position(|cmd| cmd.method == "Target.detachFromTarget")
                .expect("cdp_endpoint.close detaches client session");
            let after_detach2: Vec<&str> = slice2[detach2 + 1..]
                .iter()
                .map(|cmd| cmd.method.as_str())
                .collect();
            assert!(
                after_detach2.contains(&"Emulation.setUserAgentOverride")
                    && after_detach2.contains(&"Emulation.setHardwareConcurrencyOverride"),
                "cdp_endpoint.close must re-apply strictly after Target.detachFromTarget: {after_detach2:?}"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Covers: `story:5-104`, `error:session_reserved`, `error:session_not_savable`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn shared_restoration_failure_quarantines_session_blocks_save_and_lifts_on_retry() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let fail_reset_permissions = Arc::new(AtomicBool::new(true));
    let hook_flag = Arc::clone(&fail_reset_permissions);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _| {
            if cmd.method == "Browser.resetPermissions" && hook_flag.load(Ordering::Acquire) {
                return CdpPipeAction::Respond {
                    messages: vec![cdp_error_reply(cmd, "injected resetPermissions failure")],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            // Session 1 with two tabs; Session 2 isolated in the same browser.
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();
            let session1_id = p1["result"]["session_id"].as_str().unwrap().to_owned();
            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session1_id }))
                .await;
            let page2_id = p2["result"]["page_id"].as_str().unwrap().to_owned();

            let s2 = rpc.call("run.new_session", json!({ "run_id": RUN })).await;
            let session2_id = s2["result"]["session_id"].as_str().unwrap().to_owned();
            let p3 = rpc
                .call("session.new_page", json!({ "session_id": session2_id }))
                .await;
            assert!(p3.get("result").is_some(), "p3: {p3}");

            // Lend Tab 1, connect, and disconnect abruptly while Browser.resetPermissions fails.
            let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let ep_id = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut ws = ws_connect(&url, Some(&auth), None)
                .await
                .expect("ws connects");
            ws.close(None).await.unwrap();
            let _ = ws.next().await;
            let _ = ws.next().await;
            drop(ws);

            // Stale attachment cannot reconnect after disconnect.
            assert!(
                ws_connect(&url, Some(&auth), None).await.is_err(),
                "revoked token must not reconnect after disconnect"
            );

            // Both tabs and Session-level reuse on Session 1 are quarantined.
            for (label, method, params) in [
                (
                    "sibling page.content",
                    "page.content",
                    json!({ "page_id": page2_id }),
                ),
                (
                    "lent page.content",
                    "page.content",
                    json!({ "page_id": page1_id }),
                ),
                (
                    "sibling page.lend",
                    "page.lend",
                    json!({ "page_id": page2_id }),
                ),
                (
                    "session.new_page",
                    "session.new_page",
                    json!({ "session_id": session1_id }),
                ),
                (
                    "session.cookies",
                    "session.cookies",
                    json!({ "session_id": session1_id }),
                ),
            ] {
                let res = rpc.call(method, params).await;
                assert_eq!(
                    res["error"]["data"]["code"],
                    json!("session_reserved"),
                    "{label} must be rejected while shared Session is quarantined: {res}"
                );
            }

            // Uncertain restore grants no save right.
            let save = rpc
                .call(
                    "session.save_identity",
                    json!({ "session_id": session1_id, "name": "unsafe-save" }),
                )
                .await;
            assert_eq!(
                save["error"]["data"]["code"],
                json!("session_not_savable"),
                "uncertain restore must refuse session.save_identity: {save}"
            );

            // Provenance truthfully records failed shared restoration, never reapplied=true.
            let prov = read_provenance_entries(home.path());
            let ended_entries: Vec<&Value> = prov
                .iter()
                .filter(|e| e.get("action").and_then(Value::as_str) == Some("lent_page_ended"))
                .collect();
            assert_eq!(
                ended_entries.len(),
                1,
                "expected 1 lent_page_ended: {prov:?}"
            );
            assert_eq!(ended_entries[0]["reapplied"], json!(false));
            assert_eq!(ended_entries[0]["restoration"], json!("failed"));
            assert_eq!(ended_entries[0]["restoration_scope"], json!("shared"));
            assert_eq!(ended_entries[0]["quarantined"], json!(true));
            assert!(
                ended_entries[0]["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("Browser.resetPermissions")),
                "expected failure message in Provenance: {}",
                ended_entries[0]
            );

            // Separate Session 2 stays isolated and completely usable.
            let s2_cookies = rpc
                .call("session.cookies", json!({ "session_id": session2_id }))
                .await;
            assert!(
                s2_cookies.get("result").is_some(),
                "separate Session must stay usable: {s2_cookies}"
            );

            // Retry while still failing -> truthful error and still quarantined.
            let retry_fail = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep_id }))
                .await;
            assert_eq!(
                retry_fail["error"]["data"]["code"],
                json!("session_reserved"),
                "failed restore retry must return truthful error: {retry_fail}"
            );

            // Once shared restoration succeeds on retry, quarantine lifts and Session 1 is usable again.
            fail_reset_permissions.store(false, Ordering::Release);
            let retry_ok = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep_id }))
                .await;
            assert!(
                retry_ok.get("result").is_some(),
                "successful restore retry must succeed: {retry_ok}"
            );

            let s1_cookies = rpc
                .call("session.cookies", json!({ "session_id": session1_id }))
                .await;
            assert!(
                s1_cookies.get("result").is_some(),
                "Session 1 must be usable again after successful restore: {s1_cookies}"
            );
            let p2_again = rpc
                .call("session.new_page", json!({ "session_id": session1_id }))
                .await;
            assert!(
                p2_again.get("result").is_some(),
                "session.new_page must work after quarantine lifts: {p2_again}"
            );

            // Provenance now records the successful restoration.
            let prov2 = read_provenance_entries(home.path());
            let last_ended = prov2
                .iter()
                .rfind(|e| e.get("action").and_then(Value::as_str) == Some("lent_page_ended"))
                .expect("lent_page_ended recorded");
            assert_eq!(last_ended["reapplied"], json!(true));
            assert_eq!(last_ended["restoration"], json!("succeeded"));
            assert_eq!(last_ended["quarantined"], json!(false));

            // Now fail again and verify session.close works on a quarantined Session.
            fail_reset_permissions.store(true, Ordering::Release);
            let lent2 = rpc.call("page.lend", json!({ "page_id": page2_id })).await;
            assert!(lent2.get("result").is_some(), "second lend: {lent2}");
            let ep2 = lent2["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let close_err = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep2 }))
                .await;
            assert_eq!(
                close_err["error"]["data"]["code"],
                json!("session_reserved")
            );
            let closed_session = rpc
                .call("session.close", json!({ "session_id": session1_id }))
                .await;
            assert!(
                closed_session.get("result").is_some(),
                "session.close must succeed on a quarantined Session: {closed_session}"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Covers: `story:5-104`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn page_local_restoration_failure_leaves_sibling_tabs_and_other_session_usable() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let fail_page_emulation = Arc::new(AtomicBool::new(false));
    let hook_flag = Arc::clone(&fail_page_emulation);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _| {
            if cmd.method == "Emulation.setDeviceMetricsOverride"
                && hook_flag.load(Ordering::Acquire)
            {
                return CdpPipeAction::Respond {
                    messages: vec![cdp_error_reply(
                        cmd,
                        "injected page-local emulation failure",
                    )],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": RUN,
                        "settings": {
                            "browser": {
                                "headless": false,
                                "viewport": { "width": 1024, "height": 768 }
                            }
                        }
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            // Open two tabs in Session 1 and one tab in Session 2 before enabling failure.
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();
            let session1_id = p1["result"]["session_id"].as_str().unwrap().to_owned();
            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session1_id }))
                .await;
            let page2_id = p2["result"]["page_id"].as_str().unwrap().to_owned();

            let s2 = rpc.call("run.new_session", json!({ "run_id": RUN })).await;
            let session2_id = s2["result"]["session_id"].as_str().unwrap().to_owned();
            let p3 = rpc
                .call("session.new_page", json!({ "session_id": session2_id }))
                .await;
            let page3_id = p3["result"]["page_id"].as_str().unwrap().to_owned();

            // Lend Tab 1, then inject a Page-local emulation failure on handback while
            // shared Browser.resetPermissions succeeds.
            let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let ep_id = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();

            fail_page_emulation.store(true, Ordering::Release);
            let closed = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep_id }))
                .await;
            assert_eq!(
                closed["error"]["data"]["code"],
                json!("session_reserved"),
                "page-local failure must report truthful error on handback: {closed}"
            );

            // Provenance proves shared restoration succeeded while page-local failed.
            let prov = read_provenance_entries(home.path());
            let ended = prov
                .iter()
                .rfind(|e| e.get("action").and_then(Value::as_str) == Some("lent_page_ended"))
                .expect("lent_page_ended recorded");
            assert_eq!(ended["reapplied"], json!(false));
            assert_eq!(ended["restoration"], json!("failed"));
            assert_eq!(ended["restoration_scope"], json!("page_local"));
            assert_eq!(ended["quarantined"], json!(false));
            assert_eq!(ended["page_quarantined"], json!(true));

            // Failed lent Tab 1 itself rejects reuse...
            let tab1_use = rpc
                .call("page.lend", json!({ "page_id": page1_id }))
                .await;
            assert_eq!(
                tab1_use["error"]["data"]["code"],
                json!("session_reserved"),
                "failed lent page itself must be quarantined: {tab1_use}"
            );

            // ...while sibling Tab 2 in the SAME Session remains usable (including lending & cookies)...
            let s1_cookies = rpc
                .call("session.cookies", json!({ "session_id": session1_id }))
                .await;
            assert!(
                s1_cookies.get("result").is_some(),
                "Session 1 must remain usable after proven Page-local failure: {s1_cookies}"
            );
            fail_page_emulation.store(false, Ordering::Release);
            let lent_sibling = rpc
                .call("page.lend", json!({ "page_id": page2_id }))
                .await;
            assert!(
                lent_sibling.get("result").is_some(),
                "sibling tab in same Session must remain usable after Page-local failure: {lent_sibling}"
            );
            let ep_sibling = lent_sibling["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let close_sibling = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep_sibling }))
                .await;
            assert!(
                close_sibling.get("result").is_some(),
                "sibling lend close must succeed: {close_sibling}"
            );

            // ...separate Session 2 remains isolated and usable...
            let s2_cookies = rpc
                .call("session.cookies", json!({ "session_id": session2_id }))
                .await;
            assert!(s2_cookies.get("result").is_some());
            let _ = page3_id;

            // ...and closing the quarantined lent Tab 1 succeeds cleanly.
            let close_tab1 = rpc
                .call("page.close", json!({ "page_id": page1_id }))
                .await;
            assert!(
                close_tab1.get("result").is_some(),
                "page.close must succeed on a quarantined Page: {close_tab1}"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Covers: `story:5-104`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn restoration_holds_sibling_call_and_cancellation_quarantines_session() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let withhold_reset = Arc::new(AtomicBool::new(true));
    let reset_seen = Arc::new(tokio::sync::Notify::new());
    let hook_withhold = Arc::clone(&withhold_reset);
    let hook_seen = Arc::clone(&reset_seen);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _| {
            if cmd.method == "Browser.resetPermissions" {
                hook_seen.notify_one();
                if hook_withhold.load(Ordering::Acquire) {
                    return CdpPipeAction::Withhold;
                }
            }
            CdpPipeAction::Forward
        }),
    );
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();
            let session1_id = p1["result"]["session_id"].as_str().unwrap().to_owned();
            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session1_id }))
                .await;
            let page2_id = p2["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let ep_id = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // Start cdp_endpoint.close (which blocks inside withheld Browser.resetPermissions).
            let close_req_id = rpc
                .send_request("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep_id }))
                .await;
            // Wait until Browser.resetPermissions has actually reached the browser.
            tokio::time::timeout(Duration::from_secs(5), reset_seen.notified())
                .await
                .expect("timed out waiting for Browser.resetPermissions");

            // Concurrently send a call on sibling Tab 2 -> must be HELD by Session-wide lend_teardown!
            let sibling_req_id = rpc
                .send_request("page.content", json!({ "page_id": page2_id }))
                .await;
            let early =
                tokio::time::timeout(Duration::from_millis(80), rpc.read_next_response()).await;
            assert!(
                early.is_err(),
                "sibling tab call must stay held while restoration is in flight, got: {early:?}"
            );

            // Cancel cdp_endpoint.close -> restoration is cancelled, Session quarantined,
            // and the held sibling call wakes and is rejected with session_reserved!
            rpc.send_cancel(close_req_id).await;
            let first = rpc.read_next_response().await;
            let second = rpc.read_next_response().await;
            let (close_resp, sibling_resp) = if first["id"].as_u64() == Some(close_req_id) {
                (first, second)
            } else {
                (second, first)
            };
            assert_eq!(close_resp["id"].as_u64(), Some(close_req_id));
            assert_eq!(
                close_resp["error"]["data"]["code"],
                json!("call_cancelled"),
                "cancelled cdp_endpoint.close must return call_cancelled: {close_resp}"
            );
            assert_eq!(sibling_resp["id"].as_u64(), Some(sibling_req_id));
            assert_eq!(
                sibling_resp["error"]["data"]["code"],
                json!("session_reserved"),
                "held sibling call must be rejected after cancelled restoration: {sibling_resp}"
            );

            // Provenance truthfully records cancellation at shared scope.
            let prov = read_provenance_entries(home.path());
            let ended = prov
                .iter()
                .rfind(|e| e.get("action").and_then(Value::as_str) == Some("lent_page_ended"))
                .expect("lent_page_ended recorded after cancellation");
            assert_eq!(ended["reapplied"], json!(false));
            assert_eq!(ended["restoration"], json!("cancelled"));
            assert_eq!(ended["restoration_scope"], json!("shared"));
            assert_eq!(ended["quarantined"], json!(true));

            // Allow Browser.resetPermissions to succeed and retry cdp_endpoint.close -> lifts quarantine!
            withhold_reset.store(false, Ordering::Release);
            let retried = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep_id }))
                .await;
            assert!(
                retried.get("result").is_some(),
                "retry cdp_endpoint.close must succeed: {retried}"
            );
            let cookies_ok = rpc
                .call("session.cookies", json!({ "session_id": session1_id }))
                .await;
            assert!(
                cookies_ok.get("result").is_some(),
                "Session 1 must be usable after successful retry: {cookies_ok}"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Covers: `story:5-104`, `story:8-101`, `setting:stealth.allow_runtime`, `operation:page.lend`, `operation:cdp_endpoint.close`, `error:session_not_savable`
#[test]
fn borrowed_browser_preserves_original_tab_popup_and_browser_while_closing_library_descendants() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let emit_popups_for_lent: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let synthetic_popups: Arc<std::sync::Mutex<Vec<Value>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook_emit = Arc::clone(&emit_popups_for_lent);
    let hook_popups = Arc::clone(&synthetic_popups);
    let fake = start_lending_fake(CertifiedFakeCdp::new());
    let borrowed_fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, fake| {
            // Keep synthetic popup targets visible in Target.getTargets until
            // teardown closes them so live-target reconciliation sees them.
            if cmd.method == "Target.getTargets" && !hook_popups.lock().unwrap().is_empty() {
                let raw = serde_json::to_string(&json!({
                    "id": cmd.id,
                    "method": cmd.method,
                    "params": cmd.params,
                }))
                .unwrap();
                let mut exchange = fake.handle_raw(&raw);
                let extra = hook_popups.lock().unwrap().clone();
                if let Some(infos) = exchange
                    .messages
                    .first_mut()
                    .and_then(|m| m.get_mut("result"))
                    .and_then(|r| r.get_mut("targetInfos"))
                    .and_then(Value::as_array_mut)
                {
                    infos.extend(extra);
                }
                return CdpPipeAction::Respond {
                    messages: exchange.messages,
                    close_transport: exchange.close_transport,
                };
            }
            if cmd.method == "Target.closeTarget"
                && let Some(tid) = cmd.params.get("targetId").and_then(Value::as_str)
            {
                hook_popups
                    .lock()
                    .unwrap()
                    .retain(|info| info.get("targetId").and_then(Value::as_str) != Some(tid));
            }
            // When the lent library sends `Target.createTarget` during the test,
            // forward it and also synthesize:
            //   1) a popup opened from the original lent tab (`openerId == lent_tid`),
            //   2) a descendant popup opened from the library-created tab (`openerId == created_tid`),
            //   3) a grandchild popup opened from that descendant (`openerId == created_popup_tid`),
            //   4) an unrelated popup opened from a sibling tab (`openerId == unrelated_tid`).
            if cmd.method == "Target.createTarget"
                && let Some(lent_tid) = hook_emit.lock().unwrap().take()
            {
                let mut clean_params = cmd.params.clone();
                if let Some(obj) = clean_params.as_object_mut()
                    && obj
                        .get("browserContextId")
                        .and_then(Value::as_str)
                        .is_some_and(|c| c.is_empty() || c == "DEFAULT-CONTEXT-1")
                {
                    obj.remove("browserContextId");
                }
                let raw = serde_json::to_string(&json!({
                    "id": cmd.id,
                    "method": cmd.method,
                    "params": clean_params,
                }))
                .unwrap();
                let mut exchange = fake.handle_raw(&raw);
                let created_tid = exchange
                    .messages
                    .iter()
                    .find_map(|m| {
                        m.get("result")
                            .and_then(|r| r.get("targetId"))
                            .and_then(Value::as_str)
                    })
                    .unwrap_or_else(|| panic!("expected targetId in {exchange:?}"))
                    .to_owned();
                let ctx_id = cmd
                    .params
                    .get("browserContextId")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty())
                    .unwrap_or("DEFAULT-CONTEXT-1")
                    .to_owned();
                let sibling_tid = "unrelated-sibling-target";
                let popups = vec![
                    json!({
                        "targetId": "popup-of-original-tab",
                        "type": "page",
                        "title": "",
                        "url": "about:blank",
                        "attached": false,
                        "openerId": lent_tid,
                        "browserContextId": ctx_id,
                    }),
                    json!({
                        "targetId": "popup-of-library-tab",
                        "type": "page",
                        "title": "",
                        "url": "about:blank",
                        "attached": false,
                        "openerId": created_tid,
                        "browserContextId": ctx_id,
                    }),
                    json!({
                        "targetId": "grandchild-of-library-tab",
                        "type": "page",
                        "title": "",
                        "url": "about:blank",
                        "attached": false,
                        "openerId": "popup-of-library-tab",
                        "browserContextId": ctx_id,
                    }),
                    json!({
                        "targetId": "unrelated-popup",
                        "type": "page",
                        "title": "",
                        "url": "about:blank",
                        "attached": false,
                        "openerId": sibling_tid,
                        "browserContextId": ctx_id,
                    }),
                ];
                *hook_popups.lock().unwrap() = popups.clone();
                for info in popups {
                    exchange.messages.push(json!({
                        "method": "Target.targetCreated",
                        "params": { "targetInfo": info },
                    }));
                }
                return CdpPipeAction::Respond {
                    messages: exchange.messages,
                    close_transport: exchange.close_transport,
                };
            }
            CdpPipeAction::Forward
        }),
    );
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            // Stealth Session without stealth.allow_runtime refuses before issuing an endpoint.
            let stealth_s = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": RUN,
                        "settings": {
                            "browser": { "access_mode": "stealth" },
                            "stealth": { "allow_runtime": false }
                        }
                    }),
                )
                .await;
            assert!(stealth_s.get("result").is_some(), "stealth session: {stealth_s}");
            let stealth_sid = stealth_s["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let stealth_p = rpc
                .call("session.new_page", json!({ "session_id": stealth_sid }))
                .await;
            let stealth_page_id = stealth_p["result"]["page_id"].as_str().unwrap().to_owned();
            let refused_lend = rpc
                .call("page.lend", json!({ "page_id": stealth_page_id }))
                .await;
            assert_eq!(
                refused_lend["error"]["data"]["code"],
                json!("capability_unavailable"),
                "stealth without allow_runtime must refuse before issuing endpoint: {refused_lend}"
            );

            // Open a Borrowed browser Session with two tabs.
            let borrowed_s = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": RUN,
                        "source": {
                            "kind": "cdp_url",
                            "url": borrowed_fake.url(),
                            "exclusive": true
                        }
                    }),
                )
                .await;
            assert!(
                borrowed_s.get("result").is_some(),
                "borrowed session: {borrowed_s}"
            );
            let borrowed_sid = borrowed_s["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let b_p1 = rpc
                .call("session.new_page", json!({ "session_id": borrowed_sid }))
                .await;
            let b_page1_id = b_p1["result"]["page_id"].as_str().unwrap().to_owned();
            let b_p2 = rpc
                .call("session.new_page", json!({ "session_id": borrowed_sid }))
                .await;
            assert!(b_p2.get("result").is_some(), "borrowed tab 2: {b_p2}");

            // Lend Tab 1 on the Borrowed browser.
            let lent = rpc
                .call("page.lend", json!({ "page_id": b_page1_id }))
                .await;
            assert!(lent.get("result").is_some(), "borrowed page.lend: {lent}");
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut ws = ws_connect(&url, Some(&auth), None)
                .await
                .expect("borrowed ws connects");
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let lent_tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            let _ = ws_send_and_recv(
                &mut ws,
                2,
                "Target.setDiscoverTargets",
                None,
                json!({ "discover": true }),
            )
            .await;

            // Create a library tab and trigger the popup + descendant + grandchild + unrelated popup events.
            *emit_popups_for_lent.lock().unwrap() = Some(lent_tid.clone());
            let (created_resp, _) = ws_send_and_recv(
                &mut ws,
                3,
                "Target.createTarget",
                None,
                json!({ "url": "about:blank" }),
            )
            .await;
            let created_tid = created_resp["result"]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            // Let the browser_events loop ingest the four Target.targetCreated events before returning.
            let mut seen_discoveries = 0usize;
            while seen_discoveries < 3 {
                let frame = tokio::time::timeout(Duration::from_secs(2), ws.next())
                    .await
                    .expect("expected Target.targetCreated event")
                    .expect("ws open")
                    .expect("ws frame");
                if let Message::Text(text) = frame {
                    let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                    if parsed.get("method").and_then(Value::as_str) == Some("Target.targetCreated") {
                        let tid = parsed["params"]["targetInfo"]["targetId"]
                            .as_str()
                            .unwrap_or("");
                        assert_ne!(
                            tid, "unrelated-popup",
                            "unrelated popup must never be exposed to lent library"
                        );
                        if matches!(
                            tid,
                            "popup-of-original-tab"
                                | "popup-of-library-tab"
                                | "grandchild-of-library-tab"
                        ) {
                            seen_discoveries += 1;
                        }
                    }
                }
            }

            // End lend via abrupt WS disconnect -> library-created tab + descendants close;
            // original tab + its popup + unrelated popup survive.
            ws.close(None).await.unwrap();
            let _ = ws.next().await;
            let _ = ws.next().await;
            drop(ws);

            let log = borrowed_fake.received();
            let closed_targets: Vec<&str> = log
                .iter()
                .filter(|cmd| cmd.method == "Target.closeTarget")
                .filter_map(|cmd| cmd.params.get("targetId").and_then(Value::as_str))
                .collect();
            assert!(
                closed_targets.contains(&created_tid.as_str())
                    && closed_targets.contains(&"popup-of-library-tab")
                    && closed_targets.contains(&"grandchild-of-library-tab"),
                "library-created page and its descendants must close on lend end: {closed_targets:?}"
            );
            assert!(
                !closed_targets.contains(&lent_tid.as_str())
                    && !closed_targets.contains(&"popup-of-original-tab")
                    && !closed_targets.contains(&"unrelated-popup"),
                "original tab, its popup, and unrelated popup must survive: {closed_targets:?}"
            );

            // Alternating drivers: Collie call -> lend #2 -> explicit close -> Collie call.
            let cookies_mid = rpc
                .call("session.cookies", json!({ "session_id": borrowed_sid }))
                .await;
            assert!(
                cookies_mid.get("result").is_some(),
                "Collie turn: {cookies_mid}"
            );
            let lent2 = rpc
                .call("page.lend", json!({ "page_id": b_page1_id }))
                .await;
            assert!(lent2.get("result").is_some(), "second lend turn: {lent2}");
            let ep2 = lent2["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let closed2 = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep2 }))
                .await;
            assert!(
                closed2.get("result").is_some(),
                "second lend close: {closed2}"
            );
            let cookies_after = rpc
                .call("session.cookies", json!({ "session_id": borrowed_sid }))
                .await;
            assert!(
                cookies_after.get("result").is_some(),
                "Collie turn after second lend: {cookies_after}"
            );

            // Lending and returning on a Borrowed browser never grants save_identity right.
            let save_borrowed = rpc
                .call(
                    "session.save_identity",
                    json!({ "session_id": borrowed_sid, "name": "borrowed-save" }),
                )
                .await;
            assert_eq!(
                save_borrowed["error"]["data"]["code"],
                json!("session_not_savable"),
                "Borrowed browser must never gain save right after lending: {save_borrowed}"
            );

            // Closing the Borrowed Session must never send Browser.close to the Borrowed browser.
            let close_borrowed = rpc
                .call("session.close", json!({ "session_id": borrowed_sid }))
                .await;
            assert!(
                close_borrowed.get("result").is_some(),
                "session.close on Borrowed browser: {close_borrowed}"
            );
            assert!(
                !borrowed_fake
                    .received()
                    .iter()
                    .any(|cmd| cmd.method == "Browser.close"),
                "Borrowed browser must NEVER receive Browser.close"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    borrowed_fake.shutdown();
    fake.shutdown();
}

/// When `Target.getTargets` or `Target.setDiscoverTargets` reconciles a newly
/// discovered popup descendant into `visible_targets` ahead of browser-level
/// `Target.attachedToTarget` / `Target.targetCreated`, the endpoint must
/// immediately auto-attach it (when `auto_attach_browser` is enabled) and emit
/// `Target.targetCreated` once (when `discover_targets` is enabled) without
/// duplicating `Target.targetCreated` or double-attaching when the browser
/// event arrives afterwards.
/// Covers: `operation:page.lend`
#[test]
fn reconciled_get_targets_popup_auto_attaches_and_announces_once_without_duplicates() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let injected_popup: Arc<std::sync::Mutex<Option<Value>>> =
        Arc::new(std::sync::Mutex::new(None));
    let emit_late_browser_events = Arc::new(AtomicBool::new(false));
    let hook_popup = Arc::clone(&injected_popup);
    let hook_late = Arc::clone(&emit_late_browser_events);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, fake| {
            if cmd.method == "Target.getTargets"
                && let Some(popup_info) = hook_popup.lock().unwrap().clone()
            {
                let raw = serde_json::to_string(&json!({
                    "id": cmd.id,
                    "method": cmd.method,
                    "params": cmd.params,
                }))
                .unwrap();
                let mut exchange = fake.handle_raw(&raw);
                if let Some(infos) = exchange
                    .messages
                    .first_mut()
                    .and_then(|m| m.get_mut("result"))
                    .and_then(|r| r.get_mut("targetInfos"))
                    .and_then(Value::as_array_mut)
                {
                    infos.push(popup_info.clone());
                }
                // On the second call (when hook_late is true), also deliver the late
                // browser-level Target.attachedToTarget + Target.targetCreated events
                // that raced behind the first Target.getTargets reconciliation.
                if hook_late.swap(false, Ordering::AcqRel) {
                    exchange.messages.push(json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": "engine-late-sid",
                            "targetInfo": popup_info,
                            "waitingForDebugger": false,
                        },
                    }));
                    exchange.messages.push(json!({
                        "method": "Target.targetCreated",
                        "params": { "targetInfo": popup_info },
                    }));
                }
                return CdpPipeAction::Respond {
                    messages: exchange.messages,
                    close_transport: exchange.close_transport,
                };
            }
            if cmd.method == "Target.attachToTarget"
                && cmd.params.get("targetId").and_then(Value::as_str)
                    == Some("late-reconciled-popup")
            {
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(
                        cmd,
                        &json!({ "sessionId": "CLIENT-LATE-SID" }),
                    )],
                    close_transport: false,
                };
            }
            if cmd.method == "Target.getTargetInfo"
                && cmd.params.get("targetId").and_then(Value::as_str)
                    == Some("late-reconciled-popup")
                && let Some(popup_info) = hook_popup.lock().unwrap().clone()
            {
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({ "targetInfo": popup_info }))],
                    close_transport: false,
                };
            }
            if cmd.method == "Target.detachFromTarget"
                && cmd.params.get("sessionId").and_then(Value::as_str) == Some("CLIENT-LATE-SID")
            {
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Target.closeTarget"
                && cmd.params.get("targetId").and_then(Value::as_str)
                    == Some("late-reconciled-popup")
            {
                *hook_popup.lock().unwrap() = None;
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({ "success": true }))],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );
    let eng = engine(Metrics::none(), Launcher::cdp_endpoint(fake.url(), None));

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page1_id = p1["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page1_id })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None)
                .await
                .expect("ws connects");

            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let lent_tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            let ctx_id = targets["result"]["targetInfos"][0]["browserContextId"]
                .as_str()
                .unwrap()
                .to_owned();

            // Enable both browser-level auto-attach and discoverTargets (Playwright/Puppeteer defaults).
            let (disc_resp, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.setDiscoverTargets",
                None,
                json!({ "discover": true }),
            )
            .await;
            assert!(disc_resp.get("result").is_some());
            let (auto_resp, _) = ws_send_and_recv(
                &mut ws,
                3,
                "Target.setAutoAttach",
                None,
                json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
            )
            .await;
            assert!(auto_resp.get("result").is_some());

            // Inject a popup opened by lent_tid into Target.getTargets BEFORE any browser event arrives.
            *injected_popup.lock().unwrap() = Some(json!({
                "targetId": "late-reconciled-popup",
                "type": "page",
                "title": "",
                "url": "about:blank",
                "attached": false,
                "openerId": lent_tid,
                "browserContextId": ctx_id,
            }));

            let (gt_resp, gt_events) =
                ws_send_and_recv(&mut ws, 4, "Target.getTargets", None, json!({})).await;
            let gt_ids: Vec<&str> = gt_resp["result"]["targetInfos"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t["targetId"].as_str())
                .collect();
            assert!(
                gt_ids.contains(&"late-reconciled-popup"),
                "reconciled popup must appear in Target.getTargets: {gt_ids:?}"
            );

            let created_count = gt_events
                .iter()
                .filter(|e| {
                    e["method"] == "Target.targetCreated"
                        && e["params"]["targetInfo"]["targetId"] == "late-reconciled-popup"
                })
                .count();
            let attached_count = gt_events
                .iter()
                .filter(|e| {
                    e["method"] == "Target.attachedToTarget"
                        && e["params"]["targetInfo"]["targetId"] == "late-reconciled-popup"
                })
                .count();
            assert_eq!(
                created_count, 1,
                "Target.getTargets reconciliation must announce Target.targetCreated once when discover_targets is true: {gt_events:?}"
            );
            assert_eq!(
                attached_count, 1,
                "Target.getTargets reconciliation must auto-attach newly visible popup when auto_attach_browser is true: {gt_events:?}"
            );

            // Now deliver the late browser-level Target.attachedToTarget + Target.targetCreated events
            // and verify neither event is duplicated nor triggers a second attach.
            emit_late_browser_events.store(true, Ordering::Release);
            let (_, late_events) =
                ws_send_and_recv(&mut ws, 5, "Target.getTargets", None, json!({})).await;
            // Send one more round-trip so any browser events queued after id=5 flush through the select loop.
            let (_, flush_events) =
                ws_send_and_recv(&mut ws, 6, "Target.getBrowserContexts", None, json!({})).await;
            let all_late: Vec<&Value> = late_events.iter().chain(flush_events.iter()).collect();
            let dup_created = all_late
                .iter()
                .filter(|e| {
                    e["method"] == "Target.targetCreated"
                        && e["params"]["targetInfo"]["targetId"] == "late-reconciled-popup"
                })
                .count();
            let dup_attached = all_late
                .iter()
                .filter(|e| {
                    e["method"] == "Target.attachedToTarget"
                        && e["params"]["targetInfo"]["targetId"] == "late-reconciled-popup"
                })
                .count();
            assert_eq!(
                dup_created, 0,
                "late browser events must not emit duplicate Target.targetCreated: {all_late:?}"
            );
            assert_eq!(
                dup_attached, 0,
                "late browser events must not double-attach already-attached popup: {all_late:?}"
            );

            let (close_resp, _) =
                ws_send_and_recv(&mut ws, 7, "Browser.close", None, json!({})).await;
            assert!(close_resp.get("result").is_some());
            drop(ws);

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous fake CDP hook writes staged download files outside any async worker"
)]
fn write_staged_download(dir: &str, filename: &str, bytes: &[u8]) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let staged = Path::new(dir).join(filename);
    std::fs::write(&staged, bytes).unwrap();
    staged
}

#[expect(
    clippy::disallowed_methods,
    reason = "integration test reads back a small saved download file from its temp folder"
)]
fn read_saved_download(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "integration test cleans up a small staging blocker fixture file in its temp folder"
)]
fn remove_test_file(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `operation:run.discard`, `event:page.download`
#[test]
fn lent_page_download_is_kept_with_run_saved_after_close_and_deleted_on_discard() {
    const PAYLOAD: &[u8] = b"id,value\n1,lent-download\n";
    const GUID: &str = "lent-dl-guid-001";
    const DOWNLOAD_URL: &str = "https://files.test/files/export.csv";
    const SUGGESTED_NAME: &str = "export.csv";

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                let behavior = cmd.params["behavior"].as_str();
                let path = cmd.params["downloadPath"].as_str().map(str::to_owned);
                let events_enabled = cmd.params["eventsEnabled"].as_bool();
                if behavior == Some("allowAndName") && events_enabled == Some(true) {
                    *download_dir_hook.lock().unwrap() = path;
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__triggerLentDownload()")
            {
                let dir = download_dir_hook
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("engine must configure Browser.setDownloadBehavior(allowAndName) with downloadPath before download");
                let staged = write_staged_download(&dir, GUID, PAYLOAD);
                let frame_id = lent_target_id_hook
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("lent target id captured");
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": frame_id,
                                "guid": GUID,
                                "url": DOWNLOAD_URL,
                                "suggestedFilename": SUGGESTED_NAME,
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": GUID,
                                "totalBytes": PAYLOAD.len(),
                                "receivedBytes": PAYLOAD.len(),
                                "state": "completed",
                                "filePath": staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let saved_path = env.folder().join("saved-lent-export.csv");
    let after_discard_path = env.folder().join("after-discard-export.csv");

    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            assert!(started.get("result").is_some(), "run.start: {started}");

            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;

            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth_header = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut ws = ws_connect(&url, Some(&auth_header), None)
                .await
                .expect("valid lent connection must succeed");

            // Library tries to hijack downloadPath; endpoint must answer no-op without changing engine's path.
            let (dl_noop, _) = ws_send_and_recv(
                &mut ws,
                1,
                "Browser.setDownloadBehavior",
                None,
                json!({ "behavior": "allow", "downloadPath": "/tmp/library-hijack", "eventsEnabled": true }),
            )
            .await;
            assert!(dl_noop.get("result").is_some(), "noop reply: {dl_noop}");

            let (targets_resp, _) =
                ws_send_and_recv(&mut ws, 2, "Target.getTargets", None, json!({})).await;
            let tid = targets_resp["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *lent_target_id.lock().unwrap() = Some(tid.clone());

            let (attached, _) = ws_send_and_recv(
                &mut ws,
                3,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid, "flatten": true }),
            )
            .await;
            let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            // Library triggers a download on the lent page.
            let (eval_resp, _) = ws_send_and_recv(
                &mut ws,
                4,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__triggerLentDownload()" }),
            )
            .await;
            assert!(eval_resp.get("result").is_some(), "eval: {eval_resp}");

            // Library closes its lent connection (like Playwright browser.close()).
            let (close_resp, _) =
                ws_send_and_recv(&mut ws, 5, "Browser.close", None, json!({})).await;
            assert!(close_resp.get("result").is_some(), "close: {close_resp}");
            drop(ws);

            // The Run's program receives `page.download` carrying `download_id`.
            let download_evt = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("Run must emit page.download for the lent page's download");
            assert_eq!(download_evt["page_id"], json!(page_id));
            assert_eq!(download_evt["url"], json!(DOWNLOAD_URL));
            assert_eq!(download_evt["suggested_filename"], json!(SUGGESTED_NAME));
            let download_id = download_evt["download_id"]
                .as_str()
                .expect("page.download must include download_id")
                .to_owned();

            // Save the download whole AFTER the lent connection has closed.
            let saved = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": download_id,
                        "path": saved_path.display().to_string(),
                    }),
                )
                .await;
            assert!(saved.get("result").is_some(), "download.save_as: {saved}");
            assert_eq!(saved["result"]["written"], json!(true));
            assert_eq!(
                saved["result"]["size"],
                json!(u64::try_from(PAYLOAD.len()).unwrap())
            );
            assert_eq!(read_saved_download(&saved_path), PAYLOAD);

            // Staging copy must have been removed after keeping into run_files.
            let staged_dir = download_dir.lock().unwrap().clone().unwrap();
            assert!(
                !Path::new(&staged_dir).join(GUID).exists(),
                "staging file must be cleaned up after Run keeps download"
            );

            // Finish and discard the Run: the lent page's Download must be deleted with it.
            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            let discarded = rpc.call("run.discard", json!({ "run_id": RUN })).await;
            assert!(discarded.get("result").is_some(), "run.discard: {discarded}");

            let after_discard = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": download_id,
                        "path": after_discard_path.display().to_string(),
                    }),
                )
                .await;
            assert_eq!(
                after_discard["error"]["data"]["code"],
                json!("run_not_found"),
                "discarded Run's lent download must be gone: {after_discard}"
            );
            assert!(!after_discard_path.exists());

            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// An in-flight download that begins while lent and completes only AFTER the
/// lent WebSocket has closed still completes on the Run-owned watcher, is kept
/// in `run_files`, and can be saved whole via `download.save_as` (#806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[test]
fn lent_page_download_in_flight_completes_after_ws_close_and_is_kept_with_run() {
    const PAYLOAD: &[u8] = b"slow,download\n42,finished-after-ws-close\n";
    const GUID: &str = "lent-dl-inflight-001";
    const DOWNLOAD_URL: &str = "https://files.test/files/slow.csv";
    const SUGGESTED_NAME: &str = "slow.csv";

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let in_flight_dir: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let in_flight_dir_hook = Arc::clone(&in_flight_dir);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);
    let ready_to_complete = Arc::new(AtomicBool::new(false));
    let ready_to_complete_hook = Arc::clone(&ready_to_complete);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                if cmd.params["behavior"].as_str() == Some("allowAndName")
                    && cmd.params["eventsEnabled"].as_bool() == Some(true)
                {
                    *download_dir_hook.lock().unwrap() =
                        cmd.params["downloadPath"].as_str().map(str::to_owned);
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__startSlowDownload()")
            {
                // Mirror Chromium: a download binds its staging dir when
                // downloadWillBegin fires, even if Browser.setDownloadBehavior
                // later restores the Run's staging dir on Browser.close.
                *in_flight_dir_hook.lock().unwrap() = download_dir_hook.lock().unwrap().clone();
                let frame_id = lent_target_id_hook
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("lent target id captured");
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": frame_id,
                                "guid": GUID,
                                "url": DOWNLOAD_URL,
                                "suggestedFilename": SUGGESTED_NAME,
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": GUID,
                                "totalBytes": PAYLOAD.len(),
                                "receivedBytes": 4,
                                "state": "inProgress",
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            if ready_to_complete_hook.swap(false, Ordering::AcqRel)
                && matches!(
                    cmd.method.as_str(),
                    "Runtime.callFunctionOn" | "Runtime.evaluate"
                )
            {
                let dir = in_flight_dir_hook.lock().unwrap().clone().unwrap();
                let staged = write_staged_download(&dir, GUID, PAYLOAD);
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(
                            cmd,
                            &json!({ "result": { "type": "string", "value": "ok" } }),
                        ),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": GUID,
                                "totalBytes": PAYLOAD.len(),
                                "receivedBytes": PAYLOAD.len(),
                                "state": "completed",
                                "filePath": staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let saved_path = env.folder().join("saved-inflight.csv");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *lent_target_id.lock().unwrap() = Some(tid.clone());
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid, "flatten": true }),
            )
            .await;
            let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            // Start the download; it stays inProgress across Browser.close.
            let _ = ws_send_and_recv(
                &mut ws,
                3,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__startSlowDownload()" }),
            )
            .await;
            let (close_resp, _) =
                ws_send_and_recv(&mut ws, 4, "Browser.close", None, json!({})).await;
            assert!(close_resp.get("result").is_some(), "close: {close_resp}");
            drop(ws);

            // Download finishes AFTER the lent WebSocket has closed.
            ready_to_complete.store(true, Ordering::Release);
            let _ = rpc
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_id, "function": "() => 'tick'" }),
                )
                .await;

            let evt = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("in-flight download must still emit page.download after WS close");
            assert_eq!(evt["suggested_filename"], json!(SUGGESTED_NAME));
            let download_id = evt["download_id"].as_str().unwrap().to_owned();

            let saved = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": download_id,
                        "path": saved_path.display().to_string(),
                    }),
                )
                .await;
            assert!(saved.get("result").is_some(), "save_as: {saved}");
            assert_eq!(read_saved_download(&saved_path), PAYLOAD);

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// A download initiated from a tab the library created via `Target.createTarget`
/// is captured under the Run, survives closing that tab during lend teardown,
/// and is saved whole via `download.save_as` (#806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[test]
fn lent_page_download_from_library_created_tab_is_kept_with_run() {
    const PAYLOAD: &[u8] = b"tab,payload\n2,created-tab\n";
    const GUID: &str = "lent-dl-created-tab-001";
    const DOWNLOAD_URL: &str = "https://files.test/files/tab-export.csv";
    const SUGGESTED_NAME: &str = "tab-export.csv";

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let created_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let created_target_id_hook = Arc::clone(&created_target_id);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                if cmd.params["behavior"].as_str() == Some("allowAndName")
                    && cmd.params["eventsEnabled"].as_bool() == Some(true)
                {
                    *download_dir_hook.lock().unwrap() =
                        cmd.params["downloadPath"].as_str().map(str::to_owned);
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__downloadInCreatedTab()")
            {
                let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                let staged = write_staged_download(&dir, GUID, PAYLOAD);
                let frame_id = created_target_id_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": frame_id,
                                "guid": GUID,
                                "url": DOWNLOAD_URL,
                                "suggestedFilename": SUGGESTED_NAME,
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": GUID,
                                "totalBytes": PAYLOAD.len(),
                                "receivedBytes": PAYLOAD.len(),
                                "state": "completed",
                                "filePath": staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let saved_path = env.folder().join("saved-created-tab.csv");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();

            let (created, _) = ws_send_and_recv(
                &mut ws,
                1,
                "Target.createTarget",
                None,
                json!({ "url": "about:blank" }),
            )
            .await;
            let created_tid = created["result"]["targetId"].as_str().unwrap().to_owned();
            *created_target_id.lock().unwrap() = Some(created_tid.clone());

            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": created_tid, "flatten": true }),
            )
            .await;
            let tab_session_id = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            let _ = ws_send_and_recv(
                &mut ws,
                3,
                "Runtime.evaluate",
                Some(&tab_session_id),
                json!({ "expression": "window.__downloadInCreatedTab()" }),
            )
            .await;
            let (close_resp, _) =
                ws_send_and_recv(&mut ws, 4, "Browser.close", None, json!({})).await;
            assert!(close_resp.get("result").is_some(), "close: {close_resp}");
            drop(ws);

            let evt = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("library-created tab download must emit page.download");
            assert_eq!(evt["page_id"], json!(page_id));
            assert_eq!(evt["suggested_filename"], json!(SUGGESTED_NAME));
            let download_id = evt["download_id"].as_str().unwrap().to_owned();

            let saved = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": download_id,
                        "path": saved_path.display().to_string(),
                    }),
                )
                .await;
            assert!(saved.get("result").is_some(), "save_as: {saved}");
            assert_eq!(read_saved_download(&saved_path), PAYLOAD);

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Downloads in another Session on the same browser are ignored by a lent
/// page's watcher and never forwarded to its lent client, while the lent
/// page's own `Browser.downloadProgress` has `filePath` stripped before
/// forwarding to the lent client (#806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[test]
fn lent_page_downloads_stay_isolated_across_sessions_and_strip_file_path() {
    const OWNED_PAYLOAD: &[u8] = b"owned,ok\n";
    const OWNED_GUID: &str = "owned-dl-guid-001";
    const FOREIGN_GUID: &str = "foreign-dl-guid-999";

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                if cmd.params["behavior"].as_str() == Some("allowAndName")
                    && cmd.params["eventsEnabled"].as_bool() == Some(true)
                {
                    *download_dir_hook.lock().unwrap() =
                        cmd.params["downloadPath"].as_str().map(str::to_owned);
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__triggerBothDownloads()")
            {
                let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                let owned_staged = write_staged_download(&dir, OWNED_GUID, OWNED_PAYLOAD);
                let owned_frame = lent_target_id_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        // Foreign Session's download: must be ignored by watcher & never forwarded.
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": "OTHER-SESSION-TARGET",
                                "guid": FOREIGN_GUID,
                                "url": "https://other.test/secret.csv",
                                "suggestedFilename": "foreign-secret.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": FOREIGN_GUID,
                                "totalBytes": 16,
                                "receivedBytes": 16,
                                "state": "completed",
                                "filePath": "/tmp/other-session/secret.csv",
                            }
                        }),
                        // Owned lent page download: kept by Run; forwarded with filePath stripped.
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": owned_frame,
                                "guid": OWNED_GUID,
                                "url": "https://files.test/files/owned.csv",
                                "suggestedFilename": "owned.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": OWNED_GUID,
                                "totalBytes": OWNED_PAYLOAD.len(),
                                "receivedBytes": OWNED_PAYLOAD.len(),
                                "state": "completed",
                                "filePath": owned_staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let saved_path = env.folder().join("saved-owned.csv");
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;

            // Open a second Session in the same browser to confirm cross-Session isolation.
            let other_session = rpc.call("run.new_session", json!({ "run_id": RUN })).await;
            let other_sid = other_session["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let _ = rpc
                .call("session.new_page", json!({ "session_id": other_sid }))
                .await;

            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *lent_target_id.lock().unwrap() = Some(tid.clone());
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid, "flatten": true }),
            )
            .await;
            let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            let (_, mut ws_events) = ws_send_and_recv(
                &mut ws,
                3,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__triggerBothDownloads()" }),
            )
            .await;
            // Collect any trailing browser events before Browser.close.
            let (_, more_events) =
                ws_send_and_recv(&mut ws, 4, "Browser.getVersion", None, json!({})).await;
            ws_events.extend(more_events);

            assert!(
                !ws_events
                    .iter()
                    .any(|e| e["params"]["guid"] == json!(FOREIGN_GUID)),
                "foreign Session download events must never reach the lent client: {ws_events:?}"
            );
            for evt in ws_events
                .iter()
                .filter(|e| e["method"] == json!("Browser.downloadProgress"))
            {
                assert!(
                    evt["params"].get("filePath").is_none(),
                    "filePath must be stripped before forwarding downloadProgress: {evt}"
                );
            }

            let _ = ws_send_and_recv(&mut ws, 5, "Browser.close", None, json!({})).await;
            drop(ws);

            let download_evt = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("owned download must emit page.download");
            assert_eq!(download_evt["suggested_filename"], json!("owned.csv"));
            let download_id = download_evt["download_id"].as_str().unwrap().to_owned();

            // No second page.download event for the foreign download.
            let extra = rpc
                .next_event("page.download", Duration::from_millis(300))
                .await;
            assert!(
                extra.is_none(),
                "foreign Session download must not emit page.download: {extra:?}"
            );

            let saved = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": download_id,
                        "path": saved_path.display().to_string(),
                    }),
                )
                .await;
            assert!(saved.get("result").is_some(), "save_as: {saved}");
            assert_eq!(read_saved_download(&saved_path), OWNED_PAYLOAD);

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// A canceled download on a lent page is NOT kept in `run_files`, emits no
/// `page.download` event, and removes any partial staging file (#806).
///
/// Covers: `story:6-21`, `operation:page.lend`
#[test]
fn lent_page_canceled_download_is_not_kept_and_cleans_staging() {
    const GUID: &str = "lent-dl-canceled-001";

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                if cmd.params["behavior"].as_str() == Some("allowAndName")
                    && cmd.params["eventsEnabled"].as_bool() == Some(true)
                {
                    *download_dir_hook.lock().unwrap() =
                        cmd.params["downloadPath"].as_str().map(str::to_owned);
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__cancelDownload()")
            {
                let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                let _ = write_staged_download(&dir, &format!("{GUID}.crdownload"), b"part");
                let frame_id = lent_target_id_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": frame_id,
                                "guid": GUID,
                                "url": "https://files.test/files/aborted.bin",
                                "suggestedFilename": "aborted.bin",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": GUID,
                                "totalBytes": 1000,
                                "receivedBytes": 4,
                                "state": "canceled",
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *lent_target_id.lock().unwrap() = Some(tid.clone());
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid, "flatten": true }),
            )
            .await;
            let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            let _ = ws_send_and_recv(
                &mut ws,
                3,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__cancelDownload()" }),
            )
            .await;
            let _ = ws_send_and_recv(&mut ws, 4, "Browser.close", None, json!({})).await;
            drop(ws);

            let evt = rpc
                .next_event("page.download", Duration::from_millis(300))
                .await;
            assert!(
                evt.is_none(),
                "canceled download must not emit page.download: {evt:?}"
            );

            let staged_dir = download_dir.lock().unwrap().clone().unwrap();
            assert!(
                !Path::new(&staged_dir)
                    .join(format!("{GUID}.crdownload"))
                    .exists(),
                "partial staging file must be cleaned up when download is canceled"
            );

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Helper building a minimal valid CDP `Frame` object for `Page.getFrameTree`
/// replies in fake-CDP integration tests.
fn fake_frame_json(id: &str, parent_id: Option<&str>, url: &str) -> Value {
    let mut obj = json!({
        "id": id,
        "loaderId": format!("loader-{id}"),
        "url": url,
        "domainAndRegistry": "files.test",
        "securityOrigin": "https://files.test",
        "mimeType": "text/html",
        "secureContextType": "Secure",
        "crossOriginIsolatedContextType": "NotIsolated",
        "gatedAPIFeatures": [],
    });
    if let Some(parent) = parent_id {
        obj["parentId"] = json!(parent);
    }
    obj
}

/// Downloads initiated from (a) a same-origin iframe inside the lent page,
/// (b) a cross-origin OOPIF (`parentFrameId` = same-origin iframe) and a
/// nested same-origin iframe inside that OOPIF, (c) a same-origin iframe
/// inside a `Target.createTarget` tab, and (d) an auto-closing popup opened
/// from an iframe (`openerFrameId`, destroyed before `Browser.downloadWillBegin`)
/// are ALL both forwarded to the lent WS (with `filePath` stripped) AND kept
/// in `run_files` (`page.download { download_id }`) and saved whole via
/// `download.save_as` (B1, S2-S5; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[test]
fn lent_page_download_from_oopif_nested_iframe_and_created_tab_iframe_is_kept_and_forwarded() {
    const IFRAME_FRAME: &str = "SAME-ORIGIN-IFRAME";
    const OOPIF_TARGET: &str = "OOPIF-TARGET";
    const OOPIF_SESSION: &str = "OOPIF-SESSION";
    const NESTED_IN_OOPIF: &str = "NESTED-IN-OOPIF";
    const TAB_IFRAME: &str = "CREATED-TAB-IFRAME";
    const IFRAME_POPUP: &str = "AUTO-CLOSED-IFRAME-POPUP";

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);
    let created_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let created_target_id_hook = Arc::clone(&created_target_id);
    let created_session_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let created_session_id_hook = Arc::clone(&created_session_id);
    let ctx_id_cell: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let ctx_id_hook = Arc::clone(&ctx_id_cell);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                if cmd.params["behavior"].as_str() == Some("allowAndName")
                    && cmd.params["eventsEnabled"].as_bool() == Some(true)
                {
                    *download_dir_hook.lock().unwrap() =
                        cmd.params["downloadPath"].as_str().map(str::to_owned);
                    *ctx_id_hook.lock().unwrap() =
                        cmd.params["browserContextId"].as_str().map(str::to_owned);
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Page.getFrameTree" {
                let sid = cmd.session_id.as_deref().unwrap_or("");
                if sid == OOPIF_SESSION {
                    return CdpPipeAction::Respond {
                        messages: vec![cdp_ok_reply(
                            cmd,
                            &json!({
                                "frameTree": {
                                    "frame": fake_frame_json(OOPIF_TARGET, None, "https://cross.test/oopif"),
                                    "childFrames": [{
                                        "frame": fake_frame_json(NESTED_IN_OOPIF, Some(OOPIF_TARGET), "https://cross.test/nested")
                                    }]
                                }
                            }),
                        )],
                        close_transport: false,
                    };
                }
                if created_session_id_hook.lock().unwrap().as_deref() == Some(sid)
                    && let Some(tab_tid) = created_target_id_hook.lock().unwrap().clone()
                {
                    return CdpPipeAction::Respond {
                        messages: vec![cdp_ok_reply(
                            cmd,
                            &json!({
                                "frameTree": {
                                    "frame": fake_frame_json(&tab_tid, None, "https://files.test/tab"),
                                    "childFrames": [{
                                        "frame": fake_frame_json(TAB_IFRAME, Some(&tab_tid), "https://files.test/tab-iframe")
                                    }]
                                }
                            }),
                        )],
                        close_transport: false,
                    };
                }
                if let Some(main_tid) = lent_target_id_hook.lock().unwrap().clone() {
                    return CdpPipeAction::Respond {
                        messages: vec![cdp_ok_reply(
                            cmd,
                            &json!({
                                "frameTree": {
                                    "frame": fake_frame_json(&main_tid, None, "https://files.test/main"),
                                    "childFrames": [{
                                        "frame": fake_frame_json(IFRAME_FRAME, Some(&main_tid), "https://files.test/iframe")
                                    }]
                                }
                            }),
                        )],
                        close_transport: false,
                    };
                }
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__triggerNestedDownloads()")
            {
                let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                let ctx = ctx_id_hook.lock().unwrap().clone().unwrap_or_default();
                let mut messages = vec![
                    cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                    json!({
                        "method": "Target.attachedToTarget",
                        "params": {
                            "sessionId": OOPIF_SESSION,
                            "waitingForDebugger": false,
                            "targetInfo": {
                                "targetId": OOPIF_TARGET,
                                "type": "iframe",
                                "title": "",
                                "url": "https://cross.test/oopif",
                                "attached": true,
                                "canAccessOpener": false,
                                "browserContextId": ctx,
                                "parentFrameId": IFRAME_FRAME,
                            }
                        }
                    }),
                    json!({
                        "method": "Target.targetCreated",
                        "params": {
                            "targetInfo": {
                                "targetId": IFRAME_POPUP,
                                "type": "page",
                                "title": "",
                                "url": "https://files.test/popup-export.csv",
                                "attached": false,
                                "canAccessOpener": true,
                                "browserContextId": ctx,
                                "openerFrameId": IFRAME_FRAME,
                            }
                        }
                    }),
                    json!({
                        "method": "Target.targetDestroyed",
                        "params": { "targetId": IFRAME_POPUP }
                    }),
                ];

                let cases = [
                    (
                        "dl-same-origin-iframe",
                        IFRAME_FRAME,
                        "iframe.csv",
                        b"from-iframe\n".as_slice(),
                    ),
                    (
                        "dl-oopif",
                        OOPIF_TARGET,
                        "oopif.csv",
                        b"from-oopif\n".as_slice(),
                    ),
                    (
                        "dl-nested-in-oopif",
                        NESTED_IN_OOPIF,
                        "nested.csv",
                        b"from-nested-oopif\n".as_slice(),
                    ),
                    (
                        "dl-tab-iframe",
                        TAB_IFRAME,
                        "tab-iframe.csv",
                        b"from-tab-iframe\n".as_slice(),
                    ),
                    (
                        "dl-auto-closed-popup",
                        IFRAME_POPUP,
                        "popup.csv",
                        b"from-auto-closed-popup\n".as_slice(),
                    ),
                ];
                for (guid, frame_id, name, payload) in cases {
                    let staged = write_staged_download(&dir, guid, payload);
                    messages.push(json!({
                        "method": "Browser.downloadWillBegin",
                        "params": {
                            "frameId": frame_id,
                            "guid": guid,
                            "url": format!("https://files.test/{name}"),
                            "suggestedFilename": name,
                        }
                    }));
                    messages.push(json!({
                        "method": "Browser.downloadProgress",
                        "params": {
                            "guid": guid,
                            "totalBytes": payload.len(),
                            "receivedBytes": payload.len(),
                            "state": "completed",
                            "filePath": staged.display().to_string(),
                        }
                    }));
                }
                return CdpPipeAction::Respond {
                    messages,
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();

            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let lent_tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *lent_target_id.lock().unwrap() = Some(lent_tid.clone());
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": lent_tid, "flatten": true }),
            )
            .await;
            let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            let (created, _) = ws_send_and_recv(
                &mut ws,
                3,
                "Target.createTarget",
                None,
                json!({ "url": "about:blank" }),
            )
            .await;
            let tab_tid = created["result"]["targetId"].as_str().unwrap().to_owned();
            *created_target_id.lock().unwrap() = Some(tab_tid.clone());
            let (tab_attached, _) = ws_send_and_recv(
                &mut ws,
                4,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tab_tid, "flatten": true }),
            )
            .await;
            let created_tab_session = tab_attached["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();
            *created_session_id.lock().unwrap() = Some(created_tab_session);

            let (_, mut ws_events) = ws_send_and_recv(
                &mut ws,
                5,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__triggerNestedDownloads()" }),
            )
            .await;
            let (_, more) =
                ws_send_and_recv(&mut ws, 6, "Browser.getVersion", None, json!({})).await;
            ws_events.extend(more);

            let expected = [
                ("dl-same-origin-iframe", "iframe.csv", b"from-iframe\n".as_slice()),
                ("dl-oopif", "oopif.csv", b"from-oopif\n".as_slice()),
                ("dl-nested-in-oopif", "nested.csv", b"from-nested-oopif\n".as_slice()),
                ("dl-tab-iframe", "tab-iframe.csv", b"from-tab-iframe\n".as_slice()),
                ("dl-auto-closed-popup", "popup.csv", b"from-auto-closed-popup\n".as_slice()),
            ];

            for (guid, _, _) in expected {
                assert!(
                    ws_events.iter().any(|e| {
                        e["method"] == json!("Browser.downloadWillBegin")
                            && e["params"]["guid"] == json!(guid)
                    }),
                    "lent WS must receive Browser.downloadWillBegin for {guid}: {ws_events:?}"
                );
                let progress = ws_events
                    .iter()
                    .find(|e| {
                        e["method"] == json!("Browser.downloadProgress")
                            && e["params"]["guid"] == json!(guid)
                    })
                    .unwrap_or_else(|| {
                        panic!("lent WS must receive Browser.downloadProgress for {guid}: {ws_events:?}")
                    });
                assert!(
                    progress["params"].get("filePath").is_none(),
                    "forwarded Browser.downloadProgress must strip filePath: {progress}"
                );
            }

            let (closed, _) =
                ws_send_and_recv(&mut ws, 7, "Browser.close", None, json!({})).await;
            assert!(closed.get("result").is_some(), "close: {closed}");
            drop(ws);

            let mut received = std::collections::BTreeMap::new();
            for _ in 0..expected.len() {
                let evt = rpc
                    .next_event("page.download", Duration::from_secs(5))
                    .await
                    .expect("expected 5 kept page.download events");
                let name = evt["suggested_filename"].as_str().unwrap().to_owned();
                let dl_id = evt["download_id"]
                    .as_str()
                    .expect("download_id present")
                    .to_owned();
                received.insert(name, dl_id);
            }

            for (_, name, payload) in expected {
                let dl_id = received
                    .get(name)
                    .unwrap_or_else(|| panic!("missing page.download for {name}: {received:?}"));
                let out_path = env.folder().join(format!("saved-{name}"));
                let saved = rpc
                    .call(
                        "download.save_as",
                        json!({
                            "download_id": dl_id,
                            "path": out_path.display().to_string(),
                        }),
                    )
                    .await;
                assert!(saved.get("result").is_some(), "save_as {name}: {saved}");
                assert_eq!(read_saved_download(&out_path), payload);
            }

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// A stalled `Page.getFrameTree` reply during unknown-frame download lookup
/// must be cancelled promptly when the Run stops rather than hanging shutdown
/// (`B2`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:run.finish`
#[test]
fn lent_page_frame_tree_lookup_stalled_does_not_hang_run_stop() {
    let stall_frame_tree = Arc::new(AtomicBool::new(false));
    let stall_hook = Arc::clone(&stall_frame_tree);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Page.getFrameTree" && stall_hook.load(Ordering::Acquire) {
                return CdpPipeAction::Withhold;
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__unknownFrameDownload()")
            {
                stall_hook.store(true, Ordering::Release);
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": "UNKNOWN-STALLED-FRAME",
                                "guid": "stalled-dl-001",
                                "url": "https://files.test/stalled.bin",
                                "suggestedFilename": "stalled.bin",
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    let clock = Clock::system();
    let started_at = clock.now();
    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid, "flatten": true }),
            )
            .await;
            let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            let _ = ws_send_and_recv(
                &mut ws,
                3,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__unknownFrameDownload()" }),
            )
            .await;
            drop(ws);

            let finished = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            assert!(finished.get("result").is_some(), "run.finish: {finished}");
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
    let elapsed = clock.now().saturating_duration_since(started_at);
    assert!(
        elapsed < Duration::from_secs(5),
        "stalled Page.getFrameTree must not hang run_stop (took {elapsed:?})"
    );
}

/// Restoring `Browser.setDownloadBehavior` on `Browser.close` and 0-client
/// `cdp_endpoint.close` prevents post-lend duplicate `page.download` events
/// and cleans up any stray file a non-lent sibling page staged during an
/// active lend (`B3`, `S7`, `S9`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:cdp_endpoint.close`, `operation:page.goto`, `event:page.download`
#[test]
fn lent_page_download_restores_behavior_and_prevents_post_lend_duplicate_and_sibling_leak() {
    const SIBLING_GUID: &str = "sibling-stray-guid-001";
    const POST_LEND_GUID: &str = "post-lend-pdf-guid-001";

    type BehaviorHistory = Arc<std::sync::Mutex<Vec<(String, Option<bool>)>>>;

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let current_behavior: Arc<std::sync::Mutex<String>> =
        Arc::new(std::sync::Mutex::new("default".to_owned()));
    let current_behavior_hook = Arc::clone(&current_behavior);
    let behavior_history: BehaviorHistory = Arc::new(std::sync::Mutex::new(Vec::new()));
    let behavior_history_hook = Arc::clone(&behavior_history);
    let sibling_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let sibling_target_id_hook = Arc::clone(&sibling_target_id);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                let behavior = cmd.params["behavior"].as_str().unwrap_or("").to_owned();
                let events_enabled = cmd.params["eventsEnabled"].as_bool();
                *current_behavior_hook.lock().unwrap() = behavior.clone();
                behavior_history_hook
                    .lock()
                    .unwrap()
                    .push((behavior.clone(), events_enabled));
                if behavior == "allowAndName" {
                    *download_dir_hook.lock().unwrap() =
                        cmd.params["downloadPath"].as_str().map(str::to_owned);
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__triggerSiblingStray()")
            {
                let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                let stray = write_staged_download(&dir, SIBLING_GUID, b"sibling-stray");
                let sibling_tid = sibling_target_id_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": sibling_tid,
                                "guid": SIBLING_GUID,
                                "url": "https://files.test/sibling.bin",
                                "suggestedFilename": "sibling.bin",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": SIBLING_GUID,
                                "totalBytes": 13,
                                "receivedBytes": 13,
                                "state": "completed",
                                "filePath": stray.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            if cmd.method == "Page.navigate"
                && cmd.params["url"].as_str() == Some("https://files.test/files/report.pdf")
            {
                let frame_id = lent_target_id_hook.lock().unwrap().clone().unwrap();
                let mut messages = vec![
                    json!({
                        "sessionId": cmd.session_id,
                        "method": "Page.downloadWillBegin",
                        "params": {
                            "frameId": frame_id,
                            "guid": POST_LEND_GUID,
                            "url": "https://files.test/files/report.pdf",
                            "suggestedFilename": "report.pdf",
                        }
                    }),
                    cdp_ok_reply(
                        cmd,
                        &json!({
                            "frameId": frame_id,
                            "errorText": "net::ERR_ABORTED",
                            "isDownload": true,
                        }),
                    ),
                ];
                if *current_behavior_hook.lock().unwrap() == "allowAndName" {
                    let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                    let leaked = write_staged_download(&dir, POST_LEND_GUID, b"%PDF-1.4");
                    messages.push(json!({
                        "method": "Browser.downloadWillBegin",
                        "params": {
                            "frameId": frame_id,
                            "guid": POST_LEND_GUID,
                            "url": "https://files.test/files/report.pdf",
                            "suggestedFilename": "report.pdf",
                        }
                    }));
                    messages.push(json!({
                        "method": "Browser.downloadProgress",
                        "params": {
                            "guid": POST_LEND_GUID,
                            "totalBytes": 8,
                            "receivedBytes": 8,
                            "state": "completed",
                            "filePath": leaked.display().to_string(),
                        }
                    }));
                }
                return CdpPipeAction::Respond {
                    messages,
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let default_fake = start_lending_fake(CertifiedFakeCdp::new());
    let borrowed_url = fake.url();
    let launcher = Launcher::cdp_endpoint(default_fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;

            let session = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": RUN,
                        "source": {
                            "kind": "cdp_url",
                            "url": borrowed_url,
                            "exclusive": true
                        }
                    }),
                )
                .await;
            let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
            let p1 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // 0-client cdp_endpoint.close must restore default before returning.
            let ep_zero = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            let ep_zero_id = ep_zero["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let closed_zero = rpc
                .call(
                    "cdp_endpoint.close",
                    json!({ "cdp_endpoint_id": ep_zero_id }),
                )
                .await;
            assert!(
                closed_zero.get("result").is_some(),
                "0-client cdp_endpoint.close: {closed_zero}"
            );
            assert_eq!(
                *current_behavior.lock().unwrap(),
                "default",
                "0-client cdp_endpoint.close must restore default before returning"
            );

            {
                let created_targets: Vec<String> = fake
                    .received()
                    .iter()
                    .filter(|c| c.method == "Target.attachToTarget")
                    .filter_map(|c| c.params["targetId"].as_str().map(str::to_owned))
                    .collect();
                *sibling_target_id.lock().unwrap() = created_targets.last().cloned();
            }

            let lent = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *lent_target_id.lock().unwrap() = Some(tid.clone());
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid, "flatten": true }),
            )
            .await;
            let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            let _ = ws_send_and_recv(
                &mut ws,
                3,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__triggerSiblingStray()" }),
            )
            .await;
            let (closed, _) = ws_send_and_recv(&mut ws, 4, "Browser.close", None, json!({})).await;
            assert!(closed.get("result").is_some(), "Browser.close: {closed}");
            drop(ws);

            assert_eq!(
                *current_behavior.lock().unwrap(),
                "default",
                "Browser.close must restore Browser.setDownloadBehavior before returning"
            );
            assert!(
                behavior_history
                    .lock()
                    .unwrap()
                    .last()
                    .is_some_and(|(b, ev)| b == "default" && *ev == Some(false)),
                "last restore must be (default, eventsEnabled=false): {:?}",
                *behavior_history.lock().unwrap()
            );

            let staging = download_dir.lock().unwrap().clone().unwrap();
            assert!(
                !Path::new(&staging).join(SIBLING_GUID).exists(),
                "sibling page stray file inside staging dir must be removed"
            );

            let goto = rpc
                .call(
                    "page.goto",
                    json!({ "page_id": p1, "url": "https://files.test/files/report.pdf" }),
                )
                .await;
            assert!(goto.get("result").is_some(), "post-lend goto: {goto}");
            assert_eq!(goto["result"]["response"], Value::Null);

            let pdf_evt = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("post-lend PDF goto must emit page.download");
            assert_eq!(pdf_evt["page_id"], json!(p1));
            assert_eq!(
                pdf_evt["download_id"],
                json!(POST_LEND_GUID),
                "post-lend navigation download on a Borrowed browser must emit its guid download_id: {pdf_evt}"
            );
            let dup = rpc
                .next_event("page.download", Duration::from_millis(300))
                .await;
            assert!(
                dup.is_none(),
                "post-lend PDF goto must NOT emit a duplicate page.download: {dup:?}"
            );
            assert!(
                !Path::new(&staging).join(POST_LEND_GUID).exists(),
                "post-lend download must leave zero files in staging dir"
            );

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
    default_fake.shutdown();
}

/// Lending sibling `page2` in the same Session while `page1`'s post-close
/// in-flight download `D1` is still completing preserves `page1`'s watcher,
/// does NOT clobber `page2`'s active `AllowAndName` when `page1`'s watcher
/// exits, keeps BOTH `D1` and `D2`, and restores `Browser.setDownloadBehavior`
/// when `page2` finishes (`B5`, `S8b`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[test]
fn sibling_page_lend_in_same_session_preserves_first_pages_active_grace_watcher_and_does_not_clobber_behavior()
 {
    const D1_PAYLOAD: &[u8] = b"d1,from-page1\n";
    const D2_PAYLOAD: &[u8] = b"d2,from-page2\n";
    const D1_GUID: &str = "sibling-d1-guid";
    const D2_GUID: &str = "sibling-d2-guid";

    type BehaviorLog = Arc<std::sync::Mutex<Vec<(String, Option<bool>)>>>;

    let staging_dirs: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let staging_dirs_hook = Arc::clone(&staging_dirs);
    let behavior_log: BehaviorLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let behavior_log_hook = Arc::clone(&behavior_log);
    let page1_tid: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let page1_tid_hook = Arc::clone(&page1_tid);
    let page2_tid: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let page2_tid_hook = Arc::clone(&page2_tid);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                let behavior = cmd.params["behavior"].as_str().unwrap_or("").to_owned();
                let events_enabled = cmd.params["eventsEnabled"].as_bool();
                behavior_log_hook
                    .lock()
                    .unwrap()
                    .push((behavior.clone(), events_enabled));
                if behavior == "allowAndName"
                    && let Some(path) = cmd.params["downloadPath"].as_str()
                {
                    staging_dirs_hook.lock().unwrap().push(path.to_owned());
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__startD1()")
            {
                let tid = page1_tid_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": tid,
                                "guid": D1_GUID,
                                "url": "https://files.test/d1.csv",
                                "suggestedFilename": "d1.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": D1_GUID,
                                "totalBytes": D1_PAYLOAD.len(),
                                "receivedBytes": 2,
                                "state": "inProgress",
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__completeD1AndRunD2()")
            {
                let dirs = staging_dirs_hook.lock().unwrap().clone();
                let d1_staged = write_staged_download(&dirs[0], D1_GUID, D1_PAYLOAD);
                let d2_staged = write_staged_download(&dirs[1], D2_GUID, D2_PAYLOAD);
                let tid2 = page2_tid_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": D1_GUID,
                                "totalBytes": D1_PAYLOAD.len(),
                                "receivedBytes": D1_PAYLOAD.len(),
                                "state": "completed",
                                "filePath": d1_staged.display().to_string(),
                            }
                        }),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": tid2,
                                "guid": D2_GUID,
                                "url": "https://files.test/d2.csv",
                                "suggestedFilename": "d2.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": D2_GUID,
                                "totalBytes": D2_PAYLOAD.len(),
                                "receivedBytes": D2_PAYLOAD.len(),
                                "state": "completed",
                                "filePath": d2_staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let default_fake = start_lending_fake(CertifiedFakeCdp::new());
    let borrowed_url = fake.url();
    let launcher = Launcher::cdp_endpoint(default_fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;

            let session = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": RUN,
                        "source": {
                            "kind": "cdp_url",
                            "url": borrowed_url,
                            "exclusive": true
                        }
                    }),
                )
                .await;
            let session_id = session["result"]["session_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let p1 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            let lent1 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let mut ws1 = ws_connect(
                lent1["result"]["url"].as_str().unwrap(),
                Some(lent1["result"]["headers"]["Authorization"].as_str().unwrap()),
                None,
            )
            .await
            .unwrap();
            let (t1, _) =
                ws_send_and_recv(&mut ws1, 1, "Target.getTargets", None, json!({})).await;
            let tid1 = t1["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *page1_tid.lock().unwrap() = Some(tid1.clone());
            let (a1, _) = ws_send_and_recv(
                &mut ws1,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid1, "flatten": true }),
            )
            .await;
            let sid1 = a1["result"]["sessionId"].as_str().unwrap().to_owned();
            let _ = ws_send_and_recv(
                &mut ws1,
                3,
                "Runtime.evaluate",
                Some(&sid1),
                json!({ "expression": "window.__startD1()" }),
            )
            .await;
            let (close1, _) =
                ws_send_and_recv(&mut ws1, 4, "Browser.close", None, json!({})).await;
            assert!(close1.get("result").is_some(), "close1: {close1}");
            drop(ws1);

            let lent2 = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            assert!(lent2.get("result").is_some(), "page2 lend: {lent2}");
            let log_len_after_ep2_enable = behavior_log.lock().unwrap().len();
            let mut ws2 = ws_connect(
                lent2["result"]["url"].as_str().unwrap(),
                Some(lent2["result"]["headers"]["Authorization"].as_str().unwrap()),
                None,
            )
            .await
            .unwrap();
            let (t2, _) =
                ws_send_and_recv(&mut ws2, 1, "Target.getTargets", None, json!({})).await;
            let tid2 = t2["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *page2_tid.lock().unwrap() = Some(tid2.clone());
            let (a2, _) = ws_send_and_recv(
                &mut ws2,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid2, "flatten": true }),
            )
            .await;
            let sid2 = a2["result"]["sessionId"].as_str().unwrap().to_owned();

            let _ = ws_send_and_recv(
                &mut ws2,
                3,
                "Runtime.evaluate",
                Some(&sid2),
                json!({ "expression": "window.__completeD1AndRunD2()" }),
            )
            .await;

            let mut downloads = std::collections::BTreeMap::new();
            for _ in 0..2 {
                let evt = rpc
                    .next_event("page.download", Duration::from_secs(5))
                    .await
                    .expect("both D1 and D2 must emit page.download");
                downloads.insert(
                    evt["page_id"].as_str().unwrap().to_owned(),
                    evt["download_id"].as_str().unwrap().to_owned(),
                );
            }
            assert!(downloads.contains_key(&p1), "D1 missing: {downloads:?}");
            assert!(downloads.contains_key(&p2), "D2 missing: {downloads:?}");
            assert_eq!(
                behavior_log.lock().unwrap().len(),
                log_len_after_ep2_enable,
                "ep1 exiting while ep2 is active must NOT clobber ep2's Browser.setDownloadBehavior: {:?}",
                *behavior_log.lock().unwrap()
            );

            let (close2, _) =
                ws_send_and_recv(&mut ws2, 4, "Browser.close", None, json!({})).await;
            assert!(close2.get("result").is_some(), "close2: {close2}");
            drop(ws2);
            assert_eq!(
                behavior_log.lock().unwrap().last().cloned(),
                Some(("default".to_owned(), Some(false))),
                "ep2 must restore default + eventsEnabled=false on close: {:?}",
                *behavior_log.lock().unwrap()
            );

            let outputs = [
                (&p1, D1_PAYLOAD, "saved-d1.csv"),
                (&p2, D2_PAYLOAD, "saved-d2.csv"),
            ];
            for (page_key, expected_bytes, fname) in outputs {
                let out = env.folder().join(fname);
                let saved = rpc
                    .call(
                        "download.save_as",
                        json!({
                            "download_id": downloads[page_key],
                            "path": out.display().to_string(),
                        }),
                    )
                    .await;
                assert!(saved.get("result").is_some(), "save_as {fname}: {saved}");
                assert_eq!(read_saved_download(&out), expected_bytes);
            }

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
    default_fake.shutdown();
}

/// Partial `.crdownload` / `Unconfirmed *.crdownload` staging files are
/// removed both on `Canceled` (respecting staging containment so an outside
/// `filePath` is never touched) and on abrupt browser crash / pipe disconnect
/// without `Completed` or `Canceled` (`B6`, `S10`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`
#[test]
fn lent_page_download_crash_and_commands_closed_clean_crdownload_partials() {
    const CANCEL_GUID: &str = "lent-dl-cancel-custom-001";
    const CRASH_GUID: &str = "lent-dl-crash-partial-002";

    let env = TestEnv::new();
    let outside_file = env.folder().join("must-not-delete.txt");
    write_staged_download(
        env.folder().to_str().unwrap(),
        "must-not-delete.txt",
        b"untouched",
    );
    let outside_path_str = outside_file.display().to_string();

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);
    let outside_hook = outside_path_str.clone();

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                if cmd.params["behavior"].as_str() == Some("allowAndName") {
                    *download_dir_hook.lock().unwrap() =
                        cmd.params["downloadPath"].as_str().map(str::to_owned);
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__cancelWithCustomPath()")
            {
                let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                let unconfirmed =
                    write_staged_download(&dir, "Unconfirmed 99.crdownload", b"part-cancel");
                let _ =
                    write_staged_download(&dir, &format!("{CANCEL_GUID}.crdownload"), b"part-guid");
                let frame_id = lent_target_id_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": frame_id,
                                "guid": CANCEL_GUID,
                                "url": "https://files.test/cancel.bin",
                                "suggestedFilename": "cancel.bin",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": CANCEL_GUID,
                                "totalBytes": 100,
                                "receivedBytes": 11,
                                "state": "inProgress",
                                "filePath": unconfirmed.display().to_string(),
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": CANCEL_GUID,
                                "totalBytes": 100,
                                "receivedBytes": 11,
                                "state": "canceled",
                                "filePath": outside_hook,
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__startAndCrash()")
            {
                let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                let unconfirmed =
                    write_staged_download(&dir, "Unconfirmed 77.crdownload", b"part-crash");
                let _ =
                    write_staged_download(&dir, &format!("{CRASH_GUID}.crdownload"), b"part-guid2");
                let frame_id = lent_target_id_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": frame_id,
                                "guid": CRASH_GUID,
                                "url": "https://files.test/crash.bin",
                                "suggestedFilename": "crash.bin",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": CRASH_GUID,
                                "totalBytes": 100,
                                "receivedBytes": 10,
                                "state": "inProgress",
                                "filePath": unconfirmed.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: true,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let home = tempfile::tempdir().unwrap();
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *lent_target_id.lock().unwrap() = Some(tid.clone());
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid, "flatten": true }),
            )
            .await;
            let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            let _ = ws_send_and_recv(
                &mut ws,
                3,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__cancelWithCustomPath()" }),
            )
            .await;
            let _ = ws_send_and_recv(&mut ws, 4, "Browser.getVersion", None, json!({})).await;

            // Verify Canceled itself deleted both partial files BEFORE the
            // crash triggers cleanup_staging_dir, while leaving outside_file intact.
            let mid_dir = download_dir.lock().unwrap().clone().unwrap();
            let mid_path = Path::new(&mid_dir);
            let wait_clock = Clock::system();
            let deadline = wait_clock.now() + Duration::from_secs(2);
            while (mid_path.join("Unconfirmed 99.crdownload").exists()
                || mid_path.join(format!("{CANCEL_GUID}.crdownload")).exists())
                && wait_clock.now() < deadline
            {
                tokio::task::yield_now().await;
            }
            assert!(
                !mid_path.join("Unconfirmed 99.crdownload").exists(),
                "Canceled must immediately delete its InProgress Unconfirmed 99.crdownload before crash"
            );
            assert!(
                !mid_path.join(format!("{CANCEL_GUID}.crdownload")).exists(),
                "Canceled must immediately delete its guid.crdownload before crash"
            );
            assert_eq!(
                read_saved_download(&outside_file),
                b"untouched",
                "outside filePath reported by Canceled must remain untouched"
            );

            let _ = ws_send_and_recv(
                &mut ws,
                5,
                "Runtime.evaluate",
                Some(&sid),
                json!({ "expression": "window.__startAndCrash()" }),
            )
            .await;
            drop(ws);

            let evt = rpc
                .next_event("page.download", Duration::from_millis(300))
                .await;
            assert!(
                evt.is_none(),
                "canceled and crashed downloads must not emit page.download: {evt:?}"
            );

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();

    let staged_dir = download_dir.lock().unwrap().clone().unwrap();
    let staged_path = Path::new(&staged_dir);
    assert!(
        !staged_path.join("Unconfirmed 99.crdownload").exists(),
        "canceled Unconfirmed 99.crdownload must be removed"
    );
    assert!(
        !staged_path
            .join(format!("{CANCEL_GUID}.crdownload"))
            .exists(),
        "canceled guid.crdownload must be removed"
    );
    assert!(
        !staged_path.join("Unconfirmed 77.crdownload").exists(),
        "crashed Unconfirmed 77.crdownload must be removed"
    );
    assert!(
        !staged_path
            .join(format!("{CRASH_GUID}.crdownload"))
            .exists(),
        "crashed guid.crdownload must be removed"
    );
    assert!(
        !staged_path.exists(),
        "staging dir must be removed after crash cleanup"
    );
    assert_eq!(
        read_saved_download(&outside_file),
        b"untouched",
        "outside filePath reported by Canceled must NEVER be deleted"
    );
}

/// A late `Browser.downloadWillBegin` arriving after normal `Browser.close`
/// (once `lending::start` drops its `LentDownloads` sender) must still be
/// accepted during `LATE_DOWNLOAD_GRACE` with the staging directory intact,
/// kept in `run.files`, and saved via `download.save_as` (R2 `B1`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[test]
fn lent_page_download_arriving_during_late_grace_after_close_is_kept_with_run() {
    const LATE_GUID: &str = "lent-dl-late-grace-001";
    const LATE_PAYLOAD: &[u8] = b"late,grace,payload\n";

    let download_dir: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let download_dir_hook = Arc::clone(&download_dir);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);
    let emit_late = Arc::new(AtomicBool::new(false));
    let emit_late_hook = Arc::clone(&emit_late);
    let staging_existed_before_late = Arc::new(AtomicBool::new(false));
    let staging_existed_hook = Arc::clone(&staging_existed_before_late);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                if cmd.params["behavior"].as_str() == Some("allowAndName") {
                    *download_dir_hook.lock().unwrap() =
                        cmd.params["downloadPath"].as_str().map(str::to_owned);
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if matches!(
                cmd.method.as_str(),
                "Runtime.callFunctionOn" | "Runtime.evaluate"
            ) && emit_late_hook.swap(false, Ordering::AcqRel)
            {
                let dir = download_dir_hook.lock().unwrap().clone().unwrap();
                let existed = Path::new(&dir).exists();
                staging_existed_hook.store(existed, Ordering::Release);
                let staged = write_staged_download(&dir, LATE_GUID, LATE_PAYLOAD);
                let frame_id = lent_target_id_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(
                            cmd,
                            &json!({ "result": { "type": "string", "value": "late" } }),
                        ),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": frame_id,
                                "guid": LATE_GUID,
                                "url": "https://files.test/late-after-close.csv",
                                "suggestedFilename": "late-after-close.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": LATE_GUID,
                                "totalBytes": LATE_PAYLOAD.len(),
                                "receivedBytes": LATE_PAYLOAD.len(),
                                "state": "completed",
                                "filePath": staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let saved_path = env.folder().join("late-after-close.csv");
    let default_fake = start_lending_fake(CertifiedFakeCdp::new());
    let borrowed_url = fake.url();
    let launcher = Launcher::cdp_endpoint(default_fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let session = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": RUN,
                        "source": {
                            "kind": "cdp_url",
                            "url": borrowed_url,
                            "exclusive": true
                        }
                    }),
                )
                .await;
            let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
            let opened = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();
            let (targets, _) =
                ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
            let tid = targets["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *lent_target_id.lock().unwrap() = Some(tid.clone());
            let _ = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid, "flatten": true }),
            )
            .await;

            // Normal close with zero in-flight downloads.
            let (closed, _) = ws_send_and_recv(&mut ws, 3, "Browser.close", None, json!({})).await;
            assert!(closed.get("result").is_some(), "Browser.close: {closed}");
            // Drain WS close frame + EOF so `lending::start` finishes and drops
            // its `LentDownloads` sender (`commands.recv() => None`).
            while let Some(Ok(frame)) = ws.next().await {
                if matches!(frame, Message::Close(_)) {
                    break;
                }
            }
            drop(ws);

            // Round-trip once after WS EOF so the watcher task has polled
            // `commands.recv() => None`.
            let _ = rpc
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_id, "function": "() => 'sync'" }),
                )
                .await;

            // Now emit a late download within `LATE_DOWNLOAD_GRACE` (2s).
            emit_late.store(true, Ordering::Release);
            let _ = rpc
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_id, "function": "() => 'late'" }),
                )
                .await;

            assert!(
                staging_existed_before_late.load(Ordering::Acquire),
                "staging dir must remain intact during LATE_DOWNLOAD_GRACE after Browser.close"
            );
            let evt = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("late download during LATE_DOWNLOAD_GRACE must emit page.download");
            assert_eq!(evt["suggested_filename"], json!("late-after-close.csv"));
            let download_id = evt["download_id"]
                .as_str()
                .expect("late download must have download_id")
                .to_owned();

            let saved = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": download_id,
                        "path": saved_path.display().to_string(),
                    }),
                )
                .await;
            assert!(saved.get("result").is_some(), "save_as: {saved}");
            assert_eq!(read_saved_download(&saved_path), LATE_PAYLOAD);

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
    default_fake.shutdown();
    let staged_dir = download_dir.lock().unwrap().clone().unwrap();
    assert!(
        !Path::new(&staged_dir).exists(),
        "staging dir must be cleaned up when Run finishes"
    );
}

/// First download starting inside a nested iframe of a pending OOPIF
/// (`main -> F1 -> OOPIF(parentFrameId: F1) -> F2`) or a pending
/// iframe-opened popup (`main -> F1 -> Popup(openerFrameId: F1) -> F3`) must
/// resolve on the very first download via bounded fixed-point probing without
/// re-probing `main` after round 0 (R2 `B2`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[test]
fn lent_page_first_download_from_nested_iframe_in_pending_oopif_or_popup_is_kept() {
    const F1_OOPIF: &str = "B2-F1-OOPIF";
    const OOPIF_TID: &str = "B2-OOPIF-TARGET";
    const OOPIF_SID: &str = "B2-OOPIF-SESSION";
    const F2_IN_OOPIF: &str = "B2-NESTED-IN-OOPIF";

    const F1_POPUP: &str = "B2-F1-POPUP";
    const POPUP_TID: &str = "B2-POPUP-TARGET";
    const POPUP_SID: &str = "B2-POPUP-SESSION";
    const F3_IN_POPUP: &str = "B2-NESTED-IN-POPUP";

    let download_dirs: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let download_dirs_hook = Arc::clone(&download_dirs);
    let ctx_id_cell: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let ctx_id_hook = Arc::clone(&ctx_id_cell);
    let page1_tid: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let page1_tid_hook = Arc::clone(&page1_tid);
    let page2_tid: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let page2_tid_hook = Arc::clone(&page2_tid);
    let active_phase: Arc<std::sync::Mutex<u8>> = Arc::new(std::sync::Mutex::new(1));
    let active_phase_hook = Arc::clone(&active_phase);
    let frame_tree_counts: Arc<std::sync::Mutex<std::collections::BTreeMap<String, usize>>> =
        Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let frame_tree_counts_hook = Arc::clone(&frame_tree_counts);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                if cmd.params["behavior"].as_str() == Some("allowAndName") {
                    if let Some(path) = cmd.params["downloadPath"].as_str() {
                        download_dirs_hook.lock().unwrap().push(path.to_owned());
                    }
                    if let Some(ctx) = cmd.params["browserContextId"].as_str() {
                        *ctx_id_hook.lock().unwrap() = Some(ctx.to_owned());
                    }
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Page.getFrameTree" {
                let sid = cmd.session_id.as_deref().unwrap_or("").to_owned();
                *frame_tree_counts_hook
                    .lock()
                    .unwrap()
                    .entry(sid.clone())
                    .or_insert(0) += 1;
                if sid == OOPIF_SID {
                    return CdpPipeAction::Respond {
                        messages: vec![cdp_ok_reply(
                            cmd,
                            &json!({
                                "frameTree": {
                                    "frame": fake_frame_json(OOPIF_TID, None, "https://cross.test/oopif"),
                                    "childFrames": [{
                                        "frame": fake_frame_json(F2_IN_OOPIF, Some(OOPIF_TID), "https://cross.test/f2")
                                    }]
                                }
                            }),
                        )],
                        close_transport: false,
                    };
                }
                if sid == POPUP_SID {
                    return CdpPipeAction::Respond {
                        messages: vec![cdp_ok_reply(
                            cmd,
                            &json!({
                                "frameTree": {
                                    "frame": fake_frame_json(POPUP_TID, None, "https://files.test/popup"),
                                    "childFrames": [{
                                        "frame": fake_frame_json(F3_IN_POPUP, Some(POPUP_TID), "https://files.test/f3")
                                    }]
                                }
                            }),
                        )],
                        close_transport: false,
                    };
                }
                let phase = *active_phase_hook.lock().unwrap();
                let (main_tid, child_fid) = if phase == 1 {
                    (page1_tid_hook.lock().unwrap().clone(), F1_OOPIF)
                } else {
                    (page2_tid_hook.lock().unwrap().clone(), F1_POPUP)
                };
                if let Some(main_tid) = main_tid {
                    return CdpPipeAction::Respond {
                        messages: vec![cdp_ok_reply(
                            cmd,
                            &json!({
                                "frameTree": {
                                    "frame": fake_frame_json(&main_tid, None, "https://files.test/main"),
                                    "childFrames": [{
                                        "frame": fake_frame_json(child_fid, Some(&main_tid), "https://files.test/f1")
                                    }]
                                }
                            }),
                        )],
                        close_transport: false,
                    };
                }
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__firstDownloadNestedOopif()")
            {
                let dir = download_dirs_hook.lock().unwrap().last().cloned().unwrap();
                let ctx = ctx_id_hook.lock().unwrap().clone().unwrap_or_default();
                let payload = b"first-from-nested-oopif\n";
                let staged = write_staged_download(&dir, "b2-nested-oopif", payload);
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Target.attachedToTarget",
                            "params": {
                                "sessionId": OOPIF_SID,
                                "waitingForDebugger": false,
                                "targetInfo": {
                                    "targetId": OOPIF_TID,
                                    "type": "iframe",
                                    "title": "",
                                    "url": "https://cross.test/oopif",
                                    "attached": true,
                                    "canAccessOpener": false,
                                    "browserContextId": ctx,
                                    "parentFrameId": F1_OOPIF,
                                }
                            }
                        }),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": F2_IN_OOPIF,
                                "guid": "b2-nested-oopif",
                                "url": "https://cross.test/oopif-nested.csv",
                                "suggestedFilename": "oopif-nested.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": "b2-nested-oopif",
                                "totalBytes": payload.len(),
                                "receivedBytes": payload.len(),
                                "state": "completed",
                                "filePath": staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__firstDownloadNestedPopup()")
            {
                let dir = download_dirs_hook.lock().unwrap().last().cloned().unwrap();
                let ctx = ctx_id_hook.lock().unwrap().clone().unwrap_or_default();
                let payload = b"first-from-nested-popup\n";
                let staged = write_staged_download(&dir, "b2-nested-popup", payload);
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Target.attachedToTarget",
                            "params": {
                                "sessionId": POPUP_SID,
                                "waitingForDebugger": false,
                                "targetInfo": {
                                    "targetId": POPUP_TID,
                                    "type": "page",
                                    "title": "",
                                    "url": "https://files.test/popup",
                                    "attached": true,
                                    "canAccessOpener": true,
                                    "browserContextId": ctx,
                                    "openerFrameId": F1_POPUP,
                                }
                            }
                        }),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": F3_IN_POPUP,
                                "guid": "b2-nested-popup",
                                "url": "https://files.test/popup-nested.csv",
                                "suggestedFilename": "popup-nested.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": "b2-nested-popup",
                                "totalBytes": payload.len(),
                                "receivedBytes": payload.len(),
                                "state": "completed",
                                "filePath": staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let session = rpc.call("run.new_session", json!({ "run_id": RUN })).await;
            let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
            let p1 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // Subcase 2a: first download from nested iframe inside pending OOPIF.
            let lent1 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let mut ws1 = ws_connect(
                lent1["result"]["url"].as_str().unwrap(),
                Some(lent1["result"]["headers"]["Authorization"].as_str().unwrap()),
                None,
            )
            .await
            .unwrap();
            let (t1, _) =
                ws_send_and_recv(&mut ws1, 1, "Target.getTargets", None, json!({})).await;
            let tid1 = t1["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *page1_tid.lock().unwrap() = Some(tid1.clone());
            let (a1, _) = ws_send_and_recv(
                &mut ws1,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid1, "flatten": true }),
            )
            .await;
            let sid1 = a1["result"]["sessionId"].as_str().unwrap().to_owned();
            let (_, mut ev1) = ws_send_and_recv(
                &mut ws1,
                3,
                "Runtime.evaluate",
                Some(&sid1),
                json!({ "expression": "window.__firstDownloadNestedOopif()" }),
            )
            .await;
            let (_, more1) =
                ws_send_and_recv(&mut ws1, 4, "Browser.getVersion", None, json!({})).await;
            ev1.extend(more1);
            assert!(
                ev1.iter().any(|e| {
                    e["method"] == json!("Browser.downloadWillBegin")
                        && e["params"]["guid"] == json!("b2-nested-oopif")
                }),
                "first nested OOPIF download must be forwarded to lent WS: {ev1:?}"
            );
            let (close1, _) =
                ws_send_and_recv(&mut ws1, 5, "Browser.close", None, json!({})).await;
            assert!(close1.get("result").is_some());
            drop(ws1);

            let dl1 = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("first nested OOPIF download must emit page.download");
            assert_eq!(dl1["suggested_filename"], json!("oopif-nested.csv"));
            let out1 = env.folder().join("oopif-nested.csv");
            let saved1 = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": dl1["download_id"].as_str().unwrap(),
                        "path": out1.display().to_string(),
                    }),
                )
                .await;
            assert!(saved1.get("result").is_some(), "save_as 1: {saved1}");
            assert_eq!(read_saved_download(&out1), b"first-from-nested-oopif\n");

            // Subcase 2b: first download from nested iframe inside pending iframe-opened popup.
            *active_phase.lock().unwrap() = 2;
            frame_tree_counts.lock().unwrap().clear();
            let lent2 = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            let mut ws2 = ws_connect(
                lent2["result"]["url"].as_str().unwrap(),
                Some(lent2["result"]["headers"]["Authorization"].as_str().unwrap()),
                None,
            )
            .await
            .unwrap();
            let (t2, _) =
                ws_send_and_recv(&mut ws2, 1, "Target.getTargets", None, json!({})).await;
            let tid2 = t2["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *page2_tid.lock().unwrap() = Some(tid2.clone());
            let (a2, _) = ws_send_and_recv(
                &mut ws2,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid2, "flatten": true }),
            )
            .await;
            let sid2 = a2["result"]["sessionId"].as_str().unwrap().to_owned();
            let (_, mut ev2) = ws_send_and_recv(
                &mut ws2,
                3,
                "Runtime.evaluate",
                Some(&sid2),
                json!({ "expression": "window.__firstDownloadNestedPopup()" }),
            )
            .await;
            let (_, more2) =
                ws_send_and_recv(&mut ws2, 4, "Browser.getVersion", None, json!({})).await;
            ev2.extend(more2);
            assert!(
                ev2.iter().any(|e| {
                    e["method"] == json!("Browser.downloadWillBegin")
                        && e["params"]["guid"] == json!("b2-nested-popup")
                }),
                "first nested popup download must be forwarded to lent WS: {ev2:?}"
            );
            let (close2, _) =
                ws_send_and_recv(&mut ws2, 5, "Browser.close", None, json!({})).await;
            assert!(close2.get("result").is_some());
            drop(ws2);

            let dl2 = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("first nested popup download must emit page.download");
            assert_eq!(dl2["suggested_filename"], json!("popup-nested.csv"));
            let out2 = env.folder().join("popup-nested.csv");
            let saved2 = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": dl2["download_id"].as_str().unwrap(),
                        "path": out2.display().to_string(),
                    }),
                )
                .await;
            assert!(saved2.get("result").is_some(), "save_as 2: {saved2}");
            assert_eq!(read_saved_download(&out2), b"first-from-nested-popup\n");

            // Confirm no session was probed twice in round 1 (only round 0 probes main).
            let counts = frame_tree_counts.lock().unwrap().clone();
            assert!(
                counts.get(POPUP_SID).copied().unwrap_or(0) >= 1,
                "popup session must have been probed: {counts:?}"
            );
            for (sid, count) in &counts {
                if sid != POPUP_SID {
                    assert!(
                        *count <= 2,
                        "main session {sid} probed too many times ({count}) across WS + watcher: {counts:?}"
                    );
                }
            }

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Closing or aborting a sibling lend on the same browser context while an
/// earlier lend's download `D1` is still in flight must keep
/// `eventsEnabled: true` so `D1`'s progress events are never silenced, and the
/// last in-flight watcher must restore `("default", Some(false))` once `D1`
/// settles (R2 `B3a`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:cdp_endpoint.close`, `operation:download.save_as`, `event:page.download`
#[test]
fn sibling_lend_close_or_abort_preserves_in_flight_events_until_last_download_settles() {
    const D1_GUID: &str = "b3a-slow-d1-guid";
    const D1_PAYLOAD: &[u8] = b"b3a,slow,download\n";

    type BehaviorLog = Arc<std::sync::Mutex<Vec<(String, Option<bool>)>>>;

    let staging_dirs: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let staging_dirs_hook = Arc::clone(&staging_dirs);
    let behavior_log: BehaviorLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let behavior_log_hook = Arc::clone(&behavior_log);
    let events_enabled = Arc::new(AtomicBool::new(false));
    let events_enabled_hook = Arc::clone(&events_enabled);
    let page1_tid: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let page1_tid_hook = Arc::clone(&page1_tid);
    let complete_d1 = Arc::new(AtomicBool::new(false));
    let complete_d1_hook = Arc::clone(&complete_d1);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                let behavior = cmd.params["behavior"].as_str().unwrap_or("").to_owned();
                let ev = cmd.params["eventsEnabled"].as_bool();
                behavior_log_hook
                    .lock()
                    .unwrap()
                    .push((behavior.clone(), ev));
                if let Some(enabled) = ev {
                    events_enabled_hook.store(enabled, Ordering::Release);
                }
                if behavior == "allowAndName"
                    && let Some(path) = cmd.params["downloadPath"].as_str()
                {
                    staging_dirs_hook.lock().unwrap().push(path.to_owned());
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__startSlowD1()")
            {
                let tid = page1_tid_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": tid,
                                "guid": D1_GUID,
                                "url": "https://files.test/slow-d1.csv",
                                "suggestedFilename": "slow-d1.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": D1_GUID,
                                "totalBytes": D1_PAYLOAD.len(),
                                "receivedBytes": 3,
                                "state": "inProgress",
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            if matches!(
                cmd.method.as_str(),
                "Runtime.callFunctionOn" | "Runtime.evaluate"
            ) && complete_d1_hook.swap(false, Ordering::AcqRel)
            {
                let mut messages = vec![cdp_ok_reply(
                    cmd,
                    &json!({ "result": { "type": "string", "value": "done" } }),
                )];
                // Mirror real Full/Borrowed Chrome: if eventsEnabled was turned
                // off, Browser.downloadProgress is silenced and never delivered.
                if events_enabled_hook.load(Ordering::Acquire) {
                    let dir = staging_dirs_hook.lock().unwrap()[0].clone();
                    let staged = write_staged_download(&dir, D1_GUID, D1_PAYLOAD);
                    messages.push(json!({
                        "method": "Browser.downloadProgress",
                        "params": {
                            "guid": D1_GUID,
                            "totalBytes": D1_PAYLOAD.len(),
                            "receivedBytes": D1_PAYLOAD.len(),
                            "state": "completed",
                            "filePath": staged.display().to_string(),
                        }
                    }));
                }
                return CdpPipeAction::Respond {
                    messages,
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let default_fake = start_lending_fake(CertifiedFakeCdp::new());
    let borrowed_url = fake.url();
    let launcher = Launcher::cdp_endpoint(default_fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let session = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": RUN,
                        "source": {
                            "kind": "cdp_url",
                            "url": borrowed_url,
                            "exclusive": true
                        }
                    }),
                )
                .await;
            let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
            let p1 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // 1. ep1 starts slow in-flight D1 and closes.
            let lent1 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let mut ws1 = ws_connect(
                lent1["result"]["url"].as_str().unwrap(),
                Some(
                    lent1["result"]["headers"]["Authorization"]
                        .as_str()
                        .unwrap(),
                ),
                None,
            )
            .await
            .unwrap();
            let (t1, _) = ws_send_and_recv(&mut ws1, 1, "Target.getTargets", None, json!({})).await;
            let tid1 = t1["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *page1_tid.lock().unwrap() = Some(tid1.clone());
            let (a1, _) = ws_send_and_recv(
                &mut ws1,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid1, "flatten": true }),
            )
            .await;
            let sid1 = a1["result"]["sessionId"].as_str().unwrap().to_owned();
            let _ = ws_send_and_recv(
                &mut ws1,
                3,
                "Runtime.evaluate",
                Some(&sid1),
                json!({ "expression": "window.__startSlowD1()" }),
            )
            .await;
            let (close1, _) = ws_send_and_recv(&mut ws1, 4, "Browser.close", None, json!({})).await;
            assert!(close1.get("result").is_some());
            drop(ws1);

            // 2. Sibling ep2 lends and closes quickly with zero downloads while D1 is still in flight.
            let lent2 = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            let mut ws2 = ws_connect(
                lent2["result"]["url"].as_str().unwrap(),
                Some(
                    lent2["result"]["headers"]["Authorization"]
                        .as_str()
                        .unwrap(),
                ),
                None,
            )
            .await
            .unwrap();
            let (close2, _) = ws_send_and_recv(&mut ws2, 1, "Browser.close", None, json!({})).await;
            assert!(close2.get("result").is_some());
            drop(ws2);
            assert!(
                events_enabled.load(Ordering::Acquire),
                "closing sibling ep2 while D1 is in flight must keep eventsEnabled=true: {:?}",
                *behavior_log.lock().unwrap()
            );
            assert_eq!(
                behavior_log.lock().unwrap().last().cloned(),
                Some(("default".to_owned(), Some(true))),
                "closing sibling ep2 must restore (default, true), not (default, false)"
            );

            // 3. Sibling ep3 lends and aborts immediately via 0-client cdp_endpoint.close.
            let lent3 = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            let ep3_id = lent3["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let close3 = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep3_id }))
                .await;
            assert!(close3.get("result").is_some(), "close3: {close3}");
            assert!(
                events_enabled.load(Ordering::Acquire),
                "aborting sibling ep3 while D1 is in flight must keep eventsEnabled=true: {:?}",
                *behavior_log.lock().unwrap()
            );
            assert_eq!(
                behavior_log.lock().unwrap().last().cloned(),
                Some(("default".to_owned(), Some(true))),
                "aborting sibling ep3 must restore (default, true), not (default, false)"
            );

            // 4. D1 finally completes; ep1 commits D1 AND restores (default, false).
            complete_d1.store(true, Ordering::Release);
            let _ = rpc
                .call(
                    "page.evaluate",
                    json!({ "page_id": p1, "function": "() => 'complete-d1'" }),
                )
                .await;

            let evt = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("D1 must not be silenced by sibling lend close/abort");
            assert_eq!(evt["suggested_filename"], json!("slow-d1.csv"));
            let out = env.folder().join("slow-d1.csv");
            let saved = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": evt["download_id"].as_str().unwrap(),
                        "path": out.display().to_string(),
                    }),
                )
                .await;
            assert!(saved.get("result").is_some(), "save_as: {saved}");
            assert_eq!(read_saved_download(&out), D1_PAYLOAD);

            let wait_clock = Clock::system();
            let deadline = wait_clock.now() + Duration::from_secs(2);
            while events_enabled.load(Ordering::Acquire) && wait_clock.now() < deadline {
                wait_clock.sleep(Duration::from_millis(10)).await;
            }
            let log_after_d1 = behavior_log.lock().unwrap().clone();
            assert_eq!(
                log_after_d1.last().cloned(),
                Some(("default".to_owned(), Some(false))),
                "last settling in-flight watcher must restore (default, false): {log_after_d1:?}"
            );

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
    default_fake.shutdown();
}

/// If a sibling `page.lend` fails before `mark_behavior_attempted()` (e.g.
/// staging directory creation fails), it must NOT advance the context behavior
/// generation or stop an earlier watcher with in-flight downloads from
/// restoring `Browser.setDownloadBehavior` when its download settles
/// (R2 `B3b`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:download.save_as`, `event:page.download`
#[test]
fn failed_sibling_lend_before_behavior_enable_does_not_leak_owner_generation() {
    const D1_GUID: &str = "b3b-slow-d1-guid";
    const D1_PAYLOAD: &[u8] = b"b3b,owner,preserved\n";

    type BehaviorLog = Arc<std::sync::Mutex<Vec<(String, Option<bool>)>>>;

    let staging_dir_1: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let staging_dir_1_hook = Arc::clone(&staging_dir_1);
    let behavior_log: BehaviorLog = Arc::new(std::sync::Mutex::new(Vec::new()));
    let behavior_log_hook = Arc::clone(&behavior_log);
    let page1_tid: Arc<std::sync::Mutex<Option<String>>> = Arc::new(std::sync::Mutex::new(None));
    let page1_tid_hook = Arc::clone(&page1_tid);
    let complete_d1 = Arc::new(AtomicBool::new(false));
    let complete_d1_hook = Arc::clone(&complete_d1);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                let behavior = cmd.params["behavior"].as_str().unwrap_or("").to_owned();
                let ev = cmd.params["eventsEnabled"].as_bool();
                behavior_log_hook
                    .lock()
                    .unwrap()
                    .push((behavior.clone(), ev));
                if behavior == "allowAndName"
                    && let Some(path) = cmd.params["downloadPath"].as_str()
                {
                    *staging_dir_1_hook.lock().unwrap() = Some(path.to_owned());
                }
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__startSlowD1B3b()")
            {
                let tid = page1_tid_hook.lock().unwrap().clone().unwrap();
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": tid,
                                "guid": D1_GUID,
                                "url": "https://files.test/b3b-d1.csv",
                                "suggestedFilename": "b3b-d1.csv",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": D1_GUID,
                                "totalBytes": D1_PAYLOAD.len(),
                                "receivedBytes": 3,
                                "state": "inProgress",
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            if matches!(
                cmd.method.as_str(),
                "Runtime.callFunctionOn" | "Runtime.evaluate"
            ) && complete_d1_hook.swap(false, Ordering::AcqRel)
            {
                let dir = staging_dir_1_hook.lock().unwrap().clone().unwrap();
                let staged = write_staged_download(&dir, D1_GUID, D1_PAYLOAD);
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(
                            cmd,
                            &json!({ "result": { "type": "string", "value": "done" } }),
                        ),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": D1_GUID,
                                "totalBytes": D1_PAYLOAD.len(),
                                "receivedBytes": D1_PAYLOAD.len(),
                                "state": "completed",
                                "filePath": staged.display().to_string(),
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let default_fake = start_lending_fake(CertifiedFakeCdp::new());
    let borrowed_url = fake.url();
    let launcher = Launcher::cdp_endpoint(default_fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": headful_run_settings() }),
                )
                .await;
            let sub_id = rpc.send_request("events.subscribe", json!({})).await;
            rpc.send_notification("$/credit", json!({ "id": sub_id, "credits": 64 }))
                .await;
            let session = rpc
                .call(
                    "run.new_session",
                    json!({
                        "run_id": RUN,
                        "source": {
                            "kind": "cdp_url",
                            "url": borrowed_url,
                            "exclusive": true
                        }
                    }),
                )
                .await;
            let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
            let p1 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let p2 = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // 1. ep1 lends, starts slow in-flight D1, and closes (keeping eventsEnabled=true).
            let lent1 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            assert!(lent1.get("result").is_some(), "lent1: {lent1}");
            let mut ws1 = ws_connect(
                lent1["result"]["url"].as_str().unwrap(),
                Some(lent1["result"]["headers"]["Authorization"].as_str().unwrap()),
                None,
            )
            .await
            .unwrap();
            let (t1, _) =
                ws_send_and_recv(&mut ws1, 1, "Target.getTargets", None, json!({})).await;
            let tid1 = t1["result"]["targetInfos"][0]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            *page1_tid.lock().unwrap() = Some(tid1.clone());
            let (a1, _) = ws_send_and_recv(
                &mut ws1,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": tid1, "flatten": true }),
            )
            .await;
            let sid1 = a1["result"]["sessionId"].as_str().unwrap().to_owned();
            let _ = ws_send_and_recv(
                &mut ws1,
                3,
                "Runtime.evaluate",
                Some(&sid1),
                json!({ "expression": "window.__startSlowD1B3b()" }),
            )
            .await;
            let (close1, _) =
                ws_send_and_recv(&mut ws1, 4, "Browser.close", None, json!({})).await;
            assert!(close1.get("result").is_some(), "close1: {close1}");
            drop(ws1);
            assert_eq!(
                behavior_log.lock().unwrap().last().cloned(),
                Some(("default".to_owned(), Some(true))),
                "ep1 close with in-flight D1 leaves (default, true)"
            );

            // 2. Block ep2's staging directory with a regular file so ep2 fails
            //    during `LentDownloads::start` BEFORE `mark_behavior_attempted()`.
            let ep1_dir = staging_dir_1.lock().unwrap().clone().unwrap();
            let downloads_root = Path::new(&ep1_dir).parent().unwrap().to_path_buf();
            let ep2_blocker = write_staged_download(
                downloads_root.to_str().unwrap(),
                &format!("{p2}.lend-2"),
                b"block-dir-create",
            );

            let lent2 = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            assert_eq!(
                lent2["error"]["data"]["kind"],
                json!("lent_download_staging_failed"),
                "ep2 must fail staging creation before mark_behavior_attempted: {lent2}"
            );
            remove_test_file(&ep2_blocker);

            // 3. Complete D1 on ep1: ep1 must still own the context generation
            //    and restore (default, false) once D1 settles.
            complete_d1.store(true, Ordering::Release);
            let _ = rpc
                .call(
                    "page.evaluate",
                    json!({ "page_id": p1, "function": "() => 'complete-b3b'" }),
                )
                .await;
            let evt = rpc
                .next_event("page.download", Duration::from_secs(5))
                .await
                .expect("D1 must emit page.download");
            let out = env.folder().join("b3b-d1.csv");
            let saved = rpc
                .call(
                    "download.save_as",
                    json!({
                        "download_id": evt["download_id"].as_str().unwrap(),
                        "path": out.display().to_string(),
                    }),
                )
                .await;
            assert!(saved.get("result").is_some(), "save_as: {saved}");
            assert_eq!(read_saved_download(&out), D1_PAYLOAD);

            let wait_clock = Clock::system();
            let deadline = wait_clock.now() + Duration::from_secs(2);
            while behavior_log.lock().unwrap().last()
                != Some(&("default".to_owned(), Some(false)))
                && wait_clock.now() < deadline
            {
                wait_clock.sleep(Duration::from_millis(10)).await;
            }
            let log_after_b3b = behavior_log.lock().unwrap().clone();
            assert_eq!(
                log_after_b3b.last().cloned(),
                Some(("default".to_owned(), Some(false))),
                "ep1 must still restore (default, false) after failed sibling lend: {log_after_b3b:?}"
            );

            rpc.send_cancel(sub_id).await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
    default_fake.shutdown();
}

/// Calling `run.finish` or `run.abort` (+ `run.discard`) while a Borrowed
/// browser page is actively lent must still restore
/// `Browser.setDownloadBehavior` to `("default", eventsEnabled: false)` before
/// disconnecting the Borrowed browser (R2 `B4`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:run.finish`, `operation:run.abort`, `operation:run.discard`
#[test]
fn borrowed_browser_restores_download_behavior_on_run_finish_and_run_discard_while_lent() {
    type BehaviorRecord = (String, Option<bool>, Option<String>);

    let behavior_log: Arc<std::sync::Mutex<Vec<BehaviorRecord>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let behavior_log_hook = Arc::clone(&behavior_log);
    let staging_dirs: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let staging_dirs_hook = Arc::clone(&staging_dirs);

    let fake = start_lending_fake(CertifiedFakeCdp::new());
    let borrowed_fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                let behavior = cmd.params["behavior"].as_str().unwrap_or("").to_owned();
                let ev = cmd.params["eventsEnabled"].as_bool();
                let path = cmd.params["downloadPath"].as_str().map(str::to_owned);
                if behavior == "allowAndName"
                    && let Some(dir) = path.as_ref()
                {
                    staging_dirs_hook.lock().unwrap().push(dir.clone());
                }
                behavior_log_hook.lock().unwrap().push((behavior, ev, path));
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let borrowed_url = borrowed_fake.url();
            let scenarios = [
                ("b4-borrowed-finish", "run.finish", false),
                ("b4-borrowed-abort-discard", "run.abort", true),
            ];
            for (run_id, end_op, discard_after) in scenarios {
                behavior_log.lock().unwrap().clear();
                let started = rpc
                    .call(
                        "run.start",
                        json!({ "run_id": run_id, "settings": headful_run_settings() }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "start {run_id}: {started}");
                let borrowed_s = rpc
                    .call(
                        "run.new_session",
                        json!({
                            "run_id": run_id,
                            "source": {
                                "kind": "cdp_url",
                                "url": borrowed_url,
                                "exclusive": true
                            }
                        }),
                    )
                    .await;
                assert!(
                    borrowed_s.get("result").is_some(),
                    "borrowed session {run_id}: {borrowed_s}"
                );
                let session_id = borrowed_s["result"]["session_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let page_id = rpc
                    .call("session.new_page", json!({ "session_id": session_id }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();

                let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
                assert!(lent.get("result").is_some(), "lend {run_id}: {lent}");
                let mut ws = ws_connect(
                    lent["result"]["url"].as_str().unwrap(),
                    Some(lent["result"]["headers"]["Authorization"].as_str().unwrap()),
                    None,
                )
                .await
                .unwrap();
                let (targets, _) =
                    ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
                let tid = targets["result"]["targetInfos"][0]["targetId"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let _ = ws_send_and_recv(
                    &mut ws,
                    2,
                    "Target.attachToTarget",
                    None,
                    json!({ "targetId": tid, "flatten": true }),
                )
                .await;

                // Verify allowAndName is active before ending the Run while lent.
                assert!(
                    behavior_log
                        .lock()
                        .unwrap()
                        .last()
                        .is_some_and(|(b, ev, p)| b == "allowAndName"
                            && *ev == Some(true)
                            && p.is_some()),
                    "{run_id}: allowAndName must be active before {end_op}: {:?}",
                    *behavior_log.lock().unwrap()
                );

                let ended = rpc.call(end_op, json!({ "run_id": run_id })).await;
                assert!(ended.get("result").is_some(), "{end_op} {run_id}: {ended}");
                drop(ws);

                let log_after_end = behavior_log.lock().unwrap().clone();
                assert_eq!(
                    log_after_end.last().cloned(),
                    Some(("default".to_owned(), Some(false), None)),
                    "{end_op} while lent on a Borrowed browser must restore (default, false) before disconnecting: {log_after_end:?}"
                );
                if discard_after {
                    let discarded = rpc.call("run.discard", json!({ "run_id": run_id })).await;
                    assert!(
                        discarded.get("result").is_some(),
                        "run.discard {run_id}: {discarded}"
                    );
                }
            }
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    borrowed_fake.shutdown();
    fake.shutdown();
    for dir in staging_dirs.lock().unwrap().iter() {
        assert!(
            !Path::new(dir).exists(),
            "staging dir {dir} must be removed on run end"
        );
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "integration test writes DevToolsActivePort fixture for running_browser Borrowed IT"
)]
fn write_running_browser_active_port(profile_dir: &Path, ws_url: &str) {
    std::fs::create_dir_all(profile_dir).unwrap();
    let rest = ws_url
        .strip_prefix("ws://127.0.0.1:")
        .expect("loopback CertifiedFakeCdpWs URL");
    let slash = rest.find('/').expect("WebSocket path in fake URL");
    let port = &rest[..slash];
    let ws_path = &rest[slash..];
    std::fs::write(
        profile_dir.join("DevToolsActivePort"),
        format!("{port}\n{ws_path}\n"),
    )
    .unwrap();
}

/// Closing a Borrowed-browser Session while a lent-page download (`D1`) is
/// still in flight removes the Session from the live index while leaving the
/// Run-owned download watcher active on Run-lived Borrowed browsers
/// (`running_browser`) with `("default", eventsEnabled: true)`; calling
/// `run.finish` must still drain the Run's download watchers and restore
/// `Browser.setDownloadBehavior` to `("default", eventsEnabled: false)` before
/// `pool.stop()` disconnects the Borrowed browser. Single-Session `cdp_url`
/// closes must likewise restore `("default", eventsEnabled: false)` before
/// disconnecting the WebSocket (R3 `B4-R3`; #806).
///
/// Covers: `story:6-21`, `operation:page.lend`, `operation:session.close`, `operation:run.finish`
#[test]
fn borrowed_browser_restores_download_behavior_on_run_finish_after_session_close_with_in_flight_download()
 {
    const D1_GUID: &str = "b4r3-slow-d1-guid";
    type BehaviorRecord = (String, Option<bool>, Option<String>);

    let behavior_log: Arc<std::sync::Mutex<Vec<BehaviorRecord>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let behavior_log_hook = Arc::clone(&behavior_log);
    let staging_dirs: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let staging_dirs_hook = Arc::clone(&staging_dirs);
    let lent_target_id: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let lent_target_id_hook = Arc::clone(&lent_target_id);

    let fake = start_lending_fake(CertifiedFakeCdp::new());
    let borrowed_fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if cmd.method == "Browser.setDownloadBehavior" {
                let behavior = cmd.params["behavior"].as_str().unwrap_or("").to_owned();
                let ev = cmd.params["eventsEnabled"].as_bool();
                let path = cmd.params["downloadPath"].as_str().map(str::to_owned);
                if behavior == "allowAndName"
                    && let Some(dir) = path.as_ref()
                {
                    staging_dirs_hook.lock().unwrap().push(dir.clone());
                }
                behavior_log_hook.lock().unwrap().push((behavior, ev, path));
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                };
            }
            if cmd.method == "Runtime.evaluate"
                && cmd.params["expression"].as_str() == Some("window.__startSlowD1()")
            {
                let frame_id = lent_target_id_hook
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("lent target id captured");
                return CdpPipeAction::Respond {
                    messages: vec![
                        cdp_ok_reply(cmd, &json!({ "result": { "type": "undefined" } })),
                        json!({
                            "method": "Browser.downloadWillBegin",
                            "params": {
                                "frameId": frame_id,
                                "guid": D1_GUID,
                                "url": "https://files.test/slow-d1.bin",
                                "suggestedFilename": "slow-d1.bin",
                            }
                        }),
                        json!({
                            "method": "Browser.downloadProgress",
                            "params": {
                                "guid": D1_GUID,
                                "totalBytes": 1024,
                                "receivedBytes": 16,
                                "state": "inProgress",
                            }
                        }),
                    ],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    let env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let running_profile = env.folder().join("b4r3-running-browser");
    write_running_browser_active_port(&running_profile, borrowed_fake.url());
    let launcher = Launcher::cdp_endpoint(fake.url(), None);
    let eng = engine(Metrics::default(), launcher);
    let (network, dialer) = transport::in_memory();

    live_runtime().block_on(async {
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let borrowed_url = borrowed_fake.url().to_owned();
            let scenarios = [
                (
                    "b4r3-running-browser-session-close-finish",
                    json!({
                        "kind": "running_browser",
                        "browser": "chrome",
                        "domains": ["files.test"],
                        "path": running_profile.display().to_string(),
                    }),
                    true,
                ),
                (
                    "b4r3-cdp-url-session-close-finish",
                    json!({
                        "kind": "cdp_url",
                        "url": borrowed_url,
                        "exclusive": true,
                    }),
                    false,
                ),
            ];

            for (run_id, source, outlives_session_close) in scenarios {
                behavior_log.lock().unwrap().clear();
                let staging_before = staging_dirs.lock().unwrap().len();

                let started = rpc
                    .call(
                        "run.start",
                        json!({ "run_id": run_id, "settings": headful_run_settings() }),
                    )
                    .await;
                assert!(started.get("result").is_some(), "start {run_id}: {started}");

                let borrowed_s = rpc
                    .call(
                        "run.new_session",
                        json!({ "run_id": run_id, "source": source }),
                    )
                    .await;
                assert!(
                    borrowed_s.get("result").is_some(),
                    "borrowed session {run_id}: {borrowed_s}"
                );
                let session_id = borrowed_s["result"]["session_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let page_id = rpc
                    .call("session.new_page", json!({ "session_id": session_id }))
                    .await["result"]["page_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();

                let lent = rpc.call("page.lend", json!({ "page_id": page_id })).await;
                assert!(lent.get("result").is_some(), "lend {run_id}: {lent}");
                let mut ws = ws_connect(
                    lent["result"]["url"].as_str().unwrap(),
                    Some(lent["result"]["headers"]["Authorization"].as_str().unwrap()),
                    None,
                )
                .await
                .unwrap();
                let (targets, _) =
                    ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
                let tid = targets["result"]["targetInfos"][0]["targetId"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                *lent_target_id.lock().unwrap() = Some(tid.clone());
                let (attached, _) = ws_send_and_recv(
                    &mut ws,
                    2,
                    "Target.attachToTarget",
                    None,
                    json!({ "targetId": tid, "flatten": true }),
                )
                .await;
                let cdp_session_id = attached["result"]["sessionId"]
                    .as_str()
                    .unwrap()
                    .to_owned();

                // Start slow in-flight D1 that does not finish before session.close or run.finish.
                let eval = ws_send_and_recv(
                    &mut ws,
                    3,
                    "Runtime.evaluate",
                    Some(&cdp_session_id),
                    json!({ "expression": "window.__startSlowD1()" }),
                )
                .await;
                assert!(eval.0.get("result").is_some(), "{run_id} start D1: {}", eval.0);

                // Close the Session while D1 is still in flight.
                let closed = rpc
                    .call("session.close", json!({ "session_id": session_id }))
                    .await;
                assert!(
                    closed.get("result").is_some(),
                    "{run_id} session.close: {closed}"
                );
                drop(ws);

                let current_staging = staging_dirs.lock().unwrap()[staging_before..].to_vec();
                assert_eq!(
                    current_staging.len(),
                    1,
                    "{run_id}: expected one staging dir: {current_staging:?}"
                );
                let log_after_session_close = behavior_log.lock().unwrap().clone();
                if outlives_session_close {
                    // Run-lived Borrowed browser (`running_browser`) keeps its
                    // connection and download watcher alive after session.close.
                    assert_eq!(
                        log_after_session_close.last().cloned(),
                        Some(("default".to_owned(), Some(true), None)),
                        "{run_id}: session.close with slow in-flight D1 must keep eventsEnabled=true while watcher stays alive: {log_after_session_close:?}"
                    );
                    assert!(
                        Path::new(&current_staging[0]).exists(),
                        "{run_id}: Run-owned download watcher must stay alive after session.close"
                    );
                } else {
                    // Single-Session `cdp_url` closes its WebSocket on session.close
                    // and must restore (default, false) before disconnecting.
                    assert_eq!(
                        log_after_session_close.last().cloned(),
                        Some(("default".to_owned(), Some(false), None)),
                        "{run_id}: cdp_url session.close with slow in-flight D1 must restore (default, false) before closing WebSocket: {log_after_session_close:?}"
                    );
                }

                // Finishing the Run must drain Run-scoped download watchers
                // before `pool.stop()` disconnects the Borrowed browser.
                let finished = rpc.call("run.finish", json!({ "run_id": run_id })).await;
                assert!(
                    finished.get("result").is_some(),
                    "{run_id} run.finish: {finished}"
                );

                let log_after_finish = behavior_log.lock().unwrap().clone();
                assert_eq!(
                    log_after_finish.last().cloned(),
                    Some(("default".to_owned(), Some(false), None)),
                    "{run_id}: run.finish after session.close with in-flight D1 must restore (default, false) before disconnecting Borrowed browser: {log_after_finish:?}"
                );
                assert!(
                    !Path::new(&current_staging[0]).exists(),
                    "{run_id}: staging dir {} must be removed on run end",
                    current_staging[0]
                );
            }

            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    borrowed_fake.shutdown();
    fake.shutdown();
    assert_eq!(
        staging_dirs.lock().unwrap().len(),
        2,
        "expected lent download staging dirs for both Borrowed scenarios"
    );
    for dir in staging_dirs.lock().unwrap().iter() {
        assert!(
            !Path::new(dir).exists(),
            "staging dir {dir} must be removed on run end"
        );
    }
}
