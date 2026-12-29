//! Raw CDP sessions (`page.newCDPSession()`, ADRs 0040, 0085, 0087, 0092 and
//! 0140; ticket #751) against pinned real Chrome for Testing on the local
//! Proving ground (and [`CertifiedFakeCdp`] for non-Chromium product refusal):
//! - raw commands (`Emulation.setCPUThrottlingRate`, `Runtime.evaluate`) reach
//!   real Chromium's target session and return V8's real JSON result;
//! - commands that attach or close targets or close the browser are refused
//!   with `cdp_command_refused` before reaching the browser;
//! - while open, Provenance marks results unguarded, Audit log records
//!   `cdp_session_attached`, and Secret placeholders raise `secret_input_refused`;
//! - Firefox and WebKit raise `capability_unavailable`;
//! - frames are bound to the page's lease check (`attach_ended` when expired).
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing runs in real time against the local Proving ground (ADR 0060)"
)]

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use goodfetch_counted_work::Row;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::lease::{LeaseCheck, LeaseEnded};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
};
use goodfetch_engine::{CallError, Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_page::Launcher;
use goodfetch_page::page_value::{
    DocumentResponse, HandlerPages, Navigation, NavigationGate, Observer, PageValue, Permit,
    Refusal,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CLOSED, HELLO, ProductVersion, Surface};
use goodfetch_protocol::home::{AUDIT_LOG, RUN_TRACE_CDP_COMMANDS, RUN_TRACE_PROVENANCE};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::run::RunId;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_client::{Hello, HomeLayout};
use goodfetch_test_support::{
    CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs, ProvingGround, TestEnv, browser_cache,
};
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::watch;

use crate::handler_page::{NoBlocks, dependencies as real_deps, pins, proving_ground_settings};
use crate::session_counts::session::{RUN, dependencies as mem_deps, engine};

const HISTORY: &str = "2.navigation.test";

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
                HELLO,
                Hello::needing(Product::Collie)
                    .surface(Surface::Rust)
                    .params(),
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
            assert!(n > 0, "connection closed waiting for {method}");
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

fn read_audit_kinds(home: &Path) -> Vec<String> {
    let path = home.join(AUDIT_LOG);
    let Ok(conn) = Connection::open(path) else {
        return Vec::new();
    };
    let mut stmt = conn.prepare("SELECT entry FROM entries").unwrap();
    stmt.query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .filter_map(|row| {
            let text = row.ok()?;
            let entry: Value = serde_json::from_str(&text).ok()?;
            entry.get("kind")?.as_str().map(str::to_owned)
        })
        .collect()
}

fn read_provenance(home: &Path, run: &str) -> Vec<Value> {
    let path = HomeLayout::of(home).run_trace(run, RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn read_cdp_commands(home: &Path, run: &str) -> Vec<String> {
    let path = HomeLayout::of(home).run_trace(run, RUN_TRACE_CDP_COMMANDS);
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter_map(|line| line["method"].as_str().map(str::to_owned))
        .collect()
}

/// Polls the asynchronous CDP command trace writer until `ready` holds or a
/// bounded deadline elapses, returning the last snapshot read. Predicates
/// should match `>= expected` (not `== expected`) so unexpected duplicates
/// exit the poll immediately and fail fast on the caller's assertion.
async fn wait_for_cdp_commands(
    home: &Path,
    run: &str,
    mut ready: impl FnMut(&[String]) -> bool,
) -> Vec<String> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let commands = read_cdp_commands(home, run);
        if ready(&commands) || Instant::now() >= deadline {
            return commands;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn real_engine(handler_pages: impl HandlerPages + 'static) -> Engine {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pins(), Launcher::Executable),
            handler_pages,
            Arc::new(NoBlocks),
        ));
    Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(Metrics::none())
}

/// Covers: `story:5-106`
/// Covers: `error:cdp_command_refused`
/// Covers: `operation:page.new_cdp_session`
/// Covers: `operation:cdp_session.send`
/// Covers: `operation:cdp_session.close`
#[test]
fn cdp_session_relays_raw_commands_refuses_escape_audits_marks_unguarded_and_blocks_secrets() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 751).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let eng = real_engine(RecordingGate::new());

    let mut base = Map::new();
    base.insert("browser".to_owned(), json!({ "cdp_command_log": true }));
    base.insert(
        "secrets".to_owned(),
        json!({
            "placeholders": {
                "api_token": {
                    "reference": "env:API_TOKEN",
                    "domains": ["navigation.test"]
                }
            }
        }),
    );
    let settings = proving_ground_settings(&proving_ground, base);
    let api_url = proving_ground.url(HISTORY, "/api");

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call("run.start", json!({ "run_id": RUN, "settings": settings }))
                .await;
            assert!(started.get("result").is_some(), "run.start failed: {started}");

            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            // Open raw CDP session.
            let cdp = rpc
                .call("page.new_cdp_session", json!({ "page_id": page_id }))
                .await;
            assert!(cdp.get("result").is_some(), "new_cdp_session failed: {cdp}");
            let cdp_session_id = cdp["result"]["cdp_session_id"].as_str().unwrap().to_owned();

            // Raw commands reach real Chromium's page target.
            let throttle = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Emulation.setCPUThrottlingRate",
                        "params": { "rate": 4 }
                    }),
                )
                .await;
            assert!(throttle.get("result").is_some(), "throttle failed: {throttle}");

            let eval = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Runtime.evaluate",
                        "params": { "expression": "1 + 1" }
                    }),
                )
                .await;
            assert_eq!(eval["result"]["result"]["result"]["value"], json!(2));

            // Enable Runtime so we can verify cdp_session.close sends Runtime.disable (D2).
            let rt_en = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Runtime.enable",
                        "params": {}
                    }),
                )
                .await;
            assert!(rt_en.get("result").is_some(), "Runtime.enable failed: {rt_en}");

            // Commands that attach or close targets, weaken TLS/downloads, or close the browser are refused.
            for forbidden in [
                "Target.attachToTarget",
                "Target.sendMessageToTarget",
                "Target.autoAttachRelated",
                "Target.getTargets",
                "Target.closeTarget",
                "Page.close",
                "Browser.close",
                "Security.setIgnoreCertificateErrors",
                "Page.setDownloadBehavior",
                "Extensions.loadUnpacked",
                "Network.clearBrowserCookies",
            ] {
                let refused = rpc
                    .call(
                        "cdp_session.send",
                        json!({
                            "cdp_session_id": cdp_session_id,
                            "method": forbidden
                        }),
                    )
                    .await;
                assert_eq!(
                    refused["error"]["data"]["code"],
                    json!("cdp_command_refused"),
                    "expected cdp_command_refused for {forbidden}, got {refused}"
                );
            }

            // While open, a Secret placeholder raises secret_input_refused.
            let secret_req = rpc
                .call(
                    "page.request",
                    json!({
                        "page_id": page_id,
                        "url": api_url,
                        "secret_headers": {
                            "Authorization": {
                                "form": "value",
                                "placeholder": "api_token",
                                "prefix": "Bearer "
                            }
                        }
                    }),
                )
                .await;
            assert_eq!(
                secret_req["error"]["data"]["code"],
                json!("secret_input_refused"),
                "expected secret_input_refused while CDP session open, got {secret_req}"
            );

            // Verify Audit log recorded cdp_session_attached and Provenance marked unguarded.
            let audit_kinds = read_audit_kinds(env.home());
            assert!(
                audit_kinds.iter().any(|k| k == "cdp_session_attached"),
                "expected cdp_session_attached in audit log: {audit_kinds:?}"
            );
            let prov = read_provenance(env.home(), RUN);
            assert!(
                prov.iter().any(|e| {
                    e.get("action").and_then(Value::as_str) == Some("cdp_session_attached")
                        && e.get("unguarded").and_then(Value::as_bool) == Some(true)
                }),
                "expected unguarded cdp_session_attached in provenance: {prov:?}"
            );

            // Close CDP session (idempotent).
            let closed = rpc
                .call(
                    "cdp_session.close",
                    json!({ "cdp_session_id": cdp_session_id }),
                )
                .await;
            assert!(closed.get("result").is_some(), "close failed: {closed}");
            let closed_again = rpc
                .call(
                    "cdp_session.close",
                    json!({ "cdp_session_id": cdp_session_id }),
                )
                .await;
            assert!(closed_again.get("result").is_some());

            // Sending after close fails with closed.
            let after_close = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Emulation.setCPUThrottlingRate",
                        "params": { "rate": 1 }
                    }),
                )
                .await;
            assert_eq!(after_close["error"]["data"]["code"], json!("closed"));

            // Verify forbidden commands never reached the browser and Runtime.disable was sent on close.
            // Poll the async RunTrace writer before `run.finish` (which sends `Page.close`).
            let sent_methods = wait_for_cdp_commands(env.home(), RUN, |methods| {
                methods.iter().any(|m| m == "Runtime.disable")
            })
            .await;
            assert!(
                sent_methods
                    .iter()
                    .any(|m| m == "Emulation.setCPUThrottlingRate"),
                "{sent_methods:?}"
            );
            assert!(
                sent_methods.iter().any(|m| m == "Runtime.disable"),
                "expected Runtime.disable when closing a CDP session that enabled Runtime: {sent_methods:?}"
            );
            assert!(!sent_methods.iter().any(|m| m == "Page.close"));
            assert!(!sent_methods.iter().any(|m| m == "Target.sendMessageToTarget"));
            assert!(!sent_methods.iter().any(|m| m == "Security.setIgnoreCertificateErrors"));

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = real_deps(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        ended.expect("the engine got its Connection");
    });
}

