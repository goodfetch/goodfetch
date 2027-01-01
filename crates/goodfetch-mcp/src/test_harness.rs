//! Shared in-memory duplex `FakeEngine` and paused-clock test helpers for
//! `goodfetch-mcp` unit and integration tests.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CANCEL, CancelParams, ProductVersion};
use goodfetch_protocol::events::{CREDIT, CreditParams, EVENTS_SUBSCRIBE};
use goodfetch_protocol::jsonrpc::{ErrorObject, Message, Request, RequestId};
use goodfetch_protocol::log::{LOG, LogEvent, LogLevel};
use rmcp::service::{RoleClient, RunningService, Service, ServiceExt as _};
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader, DuplexStream,
    ReadHalf, WriteHalf,
};
use tokio::task::JoinHandle;
use tokio_util::task::TaskTracker;

use crate::engine::{EngineLink, EngineLinkBounds, EngineLinkConfig};
use crate::profiles::ResolvedProfile;
use crate::resources::ResourceStore;
use crate::server::{McpServer, ServerOptions};
use crate::transports;

pub(crate) const PRODUCT_VERSION: &str = "0.1.0";

pub(crate) fn server_options(product: Product, profile: ResolvedProfile) -> ServerOptions {
    ServerOptions {
        product,
        profile,
        version: PRODUCT_VERSION.to_owned(),
        resources: ResourceStore::default(),
        continuation: None,
    }
}

/// Hold both test tasks until their results have been checked. A dropped
/// engine task can otherwise turn a failed assertion into an expected EOF.
pub(crate) struct InMemoryServer<C: Service<RoleClient>> {
    pub(crate) client: RunningService<RoleClient, C>,
    engine: JoinHandle<()>,
    server: JoinHandle<Result<(), transports::TransportError>>,
}

impl<C: Service<RoleClient>> InMemoryServer<C> {
    pub(crate) async fn start<Fut>(
        handler: C,
        options: ServerOptions,
        live_view_base_url: Option<String>,
        engine_fn: impl FnOnce(DuplexStream) -> Fut,
    ) -> Self
    where
        Fut: Future<Output = ()> + Send + 'static,
    {
        let tasks = TaskTracker::new();
        let (engine_io, peer) = tokio::io::duplex(DUPLEX_BUF_BYTES);
        let engine = tasks.spawn(engine_fn(peer));
        let config = EngineLinkConfig {
            live_view_base_url,
            ..link_config(options.product)
        };
        let (link, _) = EngineLink::connect(engine_io, config)
            .await
            .expect("engine link hello succeeded");

        let (client_io, server_io) = tokio::io::duplex(DUPLEX_BUF_BYTES);
        let (read, write) = tokio::io::split(server_io);
        let server = tasks.spawn(transports::serve_io(
            McpServer::new(options, link),
            read,
            write,
        ));
        tasks.close();
        let client = handler
            .serve(tokio::io::split(client_io))
            .await
            .expect("rmcp client initialized");
        Self {
            client,
            engine,
            server,
        }
    }

    pub(crate) async fn shutdown(self) {
        self.client.cancel().await.expect("client task");
        let (engine, server) = tokio::join!(self.engine, self.server);
        engine.expect("scripted engine task");
        server.expect("MCP server task").expect("MCP transport");
    }
}

/// Default duplex buffer size for in-memory MCP <-> `FakeEngine` connections.
pub(crate) const DUPLEX_BUF_BYTES: usize = 64 * 1024;

/// Multi-threaded Tokio runtime used by real-transport MCP integration tests.
pub(crate) fn multi_thread_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("multi-thread runtime builds")
}

/// Paused-clock single-threaded Tokio runtime for deterministic timing tests.
pub(crate) fn paused_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("paused runtime builds")
}

