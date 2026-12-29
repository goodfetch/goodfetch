//! Paused-clock integration tests for MCP engine admission, concurrency caps,
//! `events.subscribe` cap sharing, queued call deadlines, local overload bounds,
//! cancellation races, `engine_panicked`, link loss, and reconnect cap changes
//! (spec #4870, ticket #4908; ADRs 0038, 0079, 0080, 0095).

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use crate::engine::{
    CallMeta, EngineConnector, EngineLink, EngineLinkBounds, EngineLinkConfig, EngineLinkError,
    SharedEngineConnector, SupervisedEngineCall,
};
use crate::profiles::{ProfileName, ResolvedProfile};
use crate::resources::ResourceStore;
use crate::server::{McpServer, ServerOptions};
use crate::transports;
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::jsonrpc::{Message, Request, RequestId, TraceContext};
use goodfetch_protocol::page::{Navigated, PageResponse};
use goodfetch_sync::Mutex;
use rmcp::handler::client::ClientHandler;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, ClientRequest,
    ProgressNotificationParam, ServerResult,
};
use rmcp::service::{NotificationContext, PeerRequestOptions, RoleClient, ServiceExt};
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

fn paused_runtime() -> tokio::runtime::Runtime {
    goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("paused runtime builds")
}

/// Polls a future once without advancing a paused Tokio clock.
async fn poll_once<F: Future + Unpin>(mut fut: F) -> Option<F::Output> {
    std::future::poll_fn(|cx| match Pin::new(&mut fut).poll(cx) {
        Poll::Ready(val) => Poll::Ready(Some(val)),
        Poll::Pending => Poll::Ready(None),
    })
    .await
}

/// Yields the current task `turns` times without advancing the paused clock.
async fn pump(turns: usize) {
    for _ in 0..turns {
        tokio::task::yield_now().await;
    }
}

/// Awaits a `JoinHandle` by yielding on a paused clock without triggering
/// Tokio timer auto-advance.
async fn await_handle<T>(handle: &mut JoinHandle<T>, label: &str) -> T {
    for _ in 0..600 {
        if handle.is_finished() {
            return handle.await.expect("spawned task should not panic");
        }
        tokio::task::yield_now().await;
    }
    panic!("timed out waiting (600 yields) for {label}");
}

#[derive(Clone, Default)]
struct RecordingClient {
    progress: Arc<Mutex<Vec<ProgressNotificationParam>>>,
}

impl ClientHandler for RecordingClient {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress.lock().push(params);
    }
}

/// Controlled JSON-RPC engine peer speaking directly over an in-memory duplex.
struct FakeEngine {
    lines: tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>,
    write: WriteHalf<DuplexStream>,
}

impl FakeEngine {
    fn new(stream: DuplexStream) -> Self {
        let (read, write) = tokio::io::split(stream);
        Self {
            lines: BufReader::new(read).lines(),
            write,
        }
    }

    async fn read_message(&mut self) -> Message {
        for _ in 0..600 {
            if let Some(outcome) = poll_once(Box::pin(self.lines.next_line())).await {
                let line = outcome
                    .expect("engine read error")
                    .expect("engine stream closed unexpectedly");
                return serde_json::from_str(&line).expect("valid JSON-RPC message");
            }
            tokio::task::yield_now().await;
        }
        panic!("expected a JSON-RPC message from MCP server, but none arrived within 600 yields");
    }

    async fn read_request(&mut self) -> Request {
        match self.read_message().await {
            Message::Request(req) => req,
            other => panic!("expected JSON-RPC request, got {other:?}"),
        }
    }

    async fn try_read_message(&mut self) -> Option<Message> {
        for _ in 0..32 {
            if let Some(outcome) = poll_once(Box::pin(self.lines.next_line())).await {
                return outcome.expect("engine read error").map(|line| {
                    serde_json::from_str::<Message>(&line).expect("valid JSON-RPC message")
                });
            }
            tokio::task::yield_now().await;
        }
        None
    }

    async fn expect_cancel(&mut self, id: &RequestId) {
        let Message::Notification(notification) = self.read_message().await else {
            panic!("expected a cancellation notification");
        };
        assert_eq!(notification.method, "$/cancel");
        let number = notification.params.unwrap()["id"]
            .as_i64()
            .expect("numeric request ID");
        assert_eq!(&RequestId::Number(number), id);
    }

    async fn assert_no_message(&mut self, context: &str) {
        if let Some(msg) = self.try_read_message().await {
            panic!("expected no engine message ({context}), but received: {msg:?}");
        }
    }

    async fn write_json(&mut self, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("JSON value serializes");
        bytes.push(b'\n');
        self.write
            .write_all(&bytes)
            .await
            .expect("write to duplex succeeds");
        self.write.flush().await.expect("flush duplex succeeds");
    }

    async fn reply_hello(
        &mut self,
        id: &RequestId,
        product: Product,
        max_calls_in_flight: Option<u64>,
        timeouts: Vec<Value>,
    ) {
        let mut result = Map::new();
        result.insert("protocol_version".to_owned(), json!("0.1"));
        result.insert("product".to_owned(), json!(product.as_str()));
        result.insert("product_version".to_owned(), json!("0.1.0"));
        result.insert(
            "engine_instance".to_owned(),
            json!("01testengineinstance000000"),
        );
        if let Some(cap) = max_calls_in_flight {
            result.insert("max_calls_in_flight".to_owned(), json!(cap));
        }
        if !timeouts.is_empty() {
            result.insert("timeouts".to_owned(), Value::Array(timeouts));
        }
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": Value::Object(result),
        }))
        .await;
    }

    async fn reply_ok(&mut self, id: &RequestId, result: Value) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }))
        .await;
    }

    async fn reply_error(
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

struct Harness {
    client: rmcp::service::RunningService<RoleClient, RecordingClient>,
    engine: FakeEngine,
    recorder: RecordingClient,
    tasks: TaskTracker,
}

impl Harness {
    async fn start(
        product: Product,
        profile: ProfileName,
        bounds: EngineLinkBounds,
        max_calls_in_flight: Option<u64>,
        hello_timeouts: Vec<Value>,
    ) -> Self {
        let tasks = TaskTracker::new();
        let (mcp_engine_side, fake_engine_side) = tokio::io::duplex(64 * 1024);
        let mut engine = FakeEngine::new(fake_engine_side);

        let config = EngineLinkConfig {
            product,
            product_version: ProductVersion::parse("0.1.0").expect("valid version"),
            token: None,
            live_view_base_url: None,
            redirect_dialer: None,
            connect_timeout: None,
        };

        let mut connect_handle = tasks.spawn(async move {
            EngineLink::connect_with_bounds(mcp_engine_side, config, bounds).await
        });

        let hello_req = engine.read_request().await;
        assert_eq!(hello_req.method, "hello");
        engine
            .reply_hello(&hello_req.id, product, max_calls_in_flight, hello_timeouts)
            .await;

        let (link, _hello) = await_handle(&mut connect_handle, "EngineLink::connect_with_bounds")
            .await
            .expect("hello handshake succeeded");

        let server = McpServer::new(
            ServerOptions {
                product,
                version: "0.1.0".to_owned(),
                profile: ResolvedProfile::for_product(product, profile),
                resources: ResourceStore::default(),
                continuation: None,
            },
            link,
        );

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        tasks.spawn(async move {
            let _ = transports::serve_io(server, server_read, server_write).await;
        });

        let recorder = RecordingClient::default();
        let (client_read, client_write) = tokio::io::split(client_io);
        let client = recorder
            .clone()
            .serve((client_read, client_write))
            .await
            .expect("rmcp client initialized");

        Self {
            client,
            engine,
            recorder,
            tasks,
        }
    }

    fn spawn_tool(&self, name: &'static str, args: &Value) -> JoinHandle<CallToolResult> {
        let peer = self.client.peer().clone();
        let map = args.as_object().cloned().expect("args must be JSON object");
        self.tasks.spawn(async move {
            peer.call_tool(CallToolRequestParams::new(name).with_arguments(map))
                .await
                .expect("MCP tools/call transport succeeded")
        })
    }

    async fn start_cancellable_tool(
        &self,
        name: &'static str,
        args: &Value,
    ) -> rmcp::service::RequestHandle<RoleClient> {
        let map = args.as_object().cloned().expect("args must be JSON object");
        self.client
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(
                    CallToolRequestParams::new(name).with_arguments(map),
                )),
                PeerRequestOptions::no_options(),
            )
            .await
            .expect("cancellable tools/call sent")
    }

    async fn shutdown(self) {
        let _ = self.client.cancel().await;
        drop(self.engine);
        self.tasks.close();
        self.tasks.wait().await;
    }
}

fn unwrap_call_tool_result(result: ServerResult) -> CallToolResult {
    match result {
        ServerResult::CallToolResult(outcome) => outcome,
        other => panic!("expected CallToolResult, got {other:?}"),
    }
}

fn expect_error_code(outcome: &CallToolResult, expected_code: &str) -> Value {
    assert_eq!(
        outcome.is_error,
        Some(true),
        "expected isError=true for {expected_code}, got: {outcome:?}"
    );
    let structured = outcome
        .structured_content
        .clone()
        .expect("error CallToolResult carries structuredContent");
    assert_eq!(
        structured["code"], expected_code,
        "unexpected error code in {structured}"
    );
    structured
}

fn page_goto_args(page: &str, url: &str, timeout: Option<Value>) -> Value {
    let mut map = Map::new();
    map.insert("page_id".to_owned(), json!(page));
    map.insert("url".to_owned(), json!(url));
    if let Some(ms) = timeout {
        map.insert("timeout".to_owned(), ms);
    }
    Value::Object(map)
}

fn hello_timeouts_fixture() -> Vec<Value> {
    vec![
        json!({
            "key": "timeout.navigation",
            "value": 800,
            "layer": "project_configuration"
        }),
        json!({
            "key": "timeout.run",
            "value": 600,
            "layer": "user_configuration"
        }),
    ]
}

#[test]
fn cap_one_interleaves_tools_skips_subscription_and_keeps_cancel_control_available() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;

        // Tool 1 carries a progressToken; under cap == 1, MCP skips persistent
        // `events.subscribe` (D1) so the single slot is not deadlocked.
        let handle1 = harness
            .start_cancellable_tool("run_finish", &json!({ "run_id": "r1" }))
            .await;

        let req1 = harness.engine.read_request().await;
        assert_eq!(req1.method, "run.finish");

        let mut call2 = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/2", None),
        );
        let mut call3 = harness.spawn_tool("run_report", &json!({ "run_id": "r1" }));

        harness
            .engine
            .assert_no_message("cap 1 full: no events.subscribe and no queued tool sent")
            .await;

        // Control traffic (`$/cancel`) stays operable while cap 1 is full.
        handle1
            .cancel(Some("abort tool 1".to_owned()))
            .await
            .expect("cancel notification sent");

        harness.engine.expect_cancel(&req1.id).await;

        harness
            .engine
            .assert_no_message("cancelled in-flight Tool 1 still holds cap 1 until reply")
            .await;

        harness
            .engine
            .reply_error(
                &req1.id,
                -32004,
                "call_cancelled",
                false,
                "cancelled",
                &json!({ "by": "client" }),
            )
            .await;

        // Tool 2 dispatches next in strict FIFO order; Tool 3 still waits.
        let req2 = harness.engine.read_request().await;
        assert_eq!(req2.method, "page.goto");
        harness
            .engine
            .assert_no_message("Tool 3 must stay queued behind Tool 2")
            .await;

        harness
            .engine
            .reply_ok(
                &req2.id,
                json!({ "url": "https://example.com/2", "status": 200 }),
            )
            .await;
        let out2 = await_handle(&mut call2, "Tool 2").await;
        assert_ne!(out2.is_error, Some(true));

        let req3 = harness.engine.read_request().await;
        assert_eq!(req3.method, "run.report");
        harness
            .engine
            .reply_ok(&req3.id, json!({ "run_id": "r1", "status": "finished" }))
            .await;
        let out3 = await_handle(&mut call3, "Tool 3").await;
        assert_eq!(out3.structured_content.unwrap()["run_id"], "r1");

        harness.shutdown().await;
    });
}

