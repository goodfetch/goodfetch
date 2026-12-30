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

/// Lending WebSocket sends RFC 6455 `CloseFrame` with Policy (1008) and the
/// ending reason (`closed`, `page_closed`, `run_ended`) when the endpoint
/// closes, the page closes, or the Run finishes (ADR 0089; issue 1323).
/// Covers: `story:11-142`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn lending_websocket_sends_close_reason_on_close_page_close_and_run_end() {
    async fn wait_close_frame(
        ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    ) -> (
        tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode,
        String,
    ) {
        let frame = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(item) = ws.next().await {
                match item {
                    Ok(Message::Close(Some(frame))) => return frame,
                    Ok(_) => {}
                    Err(err) => panic!("WebSocket error before close frame: {err}"),
                }
            }
            panic!("WebSocket closed without a CloseFrame");
        })
        .await
        .expect("timed out waiting for WebSocket CloseFrame");
        (frame.code, frame.reason.to_string())
    }

    let cdp = CertifiedFakeCdp::new();
    let fake = start_lending_fake(cdp);
    let env = TestEnv::new();
    let home = env.folder().to_path_buf();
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

            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // 1. `cdp_endpoint.close()` -> CloseFrame(Policy, "closed")
            let lent1 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let eid1 = lent1["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let url1 = lent1["result"]["url"].as_str().unwrap().to_owned();
            let auth1 = lent1["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws1 = ws_connect_with_host(&url1, Some(&auth1), None, None)
                .await
                .expect("connect lend 1");
            let closed1 = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid1 }))
                .await;
            assert!(closed1.get("result").is_some(), "close 1: {closed1}");
            let (code1, reason1) = wait_close_frame(&mut ws1).await;
            assert_eq!(
                code1,
                tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy
            );
            assert_eq!(reason1, "closed");
            drop(ws1);

            // 2. `page.close()` -> CloseFrame(Policy, "page_closed")
            let lent2 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let url2 = lent2["result"]["url"].as_str().unwrap().to_owned();
            let auth2 = lent2["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws2 = ws_connect_with_host(&url2, Some(&auth2), None, None)
                .await
                .expect("connect lend 2");
            let page_closed = rpc.call("page.close", json!({ "page_id": p1 })).await;
            assert!(
                page_closed.get("result").is_some(),
                "page.close: {page_closed}"
            );
            let (code2, reason2) = wait_close_frame(&mut ws2).await;
            assert_eq!(
                code2,
                tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy
            );
            assert_eq!(reason2, "page_closed");
            drop(ws2);

            // 3. `run.finish()` -> CloseFrame(Policy, "run_ended")
            let p2 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let lent3 = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            let url3 = lent3["result"]["url"].as_str().unwrap().to_owned();
            let auth3 = lent3["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws3 = ws_connect_with_host(&url3, Some(&auth3), None, None)
                .await
                .expect("connect lend 3");
            let finished = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            assert!(finished.get("result").is_some(), "run.finish: {finished}");
            let (code3, reason3) = wait_close_frame(&mut ws3).await;
            assert_eq!(
                code3,
                tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy
            );
            assert_eq!(reason3, "run_ended");
            drop(ws3);

            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&home)
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// An in-flight CDP command (such as an unresolved
/// `Runtime.evaluate("new Promise(() => {})", { awaitPromise: true })`) is
/// interrupted immediately when the endpoint closes, the client disconnects,
/// the page closes, or the Run finishes — never hanging for `timeout.close`
/// (30 s) — and emits both the `attach_ended` JSON-RPC error and Policy (1008)
/// `CloseFrame` while preserving pipelined commands on healthy connections
/// (ADR 0089; issue 1323).
/// Covers: `story:11-142`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn lending_cuts_in_flight_command_promptly_on_close_page_close_run_end_and_ws_disconnect() {
    async fn attach_page_session(
        ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
        id_base: u64,
    ) -> String {
        let (targets, _) =
            ws_send_and_recv(ws, id_base, "Target.getTargets", None, json!({})).await;
        let tid = targets["result"]["targetInfos"][0]["targetId"]
            .as_str()
            .expect("visible lent target")
            .to_owned();
        let (attached, _) = ws_send_and_recv(
            ws,
            id_base + 1,
            "Target.attachToTarget",
            None,
            json!({ "targetId": tid, "flatten": true }),
        )
        .await;
        attached["result"]["sessionId"]
            .as_str()
            .expect("attached sessionId")
            .to_owned()
    }

    async fn send_unresolved_eval(
        ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
        id: u64,
        session_id: &str,
    ) {
        let frame = json!({
            "id": id,
            "sessionId": session_id,
            "method": "Runtime.evaluate",
            "params": {
                "expression": "new Promise(() => {})",
                "awaitPromise": true,
            },
        });
        ws.send(Message::Text(Utf8Bytes::from(frame.to_string())))
            .await
            .unwrap();
    }

    async fn read_attach_ended_and_close(
        ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
        expected_id: u64,
        expected_reason: &str,
    ) {
        let mut saw_error = false;
        let close_frame = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(item) = ws.next().await {
                match item {
                    Ok(Message::Text(text)) => {
                        let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                        if parsed.get("id").and_then(Value::as_u64) == Some(expected_id) {
                            assert_eq!(
                                parsed["error"]["data"]["code"],
                                json!("attach_ended"),
                                "expected attach_ended JSON-RPC error: {parsed}"
                            );
                            assert_eq!(
                                parsed["error"]["data"]["reason"],
                                json!(expected_reason),
                                "unexpected attach_ended reason: {parsed}"
                            );
                            saw_error = true;
                        }
                    }
                    Ok(Message::Close(Some(frame))) => return frame,
                    Ok(_) => {}
                    Err(err) => panic!("WebSocket error before close frame: {err}"),
                }
            }
            panic!("WebSocket closed without CloseFrame");
        })
        .await
        .expect("timed out waiting for attach_ended error + CloseFrame");
        assert!(
            saw_error,
            "expected attach_ended JSON-RPC error for in-flight command id={expected_id} before CloseFrame"
        );
        assert_eq!(
            close_frame.code,
            tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy
        );
        assert_eq!(close_frame.reason.as_str(), expected_reason);
    }

    let eval_seen = Arc::new(tokio::sync::Notify::new());
    let hook_seen = Arc::clone(&eval_seen);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _| {
            if cmd.method == "Runtime.evaluate"
                && cmd.params.get("awaitPromise").and_then(Value::as_bool) == Some(true)
            {
                hook_seen.notify_one();
                return CdpPipeAction::Withhold;
            }
            CdpPipeAction::Forward
        }),
    );
    let env = TestEnv::new();
    let home = env.folder().to_path_buf();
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

            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // 1. Pipelined commands stay intact; unresolved Runtime.evaluate + cdp_endpoint.close().
            let lent1 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let eid1 = lent1["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let url1 = lent1["result"]["url"].as_str().unwrap().to_owned();
            let auth1 = lent1["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws1 = ws_connect(&url1, Some(&auth1), None).await.unwrap();
            let sid1 = attach_page_session(&mut ws1, 10).await;

            // Pipeline two fast commands back-to-back and confirm neither is dropped.
            ws1.send(Message::Text(Utf8Bytes::from(
                json!({ "id": 100, "method": "Target.getTargets", "params": {} }).to_string(),
            )))
            .await
            .unwrap();
            ws1.send(Message::Text(Utf8Bytes::from(
                json!({ "id": 101, "method": "Target.getBrowserContexts", "params": {} })
                    .to_string(),
            )))
            .await
            .unwrap();
            let mut got_ids = Vec::new();
            while got_ids.len() < 2 {
                if let Some(Ok(Message::Text(text))) = ws1.next().await {
                    let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                    if let Some(id) = parsed.get("id").and_then(Value::as_u64) {
                        assert!(parsed.get("result").is_some(), "pipelined reply: {parsed}");
                        got_ids.push(id);
                    }
                }
            }
            assert_eq!(got_ids, vec![100, 101]);

            send_unresolved_eval(&mut ws1, 501, &sid1).await;
            tokio::time::timeout(Duration::from_secs(5), eval_seen.notified())
                .await
                .expect("Runtime.evaluate reached fake browser");

            let closed1 = tokio::time::timeout(
                Duration::from_secs(5),
                rpc.call("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid1 })),
            )
            .await
            .expect("cdp_endpoint.close must not hang while Runtime.evaluate is in flight");
            assert!(closed1.get("result").is_some(), "close 1: {closed1}");
            read_attach_ended_and_close(&mut ws1, 501, "closed").await;
            drop(ws1);

            // 2. Unresolved Runtime.evaluate + client WebSocket close/disconnect releases Session.
            let lent2 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            assert!(lent2.get("result").is_some(), "re-lend 2: {lent2}");
            let url2 = lent2["result"]["url"].as_str().unwrap().to_owned();
            let auth2 = lent2["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws2 = ws_connect(&url2, Some(&auth2), None).await.unwrap();
            let sid2 = attach_page_session(&mut ws2, 20).await;
            send_unresolved_eval(&mut ws2, 502, &sid2).await;
            tokio::time::timeout(Duration::from_secs(5), eval_seen.notified())
                .await
                .expect("Runtime.evaluate 2 reached fake browser");
            let _ = ws2.close(None).await;
            drop(ws2);

            // Re-lending succeeds promptly (Session returned to Open without waiting for timeout.close).
            let lent3 = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let resp = rpc.call("page.lend", json!({ "page_id": p1 })).await;
                    if resp.get("result").is_some() {
                        return resp;
                    }
                    assert_eq!(
                        resp["error"]["data"]["code"],
                        json!("session_reserved"),
                        "unexpected error waiting for WS disconnect teardown: {resp}"
                    );
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("Session must return to Open promptly after client WS disconnect");

            // 3. Unresolved Runtime.evaluate + page.close().
            let url3 = lent3["result"]["url"].as_str().unwrap().to_owned();
            let auth3 = lent3["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws3 = ws_connect(&url3, Some(&auth3), None).await.unwrap();
            let sid3 = attach_page_session(&mut ws3, 30).await;
            send_unresolved_eval(&mut ws3, 503, &sid3).await;
            tokio::time::timeout(Duration::from_secs(5), eval_seen.notified())
                .await
                .expect("Runtime.evaluate 3 reached fake browser");

            let page_closed = tokio::time::timeout(
                Duration::from_secs(5),
                rpc.call("page.close", json!({ "page_id": p1 })),
            )
            .await
            .expect("page.close must not hang while Runtime.evaluate is in flight");
            assert!(
                page_closed.get("result").is_some(),
                "page.close: {page_closed}"
            );
            read_attach_ended_and_close(&mut ws3, 503, "page_closed").await;
            drop(ws3);

            // 4. Unresolved Runtime.evaluate + run.finish().
            let p2 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let lent4 = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            let url4 = lent4["result"]["url"].as_str().unwrap().to_owned();
            let auth4 = lent4["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws4 = ws_connect(&url4, Some(&auth4), None).await.unwrap();
            let sid4 = attach_page_session(&mut ws4, 40).await;
            send_unresolved_eval(&mut ws4, 504, &sid4).await;
            tokio::time::timeout(Duration::from_secs(5), eval_seen.notified())
                .await
                .expect("Runtime.evaluate 4 reached fake browser");

            let finished = tokio::time::timeout(
                Duration::from_secs(5),
                rpc.call("run.finish", json!({ "run_id": RUN })),
            )
            .await
            .expect("run.finish must not hang while Runtime.evaluate is in flight");
            assert!(finished.get("result").is_some(), "run.finish: {finished}");
            read_attach_ended_and_close(&mut ws4, 504, "run_ended").await;
            drop(ws4);

            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&home)
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Non-lease attach ends (`Closed`, `PageClosed`, `RunEnded`) defer the
/// WebSocket `CloseFrame` until step `(d)` — strictly after `(a)` CDP cleanup
/// (`Runtime.disable`, `Target.detachFromTarget`), `(b)` listener revocation,
/// and `(c)` `on_detached` (Session state restoration, Provenance recording,
/// and `Lent -> Open` transition) have finished (ADR 0089; #4748/#921).
/// Covers: `story:11-142`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn lending_defers_ws_close_frame_until_after_cleanup_revoke_and_on_detached() {
    let pause_reset = Arc::new(AtomicBool::new(false));
    let reset_seen = Arc::new(tokio::sync::Notify::new());
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let hook_pause = Arc::clone(&pause_reset);
    let hook_seen = Arc::clone(&reset_seen);
    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _| {
            if cmd.method == "Browser.resetPermissions" && hook_pause.load(Ordering::Acquire) {
                hook_seen.notify_one();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            }
            CdpPipeAction::Forward
        }),
    );
    let env = TestEnv::new();
    let home = env.folder().to_path_buf();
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

            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let lent = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let eid = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut ws = ws_connect(&url, Some(&auth), None).await.unwrap();
            let (targets, _) = ws_send_and_recv(&mut ws, 1, "Target.getTargets", None, json!({})).await;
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
            let (rt, _) = ws_send_and_recv(&mut ws, 3, "Runtime.enable", Some(&sid), json!({})).await;
            assert!(rt.get("result").is_some());

            // Hold teardown inside step (c) (`on_detached` -> `Browser.resetPermissions`).
            pause_reset.store(true, Ordering::Release);
            let close_id = rpc
                .send_request("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid }))
                .await;
            tokio::time::timeout(Duration::from_secs(5), reset_seen.notified())
                .await
                .expect("timed out waiting for step (c) Browser.resetPermissions");

            // While step (c) is still in flight:
            // - step (a) cleanup already ran (`Runtime.disable`, `Target.detachFromTarget`),
            // - step (b) listener is already revoked (reconnect refused),
            // - step (d) WebSocket CloseFrame MUST NOT have been sent yet.
            let log = fake.received();
            assert!(
                log.iter().any(|cmd| cmd.method == "Runtime.disable"
                    && cmd.session_id.as_deref() == Some(sid.as_str())),
                "step (a) Runtime.disable must precede step (c) on_detached"
            );
            assert!(
                log.iter().any(|cmd| cmd.method == "Target.detachFromTarget"
                    && cmd.params["sessionId"] == json!(sid)),
                "step (a) Target.detachFromTarget must precede step (c) on_detached"
            );
            assert!(
                ws_connect(&url, Some(&auth), None).await.is_err(),
                "step (b) listener must already be revoked during step (c)"
            );
            let premature = tokio::time::timeout(Duration::from_millis(120), ws.next()).await;
            assert!(
                premature.is_err(),
                "WebSocket CloseFrame must not arrive before step (c) on_detached completes: {premature:?}"
            );

            // Release step (c) and verify step (d) now emits CloseFrame(Policy, "closed").
            pause_reset.store(false, Ordering::Release);
            let _ = release_tx.send(());

            let frame = tokio::time::timeout(Duration::from_secs(5), async {
                while let Some(item) = ws.next().await {
                    match item {
                        Ok(Message::Close(Some(frame))) => return frame,
                        Ok(_) => {}
                        Err(err) => panic!("WebSocket error waiting for CloseFrame: {err}"),
                    }
                }
                panic!("WebSocket closed without CloseFrame");
            })
            .await
            .expect("timed out waiting for deferred CloseFrame");
            assert_eq!(
                frame.code,
                tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy
            );
            assert_eq!(frame.reason.as_str(), "closed");

            // Immediately upon observing CloseFrame, Provenance already recorded
            // `lent_page_ended` and the Session is back to Open.
            let prov = read_provenance_entries(&home);
            assert!(
                prov.iter().any(|e| e["action"] == json!("lent_page_ended")),
                "Provenance must already contain lent_page_ended when CloseFrame arrives: {prov:?}"
            );

            let close_resp = rpc.read_next_response().await;
            assert_eq!(close_resp["id"].as_u64(), Some(close_id));
            assert!(close_resp.get("result").is_some(), "close_resp: {close_resp}");
            drop(ws);

            let re_lent = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            assert!(
                re_lent.get("result").is_some(),
                "Session must be Open immediately after CloseFrame: {re_lent}"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&home)
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

async fn ws_connect_small_rcvbuf(
    url: &str,
    auth_header: &str,
    rcvbuf_bytes: u32,
) -> tokio_tungstenite::WebSocketStream<TcpStream> {
    let parsed = url::Url::parse(url).expect("valid lending WS url");
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let port = parsed.port().expect("lending WS port");
    let addr: std::net::SocketAddr = format!("{host}:{port}").parse().expect("socket addr");
    let socket = tokio::net::TcpSocket::new_v4().expect("tcp v4 socket");
    socket
        .set_recv_buffer_size(rcvbuf_bytes)
        .expect("set SO_RCVBUF");
    let stream = socket.connect(addr).await.expect("connect lending WS");
    let mut req = url.into_client_request().expect("WS request");
    req.headers_mut()
        .insert("Authorization", HeaderValue::from_str(auth_header).unwrap());
    let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
    config.max_message_size = Some(64 * 1024 * 1024);
    config.max_frame_size = Some(64 * 1024 * 1024);
    let (ws, _) = tokio_tungstenite::client_async_with_config(req, stream, Some(config))
        .await
        .expect("upgrade lending WS");
    ws
}

async fn attach_lent_page_session(
    ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>,
    id_base: u64,
) -> String {
    let (targets, _) = ws_send_and_recv(ws, id_base, "Target.getTargets", None, json!({})).await;
    let tid = targets["result"]["targetInfos"][0]["targetId"]
        .as_str()
        .expect("visible lent target")
        .to_owned();
    let (attached, _) = ws_send_and_recv(
        ws,
        id_base + 1,
        "Target.attachToTarget",
        None,
        json!({ "targetId": tid, "flatten": true }),
    )
    .await;
    attached["result"]["sessionId"]
        .as_str()
        .expect("attached sessionId")
        .to_owned()
}

/// Blocker 1 regression (ADR 0089; issue 1323): interrupting
/// `Target.createTarget({ url })` mid-RPC, mid-adoption, or mid-navigation via
/// `cdp_endpoint.close()`, client WebSocket close, `page.close()`, or
/// `run.finish()` deterministically closes the created target in the browser
/// and evicts its `Page` from `session.pages()` immediately without waiting
/// for `ending::QUIT_WINDOW`.
/// Covers: `story:11-142`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn lending_interrupted_create_target_closes_tab_and_evicts_session_page_across_all_phases() {
    let pause_create_rpc = Arc::new(AtomicBool::new(false));
    let create_rpc_seen = Arc::new(tokio::sync::Notify::new());
    let (release_create_tx, release_create_rx) = std::sync::mpsc::channel::<()>();

    let pause_adopt = Arc::new(AtomicBool::new(false));
    let adopt_seen = Arc::new(tokio::sync::Notify::new());
    let (release_adopt_tx, release_adopt_rx) = std::sync::mpsc::channel::<()>();

    let nav_seen = Arc::new(tokio::sync::Notify::new());
    let created_target_ids: Arc<std::sync::Mutex<Vec<String>>> =
        Arc::new(std::sync::Mutex::new(Vec::new()));

    let h_pause_rpc = Arc::clone(&pause_create_rpc);
    let h_rpc_seen = Arc::clone(&create_rpc_seen);
    let h_pause_adopt = Arc::clone(&pause_adopt);
    let h_adopt_seen = Arc::clone(&adopt_seen);
    let h_nav_seen = Arc::clone(&nav_seen);
    let h_created = Arc::clone(&created_target_ids);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, fake| {
            if cmd.method == "Target.createTarget" {
                if h_pause_rpc.swap(false, Ordering::AcqRel) {
                    h_rpc_seen.notify_one();
                    let _ = release_create_rx.recv_timeout(Duration::from_secs(5));
                }
                let raw = serde_json::to_string(&json!({
                    "id": cmd.id,
                    "method": cmd.method,
                    "params": cmd.params,
                }))
                .unwrap();
                let exchange = fake.handle_raw(&raw);
                for msg in &exchange.messages {
                    if let Some(tid) = msg
                        .get("result")
                        .and_then(|r| r.get("targetId"))
                        .and_then(Value::as_str)
                    {
                        h_created.lock().unwrap().push(tid.to_owned());
                    }
                }
                return CdpPipeAction::Respond {
                    messages: exchange.messages,
                    close_transport: exchange.close_transport,
                };
            }
            if cmd.method == "Page.enable"
                && cmd.session_id.is_some()
                && h_pause_adopt.swap(false, Ordering::AcqRel)
            {
                h_adopt_seen.notify_one();
                let _ = release_adopt_rx.recv_timeout(Duration::from_secs(5));
            }
            if cmd.method == "Page.navigate"
                && cmd
                    .params
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|url| url.contains("/hang-nav"))
            {
                h_nav_seen.notify_one();
                return CdpPipeAction::Withhold;
            }
            CdpPipeAction::Forward
        }),
    );
    let env = TestEnv::new();
    let home = env.folder().to_path_buf();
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

            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let p1 = opened["result"]["page_id"].as_str().unwrap().to_owned();
            let session_id = opened["result"]["session_id"].as_str().unwrap().to_owned();

            let count_closed = |tid: &str| {
                fake.received().iter().any(|cmd| {
                    cmd.method == "Target.closeTarget"
                        && cmd.params.get("targetId").and_then(Value::as_str) == Some(tid)
                })
            };

            // 1. Mid-RPC cancellation via `cdp_endpoint.close()`.
            let lent1 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let eid1 = lent1["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let url1 = lent1["result"]["url"].as_str().unwrap().to_owned();
            let auth1 = lent1["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws1 = ws_connect(&url1, Some(&auth1), None).await.unwrap();
            let before_count = created_target_ids.lock().unwrap().len();
            pause_create_rpc.store(true, Ordering::Release);
            ws1.send(Message::Text(Utf8Bytes::from(
                json!({
                    "id": 701,
                    "method": "Target.createTarget",
                    "params": { "url": "http://example.test/mid-rpc" },
                })
                .to_string(),
            )))
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(5), create_rpc_seen.notified())
                .await
                .expect("Target.createTarget reached fake browser");
            let close1_id = rpc
                .send_request("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid1 }))
                .await;
            // Allow serve_connection to cancel wait_rpc and enter reap_for_teardown.
            Clock::system().sleep(Duration::from_millis(60)).await;
            let _ = release_create_tx.send(());
            let close1 = tokio::time::timeout(Duration::from_secs(5), rpc.read_next_response())
                .await
                .expect("mid-RPC cdp_endpoint.close must complete");
            assert_eq!(close1["id"].as_u64(), Some(close1_id));
            assert!(close1.get("result").is_some(), "close1: {close1}");
            let tid_rpc = created_target_ids.lock().unwrap()[before_count].clone();
            assert!(
                count_closed(&tid_rpc),
                "mid-RPC cancelled target {tid_rpc} must be closed in browser"
            );
            let pages_after_1 = rpc
                .call("session.pages", json!({ "session_id": session_id }))
                .await;
            assert_eq!(
                pages_after_1["result"]["pages"],
                json!([p1]),
                "mid-RPC cancelled target must not remain in session.pages()"
            );
            drop(ws1);

            // 2. Mid-adoption cancellation via client `ws.close()`.
            let lent2 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            assert!(lent2.get("result").is_some(), "re-lend 2: {lent2}");
            let url2 = lent2["result"]["url"].as_str().unwrap().to_owned();
            let auth2 = lent2["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws2 = ws_connect(&url2, Some(&auth2), None).await.unwrap();
            let before_count = created_target_ids.lock().unwrap().len();
            pause_adopt.store(true, Ordering::Release);
            ws2.send(Message::Text(Utf8Bytes::from(
                json!({
                    "id": 702,
                    "method": "Target.createTarget",
                    "params": { "url": "http://example.test/mid-adopt" },
                })
                .to_string(),
            )))
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(5), adopt_seen.notified())
                .await
                .expect("handle_popup_attach entered prepare_page");
            let _ = ws2.close(None).await;
            drop(ws2);
            Clock::system().sleep(Duration::from_millis(60)).await;
            let _ = release_adopt_tx.send(());

            // Wait until WS-disconnect teardown returns Session to Open.
            let lent3 = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let resp = rpc.call("page.lend", json!({ "page_id": p1 })).await;
                    if resp.get("result").is_some() {
                        return resp;
                    }
                    assert_eq!(
                        resp["error"]["data"]["code"],
                        json!("session_reserved"),
                        "unexpected re-lend error: {resp}"
                    );
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("Session returns to Open after mid-adoption ws.close()");
            let tid_adopt = created_target_ids.lock().unwrap()[before_count].clone();
            assert!(
                count_closed(&tid_adopt),
                "mid-adoption cancelled target {tid_adopt} must be closed in browser"
            );
            let pages_after_2 = rpc
                .call("session.pages", json!({ "session_id": session_id }))
                .await;
            assert_eq!(
                pages_after_2["result"]["pages"],
                json!([p1]),
                "mid-adoption cancelled target must not remain in session.pages()"
            );

            // 3a. Mid-navigation cancellation via `cdp_endpoint.close()`.
            let eid3 = lent3["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let url3 = lent3["result"]["url"].as_str().unwrap().to_owned();
            let auth3 = lent3["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws3 = ws_connect(&url3, Some(&auth3), None).await.unwrap();
            let before_count = created_target_ids.lock().unwrap().len();
            ws3.send(Message::Text(Utf8Bytes::from(
                json!({
                    "id": 703,
                    "method": "Target.createTarget",
                    "params": { "url": "http://example.test/hang-nav-1" },
                })
                .to_string(),
            )))
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(5), nav_seen.notified())
                .await
                .expect("Page.navigate 1 reached fake browser");
            let close3 = tokio::time::timeout(
                Duration::from_secs(5),
                rpc.call("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid3 })),
            )
            .await
            .expect("mid-navigate cdp_endpoint.close must complete");
            assert!(close3.get("result").is_some(), "close3: {close3}");
            let tid_nav1 = created_target_ids.lock().unwrap()[before_count].clone();
            assert!(
                count_closed(&tid_nav1),
                "mid-navigate ep.close() target {tid_nav1} must be closed"
            );
            let pages_after_3 = rpc
                .call("session.pages", json!({ "session_id": session_id }))
                .await;
            assert_eq!(
                pages_after_3["result"]["pages"],
                json!([p1]),
                "mid-navigate ep.close() must evict created Page immediately from session.pages()"
            );
            drop(ws3);

            // 3b. Mid-navigation cancellation via `page.close()` (keep sibling page open).
            let p_sibling = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let lent4 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let url4 = lent4["result"]["url"].as_str().unwrap().to_owned();
            let auth4 = lent4["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws4 = ws_connect(&url4, Some(&auth4), None).await.unwrap();
            let before_count = created_target_ids.lock().unwrap().len();
            ws4.send(Message::Text(Utf8Bytes::from(
                json!({
                    "id": 704,
                    "method": "Target.createTarget",
                    "params": { "url": "http://example.test/hang-nav-2" },
                })
                .to_string(),
            )))
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(5), nav_seen.notified())
                .await
                .expect("Page.navigate 2 reached fake browser");
            let pclose = tokio::time::timeout(
                Duration::from_secs(5),
                rpc.call("page.close", json!({ "page_id": p1 })),
            )
            .await
            .expect("mid-navigate page.close must complete");
            assert!(pclose.get("result").is_some(), "page.close: {pclose}");
            let tid_nav2 = created_target_ids.lock().unwrap()[before_count].clone();
            assert!(
                count_closed(&tid_nav2),
                "mid-navigate page.close() target {tid_nav2} must be closed"
            );
            let pages_after_4 = rpc
                .call("session.pages", json!({ "session_id": session_id }))
                .await;
            assert_eq!(
                pages_after_4["result"]["pages"],
                json!([p_sibling]),
                "mid-navigate page.close() must evict both closed page and created tab immediately"
            );
            drop(ws4);

            // 3c. Mid-navigation cancellation via `run.finish()`.
            let lent5 = rpc.call("page.lend", json!({ "page_id": p_sibling })).await;
            let url5 = lent5["result"]["url"].as_str().unwrap().to_owned();
            let auth5 = lent5["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let mut ws5 = ws_connect(&url5, Some(&auth5), None).await.unwrap();
            let before_count = created_target_ids.lock().unwrap().len();
            ws5.send(Message::Text(Utf8Bytes::from(
                json!({
                    "id": 705,
                    "method": "Target.createTarget",
                    "params": { "url": "http://example.test/hang-nav-3" },
                })
                .to_string(),
            )))
            .await
            .unwrap();
            tokio::time::timeout(Duration::from_secs(5), nav_seen.notified())
                .await
                .expect("Page.navigate 3 reached fake browser");
            let finished = tokio::time::timeout(
                Duration::from_secs(5),
                rpc.call("run.finish", json!({ "run_id": RUN })),
            )
            .await
            .expect("mid-navigate run.finish must complete");
            assert!(finished.get("result").is_some(), "run.finish: {finished}");
            let tid_nav3 = created_target_ids.lock().unwrap()[before_count].clone();
            assert!(
                count_closed(&tid_nav3),
                "mid-navigate run.finish() target {tid_nav3} must be closed"
            );
            drop(ws5);

            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&home)
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Blocker 2 regression (ADR 0089; issue 1323): cutting an attach mid-flush
/// while a large CDP response is blocked by small TCP `SO_RCVBUF` backpressure
/// emits at most one JSON-RPC response per request `id` (never both `result`
/// and `attach_ended` `error`), followed cleanly by `CloseFrame(1008, reason)`.
/// Covers: `story:11-142`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn lending_mid_flush_cut_under_backpressure_never_emits_duplicate_response_for_id() {
    let big_reply_sent = Arc::new(tokio::sync::Notify::new());
    let hook_sent = Arc::clone(&big_reply_sent);
    let big_payload = Arc::new("x".repeat(16 * 1024 * 1024));
    let hook_payload = Arc::clone(&big_payload);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _| {
            if cmd.method == "Runtime.evaluate"
                && cmd.params.get("expression").and_then(Value::as_str) == Some("BIG_PAYLOAD")
            {
                hook_sent.notify_one();
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(
                        cmd,
                        &json!({ "result": { "type": "string", "value": hook_payload.as_str() } }),
                    )],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );
    let env = TestEnv::new();
    let home = env.folder().to_path_buf();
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
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut saw_committed_result = false;
            for attempt in 0_u64..3 {
                let lent = rpc.call("page.lend", json!({ "page_id": p1 })).await;
                let eid = lent["result"]["cdp_endpoint_id"]
                    .as_str()
                    .unwrap()
                    .to_owned();
                let url = lent["result"]["url"].as_str().unwrap().to_owned();
                let auth = lent["result"]["headers"]["Authorization"]
                    .as_str()
                    .unwrap()
                    .to_owned();

                let mut ws = ws_connect_small_rcvbuf(&url, &auth, 4096).await;
                let sid = attach_lent_page_session(&mut ws, 10 + attempt * 10).await;

                let req_id = 900 + attempt;
                ws.send(Message::Text(Utf8Bytes::from(
                    json!({
                        "id": req_id,
                        "sessionId": sid,
                        "method": "Runtime.evaluate",
                        "params": { "expression": "BIG_PAYLOAD" },
                    })
                    .to_string(),
                )))
                .await
                .unwrap();
                tokio::time::timeout(Duration::from_secs(10), big_reply_sent.notified())
                    .await
                    .expect("big reply returned by fake CDP");
                // Wait until at least one byte of the 16 MiB reply frame
                // physically reaches the client's TCP receive buffer (proving
                // Phase 1 finished, `ws_tx.feed()` committed, and `ws_tx.flush()`
                // is actively writing into a full TCP window) without reading it.
                let mut peek_byte = [0_u8; 1];
                let peeked = tokio::time::timeout(
                    Duration::from_secs(10),
                    ws.get_ref().peek(&mut peek_byte),
                )
                .await
                .expect("first byte of 16 MiB reply must reach TCP buffer")
                .expect("TCP peek succeeds");
                assert_eq!(peeked, 1);
                Clock::system().sleep(Duration::from_millis(30)).await;

                let close_rpc_id = rpc
                    .send_request("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid }))
                    .await;
                Clock::system().sleep(Duration::from_millis(40)).await;

                let mut replies_for_id = Vec::new();
                let mut close_frame = None;
                tokio::time::timeout(Duration::from_secs(10), async {
                    while let Some(item) = ws.next().await {
                        match item {
                            Ok(Message::Text(text)) => {
                                let parsed: Value = serde_json::from_str(text.as_str()).unwrap();
                                if parsed.get("id").and_then(Value::as_u64) == Some(req_id) {
                                    replies_for_id.push(parsed);
                                }
                            }
                            Ok(Message::Close(frame)) => {
                                close_frame = frame;
                                break;
                            }
                            Ok(_) => {}
                            Err(_) => break,
                        }
                    }
                })
                .await
                .expect("draining WS after mid-flush cut must finish");

                let close_resp = rpc.read_next_response().await;
                assert_eq!(close_resp["id"].as_u64(), Some(close_rpc_id));
                assert!(close_resp.get("result").is_some(), "close: {close_resp}");

                assert_eq!(
                    replies_for_id.len(),
                    1,
                    "attempt {attempt}: request id={req_id} must receive exactly one JSON-RPC response, never result + attach_ended: {replies_for_id:?}"
                );
                if replies_for_id[0].get("result").is_some() {
                    saw_committed_result = true;
                }
                if let Some(frame) = close_frame {
                    assert_eq!(
                        frame.code,
                        tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode::Policy
                    );
                    assert_eq!(frame.reason.as_str(), "closed");
                }
                drop(ws);
            }
            assert!(
                saw_committed_result,
                "expected at least one attempt to observe the committed 16 MiB result without duplicate attach_ended"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&home)
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Stalled TCP reader regression (ADR 0059, ADR 0089; issue 1323): a client
/// socket that permanently stops reading after triggering TCP write
/// backpressure never hangs `cdp_endpoint.close()`, `page.close()`,
/// `run.finish()`, or a handler lease cut beyond `WS_TEARDOWN_WRITE_TIMEOUT`.
/// Covers: `story:11-142`, `operation:page.lend`, `operation:cdp_endpoint.close`
#[test]
fn lending_stalled_tcp_reader_does_not_hang_teardown_or_lease_cut() {
    use std::future::Future;
    use std::pin::Pin;

    use goodfetch_engine::lease::{AttachLeaseSignal, AttachReservation, LeaseCheck, LeaseEnded};
    use goodfetch_engine::{CallError, Channel, Composition, Engine, Identity};
    use goodfetch_page::page_value::{
        DocumentResponse, HandlerPages, Navigation, NavigationGate, Observer, PageOpening,
        PageValue, Permit, Refusal,
    };
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::{CLOSED, ProductVersion};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::lend::AttachEndReason;
    use goodfetch_protocol::run::RunId;
    use tokio::sync::watch;

    #[derive(Debug)]
    struct AlwaysAdmits;
    impl NavigationGate for AlwaysAdmits {
        fn admit<'a>(
            &'a self,
            _navigation: &'a Navigation,
        ) -> Pin<Box<dyn Future<Output = Result<Permit, Refusal>> + Send + 'a>> {
            Box::pin(async { Ok(Permit::unlimited()) })
        }
        fn sending<'a>(&'a self, _url: &'a str) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
            Box::pin(async {})
        }
        fn judge_document<'a>(
            &'a self,
            _response: &'a DocumentResponse<'a>,
        ) -> Pin<Box<dyn Future<Output = Result<(), Refusal>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
        fn reads_document_body(&self) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct ToggleAttachLease {
        alive: Arc<watch::Sender<bool>>,
        signal: watch::Receiver<AttachLeaseSignal>,
    }

    impl LeaseCheck for ToggleAttachLease {
        fn check(&self) -> Result<(), LeaseEnded> {
            if *self.alive.borrow() {
                Ok(())
            } else {
                Err(LeaseEnded::Lost)
            }
        }
        fn withheld(&self, _ended: LeaseEnded, method: &str) -> CallError {
            CallError::new(
                &CLOSED,
                format!("withheld `{method}`"),
                &json!({ "reason": "attach_ended" }),
            )
        }
        fn reserve_session_for_attach(
            &self,
            _session_id: &str,
        ) -> Pin<Box<dyn Future<Output = Result<Option<AttachReservation>, CallError>> + Send + '_>>
        {
            let rx = self.signal.clone();
            Box::pin(async move {
                Ok(Some(AttachReservation::with_commit(
                    "wi-stalled".to_owned(),
                    rx,
                    None,
                    (),
                )))
            })
        }
    }

    struct LeasedLendPages {
        alive: Arc<watch::Sender<bool>>,
        signal: watch::Receiver<AttachLeaseSignal>,
    }

    impl HandlerPages for LeasedLendPages {
        fn value(
            &self,
            _run: &RunId,
            _session: &SessionId,
            _opening: PageOpening<'_>,
        ) -> PageValue {
            PageValue::new(
                AlwaysAdmits,
                ToggleAttachLease {
                    alive: Arc::clone(&self.alive),
                    signal: self.signal.clone(),
                },
            )
        }
        fn observer(
            &self,
            _run: &RunId,
            _session: &SessionId,
            _opening: PageOpening<'_>,
        ) -> Option<Observer> {
            None
        }
    }

    async fn open_stalled_ws(
        url: &str,
        auth: &str,
        id_base: u64,
        big_reply_sent: &tokio::sync::Notify,
    ) -> tokio_tungstenite::WebSocketStream<TcpStream> {
        let mut ws = ws_connect_small_rcvbuf(url, auth, 4096).await;
        let sid = attach_lent_page_session(&mut ws, id_base).await;
        ws.send(Message::Text(Utf8Bytes::from(
            json!({
                "id": id_base + 5,
                "sessionId": sid,
                "method": "Runtime.evaluate",
                "params": { "expression": "STALL_PAYLOAD" },
            })
            .to_string(),
        )))
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), big_reply_sent.notified())
            .await
            .expect("big payload sent by fake CDP");
        // Wait until the first byte of the 16 MiB reply enters the client's
        // TCP receive buffer without consuming it, proving `ws_tx.flush()` is
        // parked on TCP backpressure before triggering teardown / lease cut.
        let mut peek_byte = [0_u8; 1];
        let peeked =
            tokio::time::timeout(Duration::from_secs(10), ws.get_ref().peek(&mut peek_byte))
                .await
                .expect("first byte of stalled payload must reach TCP buffer")
                .expect("TCP peek succeeds");
        assert_eq!(peeked, 1);
        Clock::system().sleep(Duration::from_millis(30)).await;
        ws
    }

    let big_reply_sent = Arc::new(tokio::sync::Notify::new());
    let hook_sent = Arc::clone(&big_reply_sent);
    let big_payload = Arc::new("z".repeat(16 * 1024 * 1024));
    let hook_payload = Arc::clone(&big_payload);

    let fake = start_lending_fake_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, _| {
            if cmd.method == "Runtime.evaluate"
                && cmd.params.get("expression").and_then(Value::as_str) == Some("STALL_PAYLOAD")
            {
                hook_sent.notify_one();
                return CdpPipeAction::Respond {
                    messages: vec![cdp_ok_reply(
                        cmd,
                        &json!({ "result": { "type": "string", "value": hook_payload.as_str() } }),
                    )],
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    );

    // Part A: `cdp_endpoint.close()`, `page.close()`, and `run.finish()` on a stalled TCP reader.
    let env = TestEnv::new();
    let home = env.folder().to_path_buf();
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
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();

            // 1. `cdp_endpoint.close()` completes within bounded timeout while reader stays stalled.
            let lent1 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            let eid1 = lent1["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let stalled_ws1 = open_stalled_ws(
                lent1["result"]["url"].as_str().unwrap(),
                lent1["result"]["headers"]["Authorization"]
                    .as_str()
                    .unwrap(),
                10,
                &big_reply_sent,
            )
            .await;
            let close1 = tokio::time::timeout(
                Duration::from_secs(6),
                rpc.call("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid1 })),
            )
            .await
            .expect("cdp_endpoint.close must not hang on stalled TCP reader");
            assert!(close1.get("result").is_some(), "close1: {close1}");
            drop(stalled_ws1);

            // 2. `page.close()` completes within bounded timeout while reader stays stalled.
            let lent2 = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            assert!(lent2.get("result").is_some(), "re-lend 2: {lent2}");
            let stalled_ws2 = open_stalled_ws(
                lent2["result"]["url"].as_str().unwrap(),
                lent2["result"]["headers"]["Authorization"]
                    .as_str()
                    .unwrap(),
                30,
                &big_reply_sent,
            )
            .await;
            let pclose = tokio::time::timeout(
                Duration::from_secs(6),
                rpc.call("page.close", json!({ "page_id": p1 })),
            )
            .await
            .expect("page.close must not hang on stalled TCP reader");
            assert!(pclose.get("result").is_some(), "page.close: {pclose}");
            drop(stalled_ws2);

            // 3. `run.finish()` completes within bounded timeout while reader stays stalled.
            let p2 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let lent3 = rpc.call("page.lend", json!({ "page_id": p2 })).await;
            let stalled_ws3 = open_stalled_ws(
                lent3["result"]["url"].as_str().unwrap(),
                lent3["result"]["headers"]["Authorization"]
                    .as_str()
                    .unwrap(),
                50,
                &big_reply_sent,
            )
            .await;
            let finished = tokio::time::timeout(
                Duration::from_secs(6),
                rpc.call("run.finish", json!({ "run_id": RUN })),
            )
            .await
            .expect("run.finish must not hang on stalled TCP reader");
            assert!(finished.get("result").is_some(), "run.finish: {finished}");
            drop(stalled_ws3);

            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&home)
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });

    // Part B: Urgent lease cut (`LeaseLost`) against a permanently stalled TCP reader.
    let env_lease = TestEnv::new();
    let home_lease = env_lease.folder().to_path_buf();
    let lease_alive = Arc::new(watch::Sender::new(true));
    let (lease_tx, lease_rx) = watch::channel(AttachLeaseSignal::Active {
        remaining: Duration::from_secs(60),
    });
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (Vec::new(), Launcher::cdp_endpoint(fake.url(), None)),
            LeasedLendPages {
                alive: Arc::clone(&lease_alive),
                signal: lease_rx,
            },
            Arc::new(crate::handler_page::NoBlocks),
        ));
    let leased_engine = Engine::new(identity, &composition)
        .expect("invariant: one handler each")
        .with_metrics(Metrics::none());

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
            let p1 = rpc.call("run.new_page", json!({ "run_id": RUN })).await["result"]["page_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let lent = rpc.call("page.lend", json!({ "page_id": p1 })).await;
            assert!(lent.get("result").is_some(), "leased lend: {lent}");
            let eid = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let stalled_ws = open_stalled_ws(
                lent["result"]["url"].as_str().unwrap(),
                lent["result"]["headers"]["Authorization"].as_str().unwrap(),
                70,
                &big_reply_sent,
            )
            .await;

            // Fire urgent `LeaseLost` while the TCP reader is permanently stalled.
            lease_alive.send_replace(false);
            let _ = lease_tx.send(AttachLeaseSignal::Ended(AttachEndReason::LeaseLost));

            // Awaiting `cdp_endpoint.close` joins the already-running lease-cut
            // teardown and MUST finish within a single `WS_TEARDOWN_WRITE_TIMEOUT`
            // (never hanging or waiting a second timeout in step (d)).
            let close_resp = tokio::time::timeout(
                Duration::from_secs(6),
                rpc.call("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid })),
            )
            .await
            .expect("lease cut on stalled TCP reader must not hang");
            assert!(
                close_resp.get("result").is_some(),
                "lease cut close: {close_resp}"
            );
            drop(stalled_ws);

            let prov = read_provenance_entries(&home_lease);
            assert!(
                prov.iter().any(|e| {
                    e["action"] == json!("lent_page_ended") && e["reason"] == json!("lease_lost")
                }),
                "Provenance must record lease_lost after bounded stalled-reader cut: {prov:?}"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&home_lease)
        };
        let (ended, ()) = tokio::join!(
            leased_engine.run_attached(Network::InMemory(network), deps),
            driver
        );
        assert!(ended.is_ok(), "lease engine ended with error: {ended:?}");
    });
    fake.shutdown();
}

