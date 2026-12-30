//! Borrowing the program's own browser over the SDK's JSON-RPC connection
//! (`run.borrow()`, ADRs 0056, 0078, 0089, 0092 and 0140; ticket #744):
//! - relays CDP frames in both directions over JSON-RPC (`$/borrow_command`
//!   and `$/borrow_frame`) under `$/credit` with no listening port;
//! - maps each borrowed browser context to one Session of the Run (joining
//!   an existing Session when borrowing a second page in the same context);
//! - Collie's calls act on the borrowed page while the client's own browser
//!   commands keep working;
//! - closing the Run never closes the borrowed browser or its pages;
//! - `$/cancel` ends the borrow; closing the page from the crawler's side
//!   makes the Collie Page report `closed`; retiring the browser ends the
//!   borrow;
//! - Firefox and WebKit are refused with `borrow_requires_cdp`;
//! - withholding `$/credit` holds the outgoing relay stream;
//! - Secret placeholders raise `secret_input_refused`, results are marked
//!   `unguarded`, and `session.save_identity` raises `session_not_savable`.
//!
//! Covers: `story:5-70`, `operation:run.borrow`
#![expect(
    clippy::disallowed_methods,
    reason = "the engine runs on the paused Clock, the Clock's test version (ADR 0059; TESTING.md, Time)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration test opens a loopback WebSocket to real Chrome for Testing (ADR 0060)"
)]

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_engine::Dependencies;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::sync::AsyncMutex as Mutex;
use goodfetch_engine::transport::{
    self, ConnectionReader, ConnectionWriter, InMemoryDialer, Network,
};
use goodfetch_page::Launcher;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    CertifiedFakeCdp, TestEnv, browser_cache, chrome_for_testing_debugged, runtime,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpStream;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::session_counts::session::{RUN, dependencies, engine};

const BORROW_PAGE_URL: &str = "data:text/html,%3C!doctype%20html%3E%3Chtml%3E%3Chead%3E%3Ctitle%3ECrawler%20page%3C%2Ftitle%3E%3C%2Fhead%3E%3Cbody%3E%3Cmain%3ECrawler%20page%3C%2Fmain%3E%3Cinput%20id%3D%22password%22%20type%3D%22password%22%3E%3C%2Fbody%3E%3C%2Fhtml%3E";

fn live_runtime() -> goodfetch_runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("live tokio runtime")
}

/// Simulated crawler-owned Chromium browser backed by [`CertifiedFakeCdp`]
/// that answers CDP commands over the `run.borrow()` JSON-RPC relay and
/// records every command sent to it.
#[derive(Clone)]
struct FakeCrawlerBrowser {
    state: Arc<Mutex<FakeBrowserState>>,
}

struct FakeBrowserState {
    cdp: CertifiedFakeCdp,
    attached: BTreeMap<String, String>,
    targets: Vec<String>,
    created_targets: Vec<String>,
}

impl FakeCrawlerBrowser {
    /// Creates a [`CertifiedFakeCdp`]-backed crawler browser with `default_count`
    /// targets in the default context and `incognito_count` targets in a second
    /// browser context.
    fn new(default_count: usize, incognito_count: usize) -> Self {
        let mut cdp = CertifiedFakeCdp::new();
        let incognito_context = if incognito_count > 0 {
            cdp.handle_raw(r#"{"id":2,"method":"Target.createBrowserContext","params":{}}"#)
                .messages
                .into_iter()
                .find_map(|m| m["result"]["browserContextId"].as_str().map(str::to_owned))
                .expect("browserContextId")
        } else {
            String::new()
        };
        let mut next_id = 3u64;
        let mut targets = Vec::new();
        for _ in 0..default_count {
            let req = json!({
                "id": next_id,
                "method": "Target.createTarget",
                "params": { "url": "https://example.test/" },
            });
            next_id += 1;
            let tid = cdp
                .handle_raw(&req.to_string())
                .messages
                .into_iter()
                .find_map(|m| m["result"]["targetId"].as_str().map(str::to_owned))
                .expect("targetId");
            targets.push(tid);
        }
        for _ in 0..incognito_count {
            let req = json!({
                "id": next_id,
                "method": "Target.createTarget",
                "params": {
                    "url": "https://example.test/",
                    "browserContextId": incognito_context,
                },
            });
            next_id += 1;
            let tid = cdp
                .handle_raw(&req.to_string())
                .messages
                .into_iter()
                .find_map(|m| m["result"]["targetId"].as_str().map(str::to_owned))
                .expect("targetId");
            targets.push(tid);
        }
        Self {
            state: Arc::new(Mutex::new(FakeBrowserState {
                cdp,
                attached: BTreeMap::new(),
                targets,
                created_targets: Vec::new(),
            })),
        }
    }

    async fn target(&self, index: usize) -> String {
        self.state.lock().await.targets[index].clone()
    }

    /// Processes one raw CDP JSON command from the engine through
    /// [`CertifiedFakeCdp`] and returns the raw CDP JSON response string.
    async fn handle_command(&self, raw: &str) -> String {
        let cmd: Value = serde_json::from_str(raw).expect("CDP command is JSON");
        let method = cmd["method"].as_str().expect("CDP command names method");
        let params = cmd.get("params").cloned().unwrap_or_else(|| json!({}));
        let mut state = self.state.lock().await;

        if method == "Storage.getCookies" {
            let id = cmd.get("id").cloned().unwrap_or_else(|| json!(0));
            return json!({ "id": id, "result": { "cookies": [] } }).to_string();
        }
        if method == "Runtime.evaluate" {
            let id = cmd.get("id").cloned().unwrap_or_else(|| json!(0));
            let mut reply = json!({
                "id": id,
                "result": { "result": { "type": "object", "value": { "value": 42 } } },
            });
            if let Some(sid) = cmd.get("sessionId").cloned() {
                reply["sessionId"] = sid;
            }
            return reply.to_string();
        }

        let exchange = state.cdp.handle_raw(raw);
        let reply = exchange
            .messages
            .into_iter()
            .find(|m| m.get("id").is_some())
            .expect("CDP response carries id");
        if method == "Target.attachToTarget"
            && let (Some(tid), Some(sid)) = (
                params.get("targetId").and_then(Value::as_str),
                reply["result"]["sessionId"].as_str(),
            )
        {
            state.attached.insert(tid.to_owned(), sid.to_owned());
        }
        if method == "Target.createTarget"
            && let Some(tid) = reply["result"]["targetId"].as_str()
        {
            state.created_targets.push(tid.to_owned());
        }
        reply.to_string()
    }

    async fn session_for_target(&self, target_id: &str) -> Option<String> {
        self.state.lock().await.attached.get(target_id).cloned()
    }

    async fn seen_methods(&self) -> Vec<String> {
        self.state
            .lock()
            .await
            .cdp
            .received()
            .iter()
            .map(|cmd| cmd.method.clone())
            .collect()
    }

    async fn last_created_target(&self) -> Option<String> {
        self.state.lock().await.created_targets.last().cloned()
    }

    async fn closed_targets(&self) -> Vec<String> {
        self.state
            .lock()
            .await
            .cdp
            .received()
            .iter()
            .filter(|cmd| cmd.method == "Target.closeTarget")
            .filter_map(|cmd| cmd.params.get("targetId").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }
}

/// Real Chromium browser backed by pinned `chrome_for_testing_debugged`,
/// bridging `$/borrow_command` JSON-RPC relay frames to Chrome's loopback
/// browser WebSocket while recording every method sent (`F12`).
#[derive(Clone)]
struct RealChromeBrowser {
    state: Arc<Mutex<RealChromeState>>,
}

struct RealChromeState {
    ws: WebSocketStream<TcpStream>,
    seen_methods: Vec<String>,
    next_setup_id: u64,
}

impl RealChromeBrowser {
    async fn connect(ws_url: &str) -> Self {
        let parsed = Url::parse(ws_url).expect("valid Chrome WS URL");
        let host = parsed.host_str().expect("Chrome WS host");
        let port = parsed.port_or_known_default().unwrap_or(80);
        let stream = TcpStream::connect((host, port))
            .await
            .expect("connect to Chrome WS");
        let (ws, _) = tokio_tungstenite::client_async(ws_url, stream)
            .await
            .expect("Chrome WS handshake");
        Self {
            state: Arc::new(Mutex::new(RealChromeState {
                ws,
                seen_methods: Vec::new(),
                next_setup_id: 100_000,
            })),
        }
    }

    async fn send_setup(&self, method: &str, params: Value) -> Value {
        self.send_setup_on(None, method, params).await
    }

    async fn send_setup_on(&self, session_id: Option<&str>, method: &str, params: Value) -> Value {
        let mut state = self.state.lock().await;
        let id = state.next_setup_id;
        state.next_setup_id += 1;
        let mut req = json!({ "id": id, "method": method, "params": params });
        if let Some(session_id) = session_id {
            req["sessionId"] = json!(session_id);
        }
        state
            .ws
            .send(Message::Text(req.to_string().into()))
            .await
            .expect("send setup CDP command");
        loop {
            let msg = state
                .ws
                .next()
                .await
                .expect("Chrome WS open")
                .expect("Chrome WS frame");
            if let Message::Text(text) = msg {
                let parsed: Value = serde_json::from_str(&text).expect("Chrome CDP JSON");
                if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                    return parsed;
                }
            }
        }
    }

    /// Deterministically waits until `expression` evaluates to `true` on
    /// `target_id` (using a temporary flat CDP session that is detached before
    /// returning), avoiding blind wall-clock sleeps.
    async fn wait_for_eval_true(&self, target_id: &str, expression: &str) {
        let attached = self
            .send_setup(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await;
        let session_id = attached["result"]["sessionId"]
            .as_str()
            .expect("setup attach sessionId")
            .to_owned();
        let _ = self
            .send_setup_on(Some(&session_id), "Page.enable", json!({}))
            .await;
        loop {
            let eval = self
                .send_setup_on(
                    Some(&session_id),
                    "Runtime.evaluate",
                    json!({
                        "expression": expression,
                        "awaitPromise": true,
                        "returnByValue": true,
                    }),
                )
                .await;
            if eval["result"]["result"]["value"] == json!(true) {
                break;
            }
            let mut state = self.state.lock().await;
            let _ = state.ws.next().await.expect("Chrome WS open");
        }
        let _ = self
            .send_setup(
                "Target.detachFromTarget",
                json!({ "sessionId": session_id }),
            )
            .await;
    }

    async fn handle_command(&self, raw: &str) -> String {
        let cmd: Value = serde_json::from_str(raw).expect("CDP command is JSON");
        let id = cmd["id"].as_u64().expect("CDP command carries id");
        let method = cmd["method"].as_str().expect("CDP command names method");
        let mut state = self.state.lock().await;
        state.seen_methods.push(method.to_owned());
        state
            .ws
            .send(Message::Text(raw.to_owned().into()))
            .await
            .expect("forward CDP command to Chrome");
        loop {
            let msg = state
                .ws
                .next()
                .await
                .expect("Chrome WS open")
                .expect("Chrome WS frame");
            if let Message::Text(text) = msg {
                let parsed: Value = serde_json::from_str(&text).expect("Chrome CDP JSON");
                if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                    return text.to_string();
                }
            }
        }
    }

    async fn seen_methods(&self) -> Vec<String> {
        self.state.lock().await.seen_methods.clone()
    }
}

#[derive(Clone)]
enum CrawlerBrowser {
    Fake(FakeCrawlerBrowser),
    Real(RealChromeBrowser),
}

impl From<FakeCrawlerBrowser> for CrawlerBrowser {
    fn from(browser: FakeCrawlerBrowser) -> Self {
        Self::Fake(browser)
    }
}

impl From<RealChromeBrowser> for CrawlerBrowser {
    fn from(browser: RealChromeBrowser) -> Self {
        Self::Real(browser)
    }
}

impl CrawlerBrowser {
    async fn handle_command(&self, raw: &str) -> String {
        match self {
            Self::Fake(b) => b.handle_command(raw).await,
            Self::Real(b) => b.handle_command(raw).await,
        }
    }
}

/// Multiplexing JSON-RPC client for testing `run.borrow()` alongside ordinary
/// Collie RPC calls on the same connection.
struct BorrowRpcClient {
    reader: BufReader<ConnectionReader>,
    writer: ConnectionWriter,
    next_id: u64,
    relays: BTreeMap<u64, CrawlerBrowser>,
    buffered_notifications: VecDeque<Value>,
    buffered_replies: BTreeMap<u64, Value>,
    auto_credit: bool,
}

impl BorrowRpcClient {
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
            relays: BTreeMap::new(),
            buffered_notifications: VecDeque::new(),
            buffered_replies: BTreeMap::new(),
            auto_credit: true,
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

    async fn send_json(&mut self, msg: &Value) {
        let line = serde_json::to_string(msg).unwrap();
        self.writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }

    async fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        id
    }