/// Covers: `story:5-106`
#[test]
fn cdp_session_raises_capability_unavailable_on_firefox_and_webkit() {
    for product in ["Firefox/135.0", "WebKit/619.1"] {
        let home = tempfile::tempdir().unwrap();
        let fake_cdp = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new().with_product(product))
            .expect("CertifiedFakeCdp WebSocket starts");
        let eng = engine(
            Metrics::none(),
            Launcher::cdp_endpoint(fake_cdp.url(), None),
        );

        let rt = goodfetch_runtime::current_thread()
            .enable_all()
            .build()
            .expect("invariant: the runtime starts");
        rt.block_on(async {
            let (network, dialer) = transport::in_memory();
            let driver = async {
                let mut rpc = RpcClient::connect(&dialer).await;
                let _ = rpc
                    .call(
                        "run.start",
                        json!({ "run_id": RUN, "settings": { "browser": { "headless": false } } }),
                    )
                    .await;
                let session = rpc.call("run.new_session", json!({ "run_id": RUN })).await;
                assert!(
                    session.get("result").is_some(),
                    "run.new_session on CertifiedFakeCdp({product}) failed: {session}"
                );
                let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
                let opened = rpc
                    .call("session.new_page", json!({ "session_id": session_id }))
                    .await;
                assert!(
                    opened.get("result").is_some(),
                    "session.new_page on CertifiedFakeCdp({product}) failed: {opened}"
                );
                let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

                let refused = rpc
                    .call("page.new_cdp_session", json!({ "page_id": page_id }))
                    .await;
                assert_eq!(
                    refused["error"]["data"]["code"],
                    json!("capability_unavailable"),
                    "expected capability_unavailable on {product}, got {refused}"
                );

                let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
                rpc.close().await;
            };
            let deps = Dependencies {
                clock: Clock::system(),
                ..mem_deps(home.path())
            };
            let (ended, ()) =
                tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
            ended.expect("the engine got its Connection");
        });
        fake_cdp.shutdown();
    }
}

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
struct ToggleLease(Arc<watch::Sender<bool>>);

