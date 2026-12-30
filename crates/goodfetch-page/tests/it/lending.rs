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

use crate::session_counts::session::{RUN, dependencies, engine, engine_with_gate};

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

    async fn send_cancel(&mut self, target_id: u64) {
        let line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": { "id": target_id },
        }))
        .unwrap();
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn read_next_response(&mut self) -> Value {
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = self.reader.read_line(&mut buf).await.unwrap();
            assert!(n > 0, "connection closed waiting for JSON-RPC response");
            let msg: Value = serde_json::from_str(&buf).unwrap();
            if msg.get("id").is_some() {
                return msg;
            }
        }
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
            // and NEVER saw Browser.close, Browser.setDownloadBehavior, or Extensions.loadUnpacked.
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
                assert!(
                    !log.iter().any(|cmd| {
                        cmd.method == "Browser.close"
                            || cmd.method == "Browser.setDownloadBehavior"
                            || cmd.method == "Extensions.loadUnpacked"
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

/// Ending a Lent page attach releases paused requests (`Fetch.disable`),
/// disables session `Target.setAutoAttach`, resumes paused child targets
/// (`Runtime.runIfWaitingForDebugger`, even when the worker target is absent
/// from browser-level `Target.getTargets`), disables `Debugger` and `Runtime`,
/// and detaches child sessions before their parent session (ADR 0089; #775).
///
/// Covers: `operation:page.lend`
#[test]
fn lend_teardown_releases_paused_fetch_requests_and_paused_child_targets() {
    type CleanupCommand = (Option<String>, String, Value);
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let recorded_cleanup: Arc<std::sync::Mutex<Vec<CleanupCommand>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook_log = Arc::clone(&recorded_cleanup);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            let sid = cmd.session_id.clone();
            if matches!(
                cmd.method.as_str(),
                "Fetch.enable"
                    | "Fetch.disable"
                    | "Debugger.enable"
                    | "Debugger.disable"
                    | "Runtime.runIfWaitingForDebugger"
                    | "Target.setAutoAttach"
                    | "Target.detachFromTarget"
            ) {
                hook_log.lock().unwrap().push((
                    sid.clone(),
                    cmd.method.clone(),
                    cmd.params.clone(),
                ));
            }
            match cmd.method.as_str() {
                "Fetch.enable"
                | "Fetch.disable"
                | "Debugger.enable"
                | "Debugger.disable"
                | "Runtime.runIfWaitingForDebugger" => CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                },
                "Target.setAutoAttach" if sid.is_some() => {
                    let enable = cmd
                        .params
                        .get("autoAttach")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let mut messages = vec![cdp_ok_reply(cmd, &json!({}))];
                    if enable {
                        // Emit a dedicated-worker child target paused with
                        // `waitingForDebugger: true` (absent from browser-level
                        // `Target.getTargets`, matching Chromium workers).
                        messages.push(json!({
                            "sessionId": sid,
                            "method": "Target.attachedToTarget",
                            "params": {
                                "sessionId": "CLIENT-WORKER-SID",
                                "waitingForDebugger": true,
                                "targetInfo": {
                                    "targetId": "worker-target-1",
                                    "type": "worker",
                                    "title": "blob:worker",
                                    "url": "blob:https://site.test/worker",
                                    "attached": true,
                                },
                            },
                        }));
                    }
                    CdpPipeAction::Respond {
                        messages,
                        close_transport: false,
                    }
                }
                "Target.detachFromTarget"
                    if cmd.params.get("sessionId").and_then(Value::as_str)
                        == Some("CLIENT-WORKER-SID") =>
                {
                    CdpPipeAction::Respond {
                        messages: vec![cdp_ok_reply(cmd, &json!({}))],
                        close_transport: false,
                    }
                }
                _ => CdpPipeAction::Forward,
            }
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
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": lent_tid, "flatten": true }),
            )
            .await;
            let client_sid = attached["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();

            // Enable Fetch, Debugger, and session-level Target.setAutoAttach
            // (which delivers a child worker paused with waitingForDebugger: true).
            let (fetch_on, _) =
                ws_send_and_recv(&mut ws, 3, "Fetch.enable", Some(&client_sid), json!({})).await;
            assert!(fetch_on.get("result").is_some(), "{fetch_on}");
            let (dbg_on, _) = ws_send_and_recv(
                &mut ws,
                4,
                "Debugger.enable",
                Some(&client_sid),
                json!({}),
            )
            .await;
            assert!(dbg_on.get("result").is_some(), "{dbg_on}");
            let (auto_on, auto_events) = ws_send_and_recv(
                &mut ws,
                5,
                "Target.setAutoAttach",
                Some(&client_sid),
                json!({
                    "autoAttach": true,
                    "waitForDebuggerOnStart": true,
                    "flatten": true,
                }),
            )
            .await;
            assert!(auto_on.get("result").is_some(), "{auto_on}");
            let mut saw_worker = auto_events.iter().any(|e| {
                e["method"] == "Target.attachedToTarget"
                    && e["params"]["sessionId"] == "CLIENT-WORKER-SID"
            });
            while !saw_worker {
                let msg = ws.next().await.expect("ws open").expect("ws frame");
                if let Message::Text(text) = msg {
                    let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                    if parsed["method"] == "Target.attachedToTarget"
                        && parsed["params"]["sessionId"] == "CLIENT-WORKER-SID"
                    {
                        saw_worker = true;
                    }
                }
            }

            // Clear log before ending the attach so we inspect teardown commands cleanly.
            recorded_cleanup.lock().unwrap().clear();

            // End the attach without releasing Fetch, Debugger, or the paused worker.
            let (closed, _) =
                ws_send_and_recv(&mut ws, 6, "Browser.close", None, json!({})).await;
            assert!(closed.get("result").is_some(), "{closed}");
            drop(ws);

            let cleanup = recorded_cleanup.lock().unwrap().clone();
            let pos =
                |pred: &dyn Fn(&CleanupCommand) -> bool| cleanup.iter().position(pred);
            let auto_off = pos(&|(sid, m, p)| {
                sid.as_deref() == Some(client_sid.as_str())
                    && m == "Target.setAutoAttach"
                    && p["autoAttach"] == json!(false)
            })
            .unwrap_or_else(|| panic!("expected Target.setAutoAttach(false): {cleanup:?}"));
            let fetch_off = pos(&|(sid, m, _)| {
                sid.as_deref() == Some(client_sid.as_str()) && m == "Fetch.disable"
            })
            .unwrap_or_else(|| panic!("expected Fetch.disable on client_sid: {cleanup:?}"));
            let worker_resumed = pos(&|(sid, m, _)| {
                sid.as_deref() == Some("CLIENT-WORKER-SID")
                    && m == "Runtime.runIfWaitingForDebugger"
            })
            .unwrap_or_else(|| {
                panic!("expected Runtime.runIfWaitingForDebugger on worker: {cleanup:?}")
            });
            let dbg_off = pos(&|(sid, m, _)| {
                sid.as_deref() == Some(client_sid.as_str()) && m == "Debugger.disable"
            })
            .unwrap_or_else(|| panic!("expected Debugger.disable on client_sid: {cleanup:?}"));
            let detach_worker = pos(&|(s, m, p)| {
                s.as_deref() == Some(client_sid.as_str())
                    && m == "Target.detachFromTarget"
                    && p["sessionId"] == json!("CLIENT-WORKER-SID")
            })
            .unwrap_or_else(|| panic!("expected worker detach on parent session: {cleanup:?}"));
            let detach_parent = pos(&|(_, m, p)| {
                m == "Target.detachFromTarget" && p["sessionId"] == json!(client_sid)
            })
            .unwrap_or_else(|| panic!("expected parent detach: {cleanup:?}"));

            assert!(
                auto_off < fetch_off
                    && fetch_off < worker_resumed
                    && worker_resumed < dbg_off
                    && dbg_off < detach_worker
                    && detach_worker < detach_parent,
                "teardown must release auto-attach, Fetch, paused worker, Debugger, then detach child before parent: {cleanup:?}"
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

/// A lent `Page.navigate` held pending (such as during a Politeness permit
/// wait) does not head-of-line block follow-up commands (`Runtime.evaluate`,
/// `Page.stopLoading`, `Browser.close`), and `Target.getTargetInfo` with no
/// `targetId` at browser level returns synthetic browser info while foreign
/// targets are refused (ADR 0089; #775).
///
/// Covers: `operation:page.lend`
#[test]
fn lent_slow_navigation_does_not_head_of_line_block_followup_commands() {
    type HeldNav = (u64, Option<String>);
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let held_nav: Arc<std::sync::Mutex<Option<HeldNav>>> = Arc::new(std::sync::Mutex::new(None));
    let nav_received = Arc::new(tokio::sync::Notify::new());
    let hook_held = Arc::clone(&held_nav);
    let hook_notify = Arc::clone(&nav_received);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| match cmd.method.as_str() {
            "Page.navigate" if cmd.params["url"] == json!("https://site.test/slow-permit") => {
                *hook_held.lock().unwrap() = Some((cmd.id.unwrap(), cmd.session_id.clone()));
                hook_notify.notify_one();
                CdpPipeAction::Withhold
            }
            "Page.stopLoading" => {
                let mut messages = vec![cdp_ok_reply(cmd, &json!({}))];
                if let Some((nav_id, nav_sid)) = hook_held.lock().unwrap().take() {
                    let mut nav_reply = json!({
                        "id": nav_id,
                        "result": {
                            "frameId": "main",
                            "errorText": "net::ERR_ABORTED",
                        },
                    });
                    if let Some(sid) = nav_sid {
                        nav_reply["sessionId"] = json!(sid);
                    }
                    messages.push(nav_reply);
                }
                CdpPipeAction::Respond {
                    messages,
                    close_transport: false,
                }
            }
            "Runtime.evaluate" => CdpPipeAction::Respond {
                messages: vec![cdp_ok_reply(
                    cmd,
                    &json!({ "result": { "type": "number", "value": 42 } }),
                )],
                close_transport: false,
            },
            _ => CdpPipeAction::Forward,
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
            // Browser-level `Target.getTargetInfo` with omitted `targetId`
            // (Playwright's `connectOverCDP` barrier) returns synthetic
            // browser info, while a foreign `targetId` is still refused.
            let (browser_info, _) =
                ws_send_and_recv(&mut ws, 101, "Target.getTargetInfo", None, json!({})).await;
            assert_eq!(
                browser_info["result"]["targetInfo"]["type"],
                json!("browser"),
                "browser-level Target.getTargetInfo barrier: {browser_info}"
            );
            let (foreign_info, _) = ws_send_and_recv(
                &mut ws,
                102,
                "Target.getTargetInfo",
                None,
                json!({ "targetId": "foreign-target" }),
            )
            .await;
            assert!(
                foreign_info["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("cdp_command_refused")),
                "foreign targetId must still be refused: {foreign_info}"
            );
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": lent_tid, "flatten": true }),
            )
            .await;
            let client_sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();

            // Send slow `Page.navigate` (id=10) without waiting for its reply,
            // and wait deterministically until the CDP backend holds it.
            let nav_frame = json!({
                "id": 10,
                "sessionId": client_sid,
                "method": "Page.navigate",
                "params": { "url": "https://site.test/slow-permit" },
            });
            ws.send(Message::Text(Utf8Bytes::from(nav_frame.to_string())))
                .await
                .unwrap();
            nav_received.notified().await;

            // Send `Runtime.evaluate` (id=11) while `Page.navigate` (id=10) is
            // still pending: must answer immediately with 42 (no head-of-line stall).
            let (eval_reply, early_events) = ws_send_and_recv(
                &mut ws,
                11,
                "Runtime.evaluate",
                Some(&client_sid),
                json!({ "expression": "42" }),
            )
            .await;
            assert_eq!(
                eval_reply["result"]["result"]["value"],
                json!(42),
                "Runtime.evaluate must complete while Page.navigate is pending: {eval_reply}"
            );
            assert!(
                !early_events.iter().any(|e| e.get("id") == Some(&json!(10))),
                "Page.navigate must still be pending before stopLoading: {early_events:?}"
            );

            // Send `Page.stopLoading` (id=12): resolves both id=12 and id=10 cleanly.
            let stop_frame = json!({
                "id": 12,
                "sessionId": client_sid,
                "method": "Page.stopLoading",
                "params": {},
            });
            ws.send(Message::Text(Utf8Bytes::from(stop_frame.to_string())))
                .await
                .unwrap();
            let mut got_nav = None;
            let mut got_stop = None;
            while got_nav.is_none() || got_stop.is_none() {
                let msg = tokio::time::timeout(Duration::from_secs(5), ws.next())
                    .await
                    .expect("stopLoading + aborted navigate reply within 5s")
                    .expect("ws open")
                    .expect("ws frame");
                if let Message::Text(text) = msg {
                    let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                    if parsed.get("id") == Some(&json!(10)) {
                        got_nav = Some(parsed);
                    } else if parsed.get("id") == Some(&json!(12)) {
                        got_stop = Some(parsed);
                    }
                }
            }
            assert_eq!(
                got_nav.as_ref().unwrap()["result"]["errorText"],
                json!("net::ERR_ABORTED"),
                "aborted navigation reply: {got_nav:?}"
            );
            assert!(
                got_stop.as_ref().unwrap().get("result").is_some(),
                "stopLoading reply: {got_stop:?}"
            );

            let (closed, _) = ws_send_and_recv(&mut ws, 13, "Browser.close", None, json!({})).await;
            assert!(closed.get("result").is_some());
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

/// `Target.createTarget({ url })` splits fast create+adopt from non-blocking
/// `Page.navigate` so a stalled navigation does not head-of-line block
/// `Runtime.evaluate` or hang `cdp_endpoint.close()`, and `cdp_endpoint.close()`
/// still closes the created tab cleanly (ADR 0089; #775).
///
/// Covers: `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn lent_create_target_with_url_does_not_hol_block_or_hang_close_and_closes_tab() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let nav_received = Arc::new(tokio::sync::Notify::new());
    let closed_targets: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook_notify = Arc::clone(&nav_received);
    let hook_closed = Arc::clone(&closed_targets);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| match cmd.method.as_str() {
            "Page.navigate" if cmd.params["url"] == json!("https://site.test/stalled-create") => {
                hook_notify.notify_one();
                CdpPipeAction::Withhold
            }
            "Target.closeTarget" => {
                if let Some(tid) = cmd.params["targetId"].as_str() {
                    hook_closed.lock().unwrap().push(tid.to_owned());
                }
                CdpPipeAction::Forward
            }
            "Runtime.evaluate" => CdpPipeAction::Respond {
                messages: vec![cdp_ok_reply(
                    cmd,
                    &json!({ "result": { "type": "number", "value": 99 } }),
                )],
                close_transport: false,
            },
            _ => CdpPipeAction::Forward,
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
            let endpoint_id = lent["result"]["cdp_endpoint_id"].as_str().unwrap().to_owned();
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
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": lent_tid, "flatten": true }),
            )
            .await;
            let client_sid = attached["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();

            // Start `Target.createTarget({ url })` whose Phase-2 `Page.navigate` is held.
            let create_frame = json!({
                "id": 10,
                "method": "Target.createTarget",
                "params": { "url": "https://site.test/stalled-create" },
            });
            ws.send(Message::Text(Utf8Bytes::from(create_frame.to_string())))
                .await
                .unwrap();
            nav_received.notified().await;

            // Follow-up `Runtime.evaluate` completes immediately without waiting for id=10.
            let (eval_reply, early_events) = ws_send_and_recv(
                &mut ws,
                11,
                "Runtime.evaluate",
                Some(&client_sid),
                json!({ "expression": "99" }),
            )
            .await;
            assert_eq!(eval_reply["result"]["result"]["value"], json!(99));
            assert!(
                !early_events.iter().any(|e| e.get("id") == Some(&json!(10))),
                "Target.createTarget must still be waiting on Page.navigate: {early_events:?}"
            );

            // `cdp_endpoint.close` must NOT hang behind the pending navigation and must close the created tab!
            let closed = tokio::time::timeout(
                Duration::from_secs(5),
                rpc.call(
                    "cdp_endpoint.close",
                    json!({ "cdp_endpoint_id": endpoint_id }),
                ),
            )
            .await
            .expect("cdp_endpoint.close must not hang behind Target.createTarget navigate");
            assert!(closed.get("result").is_some(), "cdp_endpoint.close: {closed}");
            drop(ws);

            let closed_list = closed_targets.lock().unwrap().clone();
            assert!(
                closed_list.iter().any(|tid| tid != &lent_tid),
                "created tab must be closed on teardown even when Page.navigate never resolved: {closed_list:?}"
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

/// Failed `Target.detachFromTarget`, failed `Fetch.disable` /
/// `Target.setAutoAttach(false)` / `Runtime.runIfWaitingForDebugger`, and a
/// child `Target.attachedToTarget(waitingForDebugger: true)` buffered right
/// before `Target.setAutoAttach(false)` finishes during teardown all keep
/// their teardown obligations tracked and drained cleanly (ADR 0089; #775).
///
/// Covers: `operation:page.lend`
#[test]
fn lent_failed_detach_failed_disable_and_late_worker_drain_preserve_teardown_cleanup() {
    type CleanupCommand = (Option<String>, String, Value);
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let in_teardown = Arc::new(AtomicBool::new(false));
    let recorded_cleanup: Arc<std::sync::Mutex<Vec<CleanupCommand>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));
    let hook_teardown = Arc::clone(&in_teardown);
    let hook_log = Arc::clone(&recorded_cleanup);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            let sid = cmd.session_id.clone();
            let teardown = hook_teardown.load(Ordering::Acquire);
            if teardown
                && matches!(
                    cmd.method.as_str(),
                    "Fetch.disable"
                        | "Debugger.disable"
                        | "Runtime.runIfWaitingForDebugger"
                        | "Target.setAutoAttach"
                        | "Target.detachFromTarget"
                )
            {
                hook_log.lock().unwrap().push((
                    sid.clone(),
                    cmd.method.clone(),
                    cmd.params.clone(),
                ));
            }
            match cmd.method.as_str() {
                "Fetch.enable" | "Debugger.enable" => CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(cmd, &json!({}))],
                    close_transport: false,
                },
                // Fail client-initiated disables/resume/detach BEFORE teardown;
                // succeed during teardown so we assert every obligation survived.
                "Fetch.disable" | "Debugger.disable" | "Runtime.runIfWaitingForDebugger" => {
                    if teardown {
                        CdpPipeAction::Respond {
                            messages: vec![cdp_ok_reply(cmd, &json!({}))],
                            close_transport: false,
                        }
                    } else {
                        CdpPipeAction::Respond {
                            messages: vec![cdp_error_reply(cmd, "simulated disable failure")],
                            close_transport: false,
                        }
                    }
                }
                "Target.detachFromTarget" => {
                    if teardown {
                        if cmd
                            .params
                            .get("sessionId")
                            .and_then(Value::as_str)
                            .is_some_and(|s| s == "CLIENT-WORKER-1" || s == "CLIENT-WORKER-LATE")
                        {
                            CdpPipeAction::Respond {
                                messages: vec![cdp_ok_reply(cmd, &json!({}))],
                                close_transport: false,
                            }
                        } else {
                            CdpPipeAction::Forward
                        }
                    } else {
                        CdpPipeAction::Respond {
                            messages: vec![cdp_error_reply(cmd, "simulated detach failure")],
                            close_transport: false,
                        }
                    }
                }
                "Target.setAutoAttach" if sid.is_some() => {
                    let enable = cmd
                        .params
                        .get("autoAttach")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !enable && !teardown {
                        return CdpPipeAction::Respond {
                            messages: vec![cdp_error_reply(
                                cmd,
                                "simulated setAutoAttach(false) failure",
                            )],
                            close_transport: false,
                        };
                    }
                    let mut messages = Vec::new();
                    if enable {
                        messages.push(cdp_ok_reply(cmd, &json!({})));
                        messages.push(json!({
                            "sessionId": sid,
                            "method": "Target.attachedToTarget",
                            "params": {
                                "sessionId": "CLIENT-WORKER-1",
                                "waitingForDebugger": true,
                                "targetInfo": {
                                    "targetId": "worker-t-1",
                                    "type": "worker",
                                    "title": "w1",
                                    "url": "blob:https://site.test/w1",
                                    "attached": true,
                                },
                            },
                        }));
                    } else {
                        // Emit a late child worker paused with `waitingForDebugger: true`
                        // RIGHT BEFORE the `Target.setAutoAttach(false)` reply during teardown:
                        // forwarder drain must deliver it into `event_rx` before cancel!
                        messages.push(json!({
                            "sessionId": sid,
                            "method": "Target.attachedToTarget",
                            "params": {
                                "sessionId": "CLIENT-WORKER-LATE",
                                "waitingForDebugger": true,
                                "targetInfo": {
                                    "targetId": "worker-t-late",
                                    "type": "worker",
                                    "title": "w-late",
                                    "url": "blob:https://site.test/w-late",
                                    "attached": true,
                                },
                            },
                        }));
                        messages.push(cdp_ok_reply(cmd, &json!({})));
                    }
                    CdpPipeAction::Respond {
                        messages,
                        close_transport: false,
                    }
                }
                _ => CdpPipeAction::Forward,
            }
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
            let (attached, _) = ws_send_and_recv(
                &mut ws,
                2,
                "Target.attachToTarget",
                None,
                json!({ "targetId": lent_tid, "flatten": true }),
            )
            .await;
            let client_sid = attached["result"]["sessionId"]
                .as_str()
                .unwrap()
                .to_owned();

            let (r, _) =
                ws_send_and_recv(&mut ws, 3, "Fetch.enable", Some(&client_sid), json!({})).await;
            assert!(r.get("result").is_some());
            let (r, _) =
                ws_send_and_recv(&mut ws, 4, "Debugger.enable", Some(&client_sid), json!({})).await;
            assert!(r.get("result").is_some());
            let (r, evts) = ws_send_and_recv(
                &mut ws,
                5,
                "Target.setAutoAttach",
                Some(&client_sid),
                json!({ "autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true }),
            )
            .await;
            assert!(r.get("result").is_some());
            let mut saw_w1 = evts.iter().any(|e| {
                e["method"] == "Target.attachedToTarget"
                    && e["params"]["sessionId"] == "CLIENT-WORKER-1"
            });
            while !saw_w1 {
                let msg = ws.next().await.expect("ws open").expect("ws frame");
                if let Message::Text(text) = msg {
                    let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                    if parsed["method"] == "Target.attachedToTarget"
                        && parsed["params"]["sessionId"] == "CLIENT-WORKER-1"
                    {
                        saw_w1 = true;
                    }
                }
            }

            // Now issue disables, resume, AND detach — ALL fail on the browser!
            // None of them may clear teardown obligations.
            let (r6, _) =
                ws_send_and_recv(&mut ws, 6, "Fetch.disable", Some(&client_sid), json!({})).await;
            assert!(r6.get("error").is_some(), "Fetch.disable must fail: {r6}");
            let (r7, _) =
                ws_send_and_recv(&mut ws, 7, "Debugger.disable", Some(&client_sid), json!({})).await;
            assert!(
                r7.get("error").is_some(),
                "Debugger.disable must fail: {r7}"
            );
            let (r8, _) = ws_send_and_recv(
                &mut ws,
                8,
                "Runtime.runIfWaitingForDebugger",
                Some("CLIENT-WORKER-1"),
                json!({}),
            )
            .await;
            assert!(
                r8.get("error").is_some(),
                "Runtime.runIfWaitingForDebugger must fail: {r8}"
            );
            let (r9, _) = ws_send_and_recv(
                &mut ws,
                9,
                "Target.setAutoAttach",
                Some(&client_sid),
                json!({ "autoAttach": false, "waitForDebuggerOnStart": false }),
            )
            .await;
            assert!(
                r9.get("error").is_some(),
                "Target.setAutoAttach(false) must fail: {r9}"
            );
            let (r10, _) = ws_send_and_recv(
                &mut ws,
                10,
                "Target.detachFromTarget",
                None,
                json!({ "sessionId": client_sid }),
            )
            .await;
            assert!(
                r10.get("error").is_some(),
                "Target.detachFromTarget must fail: {r10}"
            );

            in_teardown.store(true, Ordering::Release);
            let (closed, _) = ws_send_and_recv(&mut ws, 11, "Browser.close", None, json!({})).await;
            assert!(closed.get("result").is_some(), "{closed}");
            drop(ws);

            let cleanup = recorded_cleanup.lock().unwrap().clone();
            assert!(
                cleanup.iter().any(|(s, m, p)| {
                    s.as_deref() == Some(client_sid.as_str())
                        && m == "Target.setAutoAttach"
                        && p["autoAttach"] == json!(false)
                }),
                "failed setAutoAttach(false) must still run in teardown: {cleanup:?}"
            );
            assert!(
                cleanup.iter().any(|(s, m, _)| {
                    s.as_deref() == Some(client_sid.as_str()) && m == "Fetch.disable"
                }),
                "failed Fetch.disable must still run in teardown: {cleanup:?}"
            );
            assert!(
                cleanup.iter().any(|(s, m, _)| {
                    s.as_deref() == Some(client_sid.as_str()) && m == "Debugger.disable"
                }),
                "failed Debugger.disable must still run in teardown: {cleanup:?}"
            );
            assert!(
                cleanup.iter().any(|(s, m, _)| {
                    s.as_deref() == Some("CLIENT-WORKER-1")
                        && m == "Runtime.runIfWaitingForDebugger"
                }),
                "failed Runtime.runIfWaitingForDebugger must still run in teardown: {cleanup:?}"
            );
            assert!(
                cleanup.iter().any(|(s, m, _)| {
                    s.as_deref() == Some("CLIENT-WORKER-LATE")
                        && m == "Runtime.runIfWaitingForDebugger"
                }),
                "buffered late worker attached before Target.setAutoAttach(false) must be drained and resumed: {cleanup:?}"
            );
            assert!(
                cleanup.iter().any(|(s, m, p)| {
                    s.as_deref() == Some(client_sid.as_str())
                        && m == "Target.detachFromTarget"
                        && p["sessionId"] == json!("CLIENT-WORKER-LATE")
                }),
                "buffered late worker must be detached in teardown: {cleanup:?}"
            );
            assert!(
                cleanup.iter().any(|(_, m, p)| {
                    m == "Target.detachFromTarget" && p["sessionId"] == json!(client_sid)
                }),
                "failed parent detach must still run in teardown: {cleanup:?}"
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

/// Cancelling Phase-1 `Target.createTarget` (via `cdp_endpoint.close` while
/// `Target.createTarget` is still awaiting its browser reply) resolves the
/// queued reply during teardown via `PendingLentCreate::resolve_abandoned` and
/// closes the exact created tab via `Target.closeTarget` with zero leak
/// (ADR 0056, ADR 0089; #775).
///
/// Covers: `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn lent_phase1_create_target_cancel_resolves_abandoned_and_closes_exact_tab() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let armed = Arc::new(AtomicBool::new(false));
    let create_seen = Arc::new(tokio::sync::Notify::new());
    let release_create = Arc::new(std::sync::Condvar::new());
    let release_flag = Arc::new(std::sync::Mutex::new(false));
    let closed_targets: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));

    let hook_armed = Arc::clone(&armed);
    let hook_seen = Arc::clone(&create_seen);
    let hook_cv = Arc::clone(&release_create);
    let hook_flag = Arc::clone(&release_flag);
    let hook_closed = Arc::clone(&closed_targets);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, fake| match cmd.method.as_str() {
            "Target.createTarget" => {
                // Only block the library's Phase-1 create once armed (after page.lend).
                if hook_armed.load(Ordering::Acquire) {
                    hook_armed.store(false, Ordering::Release);
                    hook_seen.notify_one();
                    let mut guard = hook_flag.lock().unwrap();
                    while !*guard {
                        let (g, _) = hook_cv.wait_timeout(guard, Duration::from_secs(5)).unwrap();
                        guard = g;
                        if !*guard {
                            break;
                        }
                    }
                    let raw = serde_json::to_string(&json!({
                        "id": cmd.id,
                        "method": cmd.method,
                        "params": cmd.params,
                    }))
                    .unwrap();
                    let exchange = fake.handle_raw(&raw);
                    return CdpPipeAction::Respond {
                        messages: exchange.messages,
                        close_transport: exchange.close_transport,
                    };
                }
                CdpPipeAction::Forward
            }
            "Target.closeTarget" => {
                if let Some(tid) = cmd.params["targetId"].as_str() {
                    hook_closed.lock().unwrap().push(tid.to_owned());
                }
                CdpPipeAction::Forward
            }
            _ => CdpPipeAction::Forward,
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
            let endpoint_id = lent["result"]["cdp_endpoint_id"].as_str().unwrap().to_owned();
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

            // Send `Target.createTarget` whose reply is held in Phase 1.
            armed.store(true, Ordering::Release);
            let create_frame = json!({
                "id": 10,
                "method": "Target.createTarget",
                "params": { "url": "about:blank" },
            });
            ws.send(Message::Text(Utf8Bytes::from(create_frame.to_string())))
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(5), create_seen.notified())
                .await
                .expect("Target.createTarget reached CDP pipe");

            // Start `cdp_endpoint.close` (cancelling `fence.race(handle_target_command)` mid-Phase-1),
            // yield so the in-process engine cancels `serve_connection` into `resolve_abandoned`,
            // then release the held `Target.createTarget` reply so `resolve_abandoned` learns the tid.
            let close_req = rpc
                .send_request(
                    "cdp_endpoint.close",
                    json!({ "cdp_endpoint_id": endpoint_id }),
                )
                .await;
            for _ in 0..32 {
                tokio::task::yield_now().await;
            }
            {
                *release_flag.lock().unwrap() = true;
                release_create.notify_all();
            }
            let closed = tokio::time::timeout(Duration::from_secs(5), rpc.read_next_response())
                .await
                .expect("cdp_endpoint.close finishes after resolving abandoned create");
            assert_eq!(closed["id"], json!(close_req));
            assert!(
                closed.get("result").is_some(),
                "cdp_endpoint.close: {closed}"
            );
            // Verify WS never received a Target.createTarget result (it was cancelled mid-Phase-1).
            while let Ok(Some(Ok(Message::Text(text)))) =
                tokio::time::timeout(Duration::from_millis(50), ws.next()).await
            {
                let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                assert_ne!(
                    parsed.get("id"),
                    Some(&json!(10)),
                    "cancelled Phase-1 createTarget must not deliver a result over WS: {parsed}"
                );
            }
            drop(ws);

            let closed_list = closed_targets.lock().unwrap().clone();
            assert!(
                closed_list.iter().any(|tid| tid != &lent_tid),
                "Phase-1 cancelled createTarget must still close its exact targetId during teardown: {closed_list:?}"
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

/// When the work item's lease ends while `CheckHistory` (`Page.reload` under
/// `shared_host`) or `HandleTargets` (`Target.getTargets`,
/// `Target.setDiscoverTargets`, `Target.setAutoAttach`) is executing a driver
/// command, `serve_connection` checks `fence.lease_ended_now()` and emits
/// `attach_ended` (`lease_lost`) + WebSocket Close rather than a plain `-32000`,
/// `cdp_command_refused`, or silent `Ok({})` (ADRs 0003, 0089; #775).
///
/// Covers: `operation:page.lend`
#[rstest::rstest]
#[case::check_history_reload("Page.reload", "Page.getNavigationHistory", true, json!({}))]
#[case::get_targets("Target.getTargets", "Target.getTargets", false, json!({}))]
#[case::set_discover_targets(
    "Target.setDiscoverTargets",
    "Target.getTargets",
    false,
    json!({ "discover": true })
)]
#[case::set_auto_attach(
    "Target.setAutoAttach",
    "Target.attachToTarget",
    false,
    json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true })
)]
fn lent_withheld_check_history_and_handle_targets_emit_attach_ended(
    #[case] method: &str,
    #[case] trigger_method: &'static str,
    #[case] needs_session: bool,
    #[case] params: Value,
) {
    use goodfetch_engine::lease::LeaseEnded;
    use goodfetch_recording_gate::RecordingGate;

    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let gate = RecordingGate::new();
    gate.allow_lend();
    let armed = Arc::new(AtomicBool::new(false));
    let hook_gate = gate.clone();
    let hook_armed = Arc::clone(&armed);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _fake| {
            if !hook_armed.load(Ordering::Acquire) {
                return CdpPipeAction::Forward;
            }
            if cmd.method == trigger_method {
                hook_gate.end_lease(LeaseEnded::Lost);
                return CdpPipeAction::Respond {
                    messages: vec![cdp_error_reply(cmd, "simulated post-lease driver error")],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );
    let eng = engine_with_gate(
        Metrics::none(),
        Launcher::cdp_endpoint(fake.url(), None),
        gate,
    );

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let (read, write) = dialer.connect().await.expect("connect").split();
            let mut rpc = RpcClient {
                reader: BufReader::new(read),
                writer: write,
                next_id: 1,
            };
            // Use `surface: "mcp"` so `shared_host == true` (enabling `CheckHistory`).
            let hello = rpc
                .call(
                    "hello",
                    json!({
                        "protocol_version": "0.1",
                        "surface": "mcp",
                        "needs": "collie",
                        "product_version": "0.0.0",
                    }),
                )
                .await;
            assert!(hello.get("result").is_some(), "hello failed: {hello}");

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
            let client_sid = if needs_session {
                let (attached, _) = ws_send_and_recv(
                    &mut ws,
                    2,
                    "Target.attachToTarget",
                    None,
                    json!({ "targetId": lent_tid, "flatten": true }),
                )
                .await;
                Some(
                    attached["result"]["sessionId"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
            } else {
                None
            };

            armed.store(true, Ordering::Release);
            let mut req = json!({ "id": 50, "method": method, "params": params });
            if let Some(s) = client_sid.as_deref() {
                req["sessionId"] = json!(s);
            }
            ws.send(Message::Text(Utf8Bytes::from(req.to_string())))
                .await
                .unwrap();

            let mut reply = None;
            let mut close_reason = None;
            while let Some(frame) = tokio::time::timeout(Duration::from_secs(5), ws.next())
                .await
                .expect("expected attach_ended and close frame")
            {
                match frame.expect("ws frame") {
                    Message::Text(text) => {
                        let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                        if parsed.get("id") == Some(&json!(50)) {
                            reply = Some(parsed);
                        }
                    }
                    Message::Close(frame) => {
                        close_reason = frame.map(|f| f.reason.to_string());
                        break;
                    }
                    _ => {}
                }
            }
            let reply = reply.expect("must receive attach_ended error for command id=50");
            assert_eq!(
                reply["error"]["data"]["code"],
                json!("attach_ended"),
                "case {method} must emit attach_ended (never plain -32000 / cdp_command_refused / Ok): {reply}"
            );
            assert_eq!(
                reply["error"]["data"]["reason"],
                json!("lease_lost"),
                "case {method}: {reply}"
            );
            assert_eq!(close_reason.as_deref(), Some("lease_lost"));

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