#[test]
fn cap_one_keeps_sequence_credit_control_traffic_available() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Foxhound,
            ProfileName::Crawl,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;

        let mut records_call = harness.spawn_tool("run_records", &json!({ "run_id": "r1" }));
        let records_req = harness.engine.read_request().await;
        assert_eq!(records_req.method, "run.records");

        match harness.engine.read_message().await {
            Message::Notification(notif) => {
                assert_eq!(notif.method, "$/credit");
                assert_eq!(
                    RequestId::Number(notif.params.unwrap()["id"].as_i64().unwrap()),
                    records_req.id
                );
            }
            other => panic!("expected initial $/credit notification, got {other:?}"),
        }

        let mut waiting_call = harness.spawn_tool("run_report", &json!({ "run_id": "r1" }));
        harness
            .engine
            .assert_no_message("waiting_call must wait while run.records holds cap 1")
            .await;

        harness
            .engine
            .write_json(&json!({
                "jsonrpc": "2.0",
                "method": "$/record",
                "params": { "id": records_req.id, "record": { "title": "one" } }
            }))
            .await;
        match harness.engine.read_message().await {
            Message::Notification(notif) => assert_eq!(notif.method, "$/credit"),
            other => panic!("expected replenish $/credit notification, got {other:?}"),
        }

        harness.engine.reply_ok(&records_req.id, json!({})).await;
        let records_out = await_handle(&mut records_call, "run_records").await;
        assert_eq!(records_out.structured_content.unwrap()["count"], 1);

        let waiting_req = harness.engine.read_request().await;
        assert_eq!(waiting_req.method, "run.report");
        harness
            .engine
            .reply_ok(&waiting_req.id, json!({ "run_id": "r1" }))
            .await;
        let _ = await_handle(&mut waiting_call, "waiting_call").await;

        harness.shutdown().await;
    });
}

#[test]
fn cap_two_shares_slot_with_events_subscribe_and_handles_out_of_order_replies() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(2),
            Vec::new(),
        )
        .await;

        // Tool 1 opens `events.subscribe` (place 1/2) AND `run.finish` (place 2/2).
        let handle1 = harness
            .start_cancellable_tool("run_finish", &json!({ "run_id": "r2" }))
            .await;
        let mut call1 = harness
            .tasks
            .spawn(async move { unwrap_call_tool_result(handle1.await_response().await.unwrap()) });

        let sub_req = harness.engine.read_request().await;
        assert_eq!(sub_req.method, "events.subscribe");
        let sub_id = sub_req.id.clone();

        match harness.engine.read_message().await {
            Message::Notification(notif) => assert_eq!(notif.method, "$/credit"),
            other => panic!("expected $/credit for events.subscribe, got {other:?}"),
        }

        let first_req = harness.engine.read_request().await;
        assert_eq!(first_req.method, "run.finish");

        // Tool 2 MUST queue because `events.subscribe` + `run.finish` occupy both places.
        let mut call2 = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/wait", None),
        );
        harness
            .engine
            .assert_no_message("cap 2 occupied by events.subscribe + Tool 1")
            .await;

        // Progress forwarding + `$/credit` control replenishment stay available at cap 2.
        harness
            .engine
            .write_json(&json!({
                "jsonrpc": "2.0",
                "method": "$/events",
                "params": {
                    "id": sub_id,
                    "events": [{
                        "position": 1,
                        "event": "warning",
                        "data": { "run_id": "r2", "message": "cap-2 progress" }
                    }]
                }
            }))
            .await;
        match harness.engine.read_message().await {
            Message::Notification(notif) => assert_eq!(notif.method, "$/credit"),
            other => panic!("expected $/credit replenishment, got {other:?}"),
        }
        pump(16).await;
        assert!(
            harness
                .recorder
                .progress
                .lock()
                .iter()
                .any(|p| p.message.as_deref() == Some("warning: cap-2 progress")),
            "progress update forwarded over Subscription while cap 2 is full"
        );

        // Ending `events.subscribe` frees 1 place -> Tool 2 dispatches while Tool 1 is active.
        harness.engine.reply_ok(&sub_id, json!({})).await;
        let second_req = harness.engine.read_request().await;
        assert_eq!(second_req.method, "page.goto");

        let mut call3 = harness.spawn_tool("run_report", &json!({ "run_id": "r2" }));
        harness
            .engine
            .assert_no_message("cap 2 full with Tool 1 + Tool 2")
            .await;

        // Out-of-order replies: answer Tool 2 -> dispatches Tool 3 -> answer Tool 3 -> Tool 1.
        harness
            .engine
            .reply_ok(&second_req.id, json!({ "status": 201 }))
            .await;
        let out2 = await_handle(&mut call2, "Tool 2 out-of-order").await;
        assert_eq!(out2.structured_content.unwrap()["status"], 201);

        let third_req = harness.engine.read_request().await;
        assert_eq!(third_req.method, "run.report");
        harness
            .engine
            .reply_ok(&third_req.id, json!({ "status": "ok-3" }))
            .await;
        let out3 = await_handle(&mut call3, "Tool 3 out-of-order").await;
        assert_eq!(out3.structured_content.unwrap()["status"], "ok-3");

        harness
            .engine
            .reply_ok(&first_req.id, json!({ "status": "finished-1" }))
            .await;
        let out1 = await_handle(&mut call1, "Tool 1").await;
        assert_eq!(out1.structured_content.unwrap()["status"], "finished-1");

        harness.shutdown().await;
    });
}

#[test]
fn uncapped_hello_dispatches_concurrent_tools_and_subscription_without_queueing() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            None,
            Vec::new(),
        )
        .await;

        let handle1 = harness
            .start_cancellable_tool("run_finish", &json!({ "run_id": "ru" }))
            .await;
        let mut call1 = harness
            .tasks
            .spawn(async move { unwrap_call_tool_result(handle1.await_response().await.unwrap()) });
        let mut call2 = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/a", None),
        );
        let mut call3 = harness.spawn_tool("run_report", &json!({ "run_id": "ru" }));

        let mut req_ids: BTreeMap<String, RequestId> = BTreeMap::new();
        let mut subscribe_params: Vec<Value> = Vec::new();
        for _ in 0..10 {
            match harness.engine.read_message().await {
                Message::Request(req) if req.method == "events.subscribe" => {
                    subscribe_params.push(req.params.unwrap_or(Value::Null));
                    req_ids.insert(req.method, req.id);
                }
                Message::Request(req) => {
                    req_ids.insert(req.method, req.id);
                }
                Message::Notification(notif) if notif.method == "$/credit" => {}
                other => panic!("unexpected message: {other:?}"),
            }
            if req_ids.len() == 4 && subscribe_params.len() == 2 {
                break;
            }
        }
        assert!(req_ids.contains_key("events.subscribe"));
        assert!(subscribe_params.contains(&json!({ "run_id": "ru" })));
        assert!(subscribe_params.contains(&json!({})));
        assert_eq!(
            subscribe_params.len(),
            2,
            "run.finish and run.report for `ru` share one per-Run subscription while non-Run page.goto uses local global"
        );
        assert!(req_ids.contains_key("run.finish"));
        assert!(req_ids.contains_key("page.goto"));
        assert!(req_ids.contains_key("run.report"));

        harness
            .engine
            .reply_ok(&req_ids["run.report"], json!({ "which": 3 }))
            .await;
        harness
            .engine
            .reply_ok(&req_ids["run.finish"], json!({ "which": 1 }))
            .await;
        harness
            .engine
            .reply_ok(&req_ids["page.goto"], json!({ "which": 2 }))
            .await;

        assert_eq!(
            await_handle(&mut call3, "call3")
                .await
                .structured_content
                .unwrap()["which"],
            3
        );
        assert_eq!(
            await_handle(&mut call1, "call1")
                .await
                .structured_content
                .unwrap()["which"],
            1
        );
        assert_eq!(
            await_handle(&mut call2, "call2")
                .await
                .structured_content
                .unwrap()["which"],
            2
        );

        harness.shutdown().await;
    });
}

#[test]
fn queued_deadline_expiry_and_late_timer_dispatch_guard() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;

        let mut holder = harness.spawn_tool("run_report", &json!({ "run_id": "hold" }));
        let holder_req = harness.engine.read_request().await;

        // Part A: normal queued expiry before dispatch.
        let mut queued_expire = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/expire", Some(json!(500))),
        );
        pump(16).await;
        harness
            .engine
            .assert_no_message("queued call must not dispatch while holder occupies cap 1")
            .await;

        tokio::time::advance(Duration::from_millis(499)).await;
        pump(16).await;
        assert!(
            !queued_expire.is_finished(),
            "call must not expire 1 ms early"
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        let expired_out = await_handle(&mut queued_expire, "queued deadline expiry").await;
        let err = expect_error_code(&expired_out, "deadline_exceeded");
        assert_eq!(err["waited_for"], "calls_in_flight");
        assert_eq!(err["limit"]["key"], "timeout.navigation");
        assert_eq!(err["limit"]["value"], 500);
        assert_eq!(err["limit"]["layer"], "run");
        assert_eq!(err["limit"]["origin"], "argument");
        assert!(err["elapsed"].as_u64().unwrap() >= 500);
        assert!(err["fix"].as_str().is_some());
        harness
            .engine
            .assert_no_message("expired call must never be sent to engine")
            .await;

        // Part B: late-timer dispatch-time guard when slot frees right across expiry.
        let mut late_expire = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/late", Some(json!(400))),
        );
        pump(8).await;
        let mut survivor = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/survivor", Some(json!(5000))),
        );
        pump(16).await;

        tokio::time::advance(Duration::from_millis(399)).await;
        pump(8).await;
        assert!(!late_expire.is_finished());

        harness
            .engine
            .reply_ok(&holder_req.id, json!({ "run_id": "hold" }))
            .await;
        tokio::time::advance(Duration::from_millis(2)).await;

        let late_out = await_handle(&mut late_expire, "late-timer expired call").await;
        let late_err = expect_error_code(&late_out, "deadline_exceeded");
        assert_eq!(late_err["waited_for"], "calls_in_flight");

        let survivor_req = harness.engine.read_request().await;
        assert_eq!(survivor_req.method, "page.goto");
        let survivor_params = survivor_req.params.unwrap();
        assert_eq!(survivor_params["url"], "https://example.com/survivor");
        assert_eq!(survivor_params["timeout"], 4599);

        harness
            .engine
            .reply_ok(&survivor_req.id, json!({ "status": 200 }))
            .await;
        let _ = await_handle(&mut holder, "holder").await;
        let survivor_out = await_handle(&mut survivor, "survivor").await;
        assert_ne!(survivor_out.is_error, Some(true));

        harness.shutdown().await;
    });
}

#[test]
fn explicit_timeout_subtracts_queue_wait_and_enforces_one_ms_floor() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;

        let mut call1 = harness.spawn_tool("run_report", &json!({ "run_id": "r1" }));
        let first_req = harness.engine.read_request().await;

        // 1000 ms explicit timeout waits 400 ms in queue -> dispatches with 600 ms.
        let mut call2 = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/sub", Some(json!(1000))),
        );
        pump(16).await;
        tokio::time::advance(Duration::from_millis(400)).await;
        pump(8).await;

        harness
            .engine
            .reply_ok(&first_req.id, json!({ "ok": 1 }))
            .await;
        let _ = await_handle(&mut call1, "call1").await;

        let second_req = harness.engine.read_request().await;
        assert_eq!(second_req.method, "page.goto");
        assert_eq!(second_req.params.unwrap()["timeout"], 600);

        // 500 ms explicit timeout waits 499.6 ms (0.4 ms left while eligible) -> 1 ms floor.
        let mut call3 = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/floor", Some(json!(500))),
        );
        pump(16).await;
        tokio::time::advance(Duration::from_micros(499_600)).await;
        pump(8).await;
        assert!(!call3.is_finished(), "0.4 ms left is still eligible");

        harness
            .engine
            .reply_ok(&second_req.id, json!({ "ok": 2 }))
            .await;
        let _ = await_handle(&mut call2, "call2").await;

        let third_req = harness.engine.read_request().await;
        assert_eq!(third_req.method, "page.goto");
        assert_eq!(third_req.params.unwrap()["timeout"], 1);

        harness
            .engine
            .reply_ok(&third_req.id, json!({ "ok": 3 }))
            .await;
        let out3 = await_handle(&mut call3, "call3").await;
        assert_ne!(out3.is_error, Some(true));

        harness.shutdown().await;
    });
}