impl LeaseCheck for ToggleLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        if *self.0.borrow() {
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
}

struct LeasedPages(Arc<watch::Sender<bool>>);

impl HandlerPages for LeasedPages {
    fn value(
        &self,
        _run: &RunId,
        _session: &SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> PageValue {
        PageValue::new(AlwaysAdmits, ToggleLease(Arc::clone(&self.0)))
    }

    fn observer(
        &self,
        _run: &RunId,
        _session: &SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> Option<Observer> {
        None
    }
}

/// Covers: `story:5-106`
#[test]
fn cdp_session_frames_are_bound_to_lease_check() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let lease_alive = Arc::new(watch::Sender::new(true));
    let eng = real_engine(LeasedPages(Arc::clone(&lease_alive)));

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({
                        "run_id": RUN,
                        "settings": { "browser": { "cdp_command_log": true } }
                    }),
                )
                .await;
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let cdp = rpc
                .call("page.new_cdp_session", json!({ "page_id": page_id }))
                .await;
            let cdp_session_id = cdp["result"]["cdp_session_id"].as_str().unwrap().to_owned();

            // While lease is alive, command succeeds.
            let ok = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Emulation.setCPUThrottlingRate",
                        "params": { "rate": 2 }
                    }),
                )
                .await;
            assert!(ok.get("result").is_some(), "expected ok while leased: {ok}");

            // Wait for the trace writer actor to flush the first command before
            // expiring the lease so we observe a settled baseline count.
            let count_before = wait_for_cdp_commands(env.home(), RUN, |methods| {
                methods
                    .iter()
                    .filter(|m| *m == "Emulation.setCPUThrottlingRate")
                    .count()
                    >= 1
            })
            .await
            .iter()
            .filter(|m| *m == "Emulation.setCPUThrottlingRate")
            .count();
            assert_eq!(
                count_before, 1,
                "first cdp_session.send command must flush to the CDP trace before lease expiry"
            );

            // Expire the lease: next command fails with attach_ended and never reaches the browser.
            lease_alive.send_replace(false);
            let ended = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Emulation.setCPUThrottlingRate",
                        "params": { "rate": 3 }
                    }),
                )
                .await;
            assert_eq!(ended["error"]["data"]["code"], json!("closed"), "{ended}");
            assert_eq!(
                ended["error"]["data"]["reason"],
                json!("attach_ended"),
                "{ended}"
            );
            assert!(
                ended["error"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("withheld `cdp_session.send`")),
                "expected lease.withheld error message, got: {ended}"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            let count_after = read_cdp_commands(env.home(), RUN)
                .iter()
                .filter(|m| *m == "Emulation.setCPUThrottlingRate")
                .count();
            assert_eq!(
                count_after, 1,
                "expired lease must not send command to browser"
            );
            rpc.close().await;
        };
        let deps = real_deps(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        ended.expect("the engine got its Connection");
    });
}