    async fn grant_credits(&mut self, id: u64, credits: u32) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/credit",
            "params": { "id": id, "credits": credits },
        }))
        .await;
    }

    async fn send_borrow_frame(&mut self, id: u64, frame: &str) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/borrow_frame",
            "params": { "id": id, "frame": frame },
        }))
        .await;
    }

    async fn send_borrow_end(&mut self, id: u64) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/borrow_frame",
            "params": { "id": id, "end": true },
        }))
        .await;
    }

    async fn cancel(&mut self, id: u64) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": { "id": id },
        }))
        .await;
    }

    /// Reads one message from the wire, servicing any active `$/borrow_command`
    /// relay frames transparently when `auto_credit` is enabled.
    async fn pump_one(&mut self) -> Value {
        let mut buf = String::new();
        loop {
            buf.clear();
            let n = self.reader.read_line(&mut buf).await.unwrap();
            assert!(n > 0, "connection closed unexpectedly");
            let msg: Value = serde_json::from_str(&buf).unwrap();
            if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command") {
                let id = msg["params"]["id"].as_u64().unwrap();
                let frame = msg["params"]["frame"].as_str().unwrap().to_owned();
                if let Some(browser) = self.relays.get(&id).cloned() {
                    let reply = browser.handle_command(&frame).await;
                    self.send_borrow_frame(id, &reply).await;
                    if self.auto_credit {
                        self.grant_credits(id, 1).await;
                    }
                    continue;
                }
            }
            return msg;
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        self.wait_reply(id).await
    }

    async fn wait_reply(&mut self, id: u64) -> Value {
        if let Some(reply) = self.buffered_replies.remove(&id) {
            return reply;
        }
        loop {
            let msg = self.pump_one().await;
            if let Some(reply_id) = msg.get("id").and_then(Value::as_u64) {
                if reply_id == id {
                    return msg;
                }
                self.buffered_replies.insert(reply_id, msg);
            } else {
                self.buffered_notifications.push_back(msg);
            }
        }
    }

    /// Starts `run.borrow`, grants initial credits, relays CDP frames until
    /// `$/borrow_ready` arrives, and returns `(call_id, ready_params)`.
    async fn start_borrow(
        &mut self,
        params: Value,
        browser: impl Into<CrawlerBrowser>,
    ) -> (u64, Value) {
        let id = self.send_request("run.borrow", params).await;
        self.relays.insert(id, browser.into());
        self.grant_credits(id, 64).await;
        loop {
            if let Some(pos) = self.buffered_notifications.iter().position(|n| {
                n.get("method").and_then(Value::as_str) == Some("$/borrow_ready")
                    && n["params"]["id"].as_u64() == Some(id)
            }) {
                let msg = self.buffered_notifications.remove(pos).unwrap();
                return (id, msg["params"].clone());
            }
            let msg = self.pump_one().await;
            if msg.get("method").and_then(Value::as_str) == Some("$/borrow_ready")
                && msg["params"]["id"].as_u64() == Some(id)
            {
                return (id, msg["params"].clone());
            }
            if let Some(reply_id) = msg.get("id").and_then(Value::as_u64) {
                assert!(
                    reply_id != id,
                    "run.borrow returned before $/borrow_ready: {msg}"
                );
                self.buffered_replies.insert(reply_id, msg);
            } else {
                self.buffered_notifications.push_back(msg);
            }
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
    }
}

fn provenance_entries(home: &Path, run_id: &str) -> Vec<Value> {
    let path = HomeLayout::of(home).run_trace(run_id, RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

/// Covers: `story:5-70`, `error:secret_input_refused`, `error:session_not_savable`
#[test]
fn run_borrow_maps_contexts_to_sessions_acts_on_page_unguarded_and_refuses_secrets_and_save() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let profile_dir = env.home().join("borrow-chrome-profile");
    std::fs::create_dir_all(&profile_dir).expect("borrow profile dir");
    let debugged = chrome_for_testing_debugged(&env, &cache, &profile_dir, &[] as &[&str])
        .expect("debugged Chrome for Testing starts");
    let chrome_url = debugged.url.clone();
    let eng = engine(Metrics::none(), Launcher::Executable);

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;

            let started = client
                .call(
                    "run.start",
                    json!({
                        "run_id": RUN,
                        "settings": {
                            "secrets.placeholders": {
                                "account_password": {
                                    "reference": "env:BORROW_TEST_SECRET",
                                    "domains": ["*"],
                                }
                            }
                        }
                    }),
                )
                .await;
            assert!(
                started.get("result").is_some(),
                "run.start failed: {started}"
            );

            let browser = RealChromeBrowser::connect(&chrome_url).await;
            let t1 = browser
                .send_setup("Target.createTarget", json!({ "url": BORROW_PAGE_URL }))
                .await;
            let target_a1 = t1["result"]["targetId"].as_str().unwrap().to_owned();
            let t1_info = browser
                .send_setup("Target.getTargetInfo", json!({ "targetId": target_a1 }))
                .await;
            let default_ctx = t1_info["result"]["targetInfo"]["browserContextId"]
                .as_str()
                .unwrap()
                .to_owned();

            let t2 = browser
                .send_setup("Target.createTarget", json!({ "url": BORROW_PAGE_URL }))
                .await;
            let target_a2 = t2["result"]["targetId"].as_str().unwrap().to_owned();

            let inc = browser
                .send_setup("Target.createBrowserContext", json!({}))
                .await;
            let incognito_ctx = inc["result"]["browserContextId"]
                .as_str()
                .unwrap()
                .to_owned();
            let t3 = browser
                .send_setup(
                    "Target.createTarget",
                    json!({
                        "url": BORROW_PAGE_URL,
                        "browserContextId": incognito_ctx,
                    }),
                )
                .await;
            let incognito_target = t3["result"]["targetId"].as_str().unwrap().to_owned();

            // Borrow page in default context.
            let (borrow_a1, ready_a1) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "browser": "chromium",
                        "target_id": target_a1,
                    }),
                    browser.clone(),
                )
                .await;
            let session_a = ready_a1["session_id"].as_str().unwrap().to_owned();
            let page_a1 = ready_a1["page_id"].as_str().unwrap().to_owned();
            assert_eq!(ready_a1["browser_context_id"], json!(default_ctx));

            // Borrowing a second page in the same context joins the same Session.
            let (borrow_a2, ready_a2) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "target_id": target_a2,
                    }),
                    browser.clone(),
                )
                .await;
            assert_eq!(ready_a2["session_id"], json!(session_a));
            assert_ne!(ready_a2["page_id"], json!(page_a1));

            // Borrowing a page in a different context becomes a distinct Session of the Run.
            let (incognito_borrow, incognito_ready) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "target_id": incognito_target,
                    }),
                    browser.clone(),
                )
                .await;
            let session_b = incognito_ready["session_id"].as_str().unwrap().to_owned();
            assert_ne!(session_b, session_a);
            assert_eq!(incognito_ready["browser_context_id"], json!(incognito_ctx));

            // Collie's calls act on the borrowed page and results are marked unguarded.
            let formats = client
                .call(
                    "page.formats",
                    json!({
                        "page_id": page_a1,
                        "formats": { "html": true },
                    }),
                )
                .await;
            assert!(
                formats.get("result").is_some(),
                "page.formats on borrowed page failed: {formats}"
            );

            // The client's own CDP commands on the same browser keep working.
            let client_own = browser
                .handle_command(r#"{"id":999,"method":"Browser.getVersion","params":{}}"#)
                .await;
            assert!(client_own.contains("Chrome/"));

            // Secret placeholder on a borrowed page raises secret_input_refused.
            let secret_fill = client
                .call(
                    "locator.fill",
                    json!({
                        "locator": { "page_id": page_a1, "selector": "#password" },
                        "value": "",
                        "secret": "account_password",
                    }),
                )
                .await;
            assert_eq!(
                secret_fill["error"]["data"]["code"],
                json!("secret_input_refused"),
                "expected secret_input_refused on borrowed page: {secret_fill}"
            );

            // session.save_identity on a borrowed Session raises session_not_savable.
            let save = client
                .call(
                    "session.save_identity",
                    json!({
                        "session_id": session_a,
                        "name": "borrowed-login",
                    }),
                )
                .await;
            assert_eq!(
                save["error"]["data"]["code"],
                json!("session_not_savable"),
                "expected session_not_savable on borrowed session: {save}"
            );

            // Cancelling the first borrow in a shared context must NOT break the
            // sibling borrow in that same context (D36).
            client.cancel(borrow_a1).await;
            let ended_a1 = client.wait_reply(borrow_a1).await;
            assert!(
                ended_a1["error"]["data"]["code"] == json!("call_cancelled")
                    || ended_a1["result"]["reason"] == json!("cancelled"),
                "expected $/cancel to end run.borrow cleanly: {ended_a1}"
            );

            let page_a2 = ready_a2["page_id"].as_str().unwrap().to_owned();
            let formats_a2 = client
                .call(
                    "page.formats",
                    json!({
                        "page_id": page_a2,
                        "formats": { "html": true },
                    }),
                )
                .await;
            assert!(
                formats_a2.get("result").is_some(),
                "sibling borrowed page must remain usable after first borrow stops: {formats_a2}"
            );
            let cookies_a = client
                .call("session.cookies", json!({ "session_id": session_a }))
                .await;
            assert!(
                cookies_a.get("result").is_some(),
                "shared Session must remain usable after first borrow $/cancel: {cookies_a}"
            );

            // Borrow a third tab in the same real-Chrome context, then close
            // tab a2 from the crawler's side (Target.closeTarget + end:true):
            // tab a3 and shared Session must survive on live Chrome (#1329 R2).
            let t_a3 = browser
                .send_setup("Target.createTarget", json!({ "url": BORROW_PAGE_URL }))
                .await;
            let target_a3 = t_a3["result"]["targetId"].as_str().unwrap().to_owned();
            let (borrow_a3, ready_a3) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "target_id": target_a3,
                    }),
                    browser.clone(),
                )
                .await;
            assert_eq!(ready_a3["session_id"], json!(session_a));
            let page_a3 = ready_a3["page_id"].as_str().unwrap().to_owned();

            let _ = browser
                .send_setup("Target.closeTarget", json!({ "targetId": target_a2 }))
                .await;
            client.send_borrow_end(borrow_a2).await;
            let ended_a2 = client.wait_reply(borrow_a2).await;
            assert_eq!(ended_a2["result"]["reason"], json!("browser_closed"));

            let formats_a3 = client
                .call(
                    "page.formats",
                    json!({
                        "page_id": page_a3,
                        "formats": { "html": true },
                    }),
                )
                .await;
            assert!(
                formats_a3.get("result").is_some(),
                "sibling borrowed page_a3 must survive real-Chrome crawler close of page_a2: {formats_a3}"
            );
            let cookies_a3 = client
                .call("session.cookies", json!({ "session_id": session_a }))
                .await;
            assert!(
                cookies_a3.get("result").is_some(),
                "shared Session must survive real-Chrome crawler close of page_a2: {cookies_a3}"
            );

            // Cancel remaining borrows cleanly; closing the Run never sends Browser.close.
            client.cancel(borrow_a3).await;
            client.cancel(incognito_borrow).await;

            let finished = client.call("run.finish", json!({ "run_id": RUN })).await;
            assert!(
                finished.get("result").is_some(),
                "run.finish failed: {finished}"
            );

            // Provenance marks borrowed results as unguarded.
            let prov = provenance_entries(env.home(), RUN);
            assert!(
                prov.iter()
                    .any(|entry| entry.get("unguarded") == Some(&json!(true))),
                "expected unguarded provenance entry, got: {prov:?}"
            );

            let seen = browser.seen_methods().await;
            assert!(
                !seen.iter().any(|m| m == "Browser.close"),
                "Collie must never close a borrowed browser: {seen:?}"
            );
            assert!(
                !seen.iter().any(|m| m == "Target.closeTarget"),
                "Collie must never close a borrowed page target: {seen:?}"
            );

            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(env.home())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver,);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    let _ = debugged.process.stop();
}

/// Covers: `story:5-70`
#[test]
fn run_borrow_ends_on_crawler_page_close_and_browser_retire_and_never_closes_on_run_end() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;

            let started = client
                .call(
                    "run.start",
                    json!({
                        "run_id": RUN,
                        "settings": {
                            "secrets.placeholders": {
                                "account_password": {
                                    "reference": "env:BORROW_TEST_SECRET",
                                    "domains": ["*"],
                                }
                            }
                        }
                    }),
                )
                .await;
            assert!(started.get("result").is_some());

            let browser = FakeCrawlerBrowser::new(2, 0);
            let target_1 = browser.target(0).await;
            let target_2 = browser.target(1).await;
            let (borrow_1, ready_1) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "target_id": target_1,
                    }),
                    browser.clone(),
                )
                .await;
            let page_1 = ready_1["page_id"].as_str().unwrap().to_owned();

            // Crawler closes target_1 -> CDP emits Target.detachedFromTarget -> Collie Page reports closed.
            let sid_1 = browser.session_for_target(&target_1).await.unwrap();
            let detach_event = json!({
                "method": "Target.detachedFromTarget",
                "params": { "sessionId": sid_1, "targetId": target_1 },
            })
            .to_string();
            client.send_borrow_frame(borrow_1, &detach_event).await;
            tokio::time::sleep(Duration::from_millis(50)).await;
            let after_page_close = client
                .call(
                    "page.formats",
                    json!({ "page_id": page_1, "formats": { "html": true } }),
                )
                .await;
            assert_eq!(
                after_page_close["error"]["data"]["code"],
                json!("closed"),
                "expected closed after crawler closed page: {after_page_close}"
            );

            // Crawler retires its browser (end: true) -> borrow ends cleanly.
            client.send_borrow_end(borrow_1).await;
            let ended = client.wait_reply(borrow_1).await;
            assert_eq!(ended["result"]["reason"], json!("browser_closed"));

            // Second borrow active when Run closes -> Run end stops borrow without Browser.close.
            let (borrow_2, _ready_2) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "target_id": target_2,
                    }),
                    browser.clone(),
                )
                .await;
            let finished = client.call("run.finish", json!({ "run_id": RUN })).await;
            assert!(finished.get("result").is_some());
            let ended_2 = client.wait_reply(borrow_2).await;
            assert_eq!(ended_2["result"]["reason"], json!("run_ended"));

            let seen = browser.seen_methods().await;
            assert!(
                !seen.iter().any(|m| m == "Browser.close"),
                "Run end must never close the borrowed browser: {seen:?}"
            );

            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver,);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Covers: `story:5-70`, `error:borrow_requires_cdp`