#[test]
fn hello_timeouts_defaults_preserve_layer_and_pass_through_null_zero_invalid() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            hello_timeouts_fixture(),
        )
        .await;

        let mut holder = harness.spawn_tool("run_report", &json!({ "run_id": "h1" }));
        let holder_req = harness.engine.read_request().await;

        // Resolved default expires in queue preserving `layer` and absent `origin`.
        let mut default_expire = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/def-exp", None),
        );
        pump(16).await;
        tokio::time::advance(Duration::from_millis(800)).await;
        let exp_out = await_handle(&mut default_expire, "resolved default expiry").await;
        let exp_err = expect_error_code(&exp_out, "deadline_exceeded");
        assert_eq!(exp_err["waited_for"], "calls_in_flight");
        assert_eq!(exp_err["limit"]["key"], "timeout.navigation");
        assert_eq!(exp_err["limit"]["value"], 800);
        assert_eq!(exp_err["limit"]["layer"], "project_configuration");
        assert!(exp_err["limit"].get("origin").is_none());

        // Resolved default dispatches before expiry WITHOUT injecting `timeout` on wire.
        let mut default_dispatch = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/def-ok", None),
        );
        pump(16).await;
        tokio::time::advance(Duration::from_millis(300)).await;
        harness.engine.reply_ok(&holder_req.id, json!({})).await;
        let _ = await_handle(&mut holder, "holder").await;

        let def_req = harness.engine.read_request().await;
        assert_eq!(def_req.method, "page.goto");
        assert!(def_req.params.as_ref().unwrap().get("timeout").is_none());

        // `null`, `0`, and invalid timeout pass through untouched past hello.timeouts.
        let mut pt_null = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/null", Some(Value::Null)),
        );
        pump(8).await;
        let mut pt_zero = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/zero", Some(json!(0))),
        );
        pump(8).await;
        let mut pt_bad = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/bad", Some(json!("nope"))),
        );
        pump(16).await;

        tokio::time::advance(Duration::from_millis(2000)).await;
        pump(16).await;
        assert!(!pt_null.is_finished());
        assert!(!pt_zero.is_finished());
        assert!(!pt_bad.is_finished());

        harness.engine.reply_ok(&def_req.id, json!({})).await;
        let _ = await_handle(&mut default_dispatch, "default_dispatch").await;

        let null_req = harness.engine.read_request().await;
        assert_eq!(null_req.params.unwrap()["timeout"], Value::Null);
        harness.engine.reply_ok(&null_req.id, json!({})).await;
        let _ = await_handle(&mut pt_null, "pt_null").await;

        let zero_req = harness.engine.read_request().await;
        assert_eq!(zero_req.params.unwrap()["timeout"], json!(0));
        harness
            .engine
            .reply_error(
                &zero_req.id,
                -32001,
                "setting_invalid",
                false,
                "timeout must be >= 1",
                &json!({ "key": "timeout.navigation" }),
            )
            .await;
        let zero_out = await_handle(&mut pt_zero, "pt_zero").await;
        expect_error_code(&zero_out, "setting_invalid");

        let bad_req = harness.engine.read_request().await;
        assert_eq!(bad_req.params.unwrap()["timeout"], json!("nope"));
        harness
            .engine
            .reply_error(
                &bad_req.id,
                -32001,
                "setting_invalid",
                false,
                "invalid timeout",
                &json!({ "key": "timeout.navigation" }),
            )
            .await;
        let bad_out = await_handle(&mut pt_bad, "pt_bad").await;
        expect_error_code(&bad_out, "setting_invalid");

        harness.shutdown().await;
    });
}

#[test]
fn opener_lifetime_preserved_vs_run_finish_bounded_and_absent_setting() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            hello_timeouts_fixture(),
        )
        .await;

        let mut hold = harness.spawn_tool("run_report", &json!({ "run_id": "h" }));
        let hold_req = harness.engine.read_request().await;

        // `run_start` opener preserves Run lifetime timeout (never expires/rewrites in queue).
        let mut opener_run = harness.spawn_tool("run_start", &json!({ "timeout": 200 }));
        pump(16).await;
        tokio::time::advance(Duration::from_millis(1500)).await;
        pump(16).await;
        assert!(!opener_run.is_finished());

        harness.engine.reply_ok(&hold_req.id, json!({})).await;
        let _ = await_handle(&mut hold, "hold").await;
        let start_req = harness.engine.read_request().await;
        assert_eq!(start_req.method, "run.start");
        assert_eq!(start_req.params.unwrap()["timeout"], json!(200));

        // `run_finish` IS bounded: explicit subtracts, omitted uses hello.timeouts.
        let mut finish_explicit =
            harness.spawn_tool("run_finish", &json!({ "run_id": "r1", "timeout": 1000 }));
        pump(8).await;
        let mut finish_default = harness.spawn_tool("run_finish", &json!({ "run_id": "r1" }));
        pump(16).await;

        tokio::time::advance(Duration::from_millis(400)).await;
        harness
            .engine
            .reply_ok(&start_req.id, json!({ "run_id": "r1" }))
            .await;
        let _ = await_handle(&mut opener_run, "opener_run").await;

        let fin_req = harness.engine.read_request().await;
        assert_eq!(fin_req.method, "run.finish");
        assert_eq!(fin_req.params.unwrap()["timeout"], json!(600));

        tokio::time::advance(Duration::from_millis(200)).await;
        let fin_def_out = await_handle(&mut finish_default, "finish_default expiry").await;
        let fin_def_err = expect_error_code(&fin_def_out, "deadline_exceeded");
        assert_eq!(fin_def_err["waited_for"], "calls_in_flight");
        assert_eq!(fin_def_err["limit"]["key"], "timeout.run");
        assert_eq!(fin_def_err["limit"]["layer"], "user_configuration");

        harness.engine.reply_ok(&fin_req.id, json!({})).await;
        let _ = await_handle(&mut finish_explicit, "finish_explicit").await;
        harness.shutdown().await;

        // Foxhound `crawl_start` opener preserves Run lifetime timeout untouched.
        let mut fox = Harness::start(
            Product::Foxhound,
            ProfileName::Crawl,
            EngineLinkBounds::default(),
            Some(1),
            hello_timeouts_fixture(),
        )
        .await;
        let mut fox_hold = fox.spawn_tool("run_report", &json!({ "run_id": "fh" }));
        let fox_hold_req = fox.engine.read_request().await;

        let mut crawl_open =
            fox.spawn_tool("crawl_start", &json!({ "declaration": {}, "timeout": 200 }));
        pump(16).await;
        tokio::time::advance(Duration::from_millis(1500)).await;
        pump(16).await;
        assert!(!crawl_open.is_finished());
        fox.engine.reply_ok(&fox_hold_req.id, json!({})).await;
        let _ = await_handle(&mut fox_hold, "fox_hold").await;

        let crawl_req = fox.engine.read_request().await;
        assert_eq!(crawl_req.method, "crawl.start");
        assert_eq!(crawl_req.params.unwrap()["timeout"], json!(200));
        fox.engine
            .reply_ok(&crawl_req.id, json!({ "run_id": "c1" }))
            .await;
        let _ = await_handle(&mut crawl_open, "crawl_open").await;
        fox.shutdown().await;

        // Absent setting in hello.timeouts invents no queue timer.
        let mut no_setting = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;
        let mut unbounded_hold = no_setting.spawn_tool("run_report", &json!({ "run_id": "ns" }));
        let unbounded_hold_req = no_setting.engine.read_request().await;
        let mut unbounded_goto = no_setting.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/no-setting", None),
        );
        pump(16).await;
        tokio::time::advance(Duration::from_secs(60)).await;
        pump(16).await;
        assert!(!unbounded_goto.is_finished());
        no_setting
            .engine
            .reply_ok(&unbounded_hold_req.id, json!({}))
            .await;
        let _ = await_handle(&mut unbounded_hold, "unbounded_hold").await;
        let goto_req = no_setting.engine.read_request().await;
        no_setting.engine.reply_ok(&goto_req.id, json!({})).await;
        let _ = await_handle(&mut unbounded_goto, "unbounded_goto").await;
        no_setting.shutdown().await;
    });
}

#[test]
fn invalid_bounds_rejected_with_setting_invalid() {
    let rt = paused_runtime();
    rt.block_on(async {
        let base_config = || EngineLinkConfig {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            token: None,
            live_view_base_url: None,
            redirect_dialer: None,
            connect_timeout: None,
        };

        let (a, _b) = tokio::io::duplex(1024);
        let err_pending = EngineLink::connect_with_bounds(
            a,
            base_config(),
            EngineLinkBounds {
                max_pending_calls: Some(0),
                max_queued_write_bytes: None,
            },
        )
        .await
        .expect_err("zero max_pending_calls must fail");
        match err_pending {
            EngineLinkError::Refused(obj) => {
                assert_eq!(obj.data.code, "setting_invalid");
                assert_eq!(obj.data.details["key"], "connection.max_pending_calls");
            }
            other @ EngineLinkError::Transport(_) => {
                panic!("expected Refused(setting_invalid), got {other:?}")
            }
        }

        let (a, _b) = tokio::io::duplex(1024);
        let err_bytes = EngineLink::connect_with_bounds(
            a,
            base_config(),
            EngineLinkBounds {
                max_pending_calls: None,
                max_queued_write_bytes: Some(0),
            },
        )
        .await
        .expect_err("zero max_queued_write_bytes must fail");
        match err_bytes {
            EngineLinkError::Refused(obj) => {
                assert_eq!(obj.data.code, "setting_invalid");
                assert_eq!(obj.data.details["key"], "connection.max_queued_write_bytes");
            }
            other @ EngineLinkError::Transport(_) => {
                panic!("expected Refused(setting_invalid), got {other:?}")
            }
        }
    });
}

#[test]
fn pending_calls_overload_distinct_from_too_many_calls_without_retry() {
    let rt = paused_runtime();
    rt.block_on(async {
        // `pending_calls` overload bound.
        let mut pending_h = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds {
                max_pending_calls: Some(2),
                max_queued_write_bytes: None,
            },
            Some(1),
            Vec::new(),
        )
        .await;

        let mut p1 = pending_h.spawn_tool("run_report", &json!({ "run_id": "p1" }));
        let p1_req = pending_h.engine.read_request().await;
        let mut p2 = pending_h.spawn_tool("run_report", &json!({ "run_id": "p2" }));
        pump(16).await;

        let mut p3 = pending_h.spawn_tool("run_report", &json!({ "run_id": "p3" }));
        let p3_out = await_handle(&mut p3, "p3 overload").await;
        let p3_err = expect_error_code(&p3_out, "connection_overloaded");
        assert_eq!(p3_err["bound"], "pending_calls");
        assert_eq!(p3_err["value"], 2);
        assert_eq!(p3_err["retryable"], true);
        pending_h
            .engine
            .assert_no_message("overloaded p3 must never reach engine")
            .await;

        pending_h.engine.reply_ok(&p1_req.id, json!({})).await;
        let _ = await_handle(&mut p1, "p1").await;
        let p2_req = pending_h.engine.read_request().await;
        let mut p4 = pending_h.spawn_tool("run_report", &json!({ "run_id": "p4" }));
        pending_h.engine.reply_ok(&p2_req.id, json!({})).await;
        let _ = await_handle(&mut p2, "p2").await;
        let p4_req = pending_h.engine.read_request().await;
        pending_h.engine.reply_ok(&p4_req.id, json!({})).await;
        let p4_out = await_handle(&mut p4, "p4").await;
        assert_ne!(p4_out.is_error, Some(true));
        pending_h.shutdown().await;

        // Engine `too_many_calls` distinct from `connection_overloaded` and NEVER retried.
        let mut tmc_h = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            None,
            Vec::new(),
        )
        .await;
        let mut tmc_call = tmc_h.spawn_tool("run_report", &json!({ "run_id": "tmc" }));
        let mut tmc_sub_id = None;
        let tmc_req = loop {
            match tmc_h.engine.read_message().await {
                Message::Request(req) if req.method == "events.subscribe" => {
                    tmc_sub_id = Some(req.id);
                }
                Message::Notification(notif) if notif.method == "$/credit" => {}
                Message::Request(req) => break req,
                other => panic!("unexpected engine message: {other:?}"),
            }
        };
        assert_eq!(tmc_req.method, "run.report");
        tmc_h
            .engine
            .reply_error(
                &tmc_req.id,
                -32005,
                "too_many_calls",
                true,
                "engine cap reached",
                &json!({ "max": 1 }),
            )
            .await;
        let tmc_out = await_handle(&mut tmc_call, "too_many_calls").await;
        let tmc_err = expect_error_code(&tmc_out, "too_many_calls");
        assert_eq!(tmc_err["max"], 1);
        if let Some(sub_id) = tmc_sub_id {
            tmc_h.engine.expect_cancel(&sub_id).await;
        }
        tmc_h
            .engine
            .assert_no_message("too_many_calls must never be retried automatically")
            .await;
        tmc_h.shutdown().await;
    });
}