/// Covers: `story:5-106`, `operation:cdp_session.on`, `event:cdp_session.event`
#[test]
fn cdp_session_on_streams_events_and_effect_window_marks_mid_session_effect_uncertain() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 7510).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let eng = real_engine(RecordingGate::new());
    let settings = proving_ground_settings(&proving_ground, Map::new());
    let target_url = proving_ground.url(HISTORY, "/");

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call("run.start", json!({ "run_id": RUN, "settings": settings }))
                .await;
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let cdp = rpc
                .call("page.new_cdp_session", json!({ "page_id": page_id }))
                .await;
            let cdp_session_id = cdp["result"]["cdp_session_id"].as_str().unwrap().to_owned();

            // Effect opened while a raw CDP session is open must be marked sent from its start (D35).
            let mid = rpc
                .call("effect.open", json!({ "run_id": RUN, "key": "mid-cdp" }))
                .await;
            assert!(mid.get("result").is_some(), "mid effect.open: {mid}");

            // Subscribe to real `Page.frameNavigated` events via `cdp_session.on` and grant credits.
            let sub_id = rpc.next_id;
            rpc.next_id += 1;
            let line = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": sub_id,
                "method": "cdp_session.on",
                "params": { "cdp_session_id": cdp_session_id, "event": "Page.frameNavigated" },
            }))
            .unwrap();
            rpc.writer
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
            let credit = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "method": "$/credit",
                "params": { "id": sub_id, "credits": 8 },
            }))
            .unwrap();
            rpc.writer
                .write_all(format!("{credit}\n").as_bytes())
                .await
                .unwrap();
            rpc.writer.flush().await.unwrap();

            // Synchronize with a round-trip RPC so the engine has accepted
            // `cdp_session.on` and subscribed to CDP events before triggering
            // navigation (avoiding a `cdp_session.on` / `cdp_session.send` race).
            let synced = rpc.call("run.progress", json!({ "run_id": RUN })).await;
            assert!(
                synced.get("result").is_some(),
                "run.progress sync failed: {synced}"
            );
            tokio::task::yield_now().await;

            // Trigger a real navigation in Chromium via `Page.navigate`.
            let trigger_id = rpc.next_id;
            rpc.next_id += 1;
            let trigger = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": trigger_id,
                "method": "cdp_session.send",
                "params": {
                    "cdp_session_id": cdp_session_id,
                    "method": "Page.navigate",
                    "params": { "url": target_url }
                }
            }))
            .unwrap();
            rpc.writer
                .write_all(format!("{trigger}\n").as_bytes())
                .await
                .unwrap();
            rpc.writer.flush().await.unwrap();

            let mut saw_event = false;
            let mut saw_trigger_reply = false;
            let mut buf = String::new();
            let deadline = Instant::now() + Duration::from_secs(15);
            while !(saw_event && saw_trigger_reply) {
                buf.clear();
                let n = tokio::time::timeout_at(
                    deadline.into(),
                    rpc.reader.read_line(&mut buf),
                )
                .await
                .unwrap_or_else(|_| {
                    panic!(
                        "timed out waiting for real Page.frameNavigated event (saw_event={saw_event}, saw_trigger_reply={saw_trigger_reply})"
                    )
                })
                .unwrap();
                assert!(n > 0, "connection closed before cdp_session.event arrived");
                let msg: Value = serde_json::from_str(&buf).unwrap();
                if msg.get("id").and_then(Value::as_u64) == Some(trigger_id) {
                    assert!(
                        msg.get("error").is_none(),
                        "cdp_session.send(Page.navigate) failed: {msg}"
                    );
                    saw_trigger_reply = true;
                } else if msg.get("id").and_then(Value::as_u64) == Some(sub_id) {
                    panic!("cdp_session.on ended before Page.frameNavigated arrived: {msg}");
                } else if msg.get("method").and_then(Value::as_str) == Some("$/events")
                    && let Some(batch) = msg["params"]["events"].as_array()
                {
                    for env_msg in batch {
                        if env_msg["event"] == json!("cdp_session.event")
                            && env_msg["data"]["method"] == json!("Page.frameNavigated")
                        {
                            saw_event = true;
                        }
                    }
                }
            }
            assert!(saw_event, "expected cdp_session.event via cdp_session.on");

            let _ = rpc
                .call(
                    "cdp_session.close",
                    json!({ "cdp_session_id": cdp_session_id }),
                )
                .await;
            let _ = rpc.call("run.abort", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = real_deps(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        ended.expect("the engine got its Connection");
    });

    // Resume and verify mid-cdp Effect became effect_uncertain.
    let eng2 = real_engine(RecordingGate::new());
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc.call("run.resume", json!({ "run_id": RUN })).await;
            let re = rpc
                .call("effect.open", json!({ "run_id": RUN, "key": "mid-cdp" }))
                .await;
            assert_eq!(
                re["error"]["data"]["code"],
                json!("effect_uncertain"),
                "mid-cdp Effect must be uncertain after abort: {re}"
            );
            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = real_deps(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(eng2.run_attached(Network::InMemory(network), deps), driver);
        ended.expect("the engine got its Connection");
    });
}