/// Playwright's `connectOverCDP` sends browser-level `Target.getTargetInfo`
/// without a `targetId` as a sync barrier right after `Target.setAutoAttach`.
/// The lending endpoint answers with a scoped synthetic `type: "browser"`
/// `TargetInfo` (never exposing the real browser target ID or other Sessions),
/// refuses attaching to that synthetic ID, and still refuses outside target IDs
/// (ADR 0089; issue #1325).
///
/// Covers: story:11-139
#[test]
fn lending_browser_level_get_target_info_returns_scoped_browser_info_for_playwright() {
    const RUN: &str = "run-lend-browser-target-info";
    let _env = TestEnv::new();
    let home = tempfile::tempdir().expect("temp home");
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
            let url = lent["result"]["url"].as_str().unwrap().to_owned();
            let auth = lent["result"]["headers"]["Authorization"]
                .as_str()
                .unwrap()
                .to_owned();
            let eid = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();

            let mut ws = ws_connect(&url, Some(&auth), None)
                .await
                .expect("authenticated lending connection succeeds");

            // Browser-level Target.getTargetInfo with no targetId succeeds with a scoped synthetic browser info.
            let (browser_info, _) =
                ws_send_and_recv(&mut ws, 200, "Target.getTargetInfo", None, json!({})).await;
            assert_eq!(
                browser_info["result"]["targetInfo"]["type"],
                json!("browser"),
                "expected scoped browser TargetInfo: {browser_info}"
            );
            let synthetic_tid = browser_info["result"]["targetInfo"]["targetId"]
                .as_str()
                .expect("synthetic browser targetId")
                .to_owned();
            assert_eq!(synthetic_tid, format!("lent-browser:{page1_id}"));

            // Attaching to that synthetic browser targetId is still refused.
            let (attach_refused, _) = ws_send_and_recv(
                &mut ws,
                201,
                "Target.attachToTarget",
                None,
                json!({ "targetId": synthetic_tid, "flatten": true }),
            )
            .await;
            assert!(
                attach_refused["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("cdp_command_refused"),
                "attaching to synthetic browser targetId must be refused: {attach_refused}"
            );

            // Querying an outside targetId is still refused.
            let (outside_refused, _) = ws_send_and_recv(
                &mut ws,
                202,
                "Target.getTargetInfo",
                None,
                json!({ "targetId": "outside-target-999" }),
            )
            .await;
            assert!(
                outside_refused["error"]["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("cdp_command_refused"),
                "outside targetId must be refused: {outside_refused}"
            );

            let _ = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": eid }))
                .await;
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let (ended, ()) = tokio::join!(
            eng.run_attached(Network::InMemory(network), dependencies(home.path())),
            driver
        );
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    fake.shutdown();
}