#[test]
fn queued_write_bytes_overload_and_oversized_when_empty() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut bytes_h = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds {
                max_pending_calls: None,
                max_queued_write_bytes: Some(120),
            },
            Some(1),
            Vec::new(),
        )
        .await;

        let long_url = format!("https://example.com/{}", "x".repeat(180));
        // Waiting bytes == 0 -> single oversized message (> 120 bytes) IS admitted.
        let mut b1 = bytes_h.spawn_tool("page_goto", &page_goto_args("p1", &long_url, None));
        let b1_req = bytes_h.engine.read_request().await;
        pump(16).await;

        // Waiting bytes == 0 again -> oversized b2 is admitted and stays queued (> 120 bytes).
        let mut b2 = bytes_h.spawn_tool("page_goto", &page_goto_args("p1", &long_url, None));
        pump(16).await;

        // Waiting > 0 and waiting + len > 120 -> refused unsent with `queued_write_bytes`.
        let mut b3 = bytes_h.spawn_tool("run_report", &json!({ "run_id": "b3" }));
        let b3_out = await_handle(&mut b3, "b3 queued_write_bytes overload").await;
        let b3_err = expect_error_code(&b3_out, "connection_overloaded");
        assert_eq!(b3_err["bound"], "queued_write_bytes");
        assert_eq!(b3_err["value"], 120);
        bytes_h
            .engine
            .assert_no_message("b3 must never reach engine")
            .await;

        bytes_h.engine.reply_ok(&b1_req.id, json!({})).await;
        let _ = await_handle(&mut b1, "b1").await;
        let b2_req = bytes_h.engine.read_request().await;
        bytes_h.engine.reply_ok(&b2_req.id, json!({})).await;
        let _ = await_handle(&mut b2, "b2").await;

        let mut b4 = bytes_h.spawn_tool("run_report", &json!({ "run_id": "b4" }));
        let b4_req = bytes_h.engine.read_request().await;
        bytes_h.engine.reply_ok(&b4_req.id, json!({})).await;
        let b4_out = await_handle(&mut b4, "b4").await;
        assert_ne!(b4_out.is_error, Some(true));
        bytes_h.shutdown().await;
    });
}

#[test]
fn queued_cancel_drops_unsent_without_cancel_notification() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;

        let mut hold = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/hold", None),
        );
        let hold_req = harness.engine.read_request().await;

        let queued_handle = harness
            .start_cancellable_tool(
                "page_goto",
                &page_goto_args("p1", "https://example.com/queued-cancel", None),
            )
            .await;
        pump(16).await;
        let mut after_cancel = harness.spawn_tool("run_report", &json!({ "run_id": "after" }));
        pump(16).await;

        queued_handle
            .cancel(Some("never send".to_owned()))
            .await
            .expect("cancel queued tool");
        harness
            .engine
            .assert_no_message("queued cancel must send NO $/cancel")
            .await;

        harness.engine.reply_ok(&hold_req.id, json!({})).await;
        let _ = await_handle(&mut hold, "hold").await;
        let after_req = harness.engine.read_request().await;
        assert_eq!(after_req.method, "run.report");
        harness.engine.reply_ok(&after_req.id, json!({})).await;
        let _ = await_handle(&mut after_cancel, "after_cancel").await;
        harness.shutdown().await;
    });
}

#[test]
fn direct_link_queued_cancel_returns_call_cancelled() {
    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let (mcp_io, engine_io) = tokio::io::duplex(16 * 1024);
        let mut engine = FakeEngine::new(engine_io);
        let config = EngineLinkConfig {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            token: None,
            live_view_base_url: None,
            redirect_dialer: None,
            connect_timeout: None,
        };
        let mut conn = tasks.spawn(EngineLink::connect(mcp_io, config));
        let hello = engine.read_request().await;
        engine
            .reply_hello(&hello.id, Product::Collie, Some(1), Vec::new())
            .await;
        let (link, _) = await_handle(&mut conn, "direct link connect")
            .await
            .expect("connected");

        let link1 = link.clone();
        let mut direct1 = tasks.spawn(async move {
            link1
                .call(
                    "run.report",
                    Map::new(),
                    TraceContext::default(),
                    None,
                    CallMeta {
                        cancellable: false,
                        timeout_setting: None,
                    },
                    CancellationToken::new(),
                )
                .await
        });
        let d1_req = engine.read_request().await;

        let cancel2 = CancellationToken::new();
        let cancel2_child = cancel2.clone();
        let link2 = link.clone();
        let mut direct2 = tasks.spawn(async move {
            link2
                .call(
                    "page.goto",
                    Map::new(),
                    TraceContext::default(),
                    None,
                    CallMeta {
                        cancellable: true,
                        timeout_setting: Some("timeout.navigation"),
                    },
                    cancel2_child,
                )
                .await
        });
        pump(16).await;

        cancel2.cancel();
        let err2 = await_handle(&mut direct2, "direct queued cancel")
            .await
            .expect_err("cancelled call must return Err");
        assert_eq!(err2.data.code, "call_cancelled");
        assert_eq!(err2.data.details["by"], "client");
        engine
            .assert_no_message("direct queued cancel sends no $/cancel and no request")
            .await;

        engine.reply_ok(&d1_req.id, json!({})).await;
        let _ = await_handle(&mut direct1, "direct1").await.unwrap();
        link.close().await;
        drop(engine);
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn inflight_cancellable_vs_non_cancellable_cancel_holds_slot_and_isolates_sibling() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;

        // (a) Cancellable in-flight cancel: sends `$/cancel`, holds slot until reply,
        // and lets an ordinary Ok answer win cleanly.
        let inflight_cancellable = harness
            .start_cancellable_tool(
                "page_goto",
                &page_goto_args("p1", "https://example.com/inflight-cancel", None),
            )
            .await;
        let cancel_req = harness.engine.read_request().await;
        let mut waiter = harness.spawn_tool("run_report", &json!({ "run_id": "wb" }));
        pump(16).await;

        inflight_cancellable
            .cancel(Some("cancel in flight".to_owned()))
            .await
            .expect("cancel in-flight");
        harness.engine.expect_cancel(&cancel_req.id).await;
        harness
            .engine
            .assert_no_message("waiter must wait until cancelled call gets its reply")
            .await;

        harness
            .engine
            .reply_ok(&cancel_req.id, json!({ "status": 200 }))
            .await;
        let wb_req = harness.engine.read_request().await;
        assert_eq!(wb_req.method, "run.report");
        harness.engine.reply_ok(&wb_req.id, json!({})).await;
        let wb_out = await_handle(&mut waiter, "waiter").await;
        assert_ne!(wb_out.is_error, Some(true));

        // (b) Non-cancellable in-flight cancel (`run_start`): NO `$/cancel`, slot held
        // until reply, sibling queued tool stays isolated & succeeds.
        let non_cancellable = harness
            .start_cancellable_tool("run_start", &json!({}))
            .await;
        let nc_req = harness.engine.read_request().await;
        assert_eq!(nc_req.method, "run.start");

        let mut sibling = harness.spawn_tool("run_report", &json!({ "run_id": "sib" }));
        pump(16).await;

        non_cancellable
            .cancel(Some("caller gave up on non-cancellable".to_owned()))
            .await
            .expect("cancel non-cancellable");
        harness
            .engine
            .assert_no_message("non-cancellable cancel sends NO $/cancel and holds slot")
            .await;

        harness
            .engine
            .reply_ok(&nc_req.id, json!({ "run_id": "nc1" }))
            .await;
        let sib_req = harness.engine.read_request().await;
        harness
            .engine
            .reply_ok(&sib_req.id, json!({ "run_id": "sib", "ok": true }))
            .await;
        let sib_out = await_handle(&mut sibling, "isolated sibling").await;
        assert_eq!(sib_out.structured_content.unwrap()["ok"], true);

        harness.shutdown().await;
    });
}

#[test]
fn engine_panicked_and_shared_link_loss_without_prohibited_replay() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;

        // (a) `engine_panicked`: fails Tool 1 and releases slot for Tool 2.
        let mut panicking = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/panic", None),
        );
        let panic_req = harness.engine.read_request().await;
        let mut after_panic = harness.spawn_tool("run_report", &json!({ "run_id": "after-panic" }));
        pump(16).await;

        harness
            .engine
            .reply_error(
                &panic_req.id,
                -32603,
                "engine_panicked",
                false,
                "engine task panicked",
                &json!({}),
            )
            .await;
        let panic_out = await_handle(&mut panicking, "engine_panicked call").await;
        expect_error_code(&panic_out, "engine_panicked");

        let ap_req = harness.engine.read_request().await;
        assert_eq!(ap_req.method, "run.report");
        harness
            .engine
            .reply_ok(&ap_req.id, json!({ "run_id": "after-panic", "ok": true }))
            .await;
        let ap_out = await_handle(&mut after_panic, "after_panic").await;
        assert_eq!(ap_out.structured_content.unwrap()["ok"], true);

        // (b) Shared link loss (`connection_lost`, zero prohibited replay of `run.start`).
        let mut in_flight_start = harness.spawn_tool("run_start", &json!({}));
        let start_req = harness.engine.read_request().await;
        assert_eq!(start_req.method, "run.start");
        let mut queued_goto = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/lost", None),
        );
        pump(16).await;

        let after_loss_peer = harness.client.peer().clone();
        drop(harness.engine);
        let start_out = await_handle(&mut in_flight_start, "in-flight run_start").await;
        let start_err = expect_error_code(&start_out, "connection_lost");
        assert_eq!(start_err["retryable"], Value::Bool(true));
        let goto_out = await_handle(&mut queued_goto, "queued page_goto").await;
        let goto_err = expect_error_code(&goto_out, "connection_lost");
        assert_eq!(goto_err["retryable"], Value::Bool(true));

        let mut after_loss =
            harness.tasks.spawn(async move {
                after_loss_peer
                    .call_tool(CallToolRequestParams::new("run_report").with_arguments(
                        json!({ "run_id": "closed" }).as_object().cloned().unwrap(),
                    ))
                    .await
                    .expect("MCP tools/call transport succeeded")
            });
        // `Harness::start` uses connector-less `McpServer::new`, so post-loss
        // calls continue to fail closed with typed `connection_lost` (`retryable: true`).
        let after_loss_out = await_handle(&mut after_loss, "post-loss call").await;
        let after_loss_err = expect_error_code(&after_loss_out, "connection_lost");
        assert_eq!(after_loss_err["retryable"], Value::Bool(true));

        let _ = harness.client.cancel().await;
        harness.tasks.close();
        harness.tasks.wait().await;
    });
}

/// Connector opening a fresh `EngineLink` per MCP session with a caller-supplied
/// cap per connection so reconnect / new-session cap changes are exercised.
struct ScriptedConnector {
    caps: Mutex<VecDeque<Option<u64>>>,
    engines: Mutex<Vec<FakeEngine>>,
    tasks: TaskTracker,
}

