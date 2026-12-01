//! Live-driver turn-taking navigation watch (`TurnWatch::start` through
//! `BrowserPages::start_turn_watch`, ADR 0114; ticket #752 AC1) against pinned
//! real Chrome for Testing and the local Proving ground:
//! - inactive on a page only the engine drives;
//! - active on a page with an open CDP session (`page.new_cdp_session`) and on
//!   a Lent page (`page.lend`), detecting real `Page.frameNavigated` events on
//!   the live `PageDriver` subscription, ignoring same-document
//!   `Page.navigatedWithinDocument`, and disarming on `disarm_on_input()`.
#![expect(
    clippy::disallowed_methods,
    reason = "real Chrome for Testing runs in real time against the local Proving ground (ADR 0060)"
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
use std::time::{Duration, Instant};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
};
use goodfetch_engine::{Channel, Composition, Engine, Identity};
use goodfetch_page::Launcher;
use goodfetch_page::page_value::{BrowserPages, HandlerPages, Observer, PageValue};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{HELLO, ProductVersion, Surface};
use goodfetch_protocol::page::{PageId, SessionId};
use goodfetch_protocol::run::RunId;
use goodfetch_test_client::Hello;
use goodfetch_test_support::{ProvingGround, TestEnv, browser_cache};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use crate::handler_page::{NoBlocks, dependencies, pins, proving_ground_settings};

const RUN: &str = "turns-browser";
const HISTORY: &str = "2.navigation.test";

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

/// Covers: story:5-107, error:page_navigated_during_call
#[test]
fn live_turn_watch_activates_on_shared_pages_and_detects_cross_document_navigation() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, 752).expect("the Proving ground starts");
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let captured: Arc<OnceLock<Arc<dyn BrowserPages>>> = Arc::new(OnceLock::new());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").unwrap(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pins(), Launcher::Executable),
            CaptureBrowserPages(Arc::clone(&captured)),
            Arc::new(NoBlocks),
        ));
    let eng = Engine::new(identity, &composition)
        .unwrap()
        .with_metrics(Metrics::none());
    let settings = proving_ground_settings(&proving_ground, Map::new());
    let start_url = proving_ground.url(HISTORY, "/");
    let other_url = proving_ground.url(HISTORY, "/b");

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut rpc = RpcClient::connect(&dialer).await;
            let started = rpc
                .call("run.start", json!({ "run_id": RUN, "settings": settings }))
                .await;
            assert!(started.get("result").is_some(), "{started}");
            let opened = rpc.call("run.new_page", json!({ "run_id": RUN })).await;
            let page_id = PageId(opened["result"]["page_id"].as_str().unwrap().to_owned());
            let went = rpc
                .call(
                    "page.goto",
                    json!({ "page_id": page_id.0, "url": start_url }),
                )
                .await;
            assert!(went.get("result").is_some(), "goto failed: {went}");
            let browser_pages = Arc::clone(
                captured
                    .get()
                    .expect("HandlerPages::opened supplies BrowserPages"),
            );

            // 1. Engine-only page: TurnWatch must be inactive.
            let mut engine_only = browser_pages
                .start_turn_watch(&page_id, &start_url)
                .await
                .unwrap();
            assert!(
                !engine_only.is_active(),
                "TurnWatch must stay inactive on an engine-only page"
            );
            assert!(engine_only.take_navigation().is_none());

            // 2. Open CDP session: TurnWatch activates and detects real cross-document
            //    navigation while ignoring real same-document hash navigation.
            let cdp = rpc
                .call("page.new_cdp_session", json!({ "page_id": page_id.0 }))
                .await;
            let cdp_session_id = cdp["result"]["cdp_session_id"].as_str().unwrap().to_owned();

            let mut watch_cdp = browser_pages
                .start_turn_watch(&page_id, &start_url)
                .await
                .unwrap();
            assert!(
                watch_cdp.is_active(),
                "TurnWatch must be active while a CDP session is open"
            );

            // Real same-document hash navigation in Chromium (must be ignored).
            let same_doc = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Runtime.evaluate",
                        "params": { "expression": "location.hash = '#same'; location.hash" }
                    }),
                )
                .await;
            assert!(same_doc.get("result").is_some(), "{same_doc}");
            // Synchronize on the same CDP session so any frame-navigation event
            // emitted by the hash update has been ordered ahead of this reply.
            let sync_hash = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Runtime.evaluate",
                        "params": { "expression": "location.hash" }
                    }),
                )
                .await;
            assert_eq!(
                sync_hash["result"]["result"]["result"]["value"].as_str(),
                Some("#same"),
                "{sync_hash}"
            );
            assert!(
                watch_cdp.take_navigation().is_none(),
                "same-document navigation must not trigger TurnWatch"
            );

            // Real cross-document main-frame navigation in Chromium (must be detected).
            let nav_cmd = rpc
                .call(
                    "cdp_session.send",
                    json!({
                        "cdp_session_id": cdp_session_id,
                        "method": "Page.navigate",
                        "params": { "url": other_url }
                    }),
                )
                .await;
            assert!(nav_cmd.get("result").is_some(), "{nav_cmd}");
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut detected = None;
            while Instant::now() < deadline {
                if let Some(nav) = watch_cdp.take_navigation() {
                    detected = Some(nav);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            let nav = detected.expect("TurnWatch must detect live Page.frameNavigated");
            assert_eq!(nav.url, start_url);
            assert_eq!(nav.navigated_to, other_url);

            // Disarming on input prevents further navigation reports.
            let mut disarmed = browser_pages
                .start_turn_watch(&page_id, &other_url)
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
                .start_turn_watch(&page_id, &other_url)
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
                .start_turn_watch(&page_id, &other_url)
                .await
                .unwrap();
            assert!(
                !watch_after.is_active(),
                "TurnWatch must become inactive once lend ends"
            );

            let _ = rpc.call("run.finish", json!({ "run_id": RUN })).await;
            rpc.close().await;
        };
        let deps = dependencies(env.home(), &cache, Clock::system());
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver,);
        ended.expect("the engine got its Connection");
    });
}
