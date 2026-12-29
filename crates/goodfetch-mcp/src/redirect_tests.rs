//! Paused-clock integration tests for single-hop `run_moved` redirects across
//! unary calls, sequence calls (`run.records`, `export.stream`), and supervised
//! continuations in `goodfetch-mcp` (ADR 0055; spec #5151, ticket #5159).
#![expect(
    clippy::too_many_lines,
    reason = "multi-step paused-clock redirect scenarios verify handshake, progress, cancel, and cleanup invariants together"
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CancelledBy, ProductVersion, cancelled_call};
use goodfetch_protocol::group::RUN_MOVED;
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, Request, RequestId, TraceContext};
use goodfetch_protocol::page::{Navigated, PageResponse};
use rmcp::model::CallToolRequestParams;
use rmcp::service::{RoleClient, RunningService, ServiceExt as _};
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf,
};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::continuation::{ContinuationClock, ContinuationConfig, ContinuationLimits};
use crate::engine::{
    BoxedRead, BoxedWrite, CallMeta, DialFuture, EngineLink, EngineLinkConfig, ExpiryBudget,
    ProgressUpdate, RedirectDialError, RedirectDialer, SharedRedirectDialer,
};
use crate::profiles::{
    CONTINUATION_CANCEL_TOOL_NAME, CONTINUATION_READ_TOOL_NAME, ProfileName, ResolvedProfile,
};
use crate::resources::ResourceStore;
use crate::server::{McpServer, ServerOptions};
use crate::sync::{AtomicUsize, Mutex, Ordering};
use crate::transports;

fn paused_rt() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("paused runtime builds")
}

async fn poll_once<F: Future + Unpin>(mut fut: F) -> Option<F::Output> {
    std::future::poll_fn(|cx| match Pin::new(&mut fut).poll(cx) {
        Poll::Ready(val) => Poll::Ready(Some(val)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
}

async fn yield_turns(turns: usize) {
    for _ in 0..turns {
        tokio::task::yield_now().await;
    }
}

struct PeerIo {
    lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    write: WriteHalf<DuplexStream>,
}

impl PeerIo {
    fn new(stream: DuplexStream) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            lines: BufReader::new(read).lines(),
            write,
        }
    }

    async fn next_message(&mut self) -> Option<Message> {
        for _ in 0..800 {
            if let Some(res) = poll_once(Box::pin(self.lines.next_line())).await {
                return res
                    .expect("duplex read ok")
                    .map(|line| serde_json::from_str(&line).expect("valid JSON-RPC"));
            }
            tokio::task::yield_now().await;
        }
        panic!("no message arrived on PeerIo within 800 yields");
    }

    async fn expect_request(&mut self) -> Request {
        match self.next_message().await.expect("peer stream open") {
            Message::Request(req) => req,
            other => panic!("expected request, got {other:?}"),
        }
    }

    async fn expect_tool_request(&mut self) -> Request {
        loop {
            match self.next_message().await.expect("peer stream open") {
                Message::Request(req) if req.method == "events.subscribe" => {}
                Message::Notification(n) if n.method == "$/credit" => {}
                Message::Request(req) => return req,
                Message::Notification(_) | Message::Response(_) | Message::Error(_) => {}
            }
        }
    }

    async fn expect_cancel_for(&mut self, expected_id: &RequestId) {
        loop {
            let msg = self
                .next_message()
                .await
                .expect("$/cancel expected before EOF");
            let Message::Notification(notif) = msg else {
                panic!("expected $/cancel notification, got {msg:?}");
            };
            assert_eq!(notif.method, "$/cancel");
            let id = notif.params.unwrap()["id"].clone();
            if id == json!(2) && *expected_id != RequestId::Number(2) {
                continue;
            }
            assert_eq!(id, json!(expected_id));
            return;
        }
    }

    async fn expect_initial_sequence_credit(&mut self, expected_id: i64) {
        let credit = self.next_message().await.expect("initial $/credit");
        let Message::Notification(credit) = credit else {
            panic!("expected initial $/credit, got {credit:?}");
        };
        assert_eq!(credit.method, "$/credit");
        assert_eq!(credit.params.as_ref().unwrap()["id"], expected_id);
        assert_eq!(credit.params.as_ref().unwrap()["credits"], 32);
    }

    async fn expect_eof(&mut self) {
        for _ in 0..800 {
            if let Some(res) = poll_once(Box::pin(self.lines.next_line())).await {
                match res.expect("duplex read ok") {
                    None => return,
                    Some(line) => {
                        let msg: Message = serde_json::from_str(&line).expect("valid json");
                        if matches!(
                            msg,
                            Message::Notification(ref n)
                                if n.method == "$/credit"
                                    || (n.method == "$/cancel"
                                        && n.params.as_ref().and_then(|p| p.get("id"))
                                            == Some(&json!(2)))
                        ) {
                            continue;
                        }
                        panic!("expected EOF, got message: {msg:?}");
                    }
                }
            }
            tokio::task::yield_now().await;
        }
        panic!("expected peer EOF within 800 yields");
    }

    async fn send_json(&mut self, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("json encodes");
        bytes.push(b'\n');
        self.write.write_all(&bytes).await.expect("duplex write ok");
        self.write.flush().await.expect("duplex flush ok");
    }

    async fn reply_hello(&mut self, id: &RequestId, instance: &str, max_in_flight: Option<u64>) {
        let mut result = Map::new();
        result.insert("protocol_version".to_owned(), json!("0.1"));
        result.insert("product".to_owned(), json!("collie"));
        result.insert("product_version".to_owned(), json!("0.1.0"));
        result.insert("engine_instance".to_owned(), json!(instance));
        if let Some(cap) = max_in_flight {
            result.insert("max_calls_in_flight".to_owned(), json!(cap));
        }
        result.insert(
            "timeouts".to_owned(),
            json!([
                { "key": "timeout.navigation", "value": 5000, "layer": "default" }
            ]),
        );
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
        .await;
    }

    async fn reply_error(&mut self, id: &RequestId, error: &ErrorObject) {
        self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": error,
        }))
        .await;
    }
}

fn run_moved_err(advertise_url: Option<&str>) -> ErrorObject {
    let mut details = Map::new();
    details.insert("run_id".to_owned(), json!("run-moved-1"));
    if let Some(url) = advertise_url {
        details.insert("advertise_url".to_owned(), json!(url));
    }
    ErrorObject::from_definition(
        &RUN_MOVED,
        "Run moved to another Group member.".to_owned(),
        details,
    )
}

fn ok_navigation_value(url: &str) -> Value {
    serde_json::to_value(Navigated {
        response: Some(PageResponse {
            url: url.to_owned(),
            status: 200,
            status_text: "OK".to_owned(),
            headers: BTreeMap::new(),
            encoding: Some("UTF-8".to_owned()),
            request_id: "req-1".to_owned(),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        }),
    })
    .expect("Navigated encodes")
}

type DialCallback =
    Arc<dyn Fn(String) -> Result<(BoxedRead, BoxedWrite), RedirectDialError> + Send + Sync>;

struct ScriptedDialer {
    dials: Arc<AtomicUsize>,
    urls: Arc<Mutex<Vec<String>>>,
    handler: DialCallback,
}