impl EngineConnector for ScriptedConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        Box::pin(async move {
            let cap = self.caps.lock().pop_front().flatten();
            let (mcp_io, engine_io) = tokio::io::duplex(64 * 1024);
            let mut engine = FakeEngine::new(engine_io);
            let config = EngineLinkConfig {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.1.0").expect("valid version"),
                token: None,
                live_view_base_url: None,
                redirect_dialer: None,
                connect_timeout: None,
            };
            let mut handle = self.tasks.spawn(EngineLink::connect(mcp_io, config));
            let hello = engine.read_request().await;
            engine
                .reply_hello(&hello.id, Product::Collie, cap, Vec::new())
                .await;
            let (link, _) = await_handle(&mut handle, "scripted connect").await?;
            self.engines.lock().push(engine);
            Ok(link)
        })
    }
}

struct ArcConnector(Arc<ScriptedConnector>);

impl EngineConnector for ArcConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        self.0.connect()
    }
}

async fn open_scripted_session(
    shared: SharedEngineConnector,
    tasks: &TaskTracker,
) -> rmcp::service::RunningService<RoleClient, RecordingClient> {
    let server = McpServer::with_connector(
        ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
            resources: ResourceStore::default(),
            continuation: None,
        },
        shared,
    );
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_r, server_w) = tokio::io::split(server_io);
    tasks.spawn(async move {
        let _ = transports::serve_io(server, server_r, server_w).await;
    });
    let (client_r, client_w) = tokio::io::split(client_io);
    RecordingClient::default()
        .serve((client_r, client_w))
        .await
        .expect("scripted MCP client initialized")
}

fn spawn_report(
    client: &rmcp::service::RunningService<RoleClient, RecordingClient>,
    tasks: &TaskTracker,
) -> JoinHandle<CallToolResult> {
    let peer = client.peer().clone();
    tasks.spawn(async move {
        peer.call_tool(CallToolRequestParams::new("run_report").with_arguments(Map::new()))
            .await
            .expect("run_report call succeeded")
    })
}

#[test]
fn reconnect_observes_new_connection_cap() {
    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let connector = Arc::new(ScriptedConnector {
            caps: Mutex::new(VecDeque::from([Some(1), Some(2)])),
            engines: Mutex::new(Vec::new()),
            tasks: tasks.clone(),
        });
        let shared = SharedEngineConnector::new(ArcConnector(Arc::clone(&connector)));

        // Session 1 connects to an engine announcing cap 1.
        let client1 = open_scripted_session(shared.clone(), &tasks).await;
        let mut s1_a = spawn_report(&client1, &tasks);
        pump(32).await;
        let mut engine1 = connector.engines.lock().remove(0);
        let r1_a = engine1.read_request().await;

        let mut s1_b = spawn_report(&client1, &tasks);
        engine1
            .assert_no_message("session 1 cap 1 queues second call")
            .await;

        engine1.reply_ok(&r1_a.id, json!({})).await;
        let _ = await_handle(&mut s1_a, "s1_a").await;
        let r1_b = engine1.read_request().await;
        engine1.reply_ok(&r1_b.id, json!({})).await;
        let _ = await_handle(&mut s1_b, "s1_b").await;
        let _ = client1.cancel().await;
        drop(engine1);

        // Session 2 reconnects to an engine announcing cap 2: opens `events.subscribe`
        // + first call, and after ending the Subscription serves 2 tools concurrently.
        let client2 = open_scripted_session(shared, &tasks).await;
        let mut s2_a = spawn_report(&client2, &tasks);
        pump(32).await;
        let mut engine2 = connector.engines.lock().remove(0);
        let sub_req = engine2.read_request().await;
        assert_eq!(sub_req.method, "events.subscribe");
        match engine2.read_message().await {
            Message::Notification(notif) => assert_eq!(notif.method, "$/credit"),
            other => panic!("expected $/credit for events.subscribe, got {other:?}"),
        }
        let r2_a = engine2.read_request().await;
        engine2.reply_ok(&sub_req.id, json!({})).await;

        let mut s2_b = spawn_report(&client2, &tasks);
        let r2_b = engine2.read_request().await;
        let mut s2_c = spawn_report(&client2, &tasks);
        engine2
            .assert_no_message("session 2 cap 2 queues third call")
            .await;

        engine2.reply_ok(&r2_b.id, json!({})).await;
        let _ = await_handle(&mut s2_b, "s2_b").await;
        let r2_c = engine2.read_request().await;
        engine2.reply_ok(&r2_a.id, json!({})).await;
        engine2.reply_ok(&r2_c.id, json!({})).await;
        let _ = await_handle(&mut s2_a, "s2_a").await;
        let _ = await_handle(&mut s2_c, "s2_c").await;

        let _ = client2.cancel().await;
        drop(engine2);
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn same_session_evicts_closed_link_reconnects_without_replaying_effects() {
    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let connector = Arc::new(ScriptedConnector {
            caps: Mutex::new(VecDeque::from([Some(1), Some(2)])),
            engines: Mutex::new(Vec::new()),
            tasks: tasks.clone(),
        });
        let shared = SharedEngineConnector::new(ArcConnector(Arc::clone(&connector)));

        let client = open_scripted_session(shared, &tasks).await;

        // First call opens link 1 (cap 1): in-flight Effect `run.start` + queued `page.goto`.
        let peer_start = client.peer().clone();
        let mut in_flight_start = tasks.spawn(async move {
            peer_start
                .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
                .await
                .expect("run_start MCP transport succeeded")
        });
        pump(32).await;
        let mut engine1 = connector.engines.lock().remove(0);
        let start_req = engine1.read_request().await;
        assert_eq!(start_req.method, "run.start");

        let peer_goto = client.peer().clone();
        let mut queued_goto = tasks.spawn(async move {
            peer_goto
                .call_tool(
                    CallToolRequestParams::new("page_goto").with_arguments(
                        page_goto_args("p1", "https://example.com/queued", None)
                            .as_object()
                            .cloned()
                            .unwrap(),
                    ),
                )
                .await
                .expect("page_goto MCP transport succeeded")
        });
        pump(16).await;

        // Drop engine 1 while `run.start` is in flight and `page.goto` is queued.
        drop(engine1);
        let start_err = expect_error_code(
            &await_handle(&mut in_flight_start, "in-flight run_start").await,
            "connection_lost",
        );
        assert_eq!(start_err["retryable"], Value::Bool(true));
        let goto_err = expect_error_code(
            &await_handle(&mut queued_goto, "queued page_goto").await,
            "connection_lost",
        );
        assert_eq!(goto_err["retryable"], Value::Bool(true));

        // Subsequent call on the SAME session evicts the closed link and reconnects to engine 2
        // (cap 2), with ZERO replay of `run.start` or `page.goto`.
        let mut after_reconnect = spawn_report(&client, &tasks);
        pump(32).await;
        assert_eq!(
            connector.engines.lock().len(),
            1,
            "closed link must be evicted and replaced by a single fresh EngineLink"
        );
        let mut engine2 = connector.engines.lock().remove(0);
        let sub_req = engine2.read_request().await;
        assert_eq!(sub_req.method, "events.subscribe");
        match engine2.read_message().await {
            Message::Notification(notif) => assert_eq!(notif.method, "$/credit"),
            other => panic!("expected $/credit for lazy events.subscribe, got {other:?}"),
        }
        let report_req = engine2.read_request().await;
        assert_eq!(
            report_req.method, "run.report",
            "reconnected link must receive ONLY the new call, never replayed run.start/page.goto"
        );
        engine2
            .reply_ok(
                &report_req.id,
                json!({ "run_id": "reconnected", "ok": true }),
            )
            .await;
        let report_out = await_handle(&mut after_reconnect, "post-reconnect report").await;
        assert_ne!(report_out.is_error, Some(true));
        assert_eq!(report_out.structured_content.unwrap()["ok"], true);

        let _ = client.cancel().await;
        drop(engine2);
        tasks.close();
        tasks.wait().await;
    });
}

enum ScriptedConnectOutcome {
    Open { cap: Option<u64>, product: Product },
    Err(EngineLinkError),
}

struct FallibleScriptedConnector {
    outcomes: Mutex<VecDeque<ScriptedConnectOutcome>>,
    engines: Mutex<Vec<FakeEngine>>,
    tasks: TaskTracker,
}

impl EngineConnector for FallibleScriptedConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        Box::pin(async move {
            let outcome = self
                .outcomes
                .lock()
                .pop_front()
                .expect("scripted connect outcome present");
            match outcome {
                ScriptedConnectOutcome::Err(err) => Err(err),
                ScriptedConnectOutcome::Open { cap, product } => {
                    let (mcp_io, engine_io) = tokio::io::duplex(64 * 1024);
                    let mut engine = FakeEngine::new(engine_io);
                    let config = EngineLinkConfig {
                        product,
                        product_version: ProductVersion::parse("0.1.0").expect("valid version"),
                        token: None,
                        live_view_base_url: None,
                        redirect_dialer: None,
                        connect_timeout: None,
                    };
                    let mut handle = self.tasks.spawn(EngineLink::connect(mcp_io, config));
                    let hello = engine.read_request().await;
                    engine
                        .reply_hello(&hello.id, product, cap, Vec::new())
                        .await;
                    let (link, _) = await_handle(&mut handle, "fallible scripted connect").await?;
                    self.engines.lock().push(engine);
                    Ok(link)
                }
            }
        })
    }
}

struct ArcFallibleConnector(Arc<FallibleScriptedConnector>);

impl EngineConnector for ArcFallibleConnector {
    fn connect(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<EngineLink, EngineLinkError>> + Send + '_>> {
        self.0.connect()
    }
}