#[test]
fn run_borrow_refuses_firefox_and_webkit_and_holds_stream_without_credits() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;

            let started = client
                .call(
                    "run.start",
                    json!({
                        "run_id": RUN,
                        "settings": {
                            "secrets.placeholders": {
                                "account_password": {
                                    "reference": "env:BORROW_TEST_SECRET",
                                    "domains": ["*"],
                                }
                            }
                        }
                    }),
                )
                .await;
            assert!(started.get("result").is_some());

            for non_cdp in ["firefox", "webkit"] {
                let err = client
                    .call(
                        "run.borrow",
                        json!({
                            "run_id": RUN,
                            "browser": non_cdp,
                        }),
                    )
                    .await;
                assert_eq!(
                    err["error"]["data"]["code"],
                    json!("borrow_requires_cdp"),
                    "expected borrow_requires_cdp for {non_cdp}: {err}"
                );
                assert_eq!(err["error"]["data"]["browser"], json!(non_cdp));
            }

            // Credits backpressure: with 0 credits granted by client, engine holds
            // outgoing $/borrow_command frames until a credit arrives.
            client.auto_credit = false;
            let borrow_id = client
                .send_request(
                    "run.borrow",
                    json!({
                        "run_id": RUN,
                        "browser": "chromium",
                    }),
                )
                .await;

            // The engine sends its initial $/credit grant to the client, but MUST
            // NOT send $/borrow_command before the client grants at least 1 credit.
            let mut saw_command_before_credit = false;
            let mut buf = String::new();
            while let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(80), client.reader.read_line(&mut buf))
                    .await
            {
                assert!(n > 0);
                let msg: Value = serde_json::from_str(&buf).unwrap();
                buf.clear();
                if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command") {
                    saw_command_before_credit = true;
                }
            }
            assert!(
                !saw_command_before_credit,
                "outgoing $/borrow_command must wait for client $/credit"
            );

            // Grant 1 credit -> exactly 1 $/borrow_command (Browser.getVersion) arrives.
            client.grant_credits(borrow_id, 1).await;
            let mut got_command = false;
            while let Ok(Ok(n)) = tokio::time::timeout(
                Duration::from_millis(200),
                client.reader.read_line(&mut buf),
            )
            .await
            {
                assert!(n > 0);
                let msg: Value = serde_json::from_str(&buf).unwrap();
                buf.clear();
                if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command") {
                    let frame: Value =
                        serde_json::from_str(msg["params"]["frame"].as_str().unwrap()).unwrap();
                    assert_eq!(frame["method"], json!("Browser.getVersion"));
                    got_command = true;
                    break;
                }
            }
            assert!(
                got_command,
                "granting 1 credit must release the held $/borrow_command"
            );

            client.cancel(borrow_id).await;
            let _ = client.wait_reply(borrow_id).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver,);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// On a Borrowed pre-loaded page whose scripts ran before Goodfetch attached
/// (`early === false`), an intercepted gesture fails closed with a
/// non-retryable `deadline_exceeded` carrying `observed` and never retries
/// automatically (#4783).
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:locator.click`, `error:deadline_exceeded`
#[test]
fn borrowed_preloaded_page_fails_closed_without_retry_on_interception() {
    let env = TestEnv::new();
    let cache = browser_cache(&env).expect("Chrome for Testing is installed");
    let profile_dir = env.home().join("borrow-preloaded-profile");
    std::fs::create_dir_all(&profile_dir).expect("borrow profile dir");
    let debugged = chrome_for_testing_debugged(&env, &cache, &profile_dir, &[] as &[&str])
        .expect("debugged Chrome for Testing starts");
    let chrome_url = debugged.url.clone();
    let eng = engine(Metrics::none(), Launcher::Executable);

    // The overlay's 500 ms and the action's 2.5 s timeout are margin for
    // loaded hosted macOS runners.
    let preloaded_url = "data:text/html,%3C!doctype%20html%3E%3Cbody%3E%3Cbutton%20id%3D%22btn%22%20style%3D%22position%3Afixed%3Bleft%3A40px%3Btop%3A40px%3Bwidth%3A160px%3Bheight%3A48px%22%3ESave%3C%2Fbutton%3E%3Cscript%3Ewindow.earlyDowns%3D0%3Bwindow.addEventListener(%27pointerdown%27%2C()%3D%3E%7Bwindow.earlyDowns%2B%3D1%3B%7D%2Ctrue)%3Bdocument.getElementById(%27btn%27).addEventListener(%27pointerover%27%2C()%3D%3E%7Bconst%20c%3Ddocument.createElement(%27div%27)%3Bc.style%3D%27position%3Afixed%3Bleft%3A0%3Btop%3A0%3Bwidth%3A300px%3Bheight%3A200px%3Bz-index%3A9999%27%3Bdocument.body.appendChild(c)%3BsetTimeout(()%3D%3Ec.remove()%2C500)%3B%7D%2C%7Bonce%3Atrue%7D)%3B%3C%2Fscript%3E%3C%2Fbody%3E";

    live_runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client
                .call(
                    "run.start",
                    json!({
                        "run_id": RUN,
                        "settings": { "timeout.action": 2_500 },
                    }),
                )
                .await;
            assert!(started.get("result").is_some(), "{started}");

            let browser = RealChromeBrowser::connect(&chrome_url).await;
            let created = browser
                .send_setup("Target.createTarget", json!({ "url": preloaded_url }))
                .await;
            let target_id = created["result"]["targetId"].as_str().unwrap().to_owned();
            // Deterministically wait for the pre-loaded page to finish parsing
            // and register its earlier capture listener before Goodfetch
            // borrows it.
            browser
                .wait_for_eval_true(
                    &target_id,
                    "(() => {
                        if (location.protocol !== 'data:') return false;
                        if (document.readyState === 'complete' && window.earlyDowns !== undefined) return true;
                        return new Promise((resolve) => {
                            window.addEventListener('load', () => resolve(window.earlyDowns !== undefined), { once: true });
                        });
                    })()",
                )
                .await;

            let (borrow_id, ready) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "browser": "chromium",
                        "target_id": target_id,
                    }),
                    browser.clone(),
                )
                .await;
            let page_id = ready["page_id"].as_str().unwrap().to_owned();

            let clicked = client
                .call(
                    "locator.click",
                    json!({ "locator": { "page_id": page_id, "selector": "#btn" } }),
                )
                .await;
            let downs = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_id, "function": "() => window.earlyDowns" }),
                )
                .await;
            assert_eq!(
                (
                    clicked["error"]["data"]["code"].as_str(),
                    clicked["error"]["data"]["retryable"].as_bool(),
                    clicked["error"]["data"]["observed"].is_string(),
                ),
                (Some("deadline_exceeded"), Some(false), true),
                "pre-loaded borrowed page must fail closed without retrying: {clicked} {downs}"
            );
            assert!(
                downs["result"]["value"].as_u64().unwrap_or(99) <= 1,
                "must never replay after possible earlier-listener delivery: {downs}"
            );

            client.cancel(borrow_id).await;
            let _ = client.wait_reply(borrow_id).await;

            // Also verify an already-live `about:blank` page with zero `<script>`
            // elements and an earlier capture listener (e.g. installed by an
            // opener before attach) fails closed (`early = false`) without
            // retrying (#4783).
            let blank_created = browser
                .send_setup("Target.createTarget", json!({ "url": "about:blank" }))
                .await;
            let blank_target_id = blank_created["result"]["targetId"]
                .as_str()
                .unwrap()
                .to_owned();
            browser
                .wait_for_eval_true(
                    &blank_target_id,
                    "(() => {
                        if (!document.body) return false;
                        document.body.innerHTML = '<button id=\"btn\" style=\"position:fixed;left:40px;top:40px;width:160px;height:48px\">Save</button>';
                        window.earlyDowns = 0;
                        window.addEventListener('pointerdown', () => { window.earlyDowns += 1; }, true);
                        document.getElementById('btn').addEventListener('pointerover', () => {
                            const c = document.createElement('div');
                            c.style = 'position:fixed;left:0;top:0;width:300px;height:200px;z-index:9999';
                            document.body.appendChild(c);
                            setTimeout(() => c.remove(), 500);
                        }, { once: true });
                        return document.scripts.length === 0 && location.href === 'about:blank';
                    })()",
                )
                .await;
            let (blank_borrow_id, blank_ready) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "browser": "chromium",
                        "target_id": blank_target_id,
                    }),
                    browser.clone(),
                )
                .await;
            let blank_page_id = blank_ready["page_id"].as_str().unwrap().to_owned();
            let blank_clicked = client
                .call(
                    "locator.click",
                    json!({ "locator": { "page_id": blank_page_id, "selector": "#btn" } }),
                )
                .await;
            let blank_downs = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": blank_page_id, "function": "() => window.earlyDowns" }),
                )
                .await;
            assert_eq!(
                (
                    blank_clicked["error"]["data"]["code"].as_str(),
                    blank_clicked["error"]["data"]["retryable"].as_bool(),
                    blank_clicked["error"]["data"]["observed"].is_string(),
                ),
                (Some("deadline_exceeded"), Some(false), true),
                "already-live about:blank with zero scripts must fail closed without retrying: {blank_clicked} {blank_downs}"
            );
            assert!(
                blank_downs["result"]["value"].as_u64().unwrap_or(99) <= 1,
                "must never replay on about:blank after possible opener-listener delivery: {blank_downs}"
            );

            client.cancel(blank_borrow_id).await;
            let _ = client.wait_reply(blank_borrow_id).await;
            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(env.home())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
    let _ = debugged.process.stop();
}

/// Covers: `story:5-70`, `operation:run.borrow`, `error:browser_borrowed`
#[test]
fn run_borrow_refuses_a_second_run_on_the_same_browser_with_browser_borrowed() {
    const SECOND_RUN: &str = "run_borrow_second";
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;

            for run_id in [RUN, SECOND_RUN] {
                let started = client.call("run.start", json!({ "run_id": run_id })).await;
                assert!(
                    started.get("result").is_some(),
                    "run.start {run_id} failed: {started}"
                );
            }

            let browser = FakeCrawlerBrowser::new(1, 1);
            let default_target = browser.target(0).await;
            let incognito_target = browser.target(1).await;

            let (borrow_1, ready_1) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "target_id": default_target,
                    }),
                    browser.clone(),
                )
                .await;
            let session_1 = ready_1["session_id"].as_str().unwrap().to_owned();

            // A second Run attempting to borrow a page or the browser itself on
            // the same Chromium instance fails with `browser_borrowed`.
            for params in [
                json!({ "run_id": SECOND_RUN, "target_id": incognito_target }),
                json!({ "run_id": SECOND_RUN }),
            ] {
                let id = client.send_request("run.borrow", params).await;
                client.relays.insert(id, browser.clone().into());
                client.grant_credits(id, 64).await;
                let reply = tokio::time::timeout(Duration::from_secs(5), client.wait_reply(id))
                    .await
                    .expect("expected immediate browser_borrowed refusal, not an active borrow");
                assert_eq!(
                    reply["error"]["data"]["code"],
                    json!("browser_borrowed"),
                    "expected browser_borrowed for second Run: {reply}"
                );
                assert_eq!(reply["error"]["data"]["source"], json!("client_browser"));
            }

            // The owning Run can still borrow another browser context on the
            // same browser as a second Session of that Run.
            let (borrow_2, ready_2) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "target_id": incognito_target,
                    }),
                    browser.clone(),
                )
                .await;
            assert_ne!(ready_2["session_id"], json!(session_1));

            // Ending only one of the owning Run's two borrows still keeps the
            // browser claimed by the owning Run.
            client.cancel(borrow_1).await;
            let _ = client.wait_reply(borrow_1).await;
            let still_borrowed_id = client
                .send_request("run.borrow", json!({ "run_id": SECOND_RUN }))
                .await;
            client
                .relays
                .insert(still_borrowed_id, browser.clone().into());
            client.grant_credits(still_borrowed_id, 64).await;
            let still_borrowed =
                tokio::time::timeout(Duration::from_secs(5), client.wait_reply(still_borrowed_id))
                    .await
                    .expect("expected immediate browser_borrowed refusal while Run 1 holds borrow");
            assert_eq!(
                still_borrowed["error"]["data"]["code"],
                json!("browser_borrowed"),
                "expected browser_borrowed while Run 1 still holds one borrow: {still_borrowed}"
            );

            // Once the owning Run ends its last borrow, the second Run can
            // borrow the same browser cleanly.
            client.cancel(borrow_2).await;
            let _ = client.wait_reply(borrow_2).await;

            let (second_borrow, second_ready) = client
                .start_borrow(
                    json!({
                        "run_id": SECOND_RUN,
                        "target_id": default_target,
                    }),
                    browser.clone(),
                )
                .await;
            assert!(second_ready["session_id"].is_string());
            assert!(second_ready["page_id"].is_string());

            client.cancel(second_borrow).await;
            let _ = client.wait_reply(second_borrow).await;
            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            let _ = client
                .call("run.finish", json!({ "run_id": SECOND_RUN }))
                .await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R1 blocker 5: in a 2-page borrowed context sharing one
/// Session, ending borrow 1 must make `SessionDriver::browser_lost()` report
/// `true` for the stopped relay so `SeatShared::seated_in` re-seats onto the
/// live sibling relay instead of failing `session.new_page` / `session.cookies`
/// with `page_crashed`.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:session.new_page`, `operation:session.cookies`
#[test]
fn closing_first_borrowed_page_reseats_shared_session_onto_live_sibling_relay() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some(), "{started}");

            // Two tabs in the same default browser context.
            let browser = FakeCrawlerBrowser::new(2, 0);
            let target_1 = browser.target(0).await;
            let target_2 = browser.target(1).await;

            let (borrow_1, ready_1) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_id = ready_1["session_id"].as_str().unwrap().to_owned();

            let (borrow_2, ready_2) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_2 }),
                    browser.clone(),
                )
                .await;
            assert_eq!(ready_2["session_id"], json!(session_id));

            // Close borrow 1 so the Session's initial relayed BorrowedBrowser stops.
            client.cancel(borrow_1).await;
            let ended_1 = client.wait_reply(borrow_1).await;
            assert!(
                ended_1.get("result").is_some()
                    || ended_1["error"]["data"]["code"] == json!("call_cancelled"),
                "expected BorrowEnded or call_cancelled on cancel: {ended_1}"
            );

            // Session operations must re-seat onto borrow 2's live relay rather
            // than hitting the stopped borrow 1 relay with `page_crashed`.
            let cookies = client
                .call("session.cookies", json!({ "session_id": session_id }))
                .await;
            assert!(
                cookies.get("result").is_some(),
                "session.cookies must succeed via live sibling relay: {cookies}"
            );

            let new_page = client
                .call("session.new_page", json!({ "session_id": session_id }))
                .await;
            assert!(
                new_page.get("result").is_some(),
                "session.new_page must succeed via live sibling relay: {new_page}"
            );

            client.cancel(borrow_2).await;
            let _ = client.wait_reply(borrow_2).await;
            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R1 blocker 6 & 7:
/// - `chromium-headless-shell` is accepted by `check_borrow_browser`;
/// - `setup_borrow` failing in `attach_relayed_page` after `open_relayed_session`
///   must unregister its dead `BorrowedBrowser` and release its browser claim;
/// - aborting a Run with an active borrow and immediately resuming the same
///   `run_id` + borrowing again must keep the resumed Run's claim intact so a
///   second Run is still refused with `browser_borrowed`.
///
/// Covers: `story:5-70`, `operation:run.borrow`, `error:browser_borrowed`
#[test]
fn setup_borrow_error_cleans_up_and_abort_resume_preserves_unique_claim() {
    const SECOND_RUN: &str = "run_borrow_after_resume_other";
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            for run_id in [RUN, SECOND_RUN] {
                let started = client.call("run.start", json!({ "run_id": run_id })).await;
                assert!(started.get("result").is_some(), "{started}");
            }

            let browser = FakeCrawlerBrowser::new(1, 0);
            let target_1 = browser.target(0).await;

            // 1. First establish a healthy borrow with `chromium-headless-shell`
            //    to verify browser-name alignment with Python/TS.
            let (borrow_1, ready_1) = client
                .start_borrow(
                    json!({
                        "run_id": RUN,
                        "browser": "chromium-headless-shell",
                        "target_id": target_1,
                    }),
                    browser.clone(),
                )
                .await;
            let session_id = ready_1["session_id"].as_str().unwrap().to_owned();

            // 2. Start a second borrow in the SAME context with a nonexistent
            //    target_id so `open_relayed_session` succeeds and registers a
            //    second `BorrowedBrowser` on the Seat, then `attach_relayed_page`
            //    fails. The failed setup must unregister its dead browser and
            //    release its claim.
            let bad_id = client
                .send_request(
                    "run.borrow",
                    json!({
                        "run_id": RUN,
                        "browser": "chromium-headless-shell",
                        "browser_context_id": ready_1["browser_context_id"],
                        "target_id": "nonexistent-target-id",
                    }),
                )
                .await;
            client.relays.insert(bad_id, browser.clone().into());
            client.grant_credits(bad_id, 64).await;
            let bad_reply =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(bad_id))
                    .await
                    .expect("failed setup_borrow must reply promptly");
            assert!(
                bad_reply.get("error").is_some(),
                "expected attach error for nonexistent target: {bad_reply}"
            );

            // End the healthy borrow 1: if the failed borrow leaked its claim or
            // its dead BorrowedBrowser in Seat::relayed_browsers, SECOND_RUN
            // would still be refused with `browser_borrowed` or re-seating would
            // see the leaked entry.
            client.cancel(borrow_1).await;
            let _ = client.wait_reply(borrow_1).await;

            // Session's relayed browser is now gone, and the claim count is 0,
            // so SECOND_RUN can claim the browser cleanly.
            let (other_borrow, other_ready) = client
                .start_borrow(
                    json!({ "run_id": SECOND_RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            assert!(other_ready["session_id"].is_string());
            client.cancel(other_borrow).await;
            let _ = client.wait_reply(other_borrow).await;

            // 3. Re-borrow on RUN, abort RUN while borrow is active, immediately
            //    resume the SAME RUN ID and borrow again: the old borrow's
            //    teardown must never decrement the resumed Run's fresh claim.
            let (pre_abort_borrow, pre_abort_ready) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            assert_ne!(
                pre_abort_ready["session_id"].as_str(),
                Some(session_id.as_str())
            );

            let aborted = client.call("run.abort", json!({ "run_id": RUN })).await;
            assert!(
                aborted.get("result").is_some(),
                "run.abort failed: {aborted}"
            );
            let pre_abort_reply = client.wait_reply(pre_abort_borrow).await;
            assert!(
                pre_abort_reply.get("result").is_some(),
                "aborted borrow should resolve cleanly: {pre_abort_reply}"
            );

            // Immediately resume the same Run ID and open a fresh borrow.
            let resumed = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(resumed.get("result").is_some(), "resume failed: {resumed}");

            let (post_resume_borrow, _post_ready) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;

            // SECOND_RUN must still be refused with `browser_borrowed`.
            let conflict_id = client
                .send_request("run.borrow", json!({ "run_id": SECOND_RUN }))
                .await;
            client.relays.insert(conflict_id, browser.clone().into());
            client.grant_credits(conflict_id, 64).await;
            let conflict =
                tokio::time::timeout(Duration::from_secs(5), client.wait_reply(conflict_id))
                    .await
                    .expect("expected immediate browser_borrowed refusal after resume");
            assert_eq!(
                conflict["error"]["data"]["code"],
                json!("browser_borrowed"),
                "resumed Run's claim must remain active: {conflict}"
            );

            client.cancel(post_resume_borrow).await;
            let _ = client.wait_reply(post_resume_borrow).await;
            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            let _ = client
                .call("run.finish", json!({ "run_id": SECOND_RUN }))
                .await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R2 blocker 1 (crawler close path): in a multi-page
/// shared borrowed context with active page calls, closing the first page from
/// the crawler's side (`Target.detachedFromTarget` + `end: true`) and closing
/// a second sibling directly via `end: true` (`Lost::BrowserQuit`) must close
/// only those pages while keeping the remaining sibling page and shared Session
/// (`page.formats`, `session.cookies`, `session.new_page`) alive; closing the
/// final relay (`end: true`) must end the Session cleanly with no zombie left.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:page.evaluate`, `operation:session.cookies`, `operation:session.new_page`
#[test]
fn crawler_closing_borrowed_page_after_activity_keeps_sibling_alive_until_last_closes() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some(), "{started}");

            let browser = FakeCrawlerBrowser::new(3, 0);
            let target_1 = browser.target(0).await;
            let target_2 = browser.target(1).await;
            let target_3 = browser.target(2).await;

            let (borrow_1, ready_1) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_id = ready_1["session_id"].as_str().unwrap().to_owned();
            let page_1 = ready_1["page_id"].as_str().unwrap().to_owned();

            let (borrow_2, ready_2) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_2 }),
                    browser.clone(),
                )
                .await;
            assert_eq!(ready_2["session_id"], json!(session_id));
            let page_2 = ready_2["page_id"].as_str().unwrap().to_owned();

            let (borrow_3, ready_3) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_3 }),
                    browser.clone(),
                )
                .await;
            assert_eq!(ready_3["session_id"], json!(session_id));
            let page_3 = ready_3["page_id"].as_str().unwrap().to_owned();

            // Perform real activity on every borrowed page before any close.
            let eval_1 = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_1, "function": "() => 42" }),
                )
                .await;
            assert!(
                eval_1.get("result").is_some(),
                "initial page.evaluate on page_1 failed: {eval_1}"
            );
            let eval_2 = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_2, "function": "() => 42" }),
                )
                .await;
            assert!(
                eval_2.get("result").is_some(),
                "initial page.evaluate on page_2 failed: {eval_2}"
            );
            let eval_3 = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_3, "function": "() => 42" }),
                )
                .await;
            assert!(
                eval_3.get("result").is_some(),
                "initial page.evaluate on page_3 failed: {eval_3}"
            );

            // 1. Crawler closes page_1 via Target.detachedFromTarget + end:true.
            let sid_1 = browser.session_for_target(&target_1).await.unwrap();
            let detach_1 = json!({
                "method": "Target.detachedFromTarget",
                "params": { "sessionId": sid_1, "targetId": target_1 },
            })
            .to_string();
            client.send_borrow_frame(borrow_1, &detach_1).await;
            client.send_borrow_end(borrow_1).await;
            let ended_1 = client.wait_reply(borrow_1).await;
            assert_eq!(ended_1["result"]["reason"], json!("browser_closed"));

            let p1_after = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_1, "function": "() => 42" }),
                )
                .await;
            assert_eq!(
                p1_after["error"]["data"]["code"],
                json!("closed"),
                "closed borrowed page_1 must raise closed: {p1_after}"
            );

            // Sibling pages and shared Session must survive.
            let p2_after = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_2, "function": "() => 42" }),
                )
                .await;
            assert!(
                p2_after.get("result").is_some(),
                "sibling page_2 must survive crawler closing page_1: {p2_after}"
            );
            let cookies_1 = client
                .call("session.cookies", json!({ "session_id": session_id }))
                .await;
            assert!(
                cookies_1.get("result").is_some(),
                "session.cookies must survive crawler closing page_1: {cookies_1}"
            );
            let new_page_1 = client
                .call("session.new_page", json!({ "session_id": session_id }))
                .await;
            assert!(
                new_page_1.get("result").is_some(),
                "session.new_page must survive crawler closing page_1: {new_page_1}"
            );

            // 2. Crawler closes page_2's relay directly via end:true (no prior
            //    Target.detachedFromTarget), exercising Lost::BrowserQuit on
            //    both Sessions::browser_lost and Sessions::watch.
            client.send_borrow_end(borrow_2).await;
            let ended_2 = client.wait_reply(borrow_2).await;
            assert_eq!(ended_2["result"]["reason"], json!("browser_closed"));

            let p2_closed = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_2, "function": "() => 42" }),
                )
                .await;
            assert_eq!(
                p2_closed["error"]["data"]["code"],
                json!("closed"),
                "closed borrowed page_2 must raise closed: {p2_closed}"
            );

            // Final sibling page_3 and Session must still survive.
            let p3_after = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_3, "function": "() => 42" }),
                )
                .await;
            assert!(
                p3_after.get("result").is_some(),
                "sibling page_3 must survive borrow_2 ending via BrowserQuit: {p3_after}"
            );
            let cookies_2 = client
                .call("session.cookies", json!({ "session_id": session_id }))
                .await;
            assert!(
                cookies_2.get("result").is_some(),
                "session.cookies must survive borrow_2 ending: {cookies_2}"
            );

            // 3. Closing the last remaining relay (borrow_3) via end:true must
            //    end the Session cleanly (no zombie Session).
            client.send_borrow_end(borrow_3).await;
            let ended_3 = client.wait_reply(borrow_3).await;
            assert_eq!(ended_3["result"]["reason"], json!("browser_closed"));

            let session_after = client
                .call("session.cookies", json!({ "session_id": session_id }))
                .await;
            assert_eq!(
                session_after["error"]["data"]["code"],
                json!("closed"),
                "Session must end cleanly after final relay drops: {session_after}"
            );

            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R2 blocker 1 (`$/cancel` path): cancelling `borrow_1`
/// after page activity (so `mark_borrowed_page_closed` flushes provenance
/// asynchronously while the relay stops) must never misclassify intentional
/// `$/cancel` as `Lost::BrowserQuit` or kill the shared Session or sibling page.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:page.evaluate`, `operation:session.cookies`, `operation:session.new_page`
#[test]
fn cancelling_first_borrowed_page_after_activity_keeps_sibling_and_session_alive() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some(), "{started}");

            let browser = FakeCrawlerBrowser::new(2, 0);
            let target_1 = browser.target(0).await;
            let target_2 = browser.target(1).await;

            // Repeat across multiple rounds to exercise the cancel/teardown
            // ordering deterministically after provenance-generating activity.
            for round in 0..3 {
                let (borrow_1, ready_1) = client
                    .start_borrow(
                        json!({ "run_id": RUN, "target_id": target_1 }),
                        browser.clone(),
                    )
                    .await;
                let session_id = ready_1["session_id"].as_str().unwrap().to_owned();
                let page_1 = ready_1["page_id"].as_str().unwrap().to_owned();

                let (borrow_2, ready_2) = client
                    .start_borrow(
                        json!({ "run_id": RUN, "target_id": target_2 }),
                        browser.clone(),
                    )
                    .await;
                assert_eq!(ready_2["session_id"], json!(session_id));
                let page_2 = ready_2["page_id"].as_str().unwrap().to_owned();

                let eval_1 = client
                    .call(
                        "page.evaluate",
                        json!({ "page_id": page_1, "function": "() => 42" }),
                    )
                    .await;
                assert!(eval_1.get("result").is_some(), "round {round}: {eval_1}");
                let eval_2 = client
                    .call(
                        "page.evaluate",
                        json!({ "page_id": page_2, "function": "() => 42" }),
                    )
                    .await;
                assert!(eval_2.get("result").is_some(), "round {round}: {eval_2}");

                client.cancel(borrow_1).await;
                let ended_1 = client.wait_reply(borrow_1).await;
                assert!(
                    ended_1.get("result").is_some()
                        || ended_1["error"]["data"]["code"] == json!("call_cancelled"),
                    "round {round}: expected clean borrow_1 cancel: {ended_1}"
                );

                let p1_closed = client
                    .call(
                        "page.evaluate",
                        json!({ "page_id": page_1, "function": "() => 42" }),
                    )
                    .await;
                assert_eq!(
                    p1_closed["error"]["data"]["code"],
                    json!("closed"),
                    "round {round}: cancelled page_1 must report closed: {p1_closed}"
                );

                let p2_alive = client
                    .call(
                        "page.evaluate",
                        json!({ "page_id": page_2, "function": "() => 42" }),
                    )
                    .await;
                assert!(
                    p2_alive.get("result").is_some(),
                    "round {round}: sibling page_2 must survive $/cancel of borrow_1: {p2_alive}"
                );

                let cookies = client
                    .call("session.cookies", json!({ "session_id": session_id }))
                    .await;
                assert!(
                    cookies.get("result").is_some(),
                    "round {round}: session.cookies must survive $/cancel of borrow_1: {cookies}"
                );

                let new_page = client
                    .call("session.new_page", json!({ "session_id": session_id }))
                    .await;
                assert!(
                    new_page.get("result").is_some(),
                    "round {round}: session.new_page must survive $/cancel of borrow_1: {new_page}"
                );

                client.cancel(borrow_2).await;
                let _ = client.wait_reply(borrow_2).await;
            }

            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R2 hardening nit 2: cancelling `run.borrow` mid-setup