impl ScriptedDialer {
    fn build(
        handler: impl Fn(String) -> Result<(BoxedRead, BoxedWrite), RedirectDialError>
        + Send
        + Sync
        + 'static,
    ) -> (
        SharedRedirectDialer,
        Arc<AtomicUsize>,
        Arc<Mutex<Vec<String>>>,
    ) {
        let dials = Arc::new(AtomicUsize::new(0));
        let urls = Arc::new(Mutex::new(Vec::new()));
        let dialer = SharedRedirectDialer::new(Self {
            dials: Arc::clone(&dials),
            urls: Arc::clone(&urls),
            handler: Arc::new(handler),
        });
        (dialer, dials, urls)
    }
}

impl RedirectDialer for ScriptedDialer {
    fn dial<'a>(&'a self, advertise_url: &'a str) -> DialFuture<'a> {
        self.dials.fetch_add(1, Ordering::AcqRel);
        self.urls.lock().push(advertise_url.to_owned());
        let url = advertise_url.to_owned();
        let handler = Arc::clone(&self.handler);
        Box::pin(async move { handler(url) })
    }
}

/// Spawns a scripted redirected target peer via `ScriptedDialer`, handling
/// duplex creation and splitting once so individual tests only script target
/// messages.
fn target_peer_dialer<F, Fut>(
    tasks: &TaskTracker,
    on_target: F,
) -> (
    SharedRedirectDialer,
    Arc<AtomicUsize>,
    Arc<Mutex<Vec<String>>>,
)
where
    F: Fn(String, PeerIo) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    let tasks = tasks.clone();
    let on_target = Arc::new(on_target);
    ScriptedDialer::build(move |url| {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (client_r, client_w) = tokio::io::split(client_io);
        let cb = Arc::clone(&on_target);
        tasks.spawn(async move {
            cb(url, PeerIo::new(server_io)).await;
        });
        Ok((Box::new(client_r), Box::new(client_w)))
    })
}

struct DropCounter(Arc<AtomicUsize>);

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

struct HangingDialer {
    dials: Arc<AtomicUsize>,
    started: Arc<Notify>,
    dropped: Arc<AtomicUsize>,
}

impl HangingDialer {
    fn build() -> (
        SharedRedirectDialer,
        Arc<AtomicUsize>,
        Arc<Notify>,
        Arc<AtomicUsize>,
    ) {
        let dials = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let dropped = Arc::new(AtomicUsize::new(0));
        let dialer = SharedRedirectDialer::new(Self {
            dials: Arc::clone(&dials),
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        });
        (dialer, dials, started, dropped)
    }
}

impl RedirectDialer for HangingDialer {
    fn dial<'a>(&'a self, _advertise_url: &'a str) -> DialFuture<'a> {
        self.dials.fetch_add(1, Ordering::AcqRel);
        let started = Arc::clone(&self.started);
        let mark = DropCounter(Arc::clone(&self.dropped));
        Box::pin(async move {
            let _mark = mark;
            started.notify_waiters();
            std::future::pending().await
        })
    }
}

async fn connect_primary(
    tasks: &TaskTracker,
    token: Option<&str>,
    dialer: Option<SharedRedirectDialer>,
    connect_timeout: Option<Duration>,
) -> (EngineLink, PeerIo) {
    connect_primary_with_cap(tasks, token, dialer, connect_timeout, Some(8)).await
}

async fn connect_primary_with_cap(
    tasks: &TaskTracker,
    token: Option<&str>,
    dialer: Option<SharedRedirectDialer>,
    connect_timeout: Option<Duration>,
    max_in_flight: Option<u64>,
) -> (EngineLink, PeerIo) {
    let (mcp_io, peer_io) = tokio::io::duplex(64 * 1024);
    let mut peer = PeerIo::new(peer_io);
    let config = EngineLinkConfig {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        token: token.map(str::to_owned),
        live_view_base_url: None,
        redirect_dialer: dialer,
        connect_timeout,
    };
    let conn = tasks.spawn(EngineLink::connect(mcp_io, config));
    let hello = peer.expect_request().await;
    assert_eq!(hello.method, "hello");
    peer.reply_hello(&hello.id, "primary-member", max_in_flight)
        .await;
    let (link, _) = conn
        .await
        .expect("connect task ok")
        .expect("primary connect ok");
    (link, peer)
}

async fn start_continuation_mcp(
    tasks: &TaskTracker,
    link: EngineLink,
    clock: ContinuationClock,
) -> RunningService<RoleClient, ()> {
    let continuation = ContinuationConfig {
        limits: ContinuationLimits {
            retention_ms: Some(60_000),
            max_concurrent_calls: Some(8),
            max_retained_bytes: Some(256 * 1024),
            max_read_bytes: Some(64 * 1024),
            max_wait_ms: Some(5_000),
        },
        clock,
    };
    let profile =
        ResolvedProfile::for_product(Product::Collie, ProfileName::Browser).with_continuation();
    let server = McpServer::new(
        ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile,
            resources: ResourceStore::default(),
            continuation: Some(continuation),
        },
        link,
    );
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (srv_r, srv_w) = tokio::io::split(server_io);
    tasks.spawn(async move {
        let _ = transports::serve_io(server, srv_r, srv_w).await;
    });
    let (cli_r, cli_w) = tokio::io::split(client_io);
    ().serve((cli_r, cli_w)).await.expect("rmcp client ready")
}

fn spawn_report_call(
    tasks: &TaskTracker,
    link: &EngineLink,
    cancel: CancellationToken,
) -> JoinHandle<Result<Value, ErrorObject>> {
    let link = link.clone();
    tasks.spawn(async move {
        link.call(
            "run.report",
            obj(json!({ "run_id": "run-moved-1" })),
            TraceContext::default(),
            None,
            CallMeta {
                cancellable: true,
                timeout_setting: None,
            },
            cancel,
        )
        .await
    })
}

fn spawn_records_call(
    tasks: &TaskTracker,
    link: &EngineLink,
) -> JoinHandle<Result<Value, ErrorObject>> {
    let link = link.clone();
    tasks.spawn(async move {
        link.call_records(
            obj(json!({ "run_id": "run-moved-1" })),
            TraceContext::default(),
            None,
            CallMeta {
                cancellable: true,
                timeout_setting: None,
            },
            CancellationToken::new(),
        )
        .await
    })
}

fn spawn_cancel_expecting_target(
    tasks: &TaskTracker,
    instance: &'static str,
    reply_cancelled: bool,
) -> (SharedRedirectDialer, Arc<Notify>, Arc<Notify>) {
    let seen = Arc::new(Notify::new());
    let done = Arc::new(Notify::new());
    let seen_cb = Arc::clone(&seen);
    let done_cb = Arc::clone(&done);
    let (dialer, _, _) = target_peer_dialer(tasks, move |_, mut target| {
        let seen = Arc::clone(&seen_cb);
        let done = Arc::clone(&done_cb);
        async move {
            let hello = target.expect_request().await;
            target.reply_hello(&hello.id, instance, Some(8)).await;
            let req = target.expect_tool_request().await;
            assert_eq!(req.id, RequestId::Number(3));
            seen.notify_one();
            target.expect_cancel_for(&RequestId::Number(3)).await;
            if reply_cancelled {
                target
                    .reply_error(
                        &req.id,
                        &cancelled_call(CancelledBy::Client, "cancelled on redirected target"),
                    )
                    .await;
            }
            target.expect_eof().await;
            done.notify_one();
        }
    });
    (dialer, seen, done)
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("expected JSON object, got {other}"),
    }
}