/// Polls a future once without advancing a paused Tokio clock.
pub(crate) async fn poll_once<F: Future + Unpin>(mut fut: F) -> Option<F::Output> {
    std::future::poll_fn(|cx| match Pin::new(&mut fut).poll(cx) {
        Poll::Ready(val) => Poll::Ready(Some(val)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
}

/// Yields the current task `turns` times without advancing a paused clock.
pub(crate) async fn pump(turns: usize) {
    for _ in 0..turns {
        tokio::task::yield_now().await;
    }
}

/// Awaits a `JoinHandle` by yielding on a paused clock without triggering
/// Tokio timer auto-advance.
pub(crate) async fn await_handle<T>(handle: &mut JoinHandle<T>, label: &str) -> T {
    for _ in 0..800 {
        if handle.is_finished() {
            return handle.await.expect("spawned task should not panic");
        }
        tokio::task::yield_now().await;
    }
    panic!("timed out waiting (800 yields) for {label}");
}

/// Builds a canonical `hello` JSON-RPC success response payload.
pub(crate) fn hello_ok_value(
    id: &RequestId,
    product: Product,
    engine_instance: &str,
    max_calls_in_flight: Option<u64>,
    timeouts: &[Value],
) -> Value {
    let mut result = Map::new();
    result.insert("protocol_version".to_owned(), json!("0.1"));
    result.insert("product".to_owned(), json!(product.as_str()));
    result.insert("product_version".to_owned(), json!(PRODUCT_VERSION));
    result.insert("engine_instance".to_owned(), json!(engine_instance));
    if let Some(cap) = max_calls_in_flight {
        result.insert("max_calls_in_flight".to_owned(), json!(cap));
    }
    if !timeouts.is_empty() {
        result.insert("timeouts".to_owned(), Value::Array(timeouts.to_vec()));
    }
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": Value::Object(result),
    })
}

pub(crate) fn untargeted_warning(message: impl Into<String>) -> Value {
    let event = LogEvent {
        level: LogLevel::Warn,
        target: "goodfetch::run".to_owned(),
        message: message.into(),
        fields: Map::new(),
        dropped: 0,
    };
    json!({ "jsonrpc": "2.0", "method": LOG, "params": event })
}

/// Encodes `value` as a newline-delimited JSON-RPC frame and flushes `writer`.
pub(crate) async fn write_json_line<W: AsyncWrite + Unpin>(writer: &mut W, value: &Value) {
    let mut bytes = serde_json::to_vec(value).expect("JSON value serializes");
    bytes.push(b'\n');
    writer
        .write_all(&bytes)
        .await
        .expect("duplex write succeeds");
    writer.flush().await.expect("duplex flush succeeds");
}

/// Only a clean end of stream terminates a scripted engine loop.
async fn next_json_message<R: AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
) -> Option<Message> {
    let line = lines.next_line().await.expect("duplex read succeeds")?;
    Some(serde_json::from_str(&line).expect("valid JSON-RPC message"))
}

pub(crate) async fn read_json_message<R: AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
) -> Message {
    next_json_message(lines)
        .await
        .expect("expected JSON-RPC message before EOF")
}

#[derive(Debug)]
enum ClientFrame {
    Tool(Request),
    Subscribe(RequestId),
    Credit(CreditParams),
    Cancel(RequestId),
}

fn subscription(request: &Request) -> bool {
    request.method == EVENTS_SUBSCRIBE.name
}

fn client_frame(message: Message) -> ClientFrame {
    match message {
        Message::Request(request) if subscription(&request) => ClientFrame::Subscribe(request.id),
        Message::Request(request) => ClientFrame::Tool(request),
        Message::Notification(frame) if frame.method == CREDIT => {
            let grant: CreditParams =
                serde_json::from_value(frame.params.expect("$/credit params"))
                    .expect("valid $/credit params");
            assert!(grant.credits > 0, "empty credit grant for {:?}", grant.id);
            ClientFrame::Credit(grant)
        }
        Message::Notification(frame) if frame.method == CANCEL => {
            let cancel: CancelParams =
                serde_json::from_value(frame.params.expect("$/cancel params"))
                    .expect("valid $/cancel params");
            ClientFrame::Cancel(cancel.id)
        }
        other => panic!("unexpected Client message: {other:?}"),
    }
}

fn tool_request(message: Message, subscriptions: &mut BTreeSet<RequestId>) -> Option<Request> {
    match client_frame(message) {
        ClientFrame::Tool(request) => return Some(request),
        ClientFrame::Subscribe(id) => {
            assert!(subscriptions.insert(id), "duplicate subscription ID");
        }
        ClientFrame::Credit(_) => {}
        ClientFrame::Cancel(id) => {
            assert!(
                subscriptions.remove(&id),
                "unexpected cancellation of {id:?} before a tool request"
            );
        }
    }
    None
}

fn expect_request(message: Message) -> Request {
    match message {
        Message::Request(req) => req,
        other => panic!("expected JSON-RPC request, got {other:?}"),
    }
}

fn cancel_id(message: Message) -> RequestId {
    match client_frame(message) {
        ClientFrame::Cancel(id) => id,
        other => panic!("expected $/cancel, got {other:?}"),
    }
}

