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
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::unwrap_used,
    reason = "test code, where STYLE.md allows unwrap; Clippy's test exemption does not reach integration-test helpers"
)]
#![expect(
    clippy::too_many_lines,
    reason = "each integration test drives one multi-step JSON-RPC + WebSocket scenario end to end"
)]

use std::path::Path;

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::Dependencies;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
};
use goodfetch_page::Launcher;
use goodfetch_protocol::home::AUDIT_LOG;
use goodfetch_test_support::{CertifiedFakeCdp, CertifiedFakeCdpWs, TestEnv};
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

    async fn call(&mut self, method: &str, params: Value) -> Value {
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
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = self.reader.read_line(&mut buf).await.unwrap();
            assert!(n > 0, "connection closed waiting for reply to {method}");
            let msg: Value = serde_json::from_str(&buf).unwrap();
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

/// Covers: story:5-104
/// Covers: error:session_reserved
/// Covers: operation:page.lend
/// Covers: operation:cdp_endpoint.close
#[test]
fn page_lend_scopes_targets_validates_handshake_and_restores_state() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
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

/// Covers: story:5-104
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

/// Covers: story:5-104
#[test]
fn lend_effect_window_marks_pre_and_mid_lend_effects_uncertain() {
    let home = tempfile::tempdir().unwrap();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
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
    let fake2 = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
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

/// Covers: story:5-104
/// Covers: operation:page.lend
/// Covers: operation:cdp_endpoint.close
#[test]
fn re_lend_immediately_after_websocket_close_succeeds() {
    let _env = TestEnv::new();
    let home = tempfile::tempdir().unwrap();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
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

/// Covers: story:8-101, setting:stealth.allow_runtime, setting:stealth.fingerprint_method, operation:page.lend, operation:cdp_endpoint.close
#[test]
fn stealth_basic_lent_page_reapplies_identity_after_detach_before_next_action() {
    let home = tempfile::tempdir().unwrap();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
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