#[test]
fn unary_call_follows_single_hop_run_moved_forwards_meta_progress_and_closes_temp_link() {
    paused_rt().block_on(async {
        let tasks = TaskTracker::new();
        let target_done = Arc::new(Notify::new());
        let done_cb = Arc::clone(&target_done);

        let (dialer, dials, urls) = target_peer_dialer(&tasks, move |url, mut target| {
            let done = Arc::clone(&done_cb);
            async move {
                assert_eq!(url, "ws://127.0.0.1:9002");
                let hello = target.expect_request().await;
                assert_eq!(hello.id, RequestId::Number(1));
                assert_eq!(hello.method, "hello");
                let hp = hello.params.unwrap();
                assert_eq!(hp["surface"], "mcp");
                assert_eq!(hp["form"], "tool");
                assert_eq!(hp["needs"], "collie");
                assert_eq!(hp["product_version"], "0.1.0");
                assert_eq!(hp["token"], "secret-daemon-token");
                assert_eq!(hp["log_level"], "warn");
                target
                    .reply_hello(&hello.id, "target-member", Some(4))
                    .await;

                let req = target.expect_tool_request().await;
                assert_eq!(req.id, RequestId::Number(3));
                assert_eq!(req.method, "run.report");
                let params = req.params.unwrap();
                assert_eq!(params["run_id"], "run-moved-1");
                assert_eq!(
                    params["_meta"]["traceparent"],
                    "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
                );
                assert_eq!(params["_meta"]["tracestate"], "vendor=value");

                target
                    .send_json(&json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": { "call_id": 3, "message": "redirected target progress" }
                    }))
                    .await;
                target
                    .send_json(&json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "result": { "run_id": "run-moved-1", "owner": "target-member" }
                    }))
                    .await;

                target.expect_eof().await;
                done.notify_one();
            }
        });

        let (link, mut primary) = connect_primary(
            &tasks,
            Some("secret-daemon-token"),
            Some(dialer),
            Some(Duration::from_secs(5)),
        )
        .await;

        let (progress_tx, mut progress_rx) = mpsc::channel::<ProgressUpdate>(8);
        let trace = TraceContext {
            traceparent: Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_owned()),
            tracestate: Some("vendor=value".to_owned()),
        };
        let call_fut = tasks.spawn({
            let link = link.clone();
            async move {
                link.call(
                    "run.report",
                    obj(json!({ "run_id": "run-moved-1" })),
                    trace,
                    Some(progress_tx),
                    CallMeta {
                        cancellable: true,
                        timeout_setting: None,
                    },
                    CancellationToken::new(),
                )
                .await
            }
        });

        let primary_req = primary.expect_tool_request().await;
        assert_eq!(primary_req.method, "run.report");
        primary
            .reply_error(&primary_req.id, &run_moved_err(Some("ws://127.0.0.1:9002")))
            .await;

        let value = call_fut.await.unwrap().expect("redirected call succeeds");
        assert_eq!(value["owner"], "target-member");
        assert_eq!(dials.load(Ordering::Acquire), 1);
        assert_eq!(urls.lock().as_slice(), &["ws://127.0.0.1:9002"]);

        let update = progress_rx.recv().await.expect("progress forwarded");
        assert_eq!(update.message, "redirected target progress");

        target_done.notified().await;
        link.close().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn unary_call_cancel_mid_handshake_after_redirect_and_drop_closes_temp_link() {
    paused_rt().block_on(async {
        // Subcase A: cancel mid-handshake aborts dial task immediately.
        {
            let tasks = TaskTracker::new();
            let (dialer, dials, started, dropped) = HangingDialer::build();
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(30))).await;

            let cancel = CancellationToken::new();
            let call_fut = spawn_report_call(&tasks, &link, cancel.clone());
            let req = primary.expect_tool_request().await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9003")))
                .await;
            started.notified().await;
            assert_eq!(dials.load(Ordering::Acquire), 1);

            cancel.cancel();
            let err = call_fut
                .await
                .unwrap()
                .expect_err("cancelled mid-handshake");
            assert_eq!(err.data.code, "call_cancelled");
            yield_turns(20).await;
            assert_eq!(dropped.load(Ordering::Acquire), 1);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase B & C: cancel after redirect and drop mid-redirect both send $/cancel + close temp link.
        for drop_instead_of_cancel in [false, true] {
            let tasks = TaskTracker::new();
            let (dialer, target_seen, target_done) =
                spawn_cancel_expecting_target(&tasks, "target-cancel", false);
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;

            let cancel = CancellationToken::new();
            let mut call_handle = spawn_report_call(&tasks, &link, cancel.clone());
            let req = primary.expect_tool_request().await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9004")))
                .await;
            target_seen.notified().await;

            if drop_instead_of_cancel {
                call_handle.abort();
                let _ = (&mut call_handle).await;
            } else {
                cancel.cancel();
                let err = call_handle
                    .await
                    .unwrap()
                    .expect_err("cancelled after redirect");
                assert_eq!(err.data.code, "call_cancelled");
            }

            target_done.notified().await;
            link.close().await;
            tasks.close();
            tasks.wait().await;
        }
    });
}

#[test]
fn sequence_call_records_follows_run_moved_before_first_record_and_refuses_after_first_record() {
    paused_rt().block_on(async {
        // Subcase A: run_moved BEFORE first $/record -> redirects once with initial SEQUENCE_CREDITS.
        {
            let tasks = TaskTracker::new();
            let target_eof = Arc::new(Notify::new());
            let eof_cb = Arc::clone(&target_eof);

            let (dialer, dials, _) = target_peer_dialer(&tasks, move |_, mut target| {
                let eof = Arc::clone(&eof_cb);
                async move {
                    let hello = target.expect_request().await;
                    target
                        .reply_hello(&hello.id, "target-records", Some(4))
                        .await;
                    let req = target.expect_request().await;
                    assert_eq!(req.id, RequestId::Number(3));
                    assert_eq!(req.method, "run.records");
                    target.expect_initial_sequence_credit(3).await;

                    target
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "method": "$/record",
                            "params": { "id": 3, "record": { "title": "first" } }
                        }))
                        .await;
                    target
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "method": "$/record",
                            "params": { "id": 3, "record": { "title": "second" } }
                        }))
                        .await;
                    target
                        .send_json(&json!({ "jsonrpc": "2.0", "id": 3, "result": { "last": 2 } }))
                        .await;

                    target.expect_eof().await;
                    eof.notify_one();
                }
            });

            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;
            let call_fut = spawn_records_call(&tasks, &link);

            let req = primary.expect_tool_request().await;
            assert_eq!(req.method, "run.records");
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9010")))
                .await;

            let result = call_fut.await.unwrap().expect("call_records redirected ok");
            assert_eq!(dials.load(Ordering::Acquire), 1);
            assert_eq!(result["count"], 2);
            assert_eq!(result["records"][0]["title"], "first");
            assert_eq!(result["records"][1]["title"], "second");
            target_eof.notified().await;

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase B: run_moved AFTER first $/record -> zero dials, surfaces run_moved unchanged.
        {
            let tasks = TaskTracker::new();
            let (dialer, dials, _) =
                ScriptedDialer::build(|_| panic!("must not dial after $/record arrived"));
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;
            let call_fut = spawn_records_call(&tasks, &link);

            let req = primary.expect_tool_request().await;
            primary
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/record",
                    "params": { "id": req.id, "record": { "title": "already-streamed" } }
                }))
                .await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9011")))
                .await;

            let err = call_fut
                .await
                .unwrap()
                .expect_err("must not redirect after $/record");
            assert_eq!(err.data.code, "run_moved");
            assert_eq!(dials.load(Ordering::Acquire), 0);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }
    });
}