/// Credits can still arrive for the call before its cancellation.
pub(crate) async fn expect_tool_cancel<R: AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
    expected: &RequestId,
) {
    loop {
        match client_frame(read_json_message(lines).await) {
            ClientFrame::Credit(_) => {}
            ClientFrame::Cancel(id) => {
                assert_eq!(id, *expected);
                return;
            }
            other => panic!("expected cancellation of {expected:?}, got {other:?}"),
        }
    }
}

pub(crate) async fn read_tool_request_from_lines<R: AsyncRead + Unpin>(
    lines: &mut tokio::io::Lines<BufReader<R>>,
) -> Request {
    let mut subscriptions = BTreeSet::new();
    loop {
        if let Some(request) = tool_request(read_json_message(lines).await, &mut subscriptions) {
            return request;
        }
    }
}

/// Controlled JSON-RPC engine peer speaking directly over an in-memory duplex.
pub(crate) struct FakeEngine {
    lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    write: WriteHalf<DuplexStream>,
    subscriptions: BTreeSet<RequestId>,
}

impl FakeEngine {
    pub(crate) fn new(stream: DuplexStream) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            lines: BufReader::new(read).lines(),
            write,
            subscriptions: BTreeSet::new(),
        }
    }

    pub(crate) fn duplex_pair() -> (DuplexStream, Self) {
        let (mcp_io, engine_io) = tokio::io::duplex(DUPLEX_BUF_BYTES);
        (mcp_io, Self::new(engine_io))
    }

    // A standard read would let Tokio advance to the next call deadline
    // while the peer checks that the wire is still idle.
    async fn poll_message(&mut self, turns: usize) -> Poll<Option<Message>> {
        let mut next = std::pin::pin!(next_json_message(&mut self.lines));
        for _ in 0..turns {
            if let Some(frame) = poll_once(next.as_mut()).await {
                return Poll::Ready(frame);
            }
            tokio::task::yield_now().await;
        }
        Poll::Pending
    }

    fn observe(&mut self, message: Message) -> Message {
        if let Message::Request(req) = &message
            && subscription(req)
        {
            self.subscriptions.insert(req.id.clone());
        }
        message
    }

    async fn next_message(&mut self) -> Option<Message> {
        match self.poll_message(800).await {
            Poll::Ready(frame) => frame,
            Poll::Pending => panic!("expected a JSON-RPC message or EOF within 800 yields"),
        }
    }

    pub(crate) async fn read_message(&mut self) -> Message {
        let message = self
            .next_message()
            .await
            .expect("engine stream closed unexpectedly");
        self.observe(message)
    }

    pub(crate) async fn read_message_blocking(&mut self) -> Message {
        let message = read_json_message(&mut self.lines).await;
        self.observe(message)
    }

    pub(crate) async fn read_request_blocking(&mut self) -> Request {
        expect_request(self.read_message_blocking().await)
    }

    pub(crate) async fn read_request(&mut self) -> Request {
        expect_request(self.read_message().await)
    }

    /// Reads messages on a paused clock until a non-subscription tool request arrives.
    pub(crate) async fn read_tool_request(&mut self) -> Request {
        loop {
            let message = self
                .next_message()
                .await
                .expect("expected a tool request before EOF");
            if let Some(request) = tool_request(message, &mut self.subscriptions) {
                return request;
            }
        }
    }

    /// The peer in a live server loop stops only at a clean EOF.
    pub(crate) async fn next_tool_request_blocking(&mut self) -> Option<Request> {
        loop {
            let message = next_json_message(&mut self.lines).await?;
            if let Some(request) = tool_request(message, &mut self.subscriptions) {
                return Some(request);
            }
        }
    }

    pub(crate) async fn expect_tool_cancel_blocking(&mut self, expected: &RequestId) {
        expect_tool_cancel(&mut self.lines, expected).await;
    }

    pub(crate) async fn expect_credit(&mut self, id: &RequestId, expected_credits: u32) {
        let ClientFrame::Credit(grant) = client_frame(self.read_message().await) else {
            panic!("expected $/credit notification");
        };
        assert_eq!(grant.id, *id);
        assert_eq!(grant.credits, expected_credits);
    }

    pub(crate) async fn expect_cancel(&mut self, id: &RequestId) {
        assert_eq!(cancel_id(self.read_message().await), *id);
        self.subscriptions.remove(id);
    }

    pub(crate) async fn expect_cancel_ignoring_sub(&mut self, expected: &RequestId) {
        loop {
            let id = cancel_id(self.read_message().await);
            if !self.subscriptions.remove(&id) {
                assert_eq!(id, *expected);
                return;
            }
        }
    }

    /// The peer may still receive replenishment credits and cancellation
    /// of subscriptions opened on this link.
    pub(crate) async fn expect_eof(&mut self) {
        while let Some(message) = self.next_message().await {
            match client_frame(message) {
                ClientFrame::Credit(_) => {}
                ClientFrame::Cancel(id) => {
                    assert!(
                        self.subscriptions.remove(&id),
                        "unexpected cancellation of {id:?} before EOF"
                    );
                }
                other => panic!("unexpected Client message before EOF: {other:?}"),
            }
        }
    }

    pub(crate) async fn assert_no_message(&mut self, context: &str) {
        if let Poll::Ready(Some(msg)) = self.poll_message(40).await {
            panic!("expected no engine message ({context}), got {msg:?}");
        }
    }

    pub(crate) async fn write_json(&mut self, value: &Value) {
        write_json_line(&mut self.write, value).await;
    }

    pub(crate) async fn reply_hello(
        &mut self,
        id: &RequestId,
        product: Product,
        engine_instance: &str,
        max_calls_in_flight: Option<u64>,
        timeouts: &[Value],
    ) {
        let payload = hello_ok_value(id, product, engine_instance, max_calls_in_flight, timeouts);
        self.write_json(&payload).await;
    }

    /// Reads the `hello` request (via standard `.await`) and sends `reply_hello`.
    pub(crate) async fn accept_hello_blocking(
        &mut self,
        product: Product,
        engine_instance: &str,
        max_calls_in_flight: Option<u64>,
        timeouts: &[Value],
    ) {
        let req = self.read_request_blocking().await;
        assert_eq!(req.method, "hello");
        self.reply_hello(
            &req.id,
            product,
            engine_instance,
            max_calls_in_flight,
            timeouts,
        )
        .await;
    }

    pub(crate) async fn send_record(&mut self, id: &RequestId, record: Value) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/record",
            "params": { "id": id, "record": record },
        }))
        .await;
    }

    pub(crate) async fn send_chunk(&mut self, id: &RequestId, offset: u64, data: &str) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/chunk",
            "params": { "id": id, "offset": offset, "data": data },
        }))
        .await;
    }

    pub(crate) async fn reply_ok(&mut self, id: &RequestId, result: Value) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
        .await;
    }

    pub(crate) async fn reply_error_object(&mut self, id: &RequestId, error: &ErrorObject) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": error,
        }))
        .await;
    }

    pub(crate) async fn reply_error(
        &mut self,
        id: &RequestId,
        code: i32,
        error_code: &str,
        retryable: bool,
        message: &str,
        details: &Value,
    ) {
        let mut data = details.as_object().cloned().unwrap_or_default();
        data.insert("code".to_owned(), json!(error_code));
        data.insert("retryable".to_owned(), json!(retryable));
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": code,
                "message": message,
                "data": Value::Object(data),
            }
        }))
        .await;
    }
}

