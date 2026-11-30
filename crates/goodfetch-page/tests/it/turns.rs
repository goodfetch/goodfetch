//! Live-driver turn-taking navigation watch (`TurnWatch::start` through
//! `BrowserPages::start_turn_watch`, ADR 0114; ticket #752 AC1):
//! - inactive on a page only the engine drives;
//! - active on a page with an open CDP session (`page.new_cdp_session`) and on
//!   a Lent page (`page.lend`), detecting real `Page.frameNavigated` events on
//!   the live `PageDriver` subscription, ignoring same-document
//!   `Page.navigatedWithinDocument`, and disarming on `disarm_on_input()`.
#![expect(
    clippy::disallowed_methods,
    reason = "the engine runs on the paused Clock, the Clock's test version (ADR 0059; TESTING.md, Time)"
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
    reason = "exercises live TurnWatch across engine-only, CDP session, and Lent page categories in one scenario"
)]

use std::sync::{Arc, OnceLock};
use std::time::SystemTime;

use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
};
use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
use goodfetch_page::Launcher;
use goodfetch_page::page_value::{BrowserPages, HandlerPages, Observer, PageValue};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::runtime;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::handler_page::NoBlocks;
use crate::session_counts::session::{Page, RUN, Wire, answered, dependencies};

struct CaptureBrowserPages(Arc<OnceLock<Arc<dyn BrowserPages>>>);