#[test]
fn sequence_stream_export_follows_run_moved_before_first_chunk_and_refuses_after_first_chunk() {
    paused_rt().block_on(async {
        // Subcase A: run_moved BEFORE first $/chunk -> redirects once with initial SEQUENCE_CREDITS.
        {
            let tasks = TaskTracker::new();
            let target_eof = Arc::new(Notify::new());
            let eof_cb = Arc::clone(&target_eof);

            let (dialer, dials, _) = target_peer_dialer(&tasks, move |_, mut target| {
                let eof = Arc::clone(&eof_cb);
                async move {
                    let hello = target.expect_request().await;
                    target
                        .reply_hello(&hello.id, "target-export", Some(4))
                        .await;
                    let req = target.expect_request().await;
                    assert_eq!(req.id, RequestId::Number(3));
                    assert_eq!(req.method, "export.stream");
                    assert_eq!(req.params.unwrap()["export_id"], "exp-42");
                    target.expect_initial_sequence_credit(3).await;

                    let b64 = data_encoding::BASE64.encode(b"redirected-export-bytes");
                    target
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "method": "$/chunk",
                            "params": { "id": 3, "data": b64 }
                        }))
                        .await;
                    target
                        .send_json(&json!({ "jsonrpc": "2.0", "id": 3, "result": {} }))
                        .await;

                    target.expect_eof().await;
                    eof.notify_one();
                }
            });

            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;
            let call_fut = tasks.spawn({
                let link = link.clone();
                async move {
                    link.stream_export(
                        "exp-42",
                        1024 * 1024,
                        TraceContext::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });

            let req = primary.expect_tool_request().await;
            assert_eq!(req.method, "export.stream");
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9012")))
                .await;

            let bytes = call_fut
                .await
                .unwrap()
                .expect("stream_export redirected ok");
            assert_eq!(bytes, b"redirected-export-bytes");
            assert_eq!(dials.load(Ordering::Acquire), 1);
            target_eof.notified().await;

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase B: run_moved AFTER first $/chunk -> zero dials, surfaces run_moved unchanged.
        {
            let tasks = TaskTracker::new();
            let (dialer, dials, _) =
                ScriptedDialer::build(|_| panic!("must not dial after $/chunk arrived"));
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;
            let call_fut = tasks.spawn({
                let link = link.clone();
                async move {
                    link.stream_export(
                        "exp-42",
                        1024 * 1024,
                        TraceContext::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });

            let req = primary.expect_tool_request().await;
            let b64 = data_encoding::BASE64.encode(b"chunk-one");
            primary
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/chunk",
                    "params": { "id": req.id, "data": b64 }
                }))
                .await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9013")))
                .await;

            let err = call_fut
                .await
                .unwrap()
                .expect_err("must not redirect after $/chunk");
            assert_eq!(err.data.code, "run_moved");
            assert_eq!(dials.load(Ordering::Acquire), 0);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }
    });
}

#[test]
fn supervised_continuation_follows_run_moved_forwards_progress_to_store_and_settles() {
    paused_rt().block_on(async {
        let tasks = TaskTracker::new();
        let target_eof = Arc::new(Notify::new());
        let release_target = Arc::new(Notify::new());
        let target_progress_sent = Arc::new(Notify::new());
        let eof_cb = Arc::clone(&target_eof);
        let release_cb = Arc::clone(&release_target);
        let progress_cb = Arc::clone(&target_progress_sent);

        let (dialer, dials, _) = target_peer_dialer(&tasks, move |_, mut target| {
            let eof = Arc::clone(&eof_cb);
            let release = Arc::clone(&release_cb);
            let progress_sent = Arc::clone(&progress_cb);
            async move {
                let hello = target.expect_request().await;
                target.reply_hello(&hello.id, "target-cont", Some(8)).await;

                let req = target.expect_tool_request().await;
                assert_eq!(req.id, RequestId::Number(3));
                assert_eq!(req.method, "page.goto");

                target
                    .send_json(&json!({
                        "jsonrpc": "2.0",
                        "method": "$/progress",
                        "params": { "call_id": 3, "message": "navigating on redirected owner" }
                    }))
                    .await;
                progress_sent.notify_one();

                release.notified().await;
                target
                    .send_json(&json!({
                        "jsonrpc": "2.0",
                        "id": 3,
                        "result": ok_navigation_value("https://redirected.example/")
                    }))
                    .await;

                target.expect_eof().await;
                eof.notify_one();
            }
        });

        let (link, mut primary) =
            connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;
        let client =
            start_continuation_mcp(&tasks, link, ContinuationClock::new(|| 1_700_000_000_000))
                .await;

        let start_res = client
            .call_tool(
                CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                    "page": "p1",
                    "url": "https://redirected.example/",
                    "continuation": { "wait_ms": 0 }
                }))),
            )
            .await
            .expect("initial continued call returns handle");
        let start_page = start_res.structured_content.as_ref().unwrap();
        assert_eq!(start_page["status"], "running");
        let cont_id = start_page["continuation_id"].as_str().unwrap().to_owned();

        let primary_req = primary.expect_tool_request().await;
        assert_eq!(primary_req.method, "page.goto");
        primary
            .reply_error(&primary_req.id, &run_moved_err(Some("ws://127.0.0.1:9020")))
            .await;

        target_progress_sent.notified().await;
        yield_turns(30).await;

        let mid_res = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": cont_id,
                        "cursor": 0,
                        "wait_ms": 0
                    }),
                )),
            )
            .await
            .expect("continuation_read mid-flight");
        let mid_page = mid_res.structured_content.as_ref().unwrap();
        assert_eq!(mid_page["status"], "running");
        assert!(
            mid_page["items"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["message"] == "navigating on redirected owner"),
            "redirected progress must be recorded in ContinuationStore: {mid_page}"
        );

        release_target.notify_one();
        target_eof.notified().await;
        yield_turns(30).await;

        let end_res = client
            .call_tool(
                CallToolRequestParams::new(CONTINUATION_READ_TOOL_NAME).with_arguments(obj(
                    json!({
                        "continuation_id": cont_id,
                        "cursor": mid_page["next_cursor"],
                        "wait_ms": 0
                    }),
                )),
            )
            .await
            .expect("continuation_read terminal");
        let end_page = end_res.structured_content.as_ref().unwrap();
        assert_eq!(end_page["status"], "completed");
        assert_eq!(
            end_page["result"]["response"]["url"],
            "https://redirected.example/"
        );
        assert_eq!(dials.load(Ordering::Acquire), 1);

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn supervised_cancel_routes_before_redirect_mid_handshake_after_redirect_and_on_drop() {
    paused_rt().block_on(async {
        // Subcase A: cancel requested BEFORE redirect arrives (primary races with run_moved).
        {
            let tasks = TaskTracker::new();
            let (dialer, dials, _) =
                ScriptedDialer::build(|_| panic!("must not dial once cancel was requested"));
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;

            let call = link
                .start_supervised_call(
                    "page.goto",
                    obj(json!({ "page": "p1", "url": "https://a.test/" })),
                    TraceContext::default(),
                    None,
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                )
                .unwrap();
            let handle = call.cancel_handle();
            let waiter = tasks.spawn(call.wait());

            let req = primary.expect_tool_request().await;
            handle.request_cancel();
            primary.expect_cancel_for(&req.id).await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9021")))
                .await;

            let err = waiter.await.unwrap().expect_err("surfaces run_moved");
            assert_eq!(err.data.code, "run_moved");
            assert_eq!(dials.load(Ordering::Acquire), 0);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase B: cancel MID-HANDSHAKE via continuation_cancel aborts dial immediately.
        {
            let tasks = TaskTracker::new();
            let (dialer, dials, started, dropped) = HangingDialer::build();
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(30))).await;
            let client =
                start_continuation_mcp(&tasks, link, ContinuationClock::new(|| 1_700_000_000_000))
                    .await;

            let start = client
                .call_tool(
                    CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                        "page": "p1",
                        "url": "https://hang.test/",
                        "continuation": { "wait_ms": 0 }
                    }))),
                )
                .await
                .unwrap();
            let cont_id = start.structured_content.as_ref().unwrap()["continuation_id"]
                .as_str()
                .unwrap()
                .to_owned();

            let req = primary.expect_tool_request().await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9022")))
                .await;
            started.notified().await;
            assert_eq!(dials.load(Ordering::Acquire), 1);

            let cancel_res = client
                .call_tool(
                    CallToolRequestParams::new(CONTINUATION_CANCEL_TOOL_NAME).with_arguments(obj(
                        json!({ "continuation_id": cont_id, "wait_ms": 1000 }),
                    )),
                )
                .await
                .unwrap();
            let page = cancel_res.structured_content.as_ref().unwrap();
            assert_eq!(page["status"], "cancelled");
            assert_eq!(page["cancellation"]["state"], "confirmed_cancelled");
            yield_turns(20).await;
            assert_eq!(dropped.load(Ordering::Acquire), 1);

            let _ = client.cancel().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase C: cancel AFTER redirect via continuation_cancel forwards $/cancel to temp link.
        {
            let tasks = TaskTracker::new();
            let (dialer, target_seen, target_eof) =
                spawn_cancel_expecting_target(&tasks, "target-sup-cancel", true);
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;
            let client =
                start_continuation_mcp(&tasks, link, ContinuationClock::new(|| 1_700_000_000_000))
                    .await;

            let start = client
                .call_tool(
                    CallToolRequestParams::new("page_goto").with_arguments(obj(json!({
                        "page": "p1",
                        "url": "https://cancel-after.test/",
                        "continuation": { "wait_ms": 0 }
                    }))),
                )
                .await
                .unwrap();
            let cont_id = start.structured_content.as_ref().unwrap()["continuation_id"]
                .as_str()
                .unwrap()
                .to_owned();

            let req = primary.expect_tool_request().await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9023")))
                .await;
            target_seen.notified().await;

            let cancel_res = client
                .call_tool(
                    CallToolRequestParams::new(CONTINUATION_CANCEL_TOOL_NAME).with_arguments(obj(
                        json!({ "continuation_id": cont_id, "wait_ms": 1000 }),
                    )),
                )
                .await
                .unwrap();
            let page = cancel_res.structured_content.as_ref().unwrap();
            assert_eq!(page["status"], "cancelled");
            assert_eq!(page["cancellation"]["state"], "confirmed_cancelled");
            target_eof.notified().await;

            let _ = client.cancel().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase D: dropping SupervisedEngineCall::wait mid-redirect cancels BEFORE closing temp link.
        {
            let tasks = TaskTracker::new();
            let (dialer, target_seen, target_done) =
                spawn_cancel_expecting_target(&tasks, "target-drop", false);
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;

            let call = link
                .start_supervised_call(
                    "page.goto",
                    obj(json!({ "page": "p1", "url": "https://drop.test/" })),
                    TraceContext::default(),
                    None,
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                )
                .unwrap();
            let mut waiter = tasks.spawn(call.wait());

            let req = primary.expect_tool_request().await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9024")))
                .await;
            target_seen.notified().await;

            waiter.abort();
            let _ = (&mut waiter).await;
            target_done.notified().await;

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }
    });
}