#[test]
fn call_tool_projects_engine_link_errors_while_read_resource_keeps_internal_error() {
    use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
    use rmcp::model::{ErrorCode, ReadResourceRequestParams};
    use rmcp::service::ServiceError;

    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let refused_obj = ErrorObject {
            code: -32000,
            message: "Daemon refused MCP client version.".to_owned(),
            data: ErrorData {
                code: "protocol_version_unsupported".to_owned(),
                retryable: false,
                details: json!({ "fix": "Run `goodfetch-foxhound daemon restart`." })
                    .as_object()
                    .cloned()
                    .unwrap(),
            },
        };
        let connector = Arc::new(FallibleScriptedConnector {
            outcomes: Mutex::new(VecDeque::from([
                ScriptedConnectOutcome::Err(EngineLinkError::Transport(
                    "socket unreachable".to_owned(),
                )),
                ScriptedConnectOutcome::Err(EngineLinkError::Refused(refused_obj)),
                ScriptedConnectOutcome::Open {
                    cap: Some(4),
                    product: Product::Foxhound,
                },
                ScriptedConnectOutcome::Err(EngineLinkError::Transport(
                    "daemon offline during export read".to_owned(),
                )),
                ScriptedConnectOutcome::Open {
                    cap: Some(4),
                    product: Product::Foxhound,
                },
            ])),
            engines: Mutex::new(Vec::new()),
            tasks: tasks.clone(),
        });
        let server = McpServer::with_connector(
            ServerOptions {
                product: Product::Foxhound,
                version: "0.1.0".to_owned(),
                profile: ResolvedProfile::for_product(Product::Foxhound, ProfileName::Data),
                resources: ResourceStore::default(),
                continuation: None,
            },
            SharedEngineConnector::new(ArcFallibleConnector(Arc::clone(&connector))),
        );
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_r, server_w) = tokio::io::split(server_io);
        tasks.spawn(async move {
            let _ = transports::serve_io(server, server_r, server_w).await;
        });
        let (client_r, client_w) = tokio::io::split(client_io);
        let client = RecordingClient::default()
            .serve((client_r, client_w))
            .await
            .expect("client initialized");

        // 1. EngineLinkError::Transport on tools/call -> typed CallToolResult (`connection_lost`, retryable: true).
        let transport_res = client
            .call_tool(CallToolRequestParams::new("run_report").with_arguments(Map::new()))
            .await
            .expect("Transport connect failure must project as CallToolResult, not -32603");
        let transport_err = expect_error_code(&transport_res, "connection_lost");
        assert_eq!(transport_err["retryable"], Value::Bool(true));

        // 2. EngineLinkError::Refused on tools/call -> typed CallToolResult with exact engine ErrorObject.
        let refused_res = client
            .call_tool(CallToolRequestParams::new("run_report").with_arguments(Map::new()))
            .await
            .expect("Refused connect failure must project as CallToolResult, not -32603");
        let refused_err = expect_error_code(&refused_res, "protocol_version_unsupported");
        assert_eq!(refused_err["retryable"], Value::Bool(false));
        assert_eq!(
            refused_err["fix"],
            "Run `goodfetch-foxhound daemon restart`."
        );

        // 3. Register an export URI on link 1, drop link 1, then verify read_resource preserves McpError::internal_error.
        let peer_export = client.peer().clone();
        let mut export_call = tasks.spawn(async move {
            peer_export
                .call_tool(
                    CallToolRequestParams::new("run_export").with_arguments(
                        json!({ "run_id": "run_1", "dataset": "pages", "format": "json" })
                            .as_object()
                            .cloned()
                            .unwrap(),
                    ),
                )
                .await
                .expect("run_export call")
        });
        pump(32).await;
        let mut eng1 = connector.engines.lock().remove(0);
        let mut export_req = eng1.read_request().await;
        if export_req.method == "events.subscribe" {
            let _ = eng1.read_message().await;
            export_req = eng1.read_request().await;
        }
        assert_eq!(export_req.method, "run.export");
        let payload = b"[{\"ok\":true}]\n";
        eng1.reply_ok(
            &export_req.id,
            json!({
                "export_id": "run_1.export-1-reconn",
                "format": "json",
                "compression": "none",
                "records": 1,
                "last_number": 1,
                "size": payload.len(),
                "sha256": "0".repeat(64),
                "run_epoch": 1
            }),
        )
        .await;
        let export_out = await_handle(&mut export_call, "run_export").await;
        assert_ne!(export_out.is_error, Some(true));
        drop(eng1);
        pump(16).await;

        let read_err = client
            .read_resource(ReadResourceRequestParams::new(
                "goodfetch://exports/run_1.export-1-reconn",
            ))
            .await
            .expect_err("read_resource must preserve McpError::internal_error on connect failure");
        match read_err {
            ServiceError::McpError(err) => {
                assert_eq!(err.code, ErrorCode::INTERNAL_ERROR);
                assert!(
                    err.message.contains("daemon offline during export read"),
                    "unexpected internal error message: {}",
                    err.message
                );
            }
            other => panic!("expected ServiceError::McpError, got {other:?}"),
        }

        // 4. Subsequent read_resource reconnects to link 2 and streams the export cleanly.
        let peer_read = client.peer().clone();
        let mut read_ok = tasks.spawn(async move {
            peer_read
                .read_resource(ReadResourceRequestParams::new(
                    "goodfetch://exports/run_1.export-1-reconn",
                ))
                .await
                .expect("read_resource succeeds after reconnect")
        });
        pump(32).await;
        let mut eng2 = connector.engines.lock().remove(0);
        let stream_req = eng2.read_request().await;
        assert_eq!(stream_req.method, "export.stream");
        eng2.write_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/chunk",
            "params": {
                "id": stream_req.id,
                "offset": 0,
                "data": data_encoding::BASE64.encode(payload)
            }
        }))
        .await;
        eng2.reply_ok(
            &stream_req.id,
            json!({ "size": payload.len(), "sha256": "0".repeat(64), "run_epoch": 1 }),
        )
        .await;
        let read_result = await_handle(&mut read_ok, "reconnected read_resource").await;
        assert_eq!(read_result.contents.len(), 1);

        let _ = client.cancel().await;
        drop(eng2);
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn lazy_events_subscribe_reopens_only_on_progress_call_and_respects_cap_one() {
    async fn send_client(w: &mut WriteHalf<DuplexStream>, msg: Value) {
        let mut bytes = serde_json::to_vec(&msg).unwrap();
        bytes.push(b'\n');
        w.write_all(&bytes).await.unwrap();
        w.flush().await.unwrap();
    }
    async fn recv_client(lines: &mut tokio::io::Lines<BufReader<ReadHalf<DuplexStream>>>) -> Value {
        for _ in 0..600 {
            if let Some(res) = poll_once(Box::pin(lines.next_line())).await {
                let text = res.unwrap().expect("client line");
                return serde_json::from_str::<Value>(&text).unwrap();
            }
            tokio::task::yield_now().await;
        }
        panic!("timed out reading MCP server reply");
    }

    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let connector = Arc::new(ScriptedConnector {
            caps: Mutex::new(VecDeque::from([Some(2), Some(2), Some(1)])),
            engines: Mutex::new(Vec::new()),
            tasks: tasks.clone(),
        });
        let server = McpServer::with_connector(
            ServerOptions {
                product: Product::Collie,
                version: "0.1.0".to_owned(),
                profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
                resources: ResourceStore::default(),
                continuation: None,
            },
            SharedEngineConnector::new(ArcConnector(Arc::clone(&connector))),
        );
        // Speak raw JSON-RPC over serve_io so we control `_meta.progressToken` explicitly.
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_r, server_w) = tokio::io::split(server_io);
        tasks.spawn(async move {
            let _ = transports::serve_io(server, server_r, server_w).await;
        });
        let (client_r, mut client_w) = tokio::io::split(client_io);
        let mut client_lines = BufReader::new(client_r).lines();

        send_client(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2025-11-25",
                    "capabilities": {},
                    "clientInfo": { "name": "raw-lazy-sub", "version": "1.0.0" }
                }
            }),
        )
        .await;
        assert_eq!(recv_client(&mut client_lines).await["id"], 1);
        send_client(
            &mut client_w,
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
        )
        .await;
        pump(16).await;

        // 1. Link 1 (cap 2): call WITHOUT progressToken -> NO events.subscribe opened!
        send_client(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "run_report", "arguments": {} }
            }),
        )
        .await;
        pump(32).await;
        let mut eng1 = connector.engines.lock().remove(0);
        let r1 = eng1.read_request().await;
        assert_eq!(
            r1.method, "run.report",
            "non-progress call must not open events.subscribe"
        );
        eng1.reply_ok(&r1.id, json!({ "gen": 1 })).await;
        assert_eq!(recv_client(&mut client_lines).await["id"], 2);

        // Drop link 1 so next call reconnects to link 2 (cap 2).
        drop(eng1);
        pump(16).await;

        // 2. Link 2 (cap 2): first post-reconnect call WITHOUT progressToken -> STILL no events.subscribe!
        send_client(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "run_report", "arguments": {} }
            }),
        )
        .await;
        pump(32).await;
        let mut eng2 = connector.engines.lock().remove(0);
        let r2 = eng2.read_request().await;
        assert_eq!(
            r2.method, "run.report",
            "post-reconnect non-progress call must keep events.subscribe closed"
        );
        eng2.reply_ok(&r2.id, json!({ "gen": 2 })).await;
        assert_eq!(recv_client(&mut client_lines).await["id"], 3);

        // 3. Link 2 (cap 2): next call WITH progressToken -> lazily opens events.subscribe + $/credit!
        send_client(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "run_report",
                    "arguments": {},
                    "_meta": { "progressToken": "prog-gen2" }
                }
            }),
        )
        .await;
        let sub2 = eng2.read_request().await;
        assert_eq!(sub2.method, "events.subscribe");
        match eng2.read_message().await {
            Message::Notification(notif) => assert_eq!(notif.method, "$/credit"),
            other => panic!("expected $/credit, got {other:?}"),
        }
        let r3 = eng2.read_request().await;
        assert_eq!(r3.method, "run.report");
        eng2.reply_ok(&r3.id, json!({ "gen": 2, "prog": true }))
            .await;
        assert_eq!(recv_client(&mut client_lines).await["id"], 4);

        // Drop link 2 so next call reconnects to link 3 (cap 1).
        drop(eng2);
        pump(16).await;

        // 4. Link 3 (cap 1): progressToken call MUST skip events.subscribe (single-slot guard).
        send_client(
            &mut client_w,
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "run_report",
                    "arguments": {},
                    "_meta": { "progressToken": "prog-cap1" }
                }
            }),
        )
        .await;
        pump(32).await;
        let mut eng3 = connector.engines.lock().remove(0);
        let r4 = eng3.read_request().await;
        assert_eq!(
            r4.method, "run.report",
            "cap == 1 reconnected link must skip events.subscribe even with progressToken"
        );
        eng3.reply_ok(&r4.id, json!({ "gen": 3 })).await;
        assert_eq!(recv_client(&mut client_lines).await["id"], 5);

        drop(client_w);
        drop(client_lines);
        drop(eng3);
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn large_queued_timeouts_skip_local_delay_queue_and_pass_through_untouched() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            vec![json!({
                "key": "timeout.navigation",
                "value": 100_000_000_000_u64,
                "layer": "project_configuration"
            })],
        )
        .await;

        let mut holder = harness.spawn_tool("run_report", &json!({ "run_id": "hold-large" }));
        let holder_req = harness.engine.read_request().await;

        // Enqueue `u64::MAX`, `100_000_000_000` (above DelayQueue's 2^36-1 ms wheel),
        // and an omitted timeout resolving to `100_000_000_000` from `hello.timeouts`.
        let mut max_call = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/max", Some(json!(u64::MAX))),
        );
        pump(8).await;
        let mut wheel_over_call = harness.spawn_tool(
            "page_goto",
            &page_goto_args(
                "p1",
                "https://example.com/100b",
                Some(json!(100_000_000_000_u64)),
            ),
        );
        pump(8).await;
        let mut hello_large_call = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/hello-100b", None),
        );
        pump(16).await;

        // Advancing the paused clock must neither panic DelayQueue nor expire them locally.
        tokio::time::advance(Duration::from_secs(60)).await;
        pump(16).await;
        assert!(!max_call.is_finished());
        assert!(!wheel_over_call.is_finished());
        assert!(!hello_large_call.is_finished());
        harness
            .engine
            .assert_no_message("queued large-timeout calls wait behind holder")
            .await;

        harness.engine.reply_ok(&holder_req.id, json!({})).await;
        let _ = await_handle(&mut holder, "holder").await;

        let max_req = harness.engine.read_request().await;
        assert_eq!(max_req.method, "page.goto");
        assert_eq!(max_req.params.unwrap()["timeout"], json!(u64::MAX));
        harness.engine.reply_ok(&max_req.id, json!({})).await;
        let max_out = await_handle(&mut max_call, "u64::MAX timeout call").await;
        assert_ne!(max_out.is_error, Some(true));

        let wheel_req = harness.engine.read_request().await;
        assert_eq!(wheel_req.method, "page.goto");
        assert_eq!(
            wheel_req.params.unwrap()["timeout"],
            json!(100_000_000_000_u64)
        );
        harness.engine.reply_ok(&wheel_req.id, json!({})).await;
        let wheel_out = await_handle(&mut wheel_over_call, "100_000_000_000 timeout call").await;
        assert_ne!(wheel_out.is_error, Some(true));

        let hello_req = harness.engine.read_request().await;
        assert_eq!(hello_req.method, "page.goto");
        assert!(hello_req.params.unwrap().get("timeout").is_none());
        harness.engine.reply_ok(&hello_req.id, json!({})).await;
        let hello_out = await_handle(&mut hello_large_call, "hello large timeout call").await;
        assert_ne!(hello_out.is_error, Some(true));

        harness.shutdown().await;
    });
}

async fn connect_direct_link(
    tasks: &TaskTracker,
    buf_size: usize,
    bounds: EngineLinkBounds,
    max_calls_in_flight: Option<u64>,
) -> (EngineLink, FakeEngine) {
    let (mcp_io, engine_io) = tokio::io::duplex(buf_size);
    let mut engine = FakeEngine::new(engine_io);
    let config = EngineLinkConfig {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.1.0").expect("valid version"),
        token: None,
        live_view_base_url: None,
        redirect_dialer: None,
        connect_timeout: None,
    };
    let mut conn = tasks.spawn(EngineLink::connect_with_bounds(mcp_io, config, bounds));
    let hello = engine.read_request().await;
    engine
        .reply_hello(&hello.id, Product::Collie, max_calls_in_flight, Vec::new())
        .await;
    let (link, _) = await_handle(&mut conn, "direct link connect")
        .await
        .expect("connected");
    (link, engine)
}