/// Covers: `story:11-88`
/// Covers: `operation:page.new_cdp_session`
/// Covers: `operation:cdp_session.send`
/// Covers: `operation:cdp_session.on`
/// Covers: `operation:cdp_session.close`
/// Covers: `event:cdp_session.event`
#[test]
fn cdp_session_uses_c1_seam_arms_on_synchronously_and_close_ends_zero_credit_stream() {
    let env = TestEnv::new();
    let hook = Box::new(
        |cmd: &goodfetch_test_support::RecordedCdpCommand, _cdp: &mut CertifiedFakeCdp| {
            if cmd.method == "Emulation.setCPUThrottlingRate" {
                CdpPipeAction::Respond {
                    messages: vec![
                        json!({
                            "method": "Custom.throttled",
                            "params": { "rate": cmd.params["rate"] },
                            "sessionId": cmd.session_id,
                        }),
                        json!({
                            "id": cmd.id,
                            "result": { "applied": cmd.params["rate"] },
                            "sessionId": cmd.session_id,
                        }),
                    ],
                    close_transport: false,
                }
            } else {
                CdpPipeAction::Forward
            }
        },
    );
    let fake_cdp = CertifiedFakeCdpWs::start_with_hook(CertifiedFakeCdp::new(), hook)
        .expect("fake CDP starts");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let eng = engine(metrics, Launcher::cdp_endpoint(fake_cdp.url(), None));

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let _ = rpc
                .call(
                    "run.start",
                    json!({ "run_id": RUN, "settings": { "browser": { "headless": false } } }),
                )
                .await;
            let session = rpc.call("run.new_session", json!({ "run_id": RUN })).await;
            let session_id = session["result"]["session_id"].as_str().unwrap().to_owned();
            let opened = rpc
                .call("session.new_page", json!({ "session_id": session_id }))
                .await;
            let page_id = opened["result"]["page_id"].as_str().unwrap().to_owned();

            let cdp = rpc
                .call("page.new_cdp_session", json!({ "page_id": page_id }))
                .await;
            assert!(cdp.get("result").is_some(), "new_cdp_session failed: {cdp}");
            let cdp_session_id = cdp["result"]["cdp_session_id"].as_str().unwrap().to_owned();

            // Subscribe with credits AND a second subscription with 0 credits, then
            // immediately send a raw CDP command in the same write (no sync round-trip).
            let sub_with_credits = rpc.next_id;
            rpc.next_id += 1;
            let sub_zero_credits = rpc.next_id;
            rpc.next_id += 1;
            let send_id = rpc.next_id;
            rpc.next_id += 1;

            let cdp_encodes_before = work.read(Row::CdpEncodes);
            let cdp_sends_before = work.read(Row::CdpSends);
            let cdp_file_opens_before = work.read(Row::CdpFileOpens);
            let cdp_log_sends_off_before = work.read(Row::CdpLogSendsOff);
            let cdp_event_decodes_before = work.read(Row::CdpEventDecodes);
            let msg_deep_copies_before = work.read(Row::MessageDeepCopies);

            let batch = [
                json!({
                    "jsonrpc": "2.0",
                    "id": sub_with_credits,
                    "method": "cdp_session.on",
                    "params": { "cdp_session_id": cdp_session_id, "event": "Custom.throttled" },
                }),
                json!({
                    "jsonrpc": "2.0",
                    "method": "$/credit",
                    "params": { "id": sub_with_credits, "credits": 4 },
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": sub_zero_credits,
                    "method": "cdp_session.on",
                    "params": { "cdp_session_id": cdp_session_id, "event": "Custom.throttled" },
                }),
                json!({
                    "jsonrpc": "2.0",
                    "id": send_id,
                    "method": "cdp_session.send",
                    "params": {
                        "cdp_session_id": cdp_session_id,
                        "method": "Emulation.setCPUThrottlingRate",
                        "params": { "rate": 4 },
                    },
                }),
            ];
            let mut wire = String::new();
            for frame in &batch {
                wire.push_str(&serde_json::to_string(frame).unwrap());
                wire.push('\n');
            }
            rpc.writer.write_all(wire.as_bytes()).await.unwrap();
            rpc.writer.flush().await.unwrap();

            let mut saw_event = false;
            let mut saw_send_reply = false;
            let mut buf = String::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !(saw_event && saw_send_reply) {
                buf.clear();
                let n = tokio::time::timeout_at(deadline.into(), rpc.reader.read_line(&mut buf))
                    .await
                    .expect("timed out waiting for immediate cdp_session.on event and reply")
                    .unwrap();
                assert!(n > 0, "connection closed unexpectedly");
                let msg: Value = serde_json::from_str(&buf).unwrap();
                if msg.get("id").and_then(Value::as_u64) == Some(send_id) {
                    assert_eq!(msg["result"]["result"], json!({ "applied": 4 }));
                    saw_send_reply = true;
                } else if msg.get("method").and_then(Value::as_str) == Some("$/events")
                    && let Some(events) = msg["params"]["events"].as_array()
                {
                    for env_msg in events {
                        if env_msg["event"] == json!("cdp_session.event")
                            && env_msg["data"]["method"] == json!("Custom.throttled")
                        {
                            assert_eq!(env_msg["data"]["params"], json!({ "rate": 4 }));
                            saw_event = true;
                        }
                    }
                }
            }

            // C1 seam: 1 encode, 1 send, 0 file opens, 0 log sends (off), 0 extra sockets,
            // 0 deep copies, 0 CDP event decodes for forwarded event.
            assert_eq!(
                fake_cdp.connections(),
                1,
                "must reuse goodfetch-cdp's one connection"
            );
            assert_eq!(work.read(Row::CdpEncodes) - cdp_encodes_before, 1);
            assert_eq!(work.read(Row::CdpSends) - cdp_sends_before, 1);
            assert_eq!(work.read(Row::CdpFileOpens) - cdp_file_opens_before, 0);
            assert_eq!(work.read(Row::CdpLogSendsOff) - cdp_log_sends_off_before, 0);
            assert_eq!(
                work.read(Row::CdpEventDecodes) - cdp_event_decodes_before,
                0
            );
            assert_eq!(
                work.read(Row::MessageDeepCopies) - msg_deep_copies_before,
                0
            );

            // Closing the CDP session ends both subscriptions cleanly, including
            // the 0-credit one blocked on `stream.spend`.
            let close_id = rpc.next_id;
            rpc.next_id += 1;
            let close_frame = serde_json::to_string(&json!({
                "jsonrpc": "2.0",
                "id": close_id,
                "method": "cdp_session.close",
                "params": { "cdp_session_id": cdp_session_id },
            }))
            .unwrap();
            rpc.writer
                .write_all(format!("{close_frame}\n").as_bytes())
                .await
                .unwrap();
            rpc.writer.flush().await.unwrap();

            let mut ended_close = false;
            let mut ended_with_credits = false;
            let mut ended_zero_credits = false;
            let close_deadline = Instant::now() + Duration::from_secs(5);
            while !(ended_close && ended_with_credits && ended_zero_credits) {
                buf.clear();
                let n =
                    tokio::time::timeout_at(close_deadline.into(), rpc.reader.read_line(&mut buf))
                        .await
                        .expect("timed out waiting for cdp_session.on streams to end on close")
                        .unwrap();
                assert!(n > 0, "connection closed unexpectedly");
                let msg: Value = serde_json::from_str(&buf).unwrap();
                match msg.get("id").and_then(Value::as_u64) {
                    Some(id) if id == close_id => {
                        assert!(msg.get("result").is_some(), "close failed: {msg}");
                        ended_close = true;
                    }
                    Some(id) if id == sub_with_credits => {
                        assert!(
                            msg.get("result").is_some(),
                            "sub_with_credits failed: {msg}"
                        );
                        ended_with_credits = true;
                    }
                    Some(id) if id == sub_zero_credits => {
                        assert!(
                            msg.get("result").is_some(),
                            "sub_zero_credits failed: {msg}"
                        );
                        ended_zero_credits = true;
                    }
                    _ => {}
                }
            }

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..mem_deps(env.home())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        ended.expect("the engine got its Connection");
    });
    fake_cdp.shutdown();
}