impl HandlerPages for CaptureBrowserPages {
    fn value(
        &self,
        _run: &RunId,
        _session: &SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> PageValue {
        PageValue::empty()
    }

    fn observer(
        &self,
        _run: &RunId,
        _session: &SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> Option<Observer> {
        None
    }

    fn opened(&self, pages: Arc<dyn BrowserPages>) {
        let _ = self.0.set(pages);
    }
}

struct RpcClient {
    reader: BufReader<ConnectionReader>,
    writer: ConnectionWriter,
    next_id: u64,
}

impl RpcClient {
    async fn connect(dialer: &InMemoryDialer) -> Self {
        let (read, write) = dialer.connect().await.unwrap().split();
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

/// Covers: story:5-107, error:page_navigated_during_call
#[test]
fn live_turn_watch_activates_on_shared_pages_and_detects_cross_document_navigation() {
    let home = tempfile::tempdir().unwrap();
    let (launcher, mut browsers) = Launcher::scripted(None);
    let captured: Arc<OnceLock<Arc<dyn BrowserPages>>> = Arc::new(OnceLock::new());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (Vec::new(), launcher),
            CaptureBrowserPages(Arc::clone(&captured)),
            Arc::new(NoBlocks),
        ));
    let eng = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(Metrics::none());

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some());
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = PageId(opened["result"]["page_id"].as_str().unwrap().to_owned());
            let browser_pages = Arc::clone(
                captured
                    .get()
                    .expect("HandlerPages::opened supplies BrowserPages"),
            );

            // 1. Engine-only page: TurnWatch must be inactive.
            let mut engine_only = browser_pages
                .start_turn_watch(&page_id, "https://example.test/start")
                .await
                .unwrap();
            assert!(
                !engine_only.is_active(),
                "TurnWatch must stay inactive on an engine-only page"
            );
            assert!(engine_only.take_navigation().is_none());

            // 2. Open CDP session: TurnWatch activates and detects cross-document navigation
            //    while ignoring same-document hash navigation.
            let cdp = rpc
                .call("page.new_cdp_session", json!({ "page_id": page_id.0 }))
                .await;
            let cdp_session_id = cdp["result"]["cdp_session_id"].as_str().unwrap().to_owned();

            let mut watch_cdp = browser_pages
                .start_turn_watch(&page_id, "https://example.test/start")
                .await
                .unwrap();
            assert!(
                watch_cdp.is_active(),
                "TurnWatch must be active while a CDP session is open"
            );

            // Trigger a same-document navigation (must be ignored).
            let _ = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Emulation.setCPUThrottlingRate",
                        "params": { "rate": 1 }
                    }),
                )
                .await;
            for _ in 0..5 {
                tokio::task::yield_now().await;
            }
            assert!(
                watch_cdp.take_navigation().is_none(),
                "same-document navigation must not trigger TurnWatch"
            );

            // Trigger a cross-document main-frame navigation (must be detected).
            let _ = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Emulation.setCPUThrottlingRate",
                        "params": { "rate": 2 }
                    }),
                )
                .await;
            let mut detected = None;
            for _ in 0..20 {
                if let Some(nav) = watch_cdp.take_navigation() {
                    detected = Some(nav);
                    break;
                }
                tokio::task::yield_now().await;
            }
            let nav = detected.expect("TurnWatch must detect live Page.frameNavigated");
            assert_eq!(nav.url, "https://example.test/start");
            assert_eq!(nav.navigated_to, "https://example.test/other");

            // Disarming on input prevents further navigation reports.
            let mut disarmed = browser_pages
                .start_turn_watch(&page_id, "https://example.test/other")
                .await
                .unwrap();
            assert!(disarmed.is_active());
            disarmed.disarm_on_input();
            assert!(!disarmed.is_active());

            let _ = rpc
                .call(
                    "cdp_session.close",
                    json!({ "cdp_session_id": cdp_session_id }),
                )
                .await;

            // 3. Lent page: TurnWatch activates while lent.
            let lent = rpc.call("page.lend", json!({ "page_id": page_id.0 })).await;
            assert!(lent.get("result").is_some(), "page.lend: {lent}");
            let ep_id = lent["result"]["cdp_endpoint_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let watch_lent = browser_pages
                .start_turn_watch(&page_id, "https://example.test/lent")
                .await
                .unwrap();
            assert!(
                watch_lent.is_active(),
                "TurnWatch must be active while the page is lent"
            );
            let _ = rpc
                .call("cdp_endpoint.close", json!({ "cdp_endpoint_id": ep_id }))
                .await;

            // Back to engine-only after lend ends.
            let watch_after = browser_pages
                .start_turn_watch(&page_id, "https://example.test/after")
                .await
                .unwrap();
            assert!(
                !watch_after.is_active(),
                "TurnWatch must become inactive once lend ends"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let browser = async {
            let Some(pipe) = browsers.next().await else {
                return;
            };
            let mut wire = Wire::pipe(pipe);
            let mut page = Page::blank();
            let mut main_frame_id = String::new();
            while let Some(text) = wire.next().await {
                let command: Value = serde_json::from_str(&text).unwrap();
                let method = command["method"].as_str().unwrap();
                let session = command.get("sessionId").cloned();
                let mut answer = if method == "Browser.getVersion" {
                    json!({
                        "result": {
                            "protocolVersion": "1.3",
                            "product": "HeadlessChrome/131.0.0.0",
                            "revision": "0",
                            "userAgent": "HeadlessChrome/131.0.0.0",
                            "jsVersion": "0",
                        }
                    })
                } else if method == "Emulation.setCPUThrottlingRate" {
                    let rate = command["params"]["rate"].as_u64().unwrap_or(0);
                    if let Some(sid) = &session {
                        let evt = if rate == 1 {
                            json!({
                                "sessionId": sid,
                                "method": "Page.navigatedWithinDocument",
                                "params": {
                                    "frameId": main_frame_id,
                                    "url": "https://example.test/start#hash"
                                }
                            })
                        } else {
                            json!({
                                "sessionId": sid,
                                "method": "Page.frameNavigated",
                                "params": {
                                    "frame": {
                                        "id": main_frame_id,
                                        "url": "https://example.test/other"
                                    }
                                }
                            })
                        };
                        let _ = wire.send(evt.to_string()).await;
                    }
                    json!({ "result": {} })
                } else {
                    match answered(method, &command["params"], &mut page) {
                        Ok((result, _)) => {
                            if method == "Target.createTarget"
                                && let Some(tid) = result.get("targetId").and_then(Value::as_str)
                            {
                                main_frame_id = tid.to_owned();
                            }
                            json!({ "result": result })
                        }
                        Err(error) => json!({ "error": error }),
                    }
                };
                answer["id"] = command["id"].clone();
                if let Some(sid) = session {
                    answer["sessionId"] = sid;
                }
                if !wire.send(answer.to_string()).await || method == "Browser.close" {
                    return;
                }
            }
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, (), ()) = tokio::join!(
            eng.run_attached(Network::InMemory(network), deps),
            driver,
            browser,
        );
        ended.expect("the engine got its Connection");
    });
}