fn spawn_direct_call(
    tasks: &TaskTracker,
    link: &EngineLink,
    method: &'static str,
    args: &Value,
    meta: CallMeta,
) -> JoinHandle<Result<Value, goodfetch_protocol::jsonrpc::ErrorObject>> {
    let link = link.clone();
    let map = args.as_object().cloned().expect("args must be JSON object");
    tasks.spawn(async move {
        link.call(
            method,
            map,
            TraceContext::default(),
            None,
            meta,
            CancellationToken::new(),
        )
        .await
    })
}

fn navigation_reply(request_id: &str) -> Value {
    serde_json::to_value(Navigated {
        response: Some(PageResponse {
            url: "https://example.test/".to_owned(),
            status: 200,
            status_text: "OK".to_owned(),
            headers: BTreeMap::new(),
            encoding: Some("UTF-8".to_owned()),
            request_id: request_id.to_owned(),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        }),
    })
    .expect("navigation response encodes")
}

fn supervised_navigation(
    link: &EngineLink,
    page: &str,
    progress: Option<tokio::sync::mpsc::Sender<crate::engine::ProgressUpdate>>,
) -> SupervisedEngineCall {
    let args = page_goto_args(page, "https://example.test/", Some(json!(5000)));
    link.start_supervised_call(
        "page.goto",
        args.as_object().cloned().expect("navigation arguments"),
        TraceContext::default(),
        progress,
        CallMeta {
            cancellable: true,
            timeout_setting: Some("timeout.navigation"),
        },
    )
    .expect("admit navigation")
}