/// (after `resolve_context` / `open_relayed_session` started) must leave no
/// leaked `Opening` Session or stale browser claim, so a subsequent borrow on
/// the same context attaches and runs cleanly.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:page.evaluate`
#[test]
fn cancelling_run_borrow_during_setup_allows_clean_subsequent_borrow() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some(), "{started}");

            let browser = FakeCrawlerBrowser::new(1, 0);
            let target_1 = browser.target(0).await;

            // Start borrow_1 without registering it in `client.relays`, manually
            // answering CDP setup commands up to `Target.attachToTarget` so
            // `setup_borrow` is stalled right after `open_relayed_session`, then
            // cancel `borrow_1`.
            let borrow_1 = client
                .send_request(
                    "run.borrow",
                    json!({ "run_id": RUN, "target_id": target_1 }),
                )
                .await;
            client.grant_credits(borrow_1, 64).await;

            loop {
                let mut buf = String::new();
                let n = client.reader.read_line(&mut buf).await.unwrap();
                assert!(n > 0);
                let msg: Value = serde_json::from_str(&buf).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                    && msg["params"]["id"].as_u64() == Some(borrow_1)
                {
                    let frame = msg["params"]["frame"].as_str().unwrap();
                    let cmd: Value = serde_json::from_str(frame).unwrap();
                    if cmd["method"].as_str() == Some("Target.attachToTarget") {
                        // Stall here and cancel mid-setup.
                        break;
                    }
                    let reply = browser.handle_command(frame).await;
                    client.send_borrow_frame(borrow_1, &reply).await;
                    client.grant_credits(borrow_1, 1).await;
                }
            }

            client.cancel(borrow_1).await;
            let ended_1 = tokio::time::timeout(Duration::from_secs(5), client.wait_reply(borrow_1))
                .await
                .expect("cancelled mid-setup borrow must reply promptly");
            assert!(
                ended_1.get("result").is_some()
                    || ended_1["error"]["data"]["code"] == json!("call_cancelled"),
                "expected clean cancellation of mid-setup borrow: {ended_1}"
            );

            // A subsequent borrow on the same context must open cleanly and serve page calls.
            let (borrow_2, ready_2) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let page_2 = ready_2["page_id"].as_str().unwrap().to_owned();
            let eval = client
                .call(
                    "page.evaluate",
                    json!({ "page_id": page_2, "function": "() => 42" }),
                )
                .await;
            assert!(
                eval.get("result").is_some(),
                "subsequent borrow after mid-setup cancel must work: {eval}"
            );

            client.cancel(borrow_2).await;
            let _ = client.wait_reply(borrow_2).await;
            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R3 blocker 1: cancelling the last/only `run.borrow()`
/// via `$/cancel` (`page.close()` / scoped borrow exit) must cleanly close the
/// Session (never leaving a zombie Session in `entries.sessions`), close any
/// Collie-opened sibling tabs (`session.new_page`), and make subsequent
/// `session.cookies` / `session.new_page` calls fail immediately with `closed`
/// rather than stalling 5s in `ENDING_WAIT` and raising `page_crashed`.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:session.cookies`, `operation:session.new_page`
#[test]
fn cancelling_last_borrowed_page_closes_session_immediately_with_closed() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some(), "{started}");

            let browser = FakeCrawlerBrowser::new(1, 0);
            let target_1 = browser.target(0).await;

            let mut prior_session_id: Option<String> = None;
            for round in 0..3 {
                let (borrow_id, ready) = client
                    .start_borrow(
                        json!({ "run_id": RUN, "target_id": target_1 }),
                        browser.clone(),
                    )
                    .await;
                let session_id = ready["session_id"].as_str().unwrap().to_owned();
                let page_id = ready["page_id"].as_str().unwrap().to_owned();
                if let Some(prev) = &prior_session_id {
                    assert_ne!(
                        &session_id, prev,
                        "round {round}: closed borrowed Session must not be reused"
                    );
                }

                let eval = client
                    .call(
                        "page.evaluate",
                        json!({ "page_id": page_id, "function": "() => 42" }),
                    )
                    .await;
                assert!(eval.get("result").is_some(), "round {round}: {eval}");

                let extra = client
                    .call("session.new_page", json!({ "session_id": session_id }))
                    .await;
                assert!(extra.get("result").is_some(), "round {round}: {extra}");
                let extra_page_id = extra["result"]["page_id"].as_str().unwrap().to_owned();
                let extra_target_id = browser
                    .last_created_target()
                    .await
                    .expect("session.new_page creates a CDP target");
                assert_ne!(
                    extra_target_id, target_1,
                    "round {round}: extra_page_id target must be distinct from borrowed target_1"
                );

                client.cancel(borrow_id).await;
                let ended = tokio::time::timeout(Duration::from_secs(5), client.wait_reply(borrow_id))
                    .await
                    .expect("cancelled last borrow must reply promptly");
                assert_eq!(
                    ended["result"]["reason"],
                    json!("cancelled"),
                    "round {round}: $/cancel must settle cooperatively with BorrowEnded(cancelled), not aborted call_cancelled: {ended}"
                );

                let closed_targets = browser.closed_targets().await;
                assert!(
                    closed_targets.iter().any(|tid| tid == &extra_target_id),
                    "round {round}: Target.closeTarget must be sent for extra_page_id ({extra_target_id}) during $/cancel teardown: {closed_targets:?}"
                );
                assert!(
                    !closed_targets.iter().any(|tid| tid == &target_1),
                    "round {round}: Target.closeTarget must NEVER be sent for borrowed target_1 ({target_1}): {closed_targets:?}"
                );

                // Both `session.cookies` and `session.new_page` must fail
                // immediately with `closed` (never 5s stall / `page_crashed`).
                let cookies_after = tokio::time::timeout(
                    Duration::from_secs(2),
                    client.call("session.cookies", json!({ "session_id": session_id })),
                )
                .await
                .expect("round: session.cookies after last-borrow cancel must not stall");
                assert_eq!(
                    cookies_after["error"]["data"]["code"],
                    json!("closed"),
                    "round {round}: session.cookies must raise closed, not page_crashed: {cookies_after}"
                );

                let new_page_after = tokio::time::timeout(
                    Duration::from_secs(2),
                    client.call("session.new_page", json!({ "session_id": session_id })),
                )
                .await
                .expect("round: session.new_page after last-borrow cancel must not stall 5s");
                assert_eq!(
                    new_page_after["error"]["data"]["code"],
                    json!("closed"),
                    "round {round}: session.new_page must raise closed, not page_crashed: {new_page_after}"
                );

                let extra_after = client
                    .call(
                        "page.evaluate",
                        json!({ "page_id": extra_page_id, "function": "() => 42" }),
                    )
                    .await;
                assert_eq!(
                    extra_after["error"]["data"]["code"],
                    json!("closed"),
                    "round {round}: Collie-opened tab must close cleanly with its Session: {extra_after}"
                );

                prior_session_id = Some(session_id);
            }

            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R4 blocker 1 (bounded cooperative `$/cancel` teardown):