pub(crate) fn link_config(product: Product) -> EngineLinkConfig {
    EngineLinkConfig {
        product,
        product_version: ProductVersion::parse(PRODUCT_VERSION).unwrap(),
        token: None,
        live_view_base_url: None,
        redirect_dialer: None,
        connect_timeout: None,
    }
}

/// Opens a duplex [`EngineLink`] against a [`FakeEngine`] on a paused clock,
/// completing the `hello` handshake automatically.
pub(crate) async fn connect_fake_engine(
    tasks: &TaskTracker,
    config: EngineLinkConfig,
    bounds: EngineLinkBounds,
    engine_instance: &str,
    max_calls_in_flight: Option<u64>,
    timeouts: &[Value],
) -> (EngineLink, FakeEngine) {
    let product = config.product;
    let (mcp_io, mut engine) = FakeEngine::duplex_pair();
    let mut connect_handle =
        tasks.spawn(async move { EngineLink::connect_with_bounds(mcp_io, config, bounds).await });
    let hello = engine.read_request().await;
    assert_eq!(hello.method, "hello");
    engine
        .reply_hello(
            &hello.id,
            product,
            engine_instance,
            max_calls_in_flight,
            timeouts,
        )
        .await;
    let (link, _) = await_handle(&mut connect_handle, "EngineLink::connect_with_bounds")
        .await
        .expect("hello handshake succeeded");
    (link, engine)
}