#[test]
fn supervised_cancel_before_actor_poll_frees_the_pending_slot_immediately() {
    paused_runtime().block_on(async {
        let tasks = TaskTracker::new();
        let bounds = EngineLinkBounds {
            max_pending_calls: Some(1),
            max_queued_write_bytes: Some(1),
        };
        let (link, mut engine) = connect_direct_link(&tasks, 16 * 1024, bounds, Some(1)).await;
        let first = supervised_navigation(&link, "first", None);
        first.cancel_handle().request_cancel();
        let next = supervised_navigation(&link, "next", None);
        let err = poll_once(Box::pin(first.wait()))
            .await
            .expect("withdrawal replies before the actor runs")
            .expect_err("withdrawn");
        assert_eq!(err.data.code, "call_cancelled");
        assert_eq!(err.data.details["by"], "client");
        let request = engine.read_request().await;
        assert_eq!(request.params.unwrap()["page_id"], "next");
        engine
            .assert_no_message("no cancel for an unsent call")
            .await;
        engine
            .reply_ok(&request.id, navigation_reply("next-hop"))
            .await;
        next.wait().await.expect("replacement completes");
        link.close().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn supervised_cancel_behind_an_active_call_answers_without_sending_a_frame() {
    paused_runtime().block_on(async {
        let tasks = TaskTracker::new();
        let (link, mut engine) =
            connect_direct_link(&tasks, 16 * 1024, EngineLinkBounds::default(), Some(1)).await;
        let first = supervised_navigation(&link, "active", None);
        let request = engine.read_request().await;
        let (progress, updates) = tokio::sync::mpsc::channel(1);
        let queued = supervised_navigation(&link, "queued", Some(progress));
        engine.assert_no_message("one in-flight slot").await;
        queued.cancel_handle().request_cancel();
        let mut reply = tasks.spawn(queued.wait());
        let err = await_handle(&mut reply, "supervised queue cancellation")
            .await
            .expect_err("queued call cancelled");
        assert_eq!(err.data.code, "call_cancelled");
        assert_eq!(err.data.details["by"], "client");
        assert!(updates.is_closed());
        engine
            .reply_ok(&request.id, navigation_reply("active-hop"))
            .await;
        first.wait().await.expect("active call survives");
        engine
            .assert_no_message("queued call never reaches the wire")
            .await;
        link.close().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn repeated_supervised_cancel_sends_once_and_keeps_the_engine_reply_and_slot() {
    paused_runtime().block_on(async {
        let tasks = TaskTracker::new();
        let (link, mut engine) =
            connect_direct_link(&tasks, 16 * 1024, EngineLinkBounds::default(), Some(1)).await;
        let active = supervised_navigation(&link, "active", None);
        let request = engine.read_request().await;
        let next = supervised_navigation(&link, "next", None);
        let cancel = active.cancel_handle();
        cancel.request_cancel();
        cancel.request_cancel();
        engine.expect_cancel(&request.id).await;
        engine
            .assert_no_message("no second cancel or premature dispatch")
            .await;
        let result = navigation_reply("retained-hop");
        engine.reply_ok(&request.id, result.clone()).await;
        let reply = active.wait().await.expect("engine reply wins");
        assert_eq!(reply["response"]["request_id"], "retained-hop");
        assert_eq!(reply, result);
        let successor = engine.read_request().await;
        assert_eq!(successor.params.unwrap()["page_id"], "next");
        engine
            .reply_ok(&successor.id, navigation_reply("next-hop"))
            .await;
        next.wait().await.expect("successor completes");
        link.close().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn dropping_a_supervised_wait_after_cancellation_frees_admission_but_keeps_the_wire_slot() {
    paused_runtime().block_on(async {
        let tasks = TaskTracker::new();
        let bounds = EngineLinkBounds {
            max_pending_calls: Some(1),
            ..EngineLinkBounds::default()
        };
        let (link, mut engine) = connect_direct_link(&tasks, 16 * 1024, bounds, Some(1)).await;
        let active = supervised_navigation(&link, "active", None);
        let request = engine.read_request().await;
        let cancel = active.cancel_handle();
        let mut waiting = Box::pin(active.wait());
        assert!(poll_once(&mut waiting).await.is_none());
        cancel.request_cancel();
        engine.expect_cancel(&request.id).await;
        drop(waiting);
        engine
            .assert_no_message("abandoning a wait does not send a second cancel")
            .await;
        let next = supervised_navigation(&link, "next", None);
        engine
            .assert_no_message("the engine still owes a reply")
            .await;
        engine
            .reply_ok(&request.id, navigation_reply("abandoned-hop"))
            .await;
        let successor = engine.read_request().await;
        assert_eq!(successor.params.unwrap()["page_id"], "next");
        engine
            .reply_ok(&successor.id, navigation_reply("next-hop"))
            .await;
        next.wait().await.expect("successor completes");
        link.close().await;
        tasks.close();
        tasks.wait().await;
    });
}

async fn assert_queued_bytes_overloaded(link: &EngineLink, run_id: &str, expected_bound: u64) {
    let err = link
        .call(
            "run.report",
            json!({ "run_id": run_id })
                .as_object()
                .cloned()
                .expect("JSON object"),
            TraceContext::default(),
            None,
            CallMeta::default(),
            CancellationToken::new(),
        )
        .await
        .expect_err("must immediately reject with connection_overloaded while writer stalled");
    assert_eq!(err.data.code, "connection_overloaded");
    assert_eq!(err.data.details["bound"], "queued_write_bytes");
    assert_eq!(err.data.details["value"], expected_bound);
}

#[test]
fn stalled_small_pipe_enforces_overload_unblocks_actor_and_closes_cleanly() {
    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let bounds = EngineLinkBounds {
            max_pending_calls: None,
            max_queued_write_bytes: Some(500),
        };
        let nav_meta = CallMeta {
            cancellable: true,
            timeout_setting: Some("timeout.navigation"),
        };
        // Small 256-byte pipe so a >256-byte frame stalls `run_writer` in `write_all`.
        let (link, mut engine) = connect_direct_link(&tasks, 256, bounds, Some(2)).await;

        // Part A: oversized-when-empty (> 500-byte bound AND > 256-byte pipe) is admitted
        // while `unwritten == 0`, stalls the writer, and immediately overloads follow-ups.
        let oversized_url = format!("https://example.com/{}", "a".repeat(520));
        let mut oversized = spawn_direct_call(
            &tasks,
            &link,
            "page.goto",
            &page_goto_args("p1", &oversized_url, None),
            nav_meta,
        );
        pump(16).await;
        assert_queued_bytes_overloaded(&link, "over-while-stalled", 500).await;

        let oversized_req = engine.read_request().await;
        engine
            .reply_ok(&oversized_req.id, json!({ "oversized": true }))
            .await;
        let out = await_handle(&mut oversized, "oversized-when-empty")
            .await
            .expect("oversized call succeeded");
        assert_eq!(out["oversized"], true);

        // Part B: call0 in-flight + call1 (~330 B > 256 B pipe, < 500 B bound) stalls writer.
        let mut call0 = spawn_direct_call(
            &tasks,
            &link,
            "run.report",
            &json!({ "run_id": "r0" }),
            CallMeta::default(),
        );
        let req0 = engine.read_request().await;

        let stall_url = format!("https://example.com/{}", "s".repeat(260));
        let mut call1 = spawn_direct_call(
            &tasks,
            &link,
            "page.goto",
            &page_goto_args("p1", &stall_url, None),
            nav_meta,
        );
        pump(16).await;

        // Call 2 (~115 B -> ~445 <= 500) queues behind cap 2 with a 500 ms timer.
        let mut call2 = spawn_direct_call(
            &tasks,
            &link,
            "page.goto",
            &page_goto_args("p1", "https://x.test", Some(json!(500))),
            nav_meta,
        );
        pump(16).await;

        // Call 3 pushes unwritten bytes past 500 -> immediate `connection_overloaded`.
        assert_queued_bytes_overloaded(
            &link,
            "overflow-payload-past-500-bytes-xxxxxxxxxxxxxxxxxxxx",
            500,
        )
        .await;

        // While writer stays stalled, actor timer expires call2 and inbound reply completes call0.
        tokio::time::advance(Duration::from_millis(500)).await;
        let call2_err = await_handle(&mut call2, "queued timer while writer stalled")
            .await
            .expect_err("call2 must expire while writer is stalled");
        assert_eq!(call2_err.data.code, "deadline_exceeded");
        assert_eq!(call2_err.data.details["waited_for"], "calls_in_flight");

        engine.reply_ok(&req0.id, json!({ "alive": true })).await;
        let call0_out = await_handle(&mut call0, "actor read while writer stalled")
            .await
            .expect("call0 reply must not be blocked by stalled writer");
        assert_eq!(call0_out["alive"], true);

        // Engine never drains call1: `EngineLink::close()` must cancel writer and return cleanly.
        let link_close = link.clone();
        let mut close_handle = tasks.spawn(async move { link_close.close().await });
        await_handle(&mut close_handle, "EngineLink::close on stalled pipe").await;
        let call1_err = await_handle(&mut call1, "stalled call1 after close")
            .await
            .expect_err("stalled call1 fails with connection_lost on close");
        assert_eq!(call1_err.data.code, "connection_lost");

        drop(engine);
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn queued_cancel_race_skips_closed_reply_before_dispatch() {
    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let nav_meta = CallMeta {
            cancellable: true,
            timeout_setting: Some("timeout.navigation"),
        };
        let (link, mut engine) =
            connect_direct_link(&tasks, 64 * 1024, EngineLinkBounds::default(), Some(1)).await;

        // Exercise both future-drop and token-cancel in the same synchronous turn as the
        // prior reply so `lines.next_line()` can win `select!` ahead of `wake_rx.recv()`.
        for round in 0..32_u32 {
            let mut holder = spawn_direct_call(
                &tasks,
                &link,
                "run.report",
                &json!({ "run_id": format!("hold-{round}") }),
                CallMeta::default(),
            );
            let holder_req = engine.read_request().await;

            let cancel2 = CancellationToken::new();
            let mut cancelled_fut = Box::pin(
                link.call(
                    "page.goto",
                    page_goto_args("p1", "https://example.com/race", Some(json!(5000)))
                        .as_object()
                        .cloned()
                        .unwrap(),
                    TraceContext::default(),
                    None,
                    nav_meta,
                    cancel2.clone(),
                ),
            );
            assert!(poll_once(&mut cancelled_fut).await.is_none());
            pump(16).await;

            let mut survivor = spawn_direct_call(
                &tasks,
                &link,
                "run.report",
                &json!({ "run_id": format!("survivor-{round}") }),
                CallMeta::default(),
            );
            pump(16).await;

            if round % 2 == 0 {
                drop(cancelled_fut);
            } else {
                cancel2.cancel();
                let err = poll_once(&mut cancelled_fut)
                    .await
                    .expect("cancelled call2 resolves immediately")
                    .expect_err("cancelled call2 returns Err");
                assert_eq!(err.data.code, "call_cancelled");
                drop(cancelled_fut);
            }
            engine
                .reply_ok(&holder_req.id, json!({ "round": round }))
                .await;

            let next_req = engine.read_request().await;
            assert_eq!(
                next_req.method, "run.report",
                "round {round}: cancelled queued call must be skipped before dispatch"
            );
            assert_eq!(
                next_req.params.unwrap()["run_id"],
                format!("survivor-{round}")
            );

            engine
                .reply_ok(&next_req.id, json!({ "survivor": round }))
                .await;
            let _ = await_handle(&mut holder, "holder")
                .await
                .expect("holder ok");
            let surv_out = await_handle(&mut survivor, "survivor")
                .await
                .expect("survivor ok");
            assert_eq!(surv_out["survivor"], round);
        }

        link.close().await;
        drop(engine);
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn queued_cancel_race_skips_progress_call_before_events_subscribe() {
    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let (link, mut engine) =
            connect_direct_link(&tasks, 64 * 1024, EngineLinkBounds::default(), Some(2)).await;

        let mut h1 = spawn_direct_call(
            &tasks,
            &link,
            "run.report",
            &json!({ "run_id": "h1" }),
            CallMeta::default(),
        );
        let h1_req = engine.read_request().await;
        let mut h2 = spawn_direct_call(
            &tasks,
            &link,
            "run.report",
            &json!({ "run_id": "h2" }),
            CallMeta::default(),
        );
        let h2_req = engine.read_request().await;

        let (prog_tx, _prog_rx) = tokio::sync::mpsc::channel(4);
        let mut cancelled_prog_fut = Box::pin(
            link.call(
                "page.goto",
                page_goto_args("p1", "https://example.com/prog-cancel", None)
                    .as_object()
                    .cloned()
                    .unwrap(),
                TraceContext::default(),
                Some(prog_tx),
                CallMeta {
                    cancellable: true,
                    timeout_setting: Some("timeout.navigation"),
                },
                CancellationToken::new(),
            ),
        );
        assert!(poll_once(&mut cancelled_prog_fut).await.is_none());
        pump(16).await;

        let mut next_call = spawn_direct_call(
            &tasks,
            &link,
            "run.report",
            &json!({ "run_id": "after-prog-cancel" }),
            CallMeta::default(),
        );
        pump(16).await;

        drop(cancelled_prog_fut);
        engine.reply_ok(&h1_req.id, json!({})).await;

        let dispatched = engine.read_request().await;
        assert_eq!(
            dispatched.method, "run.report",
            "cancelled queued call must not trigger events.subscribe or dispatch"
        );
        engine.reply_ok(&dispatched.id, json!({})).await;
        engine.reply_ok(&h2_req.id, json!({})).await;
        let _ = await_handle(&mut h1, "h1").await.expect("h1 ok");
        let _ = await_handle(&mut h2, "h2").await.expect("h2 ok");
        let _ = await_handle(&mut next_call, "next_call")
            .await
            .expect("next_call ok");

        link.close().await;
        drop(engine);
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn control_frames_charge_writer_bytes_and_pass_saturation() {
    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let nav_meta = CallMeta {
            cancellable: true,
            timeout_setting: Some("timeout.navigation"),
        };
        // Small 256-byte pipe so a ~330-byte frame stalls `run_writer` inside `write_all`.
        // Bound of 400 bytes allows the ~330-byte frame plus ~70 bytes of headroom,
        // so adding a ~49-byte `$/cancel` control frame to `writer` pushes a ~60-byte
        // follow-up call over the 400-byte ceiling.
        let bounds = EngineLinkBounds {
            max_pending_calls: None,
            max_queued_write_bytes: Some(400),
        };
        let (link, mut engine) = connect_direct_link(&tasks, 256, bounds, Some(2)).await;

        let stall_url = format!("https://example.com/{}", "s".repeat(220));
        let cancel1 = CancellationToken::new();
        let cancel1_child = cancel1.clone();
        let link1 = link.clone();
        let mut call1 = tasks.spawn(async move {
            link1
                .call(
                    "page.goto",
                    page_goto_args("p1", &stall_url, None)
                        .as_object()
                        .cloned()
                        .unwrap(),
                    TraceContext::default(),
                    None,
                    nav_meta,
                    cancel1_child,
                )
                .await
        });
        pump(16).await;

        // Cancel `call1` while `run_writer` is stalled on `call1`'s bytes: `$/cancel`
        // passes even under pressure AND charges `writer` unwritten bytes.
        cancel1.cancel();
        let err1 = await_handle(&mut call1, "call1 cancelled")
            .await
            .expect_err("call1 cancelled");
        assert_eq!(err1.data.code, "call_cancelled");
        pump(16).await;

        // With `call1` (~310 B) + `$/cancel` (~49 B) charged to `writer`, a ~60 B
        // follow-up call exceeds the 400 B bound and is refused synchronously.
        assert_queued_bytes_overloaded(&link, "r1", 400).await;

        // Drain `call1` and `$/cancel` from the pipe: both must arrive in order,
        // proving `$/cancel` passed write pressure and was flushed.
        let req1 = engine.read_request().await;
        assert_eq!(req1.method, "page.goto");
        engine.expect_cancel(&req1.id).await;
        engine
            .reply_error(
                &req1.id,
                -32004,
                "call_cancelled",
                false,
                "cancelled",
                &json!({ "by": "client" }),
            )
            .await;
        pump(16).await;

        // Now saturate `writer` ALREADY past 400 B with a single oversized frame
        // (admitted at waiting == 0) and prove `$/cancel` STILL passes saturation.
        let oversized_url = format!("https://example.com/{}", "x".repeat(460));
        let cancel2 = CancellationToken::new();
        let cancel2_child = cancel2.clone();
        let link2 = link.clone();
        let mut call2 = tasks.spawn(async move {
            link2
                .call(
                    "page.goto",
                    page_goto_args("p1", &oversized_url, None)
                        .as_object()
                        .cloned()
                        .unwrap(),
                    TraceContext::default(),
                    None,
                    nav_meta,
                    cancel2_child,
                )
                .await
        });
        pump(16).await;
        assert_queued_bytes_overloaded(&link, "saturated", 400).await;

        cancel2.cancel();
        let err2 = await_handle(&mut call2, "oversized call2 cancelled")
            .await
            .expect_err("call2 cancelled");
        assert_eq!(err2.data.code, "call_cancelled");

        let req2 = engine.read_request().await;
        assert_eq!(req2.method, "page.goto");
        engine.expect_cancel(&req2.id).await;
        engine.reply_ok(&req2.id, json!({})).await;
        pump(16).await;

        // After draining all frames, `writer` bytes are back to 0 and a normal call succeeds.
        let mut ok_call = spawn_direct_call(
            &tasks,
            &link,
            "run.report",
            &json!({ "run_id": "ok-after-drain" }),
            CallMeta::default(),
        );
        let ok_req = engine.read_request().await;
        engine.reply_ok(&ok_req.id, json!({ "ok": true })).await;
        let ok_reply = await_handle(&mut ok_call, "post-drain call")
            .await
            .expect("call succeeds after writer drained");
        assert_eq!(ok_reply["ok"], true);

        link.close().await;
        drop(engine);
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn empty_delay_queue_resets_wheel_after_multi_year_uptime() {
    let rt = paused_runtime();
    rt.block_on(async {
        let mut harness = Harness::start(
            Product::Collie,
            ProfileName::Browser,
            EngineLinkBounds::default(),
            Some(1),
            Vec::new(),
        )
        .await;

        // Arm and complete one timed queued call to establish an initial DelayQueue epoch.
        let mut hold1 = harness.spawn_tool("run_report", &json!({ "run_id": "h1" }));
        let hold1_req = harness.engine.read_request().await;
        let mut first = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/first", Some(json!(500))),
        );
        pump(16).await;
        harness.engine.reply_ok(&hold1_req.id, json!({})).await;
        let _ = await_handle(&mut hold1, "hold1").await;
        let first_req = harness.engine.read_request().await;
        harness.engine.reply_ok(&first_req.id, json!({})).await;
        let _ = await_handle(&mut first, "first").await;

        // Advance clock past DelayQueue's (1 << 36) - 1 ms (~2.17-year) wheel horizon.
        tokio::time::advance(Duration::from_millis((1_u64 << 36) + 60_000)).await;

        let mut hold2 = harness.spawn_tool("run_report", &json!({ "run_id": "h2" }));
        let hold2_req = harness.engine.read_request().await;
        let mut after_horizon = harness.spawn_tool(
            "page_goto",
            &page_goto_args("p1", "https://example.com/after-horizon", Some(json!(500))),
        );
        pump(16).await;
        assert!(!after_horizon.is_finished());

        tokio::time::advance(Duration::from_millis(500)).await;
        let out = await_handle(&mut after_horizon, "post-horizon deadline expiry").await;
        let err = expect_error_code(&out, "deadline_exceeded");
        assert_eq!(err["waited_for"], "calls_in_flight");

        harness.engine.reply_ok(&hold2_req.id, json!({})).await;
        let _ = await_handle(&mut hold2, "hold2").await;
        harness.shutdown().await;
    });
}

#[test]
fn direct_link_inbox_wait_counts_toward_expiry_and_wire_subtraction() {
    let rt = paused_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let (link, mut engine) =
            connect_direct_link(&tasks, 64 * 1024, EngineLinkBounds::default(), Some(4)).await;
        let nav_meta = CallMeta {
            cancellable: true,
            timeout_setting: Some("timeout.navigation"),
        };

        // Start two timed calls on free slots and poll each once so Admission stamps `admitted_at`
        // and enqueues into Admission's inbox before the actor task runs.
        let link_expired = link.clone();
        let mut expired_fut = Box::pin(async move {
            link_expired
                .call(
                    "page.goto",
                    page_goto_args("p1", "https://example.com/inbox-expired", Some(json!(200)))
                        .as_object()
                        .cloned()
                        .unwrap(),
                    TraceContext::default(),
                    None,
                    nav_meta,
                    CancellationToken::new(),
                )
                .await
        });
        assert!(poll_once(&mut expired_fut).await.is_none());

        let link_sub = link.clone();
        let mut sub_fut = Box::pin(async move {
            link_sub
                .call(
                    "page.goto",
                    page_goto_args("p1", "https://example.com/inbox-sub", Some(json!(500)))
                        .as_object()
                        .cloned()
                        .unwrap(),
                    TraceContext::default(),
                    None,
                    nav_meta,
                    CancellationToken::new(),
                )
                .await
        });
        assert!(poll_once(&mut sub_fut).await.is_none());

        // Advance paused clock 250 ms BEFORE yielding to the actor task.
        tokio::time::advance(Duration::from_millis(250)).await;

        let expired_err = expired_fut
            .await
            .expect_err("200 ms call expired in inbox before actor drained it");
        assert_eq!(expired_err.data.code, "deadline_exceeded");
        assert_eq!(expired_err.data.details["waited_for"], "calls_in_flight");

        let sub_req = engine.read_request().await;
        assert_eq!(sub_req.method, "page.goto");
        assert_eq!(
            sub_req.params.as_ref().unwrap()["url"],
            "https://example.com/inbox-sub"
        );
        assert_eq!(
            sub_req.params.as_ref().unwrap()["timeout"],
            250,
            "500 ms call must subtract 250 ms inbox wait on immediate dispatch"
        );
        engine.reply_ok(&sub_req.id, json!({})).await;
        assert!(sub_fut.await.is_ok());

        link.close().await;
        drop(engine);
        tasks.close();
        tasks.wait().await;
    });
}