/// under `CancelMode::Settle`, an unresponsive client that sends `$/cancel`
/// while Collie-opened tabs (`session.new_page`) exist and then (a) stops
/// answering `$/borrow_command`, (b) drops the relay with `end: true` before
/// answering `Target.closeTarget`, or (c) withholds `$/credit` must never hang
/// `run.borrow`: teardown finishes within the bounded `Clock` deadline (or at
/// once on `relay_ended`), replies `BorrowEnded { reason: "cancelled" }`,
/// closes the Session (`closed`), and releases the browser claim so another
/// Run can borrow immediately.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:session.new_page`, `operation:session.cookies`
#[test]
fn cancelling_borrowed_page_with_unresponsive_client_settles_within_deadline_and_closes_session() {
    const SECOND_RUN: &str = "run_borrow_after_unresponsive_cancel";
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            for run_id in [RUN, SECOND_RUN] {
                let started = client.call("run.start", json!({ "run_id": run_id })).await;
                assert!(started.get("result").is_some(), "{started}");
            }

            let browser = FakeCrawlerBrowser::new(1, 0);
            let target_1 = browser.target(0).await;

            // Case A: client stops answering `$/borrow_command` after `$/cancel`
            // (never replies to `Target.closeTarget` and never sends `end: true`).
            let (borrow_a, ready_a) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_a = ready_a["session_id"].as_str().unwrap().to_owned();
            let extra_a = client
                .call("session.new_page", json!({ "session_id": session_a }))
                .await;
            assert!(extra_a.get("result").is_some(), "case A: {extra_a}");

            // Remove the relay handler so incoming `Target.closeTarget` goes
            // completely unanswered.
            client.relays.remove(&borrow_a);
            client.cancel(borrow_a).await;
            let ended_a =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_a))
                    .await
                    .expect("case A: unresponsive client cancel must finish within 10s");
            assert_eq!(
                ended_a["result"]["reason"],
                json!("cancelled"),
                "case A: unresponsive client cancel must still settle with BorrowEnded(cancelled): {ended_a}"
            );

            let cookies_a = client
                .call("session.cookies", json!({ "session_id": session_a }))
                .await;
            assert_eq!(
                cookies_a["error"]["data"]["code"],
                json!("closed"),
                "case A: Session must be cleanly closed after deadline teardown: {cookies_a}"
            );

            // Case B: client sends `$/cancel` and immediately sends `end: true`
            // without answering `Target.closeTarget` — `biased;` select and
            // `end_reason(..., context.is_cancelled())` must deterministically
            // report `cancelled`, and `relay_ended` must unblock teardown
            // immediately on the paused clock (before the 2s close deadline).
            // Alternate separate writes (`cancel` then `end: true`) and a
            // coalesced write (`end: true` + `cancel` in one buffer) so both
            // `context.cancelled()` and `relay_ended.cancelled()` are ready at
            // `borrow()`'s `select!`.
            for round in 0..8 {
                let (borrow_b, ready_b) = client
                    .start_borrow(
                        json!({ "run_id": RUN, "target_id": target_1 }),
                        browser.clone(),
                    )
                    .await;
                let session_b = ready_b["session_id"].as_str().unwrap().to_owned();
                let extra_b = client
                    .call("session.new_page", json!({ "session_id": session_b }))
                    .await;
                assert!(
                    extra_b.get("result").is_some(),
                    "case B round {round}: {extra_b}"
                );

                client.relays.remove(&borrow_b);
                let before_b = tokio::time::Instant::now();
                if round % 2 == 0 {
                    client.cancel(borrow_b).await;
                    client.send_borrow_end(borrow_b).await;
                } else {
                    let end_line = serde_json::to_string(&json!({
                        "jsonrpc": "2.0",
                        "method": "$/borrow_frame",
                        "params": { "id": borrow_b, "end": true },
                    }))
                    .unwrap();
                    let cancel_line = serde_json::to_string(&json!({
                        "jsonrpc": "2.0",
                        "method": "$/cancel",
                        "params": { "id": borrow_b },
                    }))
                    .unwrap();
                    client
                        .writer
                        .write_all(format!("{end_line}\n{cancel_line}\n").as_bytes())
                        .await
                        .unwrap();
                }
                let ended_b =
                    tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_b))
                        .await
                        .expect("case B: $/cancel + end:true must not hang");
                let elapsed_b = before_b.elapsed();
                assert_eq!(
                    ended_b["result"]["reason"],
                    json!("cancelled"),
                    "case B round {round}: $/cancel + end:true must deterministically settle with BorrowEnded(cancelled): {ended_b}"
                );
                assert!(
                    elapsed_b < Duration::from_secs(1),
                    "case B round {round}: relay_ended must unblock teardown immediately on paused clock before 2s deadline (elapsed={elapsed_b:?})"
                );
                let cookies_b = client
                    .call("session.cookies", json!({ "session_id": session_b }))
                    .await;
                assert_eq!(
                    cookies_b["error"]["data"]["code"],
                    json!("closed"),
                    "case B round {round}: Session must be cleanly closed: {cookies_b}"
                );
            }

            // Case C: client has 0 remaining `$/credit` when sending `$/cancel`
            // while an extra tab is open (so `out_pump` cannot even send
            // `$/borrow_command` for `Target.closeTarget`).
            let borrow_c = client
                .send_request(
                    "run.borrow",
                    json!({ "run_id": RUN, "target_id": target_1 }),
                )
                .await;
            client.relays.insert(borrow_c, browser.clone().into());
            client.auto_credit = false;
            // Grant 1 credit per command during setup and `session.new_page`
            // so exactly 0 credits remain when we send `$/cancel`.
            client.grant_credits(borrow_c, 1).await;
            let ready_c = loop {
                let mut buf = String::new();
                let n = client.reader.read_line(&mut buf).await.unwrap();
                assert!(n > 0);
                let msg: Value = serde_json::from_str(&buf).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                    && msg["params"]["id"].as_u64() == Some(borrow_c)
                {
                    let frame = msg["params"]["frame"].as_str().unwrap();
                    let reply = browser.handle_command(frame).await;
                    client.send_borrow_frame(borrow_c, &reply).await;
                    client.grant_credits(borrow_c, 1).await;
                    continue;
                }
                if msg.get("method").and_then(Value::as_str) == Some("$/borrow_ready")
                    && msg["params"]["id"].as_u64() == Some(borrow_c)
                {
                    break msg["params"].clone();
                }
            };
            let session_c = ready_c["session_id"].as_str().unwrap().to_owned();
            // Open an extra tab granting 1 credit per command while it opens,
            // stopping credit grants once `session.new_page` finishes so the
            // engine holds 0 credits when `$/cancel` triggers `Target.closeTarget`.
            let new_page_req = client
                .send_request("session.new_page", json!({ "session_id": session_c }))
                .await;
            let new_page_reply = loop {
                let mut buf = String::new();
                let n = client.reader.read_line(&mut buf).await.unwrap();
                assert!(n > 0);
                let msg: Value = serde_json::from_str(&buf).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                    && msg["params"]["id"].as_u64() == Some(borrow_c)
                {
                    let frame = msg["params"]["frame"].as_str().unwrap();
                    let reply = browser.handle_command(frame).await;
                    client.send_borrow_frame(borrow_c, &reply).await;
                    client.grant_credits(borrow_c, 1).await;
                    continue;
                }
                if msg.get("id").and_then(Value::as_u64) == Some(new_page_req) {
                    break msg;
                }
            };
            assert!(
                new_page_reply.get("result").is_some(),
                "case C: {new_page_reply}"
            );
            // Open a second extra tab with 0 auto-credit? Wait: 1 credit was
            // just granted after the last command, so trigger one more command
            // (session.cookies) without re-granting to leave 0 credits.
            let drain_req = client
                .send_request("session.cookies", json!({ "session_id": session_c }))
                .await;
            let drain_reply = loop {
                let mut buf = String::new();
                let n = client.reader.read_line(&mut buf).await.unwrap();
                assert!(n > 0);
                let msg: Value = serde_json::from_str(&buf).unwrap();
                if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                    && msg["params"]["id"].as_u64() == Some(borrow_c)
                {
                    let frame = msg["params"]["frame"].as_str().unwrap();
                    let reply = browser.handle_command(frame).await;
                    client.send_borrow_frame(borrow_c, &reply).await;
                    // Deliberately do NOT grant another credit!
                    continue;
                }
                if msg.get("id").and_then(Value::as_u64) == Some(drain_req) {
                    break msg;
                }
            };
            assert!(drain_reply.get("result").is_some(), "case C drain: {drain_reply}");

            // Now 0 credits remain; remove relay and cancel.
            client.relays.remove(&borrow_c);
            client.cancel(borrow_c).await;
            let ended_c =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_c))
                    .await
                    .expect("case C: 0-credit $/cancel must settle within 10s");
            assert_eq!(
                ended_c["result"]["reason"],
                json!("cancelled"),
                "case C: 0-credit $/cancel must settle within deadline: {ended_c}"
            );
            let cookies_c = client
                .call("session.cookies", json!({ "session_id": session_c }))
                .await;
            assert_eq!(
                cookies_c["error"]["data"]["code"],
                json!("closed"),
                "case C: Session must be cleanly closed: {cookies_c}"
            );

            // Browser claim must have been released so SECOND_RUN can borrow immediately.
            client.auto_credit = true;
            let (other_borrow, other_ready) = client
                .start_borrow(
                    json!({ "run_id": SECOND_RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            assert!(other_ready["session_id"].is_string());
            client.cancel(other_borrow).await;
            let other_ended =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(other_borrow))
                    .await
                    .expect("other_borrow cancel must settle within 10s");
            assert_eq!(other_ended["result"]["reason"], json!("cancelled"));

            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            let _ = client
                .call("run.finish", json!({ "run_id": SECOND_RUN }))
                .await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R5 blocker 3 (multi-relay FIFO and re-seat tab leak):
/// Collie-opened tabs (`session.new_page`) in a shared borrowed context must be
/// tracked on `SeatShared` across re-seating and closed via the live cancelling
/// `BorrowedBrowser` when `place.at`'s earlier relay already stopped — both
/// when the second relay cancels with no intervening re-seat (FIFO) and when an
/// intervening `session.new_page` re-seats onto the second relay.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:session.new_page`, `operation:session.cookies`
#[test]
fn multi_relay_fifo_and_reseat_cancel_closes_all_collie_opened_tabs() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some(), "{started}");

            let browser = FakeCrawlerBrowser::new(2, 0);
            let target_1 = browser.target(0).await;
            let target_2 = browser.target(1).await;

            // Case 1: Multi-relay FIFO with NO intervening re-seat.
            // `borrow_1` seats `place.at` and opens `fifo_extra`, then cancels.
            // `borrow_2` cancels next without re-seating: `fifo_extra` MUST
            // still receive `Target.closeTarget` over live `borrow_2`.
            let (borrow_1, ready_1) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_1 = ready_1["session_id"].as_str().unwrap().to_owned();
            let (borrow_2, ready_2) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_2 }),
                    browser.clone(),
                )
                .await;
            assert_eq!(ready_2["session_id"], json!(session_1));

            let extra_fifo = client
                .call("session.new_page", json!({ "session_id": session_1 }))
                .await;
            assert!(extra_fifo.get("result").is_some(), "fifo new_page: {extra_fifo}");
            let fifo_target = browser
                .last_created_target()
                .await
                .expect("fifo session.new_page creates target");

            client.cancel(borrow_1).await;
            let ended_1 =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_1))
                    .await
                    .expect("fifo borrow_1 cancel settles");
            assert_eq!(ended_1["result"]["reason"], json!("cancelled"));

            // Do NOT call any `session.*` op here so `place.at` still holds
            // stopped `borrow_1`'s driver. Now cancel the last relay `borrow_2`.
            client.cancel(borrow_2).await;
            let ended_2 =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_2))
                    .await
                    .expect("fifo borrow_2 cancel settles");
            assert_eq!(ended_2["result"]["reason"], json!("cancelled"));

            let closed_after_fifo = browser.closed_targets().await;
            assert!(
                closed_after_fifo.iter().any(|tid| tid == &fifo_target),
                "multi-relay FIFO cancel must close Collie-opened tab {fifo_target} via live borrow_2: {closed_after_fifo:?}"
            );
            assert!(
                !closed_after_fifo.iter().any(|tid| tid == &target_1 || tid == &target_2),
                "borrowed user tabs must never be closed: {closed_after_fifo:?}"
            );
            let cookies_after_fifo = client
                .call("session.cookies", json!({ "session_id": session_1 }))
                .await;
            assert_eq!(cookies_after_fifo["error"]["data"]["code"], json!("closed"));

            // Case 2: Multi-relay WITH re-seat.
            // `borrow_a` opens `extra_a`, then cancels. `session.new_page`
            // re-seats onto `borrow_b` and opens `extra_b`. Cancelling
            // `borrow_b` must close BOTH `extra_a` and `extra_b`.
            let (borrow_a, ready_a) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_2 = ready_a["session_id"].as_str().unwrap().to_owned();
            assert_ne!(session_2, session_1);
            let (borrow_b, ready_b) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_2 }),
                    browser.clone(),
                )
                .await;
            assert_eq!(ready_b["session_id"], json!(session_2));

            let open_a = client
                .call("session.new_page", json!({ "session_id": session_2 }))
                .await;
            assert!(open_a.get("result").is_some(), "reseat open_a: {open_a}");
            let target_extra_a = browser
                .last_created_target()
                .await
                .expect("extra_a created");

            client.cancel(borrow_a).await;
            let ended_a =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_a))
                    .await
                    .expect("reseat borrow_a cancel settles");
            assert_eq!(ended_a["result"]["reason"], json!("cancelled"));

            // Re-seat onto `borrow_b` and open a second Collie tab.
            let open_b = client
                .call("session.new_page", json!({ "session_id": session_2 }))
                .await;
            assert!(open_b.get("result").is_some(), "reseat open_b: {open_b}");
            let target_extra_b = browser
                .last_created_target()
                .await
                .expect("extra_b created");
            assert_ne!(target_extra_a, target_extra_b);

            client.cancel(borrow_b).await;
            let ended_b =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_b))
                    .await
                    .expect("reseat borrow_b cancel settles");
            assert_eq!(ended_b["result"]["reason"], json!("cancelled"));

            let closed_after_reseat = browser.closed_targets().await;
            assert!(
                closed_after_reseat.iter().any(|tid| tid == &target_extra_a),
                "re-seat must preserve earlier Collie-opened tab {target_extra_a}: {closed_after_reseat:?}"
            );
            assert!(
                closed_after_reseat.iter().any(|tid| tid == &target_extra_b),
                "re-seat must also close newly opened tab {target_extra_b}: {closed_after_reseat:?}"
            );
            assert!(
                !closed_after_reseat.iter().any(|tid| tid == &target_1 || tid == &target_2),
                "borrowed user tabs must never be closed: {closed_after_reseat:?}"
            );
            let cookies_after_reseat = client
                .call("session.cookies", json!({ "session_id": session_2 }))
                .await;
            assert_eq!(cookies_after_reseat["error"]["data"]["code"], json!("closed"));

            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Services `$/borrow_command` on `borrow_id` until `Target.closeTarget` for
/// `target_id` arrives, returning that raw CDP command frame without replying
/// so the caller holds the Session deterministically in `SessionState::Closing`.
async fn await_in_flight_close_target(
    client: &mut BorrowRpcClient,
    browser: &FakeCrawlerBrowser,
    borrow_id: u64,
    target_id: &str,
) -> String {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let msg = client.pump_one().await;
            if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                && msg["params"]["id"].as_u64() == Some(borrow_id)
            {
                let frame = msg["params"]["frame"].as_str().unwrap().to_owned();
                let parsed: Value = serde_json::from_str(&frame).unwrap();
                if parsed["method"].as_str() == Some("Target.closeTarget")
                    && parsed["params"]["targetId"].as_str() == Some(target_id)
                {
                    break frame;
                }
                let reply = browser.handle_command(&frame).await;
                client.send_borrow_frame(borrow_id, &reply).await;
                client.grant_credits(borrow_id, 1).await;
            } else if let Some(reply_id) = msg.get("id").and_then(Value::as_u64) {
                client.buffered_replies.insert(reply_id, msg);
            }
        }
    })
    .await
    .expect("session.close must issue Target.closeTarget")
}

/// Regression for #1329 R5 blocker 4: when `session.close` has already moved a
/// relayed borrowed Session into `SessionState::Closing` (in flight on
/// `Target.closeTarget`), a racing `run.borrow` `$/cancel` observing
/// `SessionEffect::Nothing` must wait for `Closed | Crashed` (bounded by
/// `relay_ended` and `close_limit`) rather than immediately stopping the live
/// `BorrowedBrowser` and emitting `BorrowEnded` mid-teardown.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:session.close`, `operation:session.new_page`, `operation:session.cookies`
#[test]
fn cancelling_borrowed_page_during_session_close_waits_for_closing_bounded() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some(), "{started}");

            let browser = FakeCrawlerBrowser::new(1, 0);
            let target_1 = browser.target(0).await;

            // Case A: cooperative completion — `$/cancel` waits while
            // `Target.closeTarget` is held, then both finish once replied.
            let (borrow_a, ready_a) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_a = ready_a["session_id"].as_str().unwrap().to_owned();
            let extra_a = client
                .call("session.new_page", json!({ "session_id": session_a }))
                .await;
            assert!(
                extra_a.get("result").is_some(),
                "case A new_page: {extra_a}"
            );
            let extra_target_a = browser
                .last_created_target()
                .await
                .expect("case A extra target");

            client.relays.remove(&borrow_a);
            let close_req_a = client
                .send_request("session.close", json!({ "session_id": session_a }))
                .await;
            let close_cmd_a =
                await_in_flight_close_target(&mut client, &browser, borrow_a, &extra_target_a)
                    .await;

            // Now `session_a` is deterministically in `SessionState::Closing`
            // awaiting `Target.closeTarget`. Send `$/cancel` and prove
            // `borrow_a` waits (does not prematurely emit `BorrowEnded`).
            client.cancel(borrow_a).await;
            let mut probe_buf = String::new();
            let premature = tokio::time::timeout(
                Duration::from_millis(200),
                client.reader.read_line(&mut probe_buf),
            )
            .await;
            assert!(
                premature.is_err(),
                "case A: $/cancel must wait for in-flight SessionState::Closing instead of emitting early wire message: {probe_buf}"
            );

            // Now deliver the `Target.closeTarget` reply -> both `session.close`
            // and `run.borrow` must finish cleanly with `extra_target_a` closed.
            let close_cdp_reply = browser.handle_command(&close_cmd_a).await;
            client.send_borrow_frame(borrow_a, &close_cdp_reply).await;

            let close_reply_a =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(close_req_a))
                    .await
                    .expect("case A: session.close must finish once Target.closeTarget answers");
            assert!(
                close_reply_a.get("result").is_some(),
                "case A: session.close failed: {close_reply_a}"
            );
            let ended_a =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_a))
                    .await
                    .expect("case A: borrow_a must finish once session.close reaches Closed");
            assert_eq!(ended_a["result"]["reason"], json!("cancelled"));
            let closed_targets = browser.closed_targets().await;
            assert!(
                closed_targets.iter().any(|tid| tid == &extra_target_a),
                "case A: Target.closeTarget must complete for {extra_target_a}: {closed_targets:?}"
            );
            let cookies_a = client
                .call("session.cookies", json!({ "session_id": session_a }))
                .await;
            assert_eq!(cookies_a["error"]["data"]["code"], json!("closed"));

            // Case B: `relay_ended` (`end: true`) unblocks the `Closing` wait
            // immediately on the paused clock without waiting for `close_limit`.
            let (borrow_b, ready_b) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_b = ready_b["session_id"].as_str().unwrap().to_owned();
            let extra_b = client
                .call("session.new_page", json!({ "session_id": session_b }))
                .await;
            assert!(
                extra_b.get("result").is_some(),
                "case B new_page: {extra_b}"
            );
            let extra_target_b = browser
                .last_created_target()
                .await
                .expect("case B extra target");

            client.relays.remove(&borrow_b);
            let close_req_b = client
                .send_request("session.close", json!({ "session_id": session_b }))
                .await;
            let _ = await_in_flight_close_target(&mut client, &browser, borrow_b, &extra_target_b)
                .await;

            let before_b = tokio::time::Instant::now();
            client.cancel(borrow_b).await;
            client.send_borrow_end(borrow_b).await;
            let ended_b =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_b))
                    .await
                    .expect("case B: $/cancel + end:true during Closing must not hang");
            let elapsed_b = before_b.elapsed();
            assert_eq!(ended_b["result"]["reason"], json!("cancelled"));
            assert!(
                elapsed_b < Duration::from_secs(1),
                "case B: relay_ended must unblock Closing wait immediately (elapsed={elapsed_b:?})"
            );
            let close_reply_b =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(close_req_b))
                    .await
                    .expect("case B: session.close must unblock once browser stops");
            assert!(close_reply_b.get("result").is_some(), "{close_reply_b}");

            // Case C: silent client during `Closing` is bounded by `close_limit`.
            let (borrow_c, ready_c) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_c = ready_c["session_id"].as_str().unwrap().to_owned();
            let extra_c = client
                .call("session.new_page", json!({ "session_id": session_c }))
                .await;
            assert!(
                extra_c.get("result").is_some(),
                "case C new_page: {extra_c}"
            );
            let extra_target_c = browser
                .last_created_target()
                .await
                .expect("case C extra target");

            client.relays.remove(&borrow_c);
            let close_req_c = client
                .send_request("session.close", json!({ "session_id": session_c }))
                .await;
            let _ = await_in_flight_close_target(&mut client, &browser, borrow_c, &extra_target_c)
                .await;

            client.cancel(borrow_c).await;
            let ended_c =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(borrow_c))
                    .await
                    .expect("case C: silent $/cancel during Closing must settle within close_limit");
            assert_eq!(ended_c["result"]["reason"], json!("cancelled"));
            let close_reply_c =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(close_req_c))
                    .await
                    .expect("case C: session.close must unblock after deadline stops browser");
            assert!(close_reply_c.get("result").is_some(), "{close_reply_c}");
            let cookies_c = client
                .call("session.cookies", json!({ "session_id": session_c }))
                .await;
            assert_eq!(cookies_c["error"]["data"]["code"], json!("closed"));

            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R6 blocker 1 (`pages/borrow.rs:454`): when