#[test]
fn supervised_continuation_honors_expiry_and_handshake_budget() {
    paused_rt().block_on(async {
        // Subcase A: already past admission-fixed expiry when run_moved arrives -> zero dials.
        {
            let tasks = TaskTracker::new();
            let (dialer, dials, _) = ScriptedDialer::build(|_| panic!("must not dial past expiry"));
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;

            let now_ms = Arc::new(Mutex::new(1000_u64));
            let clock_reader = Arc::clone(&now_ms);
            let call = link
                .start_supervised_call(
                    "page.goto",
                    obj(json!({ "page": "p1", "url": "https://expired.test/" })),
                    TraceContext::default(),
                    None,
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                )
                .unwrap()
                .with_expiry(ExpiryBudget::from_clock_ms(
                    move || *clock_reader.lock(),
                    2000,
                ));
            let waiter = tasks.spawn(call.wait());

            let req = primary.expect_tool_request().await;
            *now_ms.lock() = 2000;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9030")))
                .await;

            let err = waiter.await.unwrap().expect_err("refuses past expiry");
            assert_eq!(err.data.code, "run_moved");
            assert_eq!(dials.load(Ordering::Acquire), 0);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase B & C: handshake clamps to min(connect_timeout, remaining_expiry).
        for (connect_ms, expiry_ms, expected_timeout_ms) in [
            (5_000_u64, 150_u64, 150_u64),
            (200_u64, 60_000_u64, 200_u64),
        ] {
            let tasks = TaskTracker::new();
            let (dialer, dials, started, _dropped) = HangingDialer::build();
            let (link, mut primary) = connect_primary(
                &tasks,
                None,
                Some(dialer),
                Some(Duration::from_millis(connect_ms)),
            )
            .await;

            let start = goodfetch_rpc_client::deadline::now();
            let call = link
                .start_supervised_call(
                    "page.goto",
                    obj(json!({ "page": "p1", "url": "https://budget.test/" })),
                    TraceContext::default(),
                    None,
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                )
                .unwrap()
                .with_expiry(ExpiryBudget::from_clock_ms(
                    move || {
                        goodfetch_rpc_client::deadline::elapsed_millis(
                            start,
                            goodfetch_rpc_client::deadline::now(),
                        )
                    },
                    expiry_ms,
                ));
            let waiter = tasks.spawn(call.wait());

            let req = primary.expect_tool_request().await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9031")))
                .await;
            started.notified().await;

            tokio::time::advance(Duration::from_millis(expected_timeout_ms - 1)).await;
            yield_turns(10).await;
            assert!(!waiter.is_finished(), "must not expire early");

            tokio::time::advance(Duration::from_millis(2)).await;
            let err = waiter
                .await
                .unwrap()
                .expect_err("must expire at tighter bound");
            assert_eq!(err.data.code, "deadline_exceeded");
            assert_eq!(dials.load(Ordering::Acquire), 1);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }
    });
}

#[test]
fn fail_closed_no_dialer_missing_or_invalid_url_and_second_run_moved() {
    paused_rt().block_on(async {
        // Subcase A: no RedirectDialer (InMemory) -> unary and supervised surface run_moved unchanged.
        {
            let tasks = TaskTracker::new();
            let (link, mut primary) = connect_primary(&tasks, None, None, None).await;

            let unary = spawn_report_call(&tasks, &link, CancellationToken::new());
            let req = primary.expect_tool_request().await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9040")))
                .await;
            assert_eq!(unary.await.unwrap().unwrap_err().data.code, "run_moved");

            let sup = link
                .start_supervised_call(
                    "page.goto",
                    obj(json!({ "page": "p1", "url": "https://a.test/" })),
                    TraceContext::default(),
                    None,
                    CallMeta::default(),
                )
                .unwrap();
            let sup_wait = tasks.spawn(sup.wait());
            let req2 = primary.expect_tool_request().await;
            primary
                .reply_error(&req2.id, &run_moved_err(Some("ws://127.0.0.1:9040")))
                .await;
            assert_eq!(sup_wait.await.unwrap().unwrap_err().data.code, "run_moved");

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase B & C: missing advertise_url, blank advertise_url, and InvalidUrl from dialer.
        {
            let tasks = TaskTracker::new();
            let (dialer, dials, _) = ScriptedDialer::build(|_| Err(RedirectDialError::InvalidUrl));
            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;

            for (case_url, expected_dials) in [
                (None, 0_usize),
                (Some("   "), 0_usize),
                (Some("ws://remote.invalid:7878"), 1_usize),
            ] {
                let fut = spawn_report_call(&tasks, &link, CancellationToken::new());
                let req = primary.expect_tool_request().await;
                let expected_err = run_moved_err(case_url);
                primary.reply_error(&req.id, &expected_err).await;
                let err = fut.await.unwrap().expect_err("surfaces original run_moved");
                assert_eq!(err, expected_err);
                assert_eq!(dials.load(Ordering::Acquire), expected_dials);
            }

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase D: second consecutive run_moved from redirected target -> surfaces unchanged, 1 dial, temp link closed.
        {
            let tasks = TaskTracker::new();
            let target_eof = Arc::new(Notify::new());
            let eof_cb = Arc::clone(&target_eof);
            let second_err = run_moved_err(Some("ws://127.0.0.1:9042"));
            let err_cb = second_err.clone();

            let (dialer, dials, _) = target_peer_dialer(&tasks, move |_, mut target| {
                let eof = Arc::clone(&eof_cb);
                let err = err_cb.clone();
                async move {
                    let hello = target.expect_request().await;
                    target.reply_hello(&hello.id, "target-hop-1", Some(4)).await;
                    let req = target.expect_tool_request().await;
                    assert_eq!(req.id, RequestId::Number(3));
                    target.reply_error(&req.id, &err).await;
                    target.expect_eof().await;
                    eof.notify_one();
                }
            });

            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;

            let fut = spawn_report_call(&tasks, &link, CancellationToken::new());
            let req = primary.expect_tool_request().await;
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9041")))
                .await;

            let err = fut
                .await
                .unwrap()
                .expect_err("second consecutive run_moved surfaces unchanged");
            assert_eq!(err, second_err);
            assert_eq!(dials.load(Ordering::Acquire), 1);
            target_eof.notified().await;

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }
    });
}

#[test]
fn queued_first_dispatched_timeout_preserved_across_unary_sequence_and_supervised_run_moved() {
    paused_rt().block_on(async {
        // Subcase A: unary call queued behind cap=1 preserves exact reduced first-dispatched timeout
        // across RTT and redirect handshake; default-governed call refreshes defaults on target.
        {
            let tasks = TaskTracker::new();
            let target_eof = Arc::new(Notify::new());
            let eof_cb = Arc::clone(&target_eof);

            let (dialer, dials, _) = target_peer_dialer(&tasks, move |url, mut target| {
                let eof = Arc::clone(&eof_cb);
                async move {
                    let hello = target.expect_request().await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    target
                        .reply_hello(&hello.id, "target-timeout", Some(4))
                        .await;
                    let req = target.expect_tool_request().await;
                    if url.ends_with(":9051") {
                        assert_eq!(req.method, "page.goto");
                        assert_eq!(
                            req.params.as_ref().unwrap()["timeout"],
                            json!(3_800),
                            "unary redirect must send exact first-dispatched timeout"
                        );
                    } else {
                        assert_eq!(req.method, "page.goto");
                        assert!(
                            req.params.as_ref().unwrap().get("timeout").is_none(),
                            "default-governed redirect must leave timeout absent on target"
                        );
                    }
                    target
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "id": req.id,
                            "result": ok_navigation_value("https://preserved.example/")
                        }))
                        .await;
                    target.expect_eof().await;
                    eof.notify_one();
                }
            });

            let (link, mut primary) = connect_primary_with_cap(
                &tasks,
                None,
                Some(dialer),
                Some(Duration::from_secs(10)),
                Some(1),
            )
            .await;

            // Explicit timeout: 5000 ms, queued 1200 ms -> first-dispatched 3800 ms.
            let blocker = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "engine.info",
                        Map::new(),
                        TraceContext::default(),
                        None,
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            let blocker_req = primary.expect_tool_request().await;
            let goto = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "page.goto",
                        obj(json!({ "page": "p1", "url": "https://a.test/", "timeout": 5_000 })),
                        TraceContext::default(),
                        None,
                        CallMeta {
                            cancellable: true,
                            timeout_setting: Some("timeout.navigation"),
                        },
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            yield_turns(20).await;
            tokio::time::advance(Duration::from_millis(1_200)).await;
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": blocker_req.id, "result": {} }))
                .await;
            blocker.await.unwrap().expect("blocker ok");

            let primary_goto = primary.expect_tool_request().await;
            assert_eq!(
                primary_goto.params.as_ref().unwrap()["timeout"],
                json!(3_800)
            );
            tokio::time::advance(Duration::from_millis(250)).await;
            primary
                .reply_error(
                    &primary_goto.id,
                    &run_moved_err(Some("ws://127.0.0.1:9051")),
                )
                .await;
            goto.await.unwrap().expect("unary redirected ok");
            target_eof.notified().await;

            // Default-governed call (no explicit timeout): queued 1000 ms -> target gets no wire timeout.
            let blocker2 = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "engine.info",
                        Map::new(),
                        TraceContext::default(),
                        None,
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            let second_blocker_req = primary.expect_tool_request().await;
            let default_goto = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "page.goto",
                        obj(json!({ "page": "p1", "url": "https://default.test/" })),
                        TraceContext::default(),
                        None,
                        CallMeta {
                            cancellable: true,
                            timeout_setting: Some("timeout.navigation"),
                        },
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            yield_turns(20).await;
            tokio::time::advance(Duration::from_millis(1_000)).await;
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": second_blocker_req.id, "result": {} }))
                .await;
            blocker2.await.unwrap().expect("blocker2 ok");

            let primary_default = primary.expect_tool_request().await;
            assert!(
                primary_default
                    .params
                    .as_ref()
                    .unwrap()
                    .get("timeout")
                    .is_none()
            );
            primary
                .reply_error(
                    &primary_default.id,
                    &run_moved_err(Some("ws://127.0.0.1:9052")),
                )
                .await;
            default_goto.await.unwrap().expect("default redirected ok");
            target_eof.notified().await;
            assert_eq!(dials.load(Ordering::Acquire), 2);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase B: handshake clamps connect_timeout (10 s) against first_dispatched_timeout_ms (150 ms).
        {
            let tasks = TaskTracker::new();
            let (dialer, dials, started, _dropped) = HangingDialer::build();
            let (link, mut primary) = connect_primary_with_cap(
                &tasks,
                None,
                Some(dialer),
                Some(Duration::from_secs(10)),
                Some(1),
            )
            .await;

            let blocker = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "engine.info",
                        Map::new(),
                        TraceContext::default(),
                        None,
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            let blocker_req = primary.expect_tool_request().await;
            let goto = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "page.goto",
                        obj(json!({ "page": "p1", "url": "https://clamp.test/", "timeout": 500 })),
                        TraceContext::default(),
                        None,
                        CallMeta {
                            cancellable: true,
                            timeout_setting: Some("timeout.navigation"),
                        },
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            yield_turns(20).await;
            tokio::time::advance(Duration::from_millis(350)).await;
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": blocker_req.id, "result": {} }))
                .await;
            blocker.await.unwrap().expect("blocker ok");

            let req = primary.expect_tool_request().await;
            assert_eq!(req.params.as_ref().unwrap()["timeout"], json!(150));
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9053")))
                .await;
            started.notified().await;

            tokio::time::advance(Duration::from_millis(149)).await;
            yield_turns(10).await;
            assert!(!goto.is_finished(), "must not expire before 150 ms");
            tokio::time::advance(Duration::from_millis(2)).await;
            let err = goto.await.unwrap().expect_err("must expire at 150 ms");
            assert_eq!(err.data.code, "deadline_exceeded");
            assert_eq!(dials.load(Ordering::Acquire), 1);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase C: sequence call (`call_records`) preserves first_dispatched_timeout_ms across run_moved.
        {
            let tasks = TaskTracker::new();
            let target_eof = Arc::new(Notify::new());
            let eof_cb = Arc::clone(&target_eof);

            let (dialer, dials, _) = target_peer_dialer(&tasks, move |_, mut target| {
                let eof = Arc::clone(&eof_cb);
                async move {
                    let hello = target.expect_request().await;
                    target
                        .reply_hello(&hello.id, "target-seq-timeout", Some(4))
                        .await;
                    let req = target.expect_request().await;
                    assert_eq!(req.method, "run.records");
                    assert_eq!(req.params.as_ref().unwrap()["timeout"], json!(3_000));
                    target.expect_initial_sequence_credit(3).await;
                    target
                        .send_json(&json!({ "jsonrpc": "2.0", "id": 3, "result": { "last": 0 } }))
                        .await;
                    target.expect_eof().await;
                    eof.notify_one();
                }
            });

            let (link, mut primary) = connect_primary_with_cap(
                &tasks,
                None,
                Some(dialer),
                Some(Duration::from_secs(10)),
                Some(1),
            )
            .await;

            let blocker = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "engine.info",
                        Map::new(),
                        TraceContext::default(),
                        None,
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            let blocker_req = primary.expect_tool_request().await;
            let seq = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call_records(
                        obj(json!({ "run_id": "run-moved-1", "timeout": 4_000 })),
                        TraceContext::default(),
                        None,
                        CallMeta {
                            cancellable: true,
                            timeout_setting: Some("timeout.navigation"),
                        },
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            yield_turns(20).await;
            tokio::time::advance(Duration::from_millis(1_000)).await;
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": blocker_req.id, "result": {} }))
                .await;
            blocker.await.unwrap().expect("blocker ok");

            let req = primary.expect_tool_request().await;
            assert_eq!(req.method, "run.records");
            assert_eq!(req.params.as_ref().unwrap()["timeout"], json!(3_000));
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9054")))
                .await;
            seq.await.unwrap().expect("sequence redirected ok");
            assert_eq!(dials.load(Ordering::Acquire), 1);
            target_eof.notified().await;

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase D: supervised continuation preserves first_dispatched_timeout_ms across run_moved.
        {
            let tasks = TaskTracker::new();
            let target_eof = Arc::new(Notify::new());
            let eof_cb = Arc::clone(&target_eof);

            let (dialer, dials, _) = target_peer_dialer(&tasks, move |_, mut target| {
                let eof = Arc::clone(&eof_cb);
                async move {
                    let hello = target.expect_request().await;
                    target
                        .reply_hello(&hello.id, "target-sup-timeout", Some(4))
                        .await;
                    let req = target.expect_tool_request().await;
                    assert_eq!(req.method, "page.goto");
                    assert_eq!(req.params.as_ref().unwrap()["timeout"], json!(2_500));
                    target
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "id": req.id,
                            "result": ok_navigation_value("https://sup-preserved.example/")
                        }))
                        .await;
                    target.expect_eof().await;
                    eof.notify_one();
                }
            });

            let (link, mut primary) = connect_primary_with_cap(
                &tasks,
                None,
                Some(dialer),
                Some(Duration::from_secs(10)),
                Some(1),
            )
            .await;

            let blocker = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "engine.info",
                        Map::new(),
                        TraceContext::default(),
                        None,
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            let blocker_req = primary.expect_tool_request().await;
            let sup = link
                .start_supervised_call(
                    "page.goto",
                    obj(json!({ "page": "p1", "url": "https://sup.test/", "timeout": 4_000 })),
                    TraceContext::default(),
                    None,
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                )
                .unwrap();
            let waiter = tasks.spawn(sup.wait());
            yield_turns(20).await;
            tokio::time::advance(Duration::from_millis(1_500)).await;
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": blocker_req.id, "result": {} }))
                .await;
            blocker.await.unwrap().expect("blocker ok");

            let req = primary.expect_tool_request().await;
            assert_eq!(req.params.as_ref().unwrap()["timeout"], json!(2_500));
            primary
                .reply_error(&req.id, &run_moved_err(Some("ws://127.0.0.1:9055")))
                .await;
            waiter.await.unwrap().expect("supervised redirected ok");
            assert_eq!(dials.load(Ordering::Acquire), 1);
            target_eof.notified().await;

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }
    });
}

#[test]
fn per_run_events_subscribe_follows_stream_redirect_routes_progress_tears_down_at_refcount_zero_and_respects_cap_one()
 {
    const VALID_RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";

    paused_rt().block_on(async {
        // Subcase A: ref-counted per-Run events.subscribe follows single-hop StreamRedirect
        // carrying after, routes RunProgress & NeedsYouChanged to active calls, keeps temp WS
        // open while refcount == 1, and immediately cancels + closes temp WS at refcount == 0.
        {
            let tasks = TaskTracker::new();
            let target_ready = Arc::new(Notify::new());
            let send_second_event = Arc::new(Notify::new());
            let target_eof = Arc::new(Notify::new());
            let ready_cb = Arc::clone(&target_ready);
            let second_cb = Arc::clone(&send_second_event);
            let eof_cb = Arc::clone(&target_eof);

            let (dialer, dials, _) = target_peer_dialer(&tasks, move |url, mut target| {
                let ready = Arc::clone(&ready_cb);
                let second = Arc::clone(&second_cb);
                let eof = Arc::clone(&eof_cb);
                async move {
                    assert_eq!(url, "ws://127.0.0.1:9060");
                    let hello = target.expect_request().await;
                    target
                        .reply_hello(&hello.id, "target-events-member", Some(8))
                        .await;
                    let sub = target.expect_request().await;
                    assert_eq!(sub.method, "events.subscribe");
                    let sub_params = sub.params.as_ref().unwrap();
                    assert_eq!(sub_params["run_id"], VALID_RUN_ID);
                    assert_eq!(
                        sub_params["after"],
                        json!({ "engine_instance": "primary-member", "position": 4 })
                    );
                    let credit = target.next_message().await.expect("initial $/credit");
                    assert!(matches!(credit, Message::Notification(n) if n.method == "$/credit"));

                    target
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "method": "$/events",
                            "params": {
                                "id": sub.id,
                                "events": [
                                    {
                                        "position": 9,
                                        "event": "run.progress",
                                        "data": {
                                            "run_id": VALID_RUN_ID,
                                            "position": 9,
                                            "at": "2026-01-01T00:00:00Z",
                                            "lifecycle": "running",
                                            "writer": "live",
                                            "epoch": 1,
                                            "pauses": [],
                                            "last": false,
                                            "message": "redirected-run-progress"
                                        }
                                    },
                                    {
                                        "position": 10,
                                        "event": "needs_you.changed",
                                        "data": {
                                            "run_id": VALID_RUN_ID,
                                            "kind": "approval"
                                        }
                                    }
                                ]
                            }
                        }))
                        .await;
                    ready.notify_one();

                    // After first call ends (refcount 2 -> 1), temp WS must stay alive and deliver.
                    second.notified().await;
                    target
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "method": "$/events",
                            "params": {
                                "id": sub.id,
                                "events": [{
                                    "position": 11,
                                    "event": "run.progress",
                                    "data": {
                                        "run_id": VALID_RUN_ID,
                                        "position": 11,
                                        "at": "2026-01-01T00:00:01Z",
                                        "lifecycle": "running",
                                        "writer": "live",
                                        "epoch": 1,
                                        "pauses": [],
                                        "last": false,
                                        "message": "after-first-call-ended"
                                    }
                                }]
                            }
                        }))
                        .await;

                    // Once second call ends (refcount 1 -> 0), temp WS receives $/cancel and EOF immediately.
                    target.expect_eof().await;
                    eof.notify_one();
                }
            });

            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;

            let (p1_tx, mut p1_rx) = mpsc::channel::<ProgressUpdate>(16);
            let (p2_tx, mut p2_rx) = mpsc::channel::<ProgressUpdate>(16);

            let call1 = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "run.report",
                        obj(json!({ "run_id": VALID_RUN_ID })),
                        TraceContext::default(),
                        Some(p1_tx),
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });

            // Primary sees per-Run events.subscribe { run_id }, $/credit, then call1.
            let sub_req = primary.expect_request().await;
            assert_eq!(sub_req.method, "events.subscribe");
            assert_eq!(sub_req.params.as_ref().unwrap()["run_id"], VALID_RUN_ID);
            let call1_req = primary.expect_tool_request().await;
            assert_eq!(call1_req.method, "run.report");

            // Second concurrent progress call on same Run reuses the ref-counted Subscription.
            let call2 = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "run.report",
                        obj(json!({ "run_id": VALID_RUN_ID })),
                        TraceContext::default(),
                        Some(p2_tx),
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });
            let call2_req = primary.expect_request().await;
            assert_eq!(
                call2_req.method, "run.report",
                "second call on same Run must share per-Run Subscription without a second events.subscribe"
            );

            // Primary sends one event at pos 4, then StreamRedirect to target.
            primary
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "method": "$/events",
                    "params": {
                        "id": sub_req.id,
                        "events": [{
                            "position": 4,
                            "event": "run.progress",
                            "data": {
                                "run_id": VALID_RUN_ID,
                                "position": 4,
                                "at": "2026-01-01T00:00:00Z",
                                "lifecycle": "running",
                                "writer": "live",
                                "epoch": 1,
                                "pauses": [],
                                "last": false,
                                "message": "primary-progress"
                            }
                        }]
                    }
                }))
                .await;
            primary
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": sub_req.id,
                    "result": {
                        "redirect": {
                            "url": "ws://127.0.0.1:9060",
                            "owner": "member-b"
                        }
                    }
                }))
                .await;

            target_ready.notified().await;
            yield_turns(20).await;

            // Both active calls received primary + redirected RunProgress + NeedsYouChanged.
            let mut got1 = Vec::new();
            while let Ok(u) = p1_rx.try_recv() {
                got1.push(u.message);
            }
            let mut got2 = Vec::new();
            while let Ok(u) = p2_rx.try_recv() {
                got2.push(u.message);
            }
            assert!(got1.iter().any(|m| m.contains("redirected-run-progress")), "{got1:?}");
            assert!(got1.iter().any(|m| m.contains("Waiting for a person (approval)")), "{got1:?}");
            assert!(got2.iter().any(|m| m.contains("redirected-run-progress")), "{got2:?}");
            assert!(got2.iter().any(|m| m.contains("Waiting for a person (approval)")), "{got2:?}");

            // Complete call1 (refcount 2 -> 1): redirected WS remains active.
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": call1_req.id, "result": { "done": 1 } }))
                .await;
            call1.await.unwrap().expect("call1 ok");

            send_second_event.notify_one();
            let after_first = p2_rx.recv().await.expect("call2 still receives progress");
            assert!(after_first.message.contains("after-first-call-ended"), "{after_first:?}");

            // Complete call2 (refcount 1 -> 0): temp redirected WS must close immediately.
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": call2_req.id, "result": { "done": 2 } }))
                .await;
            call2.await.unwrap().expect("call2 ok");
            target_eof.notified().await;
            assert_eq!(dials.load(Ordering::Acquire), 1);

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase B: second consecutive StreamRedirect fails closed (1 dial, temp WS closes cleanly).
        {
            let tasks = TaskTracker::new();
            let target_eof = Arc::new(Notify::new());
            let eof_cb = Arc::clone(&target_eof);

            let (dialer, dials, _) = target_peer_dialer(&tasks, move |_, mut target| {
                let eof = Arc::clone(&eof_cb);
                async move {
                    let hello = target.expect_request().await;
                    target
                        .reply_hello(&hello.id, "target-hop-1", Some(8))
                        .await;
                    let sub = target.expect_request().await;
                    assert_eq!(sub.method, "events.subscribe");
                    target
                        .send_json(&json!({
                            "jsonrpc": "2.0",
                            "id": sub.id,
                            "result": {
                                "redirect": {
                                    "url": "ws://127.0.0.1:9062",
                                    "owner": "member-c"
                                }
                            }
                        }))
                        .await;
                    target.expect_eof().await;
                    eof.notify_one();
                }
            });

            let (link, mut primary) =
                connect_primary(&tasks, None, Some(dialer), Some(Duration::from_secs(5))).await;
            let (p_tx, _p_rx) = mpsc::channel::<ProgressUpdate>(8);
            let call = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "run.report",
                        obj(json!({ "run_id": VALID_RUN_ID })),
                        TraceContext::default(),
                        Some(p_tx),
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });

            let sub_req = primary.expect_request().await;
            assert_eq!(sub_req.method, "events.subscribe");
            let call_req = primary.expect_tool_request().await;
            primary
                .send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": sub_req.id,
                    "result": {
                        "redirect": {
                            "url": "ws://127.0.0.1:9061",
                            "owner": "member-b"
                        }
                    }
                }))
                .await;

            target_eof.notified().await;
            assert_eq!(dials.load(Ordering::Acquire), 1);
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": call_req.id, "result": { "ok": true } }))
                .await;
            call.await.unwrap().expect("primary call finishes cleanly");

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }

        // Subcase C: max_calls_in_flight == 1 guard skips local events.subscribe so call never deadlocks.
        {
            let tasks = TaskTracker::new();
            let (link, mut primary) = connect_primary_with_cap(
                &tasks,
                None,
                None,
                Some(Duration::from_secs(5)),
                Some(1),
            )
            .await;

            let (p_tx, _p_rx) = mpsc::channel::<ProgressUpdate>(8);
            let call = tasks.spawn({
                let link = link.clone();
                async move {
                    link.call(
                        "run.report",
                        obj(json!({ "run_id": VALID_RUN_ID })),
                        TraceContext::default(),
                        Some(p_tx),
                        CallMeta::default(),
                        CancellationToken::new(),
                    )
                    .await
                }
            });

            let first = primary.expect_request().await;
            assert_eq!(
                first.method, "run.report",
                "cap == 1 must skip events.subscribe and dispatch the tool call directly"
            );
            primary
                .send_json(&json!({ "jsonrpc": "2.0", "id": first.id, "result": { "ok": true } }))
                .await;
            call.await.unwrap().expect("cap == 1 call succeeds without deadlock");

            link.close().await;
            tasks.close();
            tasks.wait().await;
        }
    });
}