/// `setup_borrow`'s `attach_relayed_page` fails and teardown enters
/// `SessionState::Closing` (with an in-flight `Target.closeTarget` for a
/// Collie-opened tab), a concurrent `$/cancel` (and `$/cancel` + `end: true`)
/// must never drop the owning close mid-`Closing` or strand the Session in
/// `SessionState::Closing`.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:session.new_page`, `operation:session.close`, `operation:session.cookies`
#[test]
fn setup_borrow_attach_error_cancel_never_strands_closing_session() {
    const SECOND_RUN: &str = "run_borrow_after_setup_err_cancel";
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            for run_id in [RUN, SECOND_RUN] {
                let started = client.call("run.start", json!({ "run_id": run_id })).await;
                assert!(started.get("result").is_some(), "{started}");
            }

            let browser = FakeCrawlerBrowser::new(1, 0);
            let target_1 = browser.target(0).await;
            let ctx_reply: Value = serde_json::from_str(
                &browser
                    .handle_command(r#"{"id":1,"method":"Target.getBrowserContexts","params":{}}"#)
                    .await,
            )
            .unwrap();
            let default_ctx = ctx_reply["result"]["defaultBrowserContextId"]
                .as_str()
                .unwrap()
                .to_owned();

            // Helper loop that starts `run.borrow` with a nonexistent target_id,
            // holds `Target.attachToTarget`, opens a Collie tab on the freshly
            // created Session, then fails `Target.attachToTarget` and waits
            // until `Target.closeTarget` for that Collie tab is in flight
            // (deterministically inside `SessionState::Closing`).
            for (case_idx, send_end_on_cancel) in [(1usize, false), (2usize, true)] {
                let session_id = format!("{RUN}.session-{case_idx}");
                let borrow_id = client
                    .send_request(
                        "run.borrow",
                        json!({
                            "run_id": RUN,
                            "browser_context_id": default_ctx,
                            "target_id": "nonexistent-target-id",
                        }),
                    )
                    .await;
                client.grant_credits(borrow_id, 64).await;

                // Forward setup commands until `Target.attachToTarget` arrives.
                let attach_cmd = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let msg = client.pump_one().await;
                        if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                            && msg["params"]["id"].as_u64() == Some(borrow_id)
                        {
                            let frame = msg["params"]["frame"].as_str().unwrap().to_owned();
                            let parsed: Value = serde_json::from_str(&frame).unwrap();
                            if parsed["method"].as_str() == Some("Target.attachToTarget") {
                                break frame;
                            }
                            let reply = browser.handle_command(&frame).await;
                            client.send_borrow_frame(borrow_id, &reply).await;
                            client.grant_credits(borrow_id, 1).await;
                        }
                    }
                })
                .await
                .expect("setup_borrow must reach Target.attachToTarget");

                // Open a Collie tab on the already-open Session while
                // `Target.attachToTarget` is held so teardown has a real
                // `Target.closeTarget` await point inside `SessionState::Closing`.
                let new_page_req = client
                    .send_request("session.new_page", json!({ "session_id": session_id }))
                    .await;
                let new_page_reply = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let msg = client.pump_one().await;
                        if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                            && msg["params"]["id"].as_u64() == Some(borrow_id)
                        {
                            let frame = msg["params"]["frame"].as_str().unwrap().to_owned();
                            let reply = browser.handle_command(&frame).await;
                            client.send_borrow_frame(borrow_id, &reply).await;
                            client.grant_credits(borrow_id, 1).await;
                        } else if msg.get("id").and_then(Value::as_u64) == Some(new_page_req) {
                            break msg;
                        }
                    }
                })
                .await
                .expect("session.new_page on open relayed session must finish");
                assert!(
                    new_page_reply.get("result").is_some(),
                    "case {case_idx}: session.new_page failed: {new_page_reply}"
                );
                let extra_target = browser
                    .last_created_target()
                    .await
                    .expect("extra target created");

                // Now fail `Target.attachToTarget` -> enters teardown and
                // issues `Target.closeTarget(extra_target)` in `SessionState::Closing`.
                let attach_err_reply = browser.handle_command(&attach_cmd).await;
                client.send_borrow_frame(borrow_id, &attach_err_reply).await;
                let close_cmd = await_in_flight_close_target(
                    &mut client,
                    &browser,
                    borrow_id,
                    &extra_target,
                )
                .await;

                // Cancel `run.borrow` while `Target.closeTarget` is in flight,
                // and issue a racing `session.close` that will observe
                // `SessionState::Closing` (`SessionEffect::Nothing`).
                client.cancel(borrow_id).await;
                let close_req = client
                    .send_request("session.close", json!({ "session_id": session_id }))
                    .await;

                if send_end_on_cancel {
                    client.send_borrow_end(borrow_id).await;
                } else {
                    // Teardown is outside `select!`: `$/cancel` must not
                    // prematurely drop the owning close or reply to `borrow_id`
                    // before `Target.closeTarget` answers.
                    let premature = tokio::time::timeout(Duration::from_millis(100), async {
                        loop {
                            let msg = client.pump_one().await;
                            if msg.get("id").and_then(Value::as_u64) == Some(borrow_id) {
                                break msg;
                            }
                            if let Some(reply_id) = msg.get("id").and_then(Value::as_u64) {
                                client.buffered_replies.insert(reply_id, msg);
                            }
                        }
                    })
                    .await;
                    assert!(
                        premature.is_err(),
                        "case {case_idx}: $/cancel must not drop owning setup_borrow teardown mid-Closing: {premature:?}"
                    );

                    let close_reply = browser.handle_command(&close_cmd).await;
                    client.send_borrow_frame(borrow_id, &close_reply).await;
                }

                let borrow_reply =
                    tokio::time::timeout(Duration::from_secs(5), client.wait_reply(borrow_id))
                        .await
                        .expect("case: run.borrow must finish promptly");
                assert!(
                    borrow_reply.get("error").is_some(),
                    "case {case_idx}: failed attach_relayed_page must settle as error, not dropped BorrowEnded: {borrow_reply}"
                );

                // `session.close` must complete promptly (proving `session_id`
                // reached `Closed` and was never stranded in `Closing`).
                let close_req_reply =
                    tokio::time::timeout(Duration::from_secs(5), client.wait_reply(close_req))
                        .await
                        .expect("case: session.close must not hang on stranded SessionState::Closing");
                assert!(
                    close_req_reply.get("result").is_some(),
                    "case {case_idx}: session.close failed: {close_req_reply}"
                );

                if !send_end_on_cancel {
                    let closed_targets = browser.closed_targets().await;
                    assert!(
                        closed_targets.iter().any(|tid| tid == &extra_target),
                        "case {case_idx}: Target.closeTarget must finish for {extra_target}: {closed_targets:?}"
                    );
                }

                let cookies = client
                    .call("session.cookies", json!({ "session_id": session_id }))
                    .await;
                assert_eq!(
                    cookies["error"]["data"]["code"],
                    json!("closed"),
                    "case {case_idx}: Session must be cleanly closed: {cookies}"
                );
            }

            // Browser claim must be cleanly released for SECOND_RUN.
            let (other_borrow, other_ready) = client
                .start_borrow(
                    json!({ "run_id": SECOND_RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            assert!(other_ready["session_id"].is_string());
            client.cancel(other_borrow).await;
            let _ = client.wait_reply(other_borrow).await;

            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            let _ = client
                .call("run.finish", json!({ "run_id": SECOND_RUN }))
                .await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R6 blocker 2 (`cdp/driver.rs` + `pool.rs`): when
/// `session.close` closes a multi-relay borrowed Session over `place.at`'s
/// active relay and that relay disconnects mid-close (`Failure::Disconnected`),
/// unclosed `borrowed_opened_targets` must be preserved and retried over the
/// live sibling relay so zero Collie-opened tabs leak.
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:session.new_page`, `operation:session.close`, `operation:session.cookies`
#[test]
fn session_close_mid_close_disconnect_retries_remaining_targets_on_live_sibling() {
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started.get("result").is_some(), "{started}");

            let browser = FakeCrawlerBrowser::new(2, 0);
            let target_1 = browser.target(0).await;
            let target_2 = browser.target(1).await;

            let (borrow_1, ready_1) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            let session_id = ready_1["session_id"].as_str().unwrap().to_owned();
            let (borrow_2, ready_2) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_2 }),
                    browser.clone(),
                )
                .await;
            assert_eq!(ready_2["session_id"], json!(session_id));

            // Open 3 Collie tabs on `session_id` (seated on `borrow_1`).
            let mut extra_targets = Vec::new();
            for i in 0..3 {
                let opened = client
                    .call("session.new_page", json!({ "session_id": session_id }))
                    .await;
                assert!(opened.get("result").is_some(), "new_page {i}: {opened}");
                extra_targets.push(
                    browser
                        .last_created_target()
                        .await
                        .expect("created extra target"),
                );
            }

            // Intercept `borrow_1` manually while keeping `borrow_2` live and
            // auto-serviced in `client.relays`.
            client.relays.remove(&borrow_1);
            let close_req = client
                .send_request("session.close", json!({ "session_id": session_id }))
                .await;

            // Answer `extra_targets[0]` on `borrow_1`, then drop `borrow_1`
            // (`end: true`) when `extra_targets[1]` arrives so `extra_targets[1]`
            // fails with `Failure::Disconnected` and `extra_targets[2]` is not
            // yet sent.
            let close_1 =
                await_in_flight_close_target(&mut client, &browser, borrow_1, &extra_targets[0])
                    .await;
            let reply_1 = browser.handle_command(&close_1).await;
            client.send_borrow_frame(borrow_1, &reply_1).await;
            client.grant_credits(borrow_1, 1).await;

            let _close_2 =
                await_in_flight_close_target(&mut client, &browser, borrow_1, &extra_targets[1])
                    .await;
            client.send_borrow_end(borrow_1).await;

            // `session.close` must succeed and retry `extra_targets[1]` and
            // `extra_targets[2]` over live sibling `borrow_2`.
            let close_reply =
                tokio::time::timeout(Duration::from_secs(10), client.wait_reply(close_req))
                    .await
                    .expect("session.close must finish via live sibling retry");
            assert!(
                close_reply.get("result").is_some(),
                "session.close failed: {close_reply}"
            );

            let ended_1 =
                tokio::time::timeout(Duration::from_secs(5), client.wait_reply(borrow_1))
                    .await
                    .expect("borrow_1 ends after end:true");
            assert_eq!(ended_1["result"]["reason"], json!("browser_closed"));

            let closed_targets = browser.closed_targets().await;
            for (idx, tid) in extra_targets.iter().enumerate() {
                assert!(
                    closed_targets.iter().any(|closed| closed == tid),
                    "Collie-opened tab {idx} ({tid}) must be closed (via borrow_1 or retried on borrow_2): {closed_targets:?}"
                );
            }
            assert!(
                !closed_targets
                    .iter()
                    .any(|closed| closed == &target_1 || closed == &target_2),
                "borrowed user tabs must never be closed: {closed_targets:?}"
            );

            let cookies = client
                .call("session.cookies", json!({ "session_id": session_id }))
                .await;
            assert_eq!(cookies["error"]["data"]["code"], json!("closed"));

            client.cancel(borrow_2).await;
            let _ = client.wait_reply(borrow_2).await;
            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}

/// Regression for #1329 R8 invariant I3 (B3):
/// - (3a) cancelling `run.borrow` while `Target.attachToTarget` is held after
///   `open_relayed_session` closes Collie-opened tabs (`TARGET-4`), never
///   closes the user's borrowed tab (`target_1`), returns `BorrowEnded("cancelled")`,
///   and immediately releases the browser claim for `SECOND_RUN`;
/// - (3b) cancelling after `take_in` commits (during `finish_relayed_page`)
///   with a live sibling `borrow_2` closes the adopted borrowed page (never
///   stranding it in `session.pages`), never sends `Target.closeTarget` on
///   `target_1`, and keeps the sibling Session open.
///
/// Covers: `story:5-70`, `operation:run.borrow`, `operation:session.new_page`, `operation:session.cookies`, `operation:session.pages`
#[test]
fn borrow_cancel_during_attach_closes_collie_tabs_and_never_strands_or_closes_user_tab() {
    const SECOND_RUN: &str = "run_borrow_after_attach_cancel_r8";
    let home = tempfile::tempdir().unwrap();
    let eng = engine(Metrics::none(), Launcher::Executable);

    runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let driver = async {
            let mut client = BorrowRpcClient::connect(&dialer).await;
            let started_1 = client.call("run.start", json!({ "run_id": RUN })).await;
            assert!(started_1.get("result").is_some(), "{started_1}");
            let started_2 = client
                .call("run.start", json!({ "run_id": SECOND_RUN }))
                .await;
            assert!(started_2.get("result").is_some(), "{started_2}");

            let browser = FakeCrawlerBrowser::new(2, 0);
            let target_1 = browser.target(0).await;
            let target_2 = browser.target(1).await;

            // (3a) Hold `Target.attachToTarget(target_1)`, open a Collie tab on
            // the freshly opened Session, send `$/cancel`, answer
            // `Target.closeTarget(extra_target)`, and verify clean teardown and
            // immediate browser-claim handoff to `SECOND_RUN`.
            let session_1 = format!("{RUN}.session-1");
            let borrow_1 = client
                .send_request(
                    "run.borrow",
                    json!({ "run_id": RUN, "target_id": target_1 }),
                )
                .await;
            client.grant_credits(borrow_1, 64).await;

            let _held_attach = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let msg = client.pump_one().await;
                    if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                        && msg["params"]["id"].as_u64() == Some(borrow_1)
                    {
                        let frame = msg["params"]["frame"].as_str().unwrap().to_owned();
                        let parsed: Value = serde_json::from_str(&frame).unwrap();
                        if parsed["method"].as_str() == Some("Target.attachToTarget") {
                            break frame;
                        }
                        let reply = browser.handle_command(&frame).await;
                        client.send_borrow_frame(borrow_1, &reply).await;
                        client.grant_credits(borrow_1, 1).await;
                    }
                }
            })
            .await
            .expect("3a: borrow_1 must reach Target.attachToTarget");

            let new_page_req = client
                .send_request("session.new_page", json!({ "session_id": session_1 }))
                .await;
            let new_page_reply = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let msg = client.pump_one().await;
                    if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                        && msg["params"]["id"].as_u64() == Some(borrow_1)
                    {
                        let frame = msg["params"]["frame"].as_str().unwrap().to_owned();
                        let reply = browser.handle_command(&frame).await;
                        client.send_borrow_frame(borrow_1, &reply).await;
                        client.grant_credits(borrow_1, 1).await;
                    } else if msg.get("id").and_then(Value::as_u64) == Some(new_page_req) {
                        break msg;
                    }
                }
            })
            .await
            .expect("3a: session.new_page on open session must finish");
            assert!(
                new_page_reply.get("result").is_some(),
                "3a: session.new_page failed: {new_page_reply}"
            );
            let extra_target = browser
                .last_created_target()
                .await
                .expect("3a: Collie tab created");

            client.cancel(borrow_1).await;
            let close_cmd =
                await_in_flight_close_target(&mut client, &browser, borrow_1, &extra_target).await;
            let close_reply = browser.handle_command(&close_cmd).await;
            client.send_borrow_frame(borrow_1, &close_reply).await;

            let ended_1 =
                tokio::time::timeout(Duration::from_secs(5), client.wait_reply(borrow_1))
                    .await
                    .expect("3a: borrow_1 must finish after Target.closeTarget");
            assert_eq!(
                ended_1["result"]["reason"],
                json!("cancelled"),
                "3a: expected BorrowEnded(cancelled), got: {ended_1}"
            );

            let closed_after_3a = browser.closed_targets().await;
            assert!(
                closed_after_3a.iter().any(|tid| tid == &extra_target),
                "3a: Collie tab {extra_target} must be closed: {closed_after_3a:?}"
            );
            assert!(
                !closed_after_3a.iter().any(|tid| tid == &target_1),
                "3a: user borrowed tab {target_1} must never be closed: {closed_after_3a:?}"
            );

            let cookies_1 = client
                .call("session.cookies", json!({ "session_id": session_1 }))
                .await;
            assert_eq!(
                cookies_1["error"]["data"]["code"],
                json!("closed"),
                "3a: session_1 must be cleanly closed: {cookies_1}"
            );

            let (second_borrow, second_ready) = client
                .start_borrow(
                    json!({ "run_id": SECOND_RUN, "target_id": target_1 }),
                    browser.clone(),
                )
                .await;
            assert!(
                second_ready["session_id"].is_string(),
                "3a: SECOND_RUN must immediately claim browser: {second_ready}"
            );
            client.cancel(second_borrow).await;
            let second_ended = client.wait_reply(second_borrow).await;
            assert_eq!(second_ended["result"]["reason"], json!("cancelled"));

            // (3b) Cancel after `take_in` commits (during `finish_relayed_page`)
            // with live sibling `borrow_2`: borrowed page must be closed (never
            // stranded in `session.pages`), `target_1` never closed, and sibling
            // Session stays open.
            let (borrow_2, ready_2) = client
                .start_borrow(
                    json!({ "run_id": RUN, "target_id": target_2 }),
                    browser.clone(),
                )
                .await;
            let session_2 = ready_2["session_id"].as_str().unwrap().to_owned();
            let page_2 = ready_2["page_id"].as_str().unwrap().to_owned();

            let on_id = client
                .send_request(
                    "session.on",
                    json!({ "session_id": session_2, "event": "page" }),
                )
                .await;
            let sub_id = client.send_request("events.subscribe", json!({})).await;
            client.grant_credits(sub_id, 64).await;
            let initial_pages = client
                .call("session.pages", json!({ "session_id": session_2 }))
                .await;
            assert_eq!(
                initial_pages["result"]["pages"],
                json!([page_2]),
                "3b: initial session.pages: {initial_pages}"
            );

            // (3b-i) Cancel while `take_in` holds `TakenIn` (at page-session
            // `Target.setAutoAttach`, before commit): `Unadopted::new_borrowed`
            // / `TakenIn::drop` must never send `Target.closeTarget(target_1)`.
            let borrow_mid_take_in = client
                .send_request(
                    "run.borrow",
                    json!({ "run_id": RUN, "target_id": target_1 }),
                )
                .await;
            client.grant_credits(borrow_mid_take_in, 64).await;
            let _held_auto_attach = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let msg = client.pump_one().await;
                    if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                        && msg["params"]["id"].as_u64() == Some(borrow_mid_take_in)
                    {
                        let frame = msg["params"]["frame"].as_str().unwrap().to_owned();
                        let parsed: Value = serde_json::from_str(&frame).unwrap();
                        if parsed["method"].as_str() == Some("Target.setAutoAttach")
                            && parsed.get("sessionId").and_then(Value::as_str).is_some()
                        {
                            break frame;
                        }
                        let reply = browser.handle_command(&frame).await;
                        client.send_borrow_frame(borrow_mid_take_in, &reply).await;
                        client.grant_credits(borrow_mid_take_in, 1).await;
                    } else if let Some(reply_id) = msg.get("id").and_then(Value::as_u64) {
                        client.buffered_replies.insert(reply_id, msg);
                    } else {
                        client.buffered_notifications.push_back(msg);
                    }
                }
            })
            .await
            .expect("3b-i: borrow must reach page-session Target.setAutoAttach");
            client.cancel(borrow_mid_take_in).await;
            let ended_mid = tokio::time::timeout(
                Duration::from_secs(5),
                client.wait_reply(borrow_mid_take_in),
            )
            .await
            .expect("3b-i: borrow cancelled inside take_in must settle");
            assert_eq!(ended_mid["result"]["reason"], json!("cancelled"));
            let pages_mid = client
                .call("session.pages", json!({ "session_id": session_2 }))
                .await;
            assert_eq!(pages_mid["result"]["pages"], json!([page_2]));
            let closed_mid = browser.closed_targets().await;
            assert!(
                !closed_mid
                    .iter()
                    .any(|tid| tid == &target_1 || tid == &target_2),
                "3b-i: TakenIn::drop on borrowed page must never close user tab: {closed_mid:?}"
            );

            // (3b-ii) Cancel strictly AFTER `take_in` commits (during
            // `finish_relayed_page`'s `stream.publish(SESSION_PAGE)`): queue a
            // burst of `events.subscribe` commands ahead of `SESSION_PAGE` in
            // the event-stream actor mailbox so `Stream::run` hits its coop
            // yield boundary while `borrow_b` is parked inside
            // `finish_relayed_page`, then deliver `$/cancel(borrow_b)`.
            let mut hit_post_take_in_cancel = false;
            let mut trace = Vec::new();
            let mut burst_sub_ids = Vec::new();
            for yields in 1..=8 {
                client.buffered_notifications.clear();
                let borrow_b = client
                    .send_request(
                        "run.borrow",
                        json!({ "run_id": RUN, "target_id": target_1 }),
                    )
                    .await;
                client.grant_credits(borrow_b, 64).await;

                let last_take_in_cmd = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let msg = client.pump_one().await;
                        if msg.get("method").and_then(Value::as_str) == Some("$/borrow_command")
                            && msg["params"]["id"].as_u64() == Some(borrow_b)
                        {
                            let frame = msg["params"]["frame"].as_str().unwrap().to_owned();
                            let parsed: Value = serde_json::from_str(&frame).unwrap();
                            if parsed["method"].as_str() == Some("Target.setAutoAttach")
                                && parsed.get("sessionId").and_then(Value::as_str).is_some()
                            {
                                break frame;
                            }
                            let reply = browser.handle_command(&frame).await;
                            client.send_borrow_frame(borrow_b, &reply).await;
                            client.grant_credits(borrow_b, 1).await;
                        } else if let Some(reply_id) = msg.get("id").and_then(Value::as_u64) {
                            client.buffered_replies.insert(reply_id, msg);
                        } else {
                            client.buffered_notifications.push_back(msg);
                        }
                    }
                })
                .await
                .expect("3b-ii: borrow_b must reach page-session Target.setAutoAttach");

                let last_reply = browser.handle_command(&last_take_in_cmd).await;
                client.send_borrow_frame(borrow_b, &last_reply).await;
                client.grant_credits(borrow_b, 1).await;
                // Queue 160 `events.subscribe` commands into the same transport
                // write batch so the event stream actor yields on coop while
                // `borrow_b` is parked inside `finish_relayed_page`.
                for _ in 0..160 {
                    let id = client.send_request("events.subscribe", json!({})).await;
                    burst_sub_ids.push(id);
                }
                for _ in 0..yields {
                    tokio::task::yield_now().await;
                }
                client.cancel(borrow_b).await;

                let ended_b =
                    tokio::time::timeout(Duration::from_secs(5), client.wait_reply(borrow_b))
                        .await
                        .expect("3b-ii: borrow_b must settle promptly after $/cancel");
                assert_eq!(
                    ended_b["result"]["reason"],
                    json!("cancelled"),
                    "3b-ii (yields={yields}): expected cancelled: {ended_b}"
                );

                // Cancel burst subscriptions from this attempt.
                for id in burst_sub_ids.drain(..) {
                    client.cancel(id).await;
                }

                // Verify `session.pages` (also flushes notifications published before it).
                let pages_after = client
                    .call("session.pages", json!({ "session_id": session_2 }))
                    .await;
                assert_eq!(
                    pages_after["result"]["pages"],
                    json!([page_2]),
                    "3b-ii (yields={yields}): borrowed page must not be stranded in session.pages: {pages_after}"
                );

                let cookies_2 = client
                    .call("session.cookies", json!({ "session_id": session_2 }))
                    .await;
                assert!(
                    cookies_2.get("result").is_some(),
                    "3b-ii (yields={yields}): sibling Session must stay open: {cookies_2}"
                );

                let closed_3b = browser.closed_targets().await;
                assert!(
                    !closed_3b
                        .iter()
                        .any(|tid| tid == &target_1 || tid == &target_2),
                    "3b-ii (yields={yields}): user tabs must never be closed: {closed_3b:?}"
                );

                let mut saw_session_page = false;
                let mut saw_borrow_ready = false;
                for notif in &client.buffered_notifications {
                    match notif.get("method").and_then(Value::as_str) {
                        Some("$/borrow_ready")
                            if notif["params"]["id"].as_u64() == Some(borrow_b) =>
                        {
                            saw_borrow_ready = true;
                        }
                        Some("$/events") if notif["params"]["id"].as_u64() == Some(sub_id) => {
                            for ev in notif["params"]["events"].as_array().into_iter().flatten() {
                                if ev["event"] == "session.page"
                                    && ev["data"]["page_id"].as_str() != Some(page_2.as_str())
                                {
                                    saw_session_page = true;
                                }
                            }
                        }
                        _ => {}
                    }
                }
                trace.push((
                    yields,
                    saw_session_page,
                    saw_borrow_ready,
                    client.buffered_notifications.len(),
                ));
                if saw_session_page && !saw_borrow_ready {
                    hit_post_take_in_cancel = true;
                    break;
                }
            }
            assert!(
                hit_post_take_in_cancel,
                "3b: must hit post-take_in / pre-borrow_ready cancel window; trace={trace:?}"
            );

            client.cancel(on_id).await;
            let _ = client.wait_reply(on_id).await;
            client.cancel(sub_id).await;
            let _ = client.wait_reply(sub_id).await;
            client.cancel(borrow_2).await;
            let _ = client.wait_reply(borrow_2).await;
            let _ = client.call("run.finish", json!({ "run_id": RUN })).await;
            let _ = client
                .call("run.finish", json!({ "run_id": SECOND_RUN }))
                .await;
            client.close().await;
        };
        let deps = Dependencies {
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            ..dependencies(home.path())
        };
        let (ended, ()) = tokio::join!(eng.run_attached(Network::InMemory(network), deps), driver);
        assert!(ended.is_ok(), "engine ended with error: {ended:?}");
    });
}
