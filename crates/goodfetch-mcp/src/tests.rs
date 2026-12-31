//! In-memory `rmcp` tests for `goodfetch-mcp` (ADR 0070, ticket #1359).
#![expect(
    clippy::disallowed_types,
    reason = "unit tests record notifications across client handler callbacks using a Mutex"
)]
#![expect(
    deprecated,
    reason = "tests verify the MCP server never sends sampling requests (SEP-2577)"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::jsonrpc::{Message, RequestId};
use rmcp::handler::client::ClientHandler;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, ClientRequest, ContentBlock,
    CreateMessageRequestParams, CreateMessageResult, ElicitRequestParams, ElicitResult,
    ProgressNotificationParam, RequestMetaObject,
};
use rmcp::service::{
    NotificationContext, PeerRequestOptions, RequestContext, RoleClient, ServiceExt,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::mpsc;
use tokio_util::task::TaskTracker;

use crate::engine::{EngineLink, EngineLinkConfig, build_clean_link};
use crate::profiles::{ProfileName, ResolvedProfile};
use crate::server::{McpServer, ServerOptions};
use crate::test_harness::{
    DUPLEX_BUF_BYTES, hello_ok_value, multi_thread_runtime as test_runtime,
    read_json_message as read_message, read_tool_request_from_lines as read_tool_request,
    write_json_line as write_line,
};
use crate::transports;

#[derive(Clone, Default)]
struct RecordingClient {
    progress: Arc<Mutex<Vec<ProgressNotificationParam>>>,
    progress_notify: Arc<tokio::sync::Notify>,
    sampling_requests: Arc<Mutex<usize>>,
    elicitation_requests: Arc<Mutex<usize>>,
}

impl ClientHandler for RecordingClient {
    async fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) {
        self.progress.lock().unwrap().push(params);
        self.progress_notify.notify_waiters();
    }

    fn create_message(
        &self,
        _params: CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<CreateMessageResult, rmcp::ErrorData>> + Send + '_
    {
        *self.sampling_requests.lock().unwrap() += 1;
        std::future::ready(Err(rmcp::ErrorData::method_not_found::<
            rmcp::model::CreateMessageRequestMethod,
        >()))
    }

    fn create_elicitation(
        &self,
        _request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = Result<ElicitResult, rmcp::ErrorData>> + Send + '_ {
        *self.elicitation_requests.lock().unwrap() += 1;
        std::future::ready(Err(rmcp::ErrorData::method_not_found::<
            rmcp::model::ElicitationCreateRequestMethod,
        >()))
    }
}

fn hello_ok(id: &RequestId) -> Value {
    hello_ok_value(id, Product::Collie, "01testengineinstance000000", None, &[])
}

/// Spawns an in-memory MCP server connected to a custom engine task and
/// returns the `rmcp` client + client recorder + shutdown tracker.
async fn start_in_memory<F, Fut>(
    live_view_base_url: Option<String>,
    engine_fn: F,
) -> (
    rmcp::service::RunningService<RoleClient, RecordingClient>,
    RecordingClient,
    TaskTracker,
)
where
    F: FnOnce(tokio::io::DuplexStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    start_in_memory_with_profile(
        Product::Collie,
        ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
        live_view_base_url,
        engine_fn,
    )
    .await
}

/// Spawns an in-memory MCP server with a chosen [`Product`] and [`ResolvedProfile`].
async fn start_in_memory_with_profile<F, Fut>(
    product: Product,
    profile: ResolvedProfile,
    live_view_base_url: Option<String>,
    engine_fn: F,
) -> (
    rmcp::service::RunningService<RoleClient, RecordingClient>,
    RecordingClient,
    TaskTracker,
)
where
    F: FnOnce(tokio::io::DuplexStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    start_in_memory_with_options(
        product,
        profile,
        crate::resources::ResourceStore::default(),
        live_view_base_url,
        engine_fn,
    )
    .await
}

/// Spawns an in-memory MCP server with a chosen [`Product`], [`ResolvedProfile`]
/// and [`crate::resources::ResourceStore`].
async fn start_in_memory_with_options<F, Fut>(
    product: Product,
    profile: ResolvedProfile,
    resources: crate::resources::ResourceStore,
    live_view_base_url: Option<String>,
    engine_fn: F,
) -> (
    rmcp::service::RunningService<RoleClient, RecordingClient>,
    RecordingClient,
    TaskTracker,
)
where
    F: FnOnce(tokio::io::DuplexStream) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let tasks = TaskTracker::new();
    let (mcp_engine_side, fake_engine_side) = tokio::io::duplex(64 * 1024);
    tasks.spawn(engine_fn(fake_engine_side));

    let config = EngineLinkConfig {
        product,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        token: None,
        live_view_base_url,
        redirect_dialer: None,
        connect_timeout: None,
    };
    let (link, _hello) = EngineLink::connect(mcp_engine_side, config)
        .await
        .expect("engine link hello succeeded");

    let server = McpServer::new(
        ServerOptions {
            product,
            version: "0.1.0".to_owned(),
            profile,
            resources,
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

    (client, recorder, tasks)
}

async fn hello_only_engine(stream: tokio::io::DuplexStream) {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    if let Message::Request(request) = read_message(&mut lines).await {
        write_line(&mut write, &hello_ok(&request.id)).await;
    }
    let _ = lines.next_line().await;
}

/// Covers: `story:11-222`, `story:11-229`
#[test]
fn initialize_names_collie_and_carries_instructions_without_sampling_or_elicitation() {
    let rt = test_runtime();
    rt.block_on(async {
        let (client, recorder, tasks) = start_in_memory(None, |engine_io| async move {
            let (r, mut w) = tokio::io::split(engine_io);
            let mut lines = BufReader::new(r).lines();
            let Message::Request(hello) = read_message(&mut lines).await else {
                panic!("expected hello");
            };
            assert_eq!(hello.method, "hello");
            let params = hello.params.unwrap();
            assert_eq!(params["surface"], "mcp");
            assert_eq!(params["form"], "tool");
            assert_eq!(params["needs"], "collie");
            write_line(&mut w, &hello_ok(&hello.id)).await;
            let _ = lines.next_line().await;
        })
        .await;

        let info = client.peer_info().expect("server info received");
        assert_eq!(
            info.server_info.as_ref().map(|s| s.name.as_str()),
            Some("goodfetch-collie")
        );
        let instructions = info.instructions.as_deref().expect("instructions present");
        assert!(
            instructions.contains("browser"),
            "instructions: {instructions}"
        );
        assert!(
            instructions.contains("goodfetch://docs/llms.txt"),
            "instructions: {instructions}"
        );
        assert!(
            instructions.contains("skills/list"),
            "instructions: {instructions}"
        );
        assert_eq!(*recorder.sampling_requests.lock().unwrap(), 0);
        assert_eq!(*recorder.elicitation_requests.lock().unwrap(), 0);

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `story:11-222`, `story:11-229`
#[test]
fn tool_call_returns_structured_content_json_text_and_error_code_as_is_error_with_fix_first() {
    let rt = test_runtime();
    rt.block_on(async {
        let (client, recorder, tasks) = start_in_memory(None, |engine_io| async move {
            let (r, mut w) = tokio::io::split(engine_io);
            let mut lines = BufReader::new(r).lines();
            let Message::Request(hello) = read_message(&mut lines).await else {
                panic!("expected hello");
            };
            write_line(&mut w, &hello_ok(&hello.id)).await;

            // Call 1: run.start succeeds
            let req1 = read_tool_request(&mut lines).await;
            assert_eq!(req1.method, "run.start");
            write_line(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req1.id,
                    "result": {
                        "run_id": "run_test_123",
                        "started_as": "new"
                    }
                }),
            )
            .await;

            // Call 2: run.finish fails with a typed Error code carrying a fix
            let req2 = read_tool_request(&mut lines).await;
            assert_eq!(req2.method, "run.finish");
            write_line(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req2.id,
                    "error": {
                        "code": -32001,
                        "message": "No Run with id `missing` exists.",
                        "data": {
                            "code": "run_not_found",
                            "retryable": false,
                            "fix": "Start a Run with `run_start` first."
                        }
                    }
                }),
            )
            .await;

            let _ = lines.next_line().await;
        })
        .await;

        let ok_res = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("run_start succeeded");
        assert_ne!(ok_res.is_error, Some(true));
        let expected_ok = json!({"run_id": "run_test_123", "started_as": "new"});
        assert_eq!(ok_res.structured_content, Some(expected_ok.clone()));
        let first_text = ok_res
            .content
            .first()
            .and_then(|block| block.as_text())
            .expect("JSON text block");
        let parsed_text: Value = serde_json::from_str(&first_text.text).unwrap();
        assert_eq!(parsed_text, expected_ok);

        let mut finish_args = Map::new();
        finish_args.insert("run_id".to_owned(), Value::String("missing".to_owned()));
        let err_res = client
            .call_tool(CallToolRequestParams::new("run_finish").with_arguments(finish_args))
            .await
            .expect("error returns as CallToolResult, not JSON-RPC error");
        assert_eq!(err_res.is_error, Some(true));
        let structured = err_res
            .structured_content
            .expect("error structuredContent present");
        assert_eq!(structured["code"], "run_not_found");
        assert_eq!(structured["group"], "program");
        assert_eq!(structured["retryable"], false);
        assert_eq!(structured["operation"], "run.finish");
        assert_eq!(structured["fix"], "Start a Run with `run_start` first.");
        let err_text = err_res
            .content
            .first()
            .and_then(|block| block.as_text())
            .expect("error text block");
        assert!(
            err_text
                .text
                .starts_with("Start a Run with `run_start` first."),
            "fix must come first in error text, got: {}",
            err_text.text
        );

        assert_eq!(*recorder.sampling_requests.lock().unwrap(), 0);
        assert_eq!(*recorder.elicitation_requests.lock().unwrap(), 0);

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

fn assert_tool_error_group(class: i32, code: &str, expected: &str) {
    let wire = serde_json::from_value(json!({
        "code": class,
        "message": "failed",
        "data": { "code": code, "retryable": true, "fix": "retry" }
    }))
    .unwrap();

    let result = crate::projection::error_tool_result(&wire, Some("run.finish"));

    assert_eq!(result.is_error, Some(true));
    let error = result.structured_content.unwrap();
    assert_eq!(error["group"], expected);
    assert_eq!(error["code"], code);
    assert_eq!(error["retryable"], true);
    assert_eq!(error["fix"], "retry");
}

#[test]
fn a_tool_reports_an_unknown_method_as_program_despite_a_conflicting_name() {
    assert_tool_error_group(-32601, "parse_error", "program");
}

#[test]
fn a_tool_reports_invalid_params_as_program_even_with_a_new_name() {
    assert_tool_error_group(-32602, "future_failure", "program");
}

#[test]
fn a_tool_reports_parse_failure_as_internal_despite_a_conflicting_name() {
    assert_tool_error_group(-32700, "invalid_params", "internal");
}

#[test]
fn a_tool_reports_an_invalid_request_as_internal_despite_a_conflicting_name() {
    assert_tool_error_group(-32600, "method_not_found", "internal");
}

#[test]
fn a_tool_reports_internal_error_despite_a_conflicting_name() {
    assert_tool_error_group(-32603, "invalid_params", "internal");
}

#[test]
fn a_tool_preserves_a_new_code_in_its_numeric_group() {
    assert_tool_error_group(-32003, "future_failure", "page");
}

#[test]
fn a_tool_keeps_the_model_group_for_a_new_code() {
    assert_tool_error_group(-32004, "future_failure", "model");
}

#[test]
fn a_tool_keeps_the_deadline_group_for_a_new_code() {
    assert_tool_error_group(-32005, "future_failure", "deadline_exceeded");
}

#[test]
fn a_tool_keeps_the_internal_group_despite_a_conflicting_name() {
    assert_tool_error_group(-32007, "invalid_params", "internal");
}

#[test]
fn a_tool_reports_an_unknown_numeric_class_as_internal_even_with_a_known_name() {
    assert_tool_error_group(-32099, "method_not_found", "internal");
}

#[test]
fn a_tool_does_not_replace_its_group_with_a_conflicting_detail() {
    let wire = serde_json::from_value(json!({
        "code": -32006,
        "message": "failed",
        "data": {
            "code": "future_failure", "retryable": true, "group": "page", "fix": "retry",
            "message": "inner", "operation": "other.call"
        }
    }))
    .unwrap();

    let result = crate::projection::error_tool_result(&wire, Some("run.finish"));

    let error = result.structured_content.unwrap();
    assert_eq!(error["group"], "unavailable");
    assert_eq!(error["message"], "failed");
    assert_eq!(error["operation"], "run.finish");
    assert_eq!(error["fix"], "retry");
    let text = &result.content[0].as_text().unwrap().text;
    let rendered: Value = serde_json::from_str(text.strip_prefix("retry\n").unwrap()).unwrap();
    assert_eq!(rendered, error);
    assert_eq!(wire.data.details["operation"], "other.call");
}

/// Covers: `story:11-229`
#[test]
fn cancelled_tool_call_reports_a_non_retryable_client_cancellation() {
    use goodfetch_protocol::jsonrpc::TraceContext;
    use tokio_util::sync::CancellationToken;

    test_runtime().block_on(async {
        let (client, engine) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();
        let cancel_observed = Arc::new(tokio::sync::Notify::new());
        let cancel_observed_rx = Arc::clone(&cancel_observed);
        let receive = async {
            let (r, mut w) = tokio::io::split(engine);
            let mut lines = BufReader::new(r).lines();
            let Message::Request(hello) = read_message(&mut lines).await else {
                panic!("expected hello");
            };
            write_line(&mut w, &hello_ok(&hello.id)).await;
            let request = read_tool_request(&mut lines).await;
            assert_eq!(request.method, "run.finish");

            cancel.cancel();

            let Message::Notification(notification) = read_message(&mut lines).await else {
                panic!("expected cancellation");
            };
            assert_eq!(notification.method, "$/cancel");
            assert_eq!(notification.params.unwrap()["id"], json!(request.id));
            cancel_observed.notify_one();
        };
        let call = async {
            let config = EngineLinkConfig {
                product: Product::Collie,
                product_version: ProductVersion::parse("0.1.0").unwrap(),
                token: None,
                live_view_base_url: None,
                redirect_dialer: None,
                connect_timeout: None,
            };
            let (link, _) = EngineLink::connect(client, config).await.unwrap();
            let mut args = Map::new();
            args.insert("run_id".to_owned(), json!("run_slow"));
            let reply = link
                .call(
                    "run.finish",
                    args,
                    TraceContext::default(),
                    None,
                    crate::engine::CallMeta {
                        cancellable: true,
                        timeout_setting: None,
                    },
                    cancel.clone(),
                )
                .await;
            // Wait until the engine half has read `$/cancel` before closing the
            // link so `link.close()` cannot race ahead of flushing `$/cancel`.
            cancel_observed_rx.notified().await;
            link.close().await;
            reply.unwrap_err()
        };

        let ((), error) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(receive, call)
        })
        .await
        .expect("client cancellation completes without an engine reply");

        assert_eq!(error.code, -32006);
        assert_eq!(error.data.code, "call_cancelled");
        assert!(!error.data.retryable);
        assert_eq!(Value::Object(error.data.details), json!({ "by": "client" }));
    });
}

/// Covers: `story:11-229`
#[test]
fn cancellation_sends_dollar_cancel_to_engine() {
    let rt = test_runtime();
    rt.block_on(async {
        let (cancelled_tx, cancelled_rx) = tokio::sync::oneshot::channel::<i64>();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();

        let (client, _recorder, tasks) = start_in_memory(None, |engine_io| async move {
            let (r, mut w) = tokio::io::split(engine_io);
            let mut lines = BufReader::new(r).lines();
            let Message::Request(hello) = read_message(&mut lines).await else {
                panic!("expected hello");
            };
            write_line(&mut w, &hello_ok(&hello.id)).await;

            let req = read_tool_request(&mut lines).await;
            let _ = started_tx.send(());

            // Wait for $/cancel notification (skipping any $/credit)
            let cancel = loop {
                match read_message(&mut lines).await {
                    Message::Notification(n) if n.method == "$/credit" => {}
                    Message::Notification(n) if n.method == "$/cancel" => break n,
                    other => panic!("expected $/cancel notification, got {other:?}"),
                }
            };
            assert_eq!(cancel.method, "$/cancel");
            let cancelled_id = cancel.params.unwrap()["id"].as_i64().unwrap();
            assert_eq!(RequestId::Number(cancelled_id), req.id);
            let _ = cancelled_tx.send(cancelled_id);
        })
        .await;

        let mut args = Map::new();
        args.insert("run_id".to_owned(), Value::String("run_slow".to_owned()));
        let handle = client
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(
                    CallToolRequestParams::new("run_finish").with_arguments(args),
                )),
                PeerRequestOptions::no_options(),
            )
            .await
            .expect("request sent");

        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("engine saw tool call")
            .unwrap();

        handle
            .cancel(Some("user aborted".to_owned()))
            .await
            .expect("cancel notification sent");

        let cancelled_id = tokio::time::timeout(Duration::from_secs(5), cancelled_rx)
            .await
            .expect("engine received $/cancel")
            .unwrap();
        assert!(cancelled_id >= 1);

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

async fn play_progress_and_pause_engine(
    engine_io: tokio::io::DuplexStream,
    mut release_rx: mpsc::Receiver<()>,
) {
    let (r, mut w) = tokio::io::split(engine_io);
    let mut lines = BufReader::new(r).lines();
    let Message::Request(hello) = read_message(&mut lines).await else {
        panic!("expected hello");
    };
    write_line(&mut w, &hello_ok(&hello.id)).await;

    let mut sub_id: Option<RequestId> = None;
    let mut call_req = None;
    while call_req.is_none() {
        match read_message(&mut lines).await {
            Message::Request(req) if req.method == "events.subscribe" => sub_id = Some(req.id),
            Message::Notification(notif) if notif.method == "$/credit" => {}
            Message::Request(req) if req.method == "run.finish" => call_req = Some(req),
            other => panic!("unexpected engine message: {other:?}"),
        }
    }
    let req = call_req.unwrap();
    let event_sub_id = sub_id.expect("events.subscribe opened for progressToken");

    write_line(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "method": "$/events",
            "params": {
                "id": event_sub_id,
                "events": [{
                    "position": 1,
                    "event": "run.progress",
                    "data": {
                        "run_id": "run_prog",
                        "position": 2,
                        "at": "2026-11-28T00:00:00Z",
                        "lifecycle": "running",
                        "writer": "live",
                        "epoch": 1,
                        "pauses": [{
                            "session": "sess_1",
                            "page": "page_1",
                            "reason": "Complete login",
                            "raised_by": { "by": "engine", "step": "login_recovery" },
                            "since": "2026-11-28T00:00:00Z"
                        }],
                        "message": "Waiting on login",
                        "last": false
                    }
                }]
            }
        }),
    )
    .await;

    write_line(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "method": "$/log",
            "params": {
                "level": "warn",
                "target": "goodfetch::run",
                "message": "Storage is running low",
                "fields": {},
                "dropped": 0
            }
        }),
    )
    .await;

    let _ = release_rx.recv().await;
    write_line(
        &mut w,
        &json!({
            "jsonrpc": "2.0",
            "id": req.id,
            "result": { "run_id": "run_prog", "lifecycle": "finished" }
        }),
    )
    .await;
}

/// Covers: `story:11-229`
#[test]
fn progress_token_receives_progress_warnings_and_human_pause_link_without_credentials() {
    let rt = test_runtime();
    rt.block_on(async {
        let (release_tx, release_rx) = mpsc::channel::<()>(1);
        let (client, recorder, tasks) = start_in_memory(
            Some("https://admin:top-secret-password@live.local:8443/?token=leaked#frag".to_owned()),
            move |engine_io| play_progress_and_pause_engine(engine_io, release_rx),
        )
        .await;

        let mut args = Map::new();
        args.insert("run_id".to_owned(), Value::String("run_prog".to_owned()));
        let req =
            CallToolRequest::new(CallToolRequestParams::new("run_finish").with_arguments(args));

        let handle = client
            .send_cancellable_request(
                ClientRequest::CallToolRequest(req),
                PeerRequestOptions::no_options(),
            )
            .await
            .expect("sent call_tool with progressToken");
        let expected_token = handle.progress_token.clone();

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = recorder.progress_notify.notified();
                if recorder.progress.lock().unwrap().len() >= 3 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for progress notifications");

        release_tx.send(()).await.unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), handle.await_response())
            .await
            .expect("call completed after human pause resolved")
            .expect("valid response");
        assert!(matches!(
            response,
            rmcp::model::ServerResult::CallToolResult(_)
        ));

        let updates = recorder.progress.lock().unwrap().clone();
        assert!(
            updates.iter().all(|u| u.progress_token == expected_token),
            "every progress notification carries the call's progressToken"
        );
        let messages: Vec<&str> = updates
            .iter()
            .filter_map(|u| u.message.as_deref())
            .collect();

        let pause_msg = messages
            .iter()
            .find(|m| m.contains("Human pause"))
            .expect("Human pause reported in progress");
        assert!(
            pause_msg
                .contains("https://live.local:8443/runs/run_prog/sessions/sess_1/pages/page_1"),
            "pause link present: {pause_msg}"
        );
        assert!(
            !pause_msg.contains("top-secret-password")
                && !pause_msg.contains("admin")
                && !pause_msg.contains("leaked"),
            "pause link must carry no credentials: {pause_msg}"
        );

        assert!(
            messages.iter().any(|m| m.contains("Waiting on login")),
            "run.progress message forwarded: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|m| m.contains("warning:") && m.contains("Storage is running low")),
            "warning forwarded: {messages:?}"
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `story:11-222`
#[test]
fn traceparent_and_tracestate_propagate_to_engine_meta_without_baggage() {
    let rt = test_runtime();
    rt.block_on(async {
        let (seen_meta_tx, seen_meta_rx) = tokio::sync::oneshot::channel::<Value>();

        let (client, _recorder, tasks) = start_in_memory(None, |engine_io| async move {
            let (r, mut w) = tokio::io::split(engine_io);
            let mut lines = BufReader::new(r).lines();
            let Message::Request(hello) = read_message(&mut lines).await else {
                panic!("expected hello");
            };
            write_line(&mut w, &hello_ok(&hello.id)).await;

            let req = read_tool_request(&mut lines).await;
            let params = req.params.unwrap();
            let _ = seen_meta_tx.send(params.get("_meta").cloned().unwrap_or(Value::Null));
            write_line(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req.id,
                    "result": { "run_id": "run_trace", "started_as": "new" }
                }),
            )
            .await;
            let _ = lines.next_line().await;
        })
        .await;

        let tp = "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01";
        let ts = "vendor=value";
        let mut meta = RequestMetaObject::new();
        meta.set_traceparent(tp);
        meta.set_tracestate(ts);
        meta.set_baggage("secret_key=do_not_forward");

        let req = CallToolRequest::new(
            CallToolRequestParams::new("run_start").with_arguments(Map::new()),
        );
        let mut options = PeerRequestOptions::no_options();
        options.meta = Some(meta);

        let handle = client
            .send_cancellable_request(ClientRequest::CallToolRequest(req), options)
            .await
            .expect("call_tool sent");
        let _ = handle.await_response().await.expect("call_tool succeeded");

        let engine_meta = seen_meta_rx.await.expect("engine received _meta");
        assert_eq!(engine_meta["traceparent"], tp);
        assert_eq!(engine_meta["tracestate"], ts);
        assert!(
            engine_meta.get("baggage").is_none(),
            "baggage must not be passed to engine: {engine_meta}"
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn screenshot_result_includes_image_content_block() {
    let raw_b64 = "iVBORw0KGgo=";
    let result = crate::projection::success_tool_result(json!({
        "mime_type": "image/png",
        "data": raw_b64,
        "resource_uri": "goodfetch://runs/r1/artifacts/shot.png",
        "width": 1280,
        "height": 720
    }));
    assert_eq!(result.content.len(), 2);
    let text_block = result.content[0]
        .as_text()
        .expect("first content block must be compact JSON text");
    assert!(
        !text_block.text.contains(raw_b64),
        "text block must contain zero raw base64 bytes, got: {}",
        text_block.text
    );
    let parsed_text: Value =
        serde_json::from_str(&text_block.text).expect("text block must be valid compact JSON");
    let text_obj = parsed_text
        .as_object()
        .expect("text block JSON must be an object");
    assert_eq!(text_obj.get("bytes"), Some(&json!(8)));
    assert_eq!(text_obj.get("mime_type"), Some(&json!("image/png")));
    assert_eq!(text_obj.get("omitted_base64"), Some(&json!(true)));
    assert_eq!(
        text_obj.get("resource_uri"),
        Some(&json!("goodfetch://runs/r1/artifacts/shot.png"))
    );
    assert!(text_obj.get("data").is_none());
    assert!(text_obj.get("base64").is_none());

    let structured = result
        .structured_content
        .as_ref()
        .expect("structuredContent must remain populated");
    assert_eq!(structured, &parsed_text);
    assert!(
        !serde_json::to_string(structured)
            .expect("structured serializes")
            .contains(raw_b64),
        "structuredContent must contain zero raw base64 bytes"
    );

    assert!(matches!(
        &result.content[1],
        ContentBlock::Image(img) if img.mime_type == "image/png" && img.data == raw_b64
    ));
}

#[test]
fn screenshot_nested_object_deduplicates_base64_and_omits_optional_uri_when_absent() {
    let raw_b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAAB";
    let result = crate::projection::success_tool_result(json!({
        "url": "https://example.test/checkout",
        "screenshot": {
            "content_type": "image/jpeg",
            "base64": raw_b64
        }
    }));
    assert_eq!(result.content.len(), 2);
    let text_block = result.content[0].as_text().expect("text block present");
    assert!(!text_block.text.contains(raw_b64));
    let parsed: Value = serde_json::from_str(&text_block.text).expect("valid JSON");
    let nested = parsed
        .get("screenshot")
        .and_then(Value::as_object)
        .expect("nested screenshot object preserved");
    assert_eq!(nested.get("bytes"), Some(&json!(24)));
    assert_eq!(nested.get("mime_type"), Some(&json!("image/jpeg")));
    assert_eq!(nested.get("omitted_base64"), Some(&json!(true)));
    assert!(nested.get("resource_uri").is_none());
    assert!(nested.get("base64").is_none());
    assert!(nested.get("data").is_none());
    assert_eq!(result.structured_content.as_ref(), Some(&parsed));
    assert!(matches!(
        &result.content[1],
        ContentBlock::Image(img) if img.mime_type == "image/jpeg" && img.data == raw_b64
    ));
}

#[test]
fn failed_capture_never_projects_screenshot_image_or_omitted_summary() {
    let failed_payload = json!({
        "ok": false,
        "error": "capture timed out",
        "mime_type": "image/png",
        "data": "iVBORw0KGgo="
    });
    let result = crate::projection::success_tool_result(failed_payload);
    assert_eq!(
        result.content.len(),
        1,
        "failed capture must not attach an image content block"
    );
    let parsed: Value =
        serde_json::from_str(&result.content[0].as_text().unwrap().text).expect("valid JSON");
    assert!(
        parsed.get("omitted_base64").is_none(),
        "failed capture must not synthesize omitted_base64 summary"
    );
    assert!(
        parsed.get("data").is_none(),
        "failed capture must not leak raw capture bytes in JSON projection"
    );
    assert_eq!(result.structured_content.as_ref(), Some(&parsed));
}

#[test]
fn non_image_failed_result_preserves_data_and_base64_while_stripping_inline_images_and_nested_screenshots()
 {
    use crate::projection::{success_tool_result, verify_zero_inline_base64_in_json};

    // 1. Non-image failed payload must keep its structured `data` and non-image `base64` fields.
    let non_image = success_tool_result(json!({
        "ok": false,
        "error": "validation failed",
        "data": { "rows": 3 },
        "base64": "plain-non-image-label"
    }));
    assert_eq!(non_image.content.len(), 1);
    let non_image_parsed: Value =
        serde_json::from_str(&non_image.content[0].as_text().unwrap().text).expect("valid JSON");
    assert_eq!(non_image_parsed.get("data"), Some(&json!({ "rows": 3 })));
    assert_eq!(
        non_image_parsed.get("base64"),
        Some(&json!("plain-non-image-label"))
    );
    assert_eq!(
        non_image.structured_content.as_ref(),
        Some(&non_image_parsed)
    );
    verify_zero_inline_base64_in_json(&non_image)
        .expect("non-image failed payload passes inline base64 guard");

    // 2. Failed payload with an inline `data:image/...;base64,` URI strips that field even without mime_type.
    let inline_uri = success_tool_result(json!({
        "ok": false,
        "error": "capture failed",
        "data": "data:image/png;base64,iVBORw0KGgo="
    }));
    let inline_parsed: Value =
        serde_json::from_str(&inline_uri.content[0].as_text().unwrap().text).expect("valid JSON");
    assert!(inline_parsed.get("data").is_none());
    assert_eq!(inline_parsed.get("error"), Some(&json!("capture failed")));
    verify_zero_inline_base64_in_json(&inline_uri)
        .expect("inline data:image URI stripped from failed payload");

    // 3. Failed payload with both top-level non-image `data` and a nested `screenshot` preserves
    // top-level `data` while still stripping raw fields from nested `screenshot`.
    let mixed = success_tool_result(json!({
        "ok": false,
        "error": "step failed",
        "data": { "rows": 3 },
        "screenshot": {
            "data": "iVBORw0KGgo=",
            "base64": "iVBORw0KGgo="
        }
    }));
    let mixed_parsed: Value =
        serde_json::from_str(&mixed.content[0].as_text().unwrap().text).expect("valid JSON");
    assert_eq!(mixed_parsed.get("data"), Some(&json!({ "rows": 3 })));
    let nested = mixed_parsed
        .get("screenshot")
        .and_then(Value::as_object)
        .expect("nested screenshot preserved");
    assert!(nested.get("data").is_none());
    assert!(nested.get("base64").is_none());
    verify_zero_inline_base64_in_json(&mixed)
        .expect("mixed failed payload strips nested screenshot raw fields");
}

#[test]
fn screenshot_projection_computes_exact_decoded_byte_len_across_padding_and_whitespace() {
    let cases = [
        ("YQ==", 1_u64),
        ("YWI=", 2_u64),
        ("YWJj", 3_u64),
        ("YQ", 1_u64),
        ("YWI", 2_u64),
        ("iVBORw0K\nGgo=\n", 8_u64),
    ];
    for (encoded, expected_bytes) in cases {
        let result = crate::projection::success_tool_result(json!({
            "mime_type": "image/png",
            "data": encoded
        }));
        let parsed: Value =
            serde_json::from_str(&result.content[0].as_text().unwrap().text).expect("valid JSON");
        assert_eq!(
            parsed.get("bytes"),
            Some(&json!(expected_bytes)),
            "decoded byte len mismatch for `{encoded}`"
        );
    }
}

#[test]
fn zero_inline_base64_guard_passes_deduplicated_and_fails_closed_on_injected_base64() {
    use crate::projection::{success_tool_result, verify_zero_inline_base64_in_json};

    let clean = success_tool_result(json!({
        "mime_type": "image/png",
        "data": "iVBORw0KGgo=",
        "resource_uri": "goodfetch://runs/r1/artifacts/shot.png"
    }));
    verify_zero_inline_base64_in_json(&clean)
        .expect("deduplicated screenshot result must contain zero inline base64 in JSON");

    // Negative control 1: injected inline base64 field in structuredContent.
    let mut poisoned_structured = clean.clone();
    poisoned_structured.structured_content = Some(json!({
        "mime_type": "image/png",
        "data": "iVBORw0KGgo="
    }));
    assert!(
        verify_zero_inline_base64_in_json(&poisoned_structured).is_err(),
        "guard must fail closed when raw base64 is injected into structuredContent"
    );

    // Negative control 2: injected inline data:image base64 URI in ContentBlock::text.
    let mut poisoned_text = clean;
    poisoned_text.content[0] = ContentBlock::text(
        r#"{"image":"data:image/png;base64,iVBORw0KGgo=","omitted_base64":false}"#,
    );
    assert!(
        verify_zero_inline_base64_in_json(&poisoned_text).is_err(),
        "guard must fail closed when a data:image base64 URI is injected into ContentBlock::text"
    );
}

#[test]
fn resolved_profile_list_tools_serves_cached_shared_slice() {
    let profile = ResolvedProfile::for_product(Product::Collie, ProfileName::Browser);
    let first = profile.list_tools();
    let second = profile.list_tools();
    assert!(
        Arc::ptr_eq(&first, &second),
        "ResolvedProfile::list_tools must return the same cached Arc<[Tool]> slice"
    );
    assert!(!first.is_empty());

    let code_profile = profile.with_code_mode(Product::Collie, ProfileName::Browser);
    let cm_first = code_profile.list_tools();
    let cm_second = code_profile.list_tools();
    assert!(
        Arc::ptr_eq(&cm_first, &cm_second),
        "with_code_mode profile must also serve a cached Arc<[Tool]> slice"
    );
    assert!(
        cm_first
            .iter()
            .any(|t| t.name.as_ref() == crate::profiles::CODE_MODE_TOOL_NAME),
        "cached slice must include code_mode_run after with_code_mode"
    );
}

// The same wire-byte and pinned o200k_base token ceilings apply with and
// without continuation. The original snapshots left ~5% headroom (#4708).
pub(super) struct ToolsListCap {
    product: Product,
    profile: ProfileName,
    bytes: usize,
    tokens: usize,
}

pub(super) const BROWSER_CAP: ToolsListCap = ToolsListCap {
    product: Product::Collie,
    profile: ProfileName::Browser,
    bytes: 143_000,
    tokens: 36_000,
};
pub(super) const CRAWL_CAP: ToolsListCap = ToolsListCap {
    product: Product::Foxhound,
    profile: ProfileName::Crawl,
    bytes: 172_000,
    tokens: 44_000,
};
pub(super) const FULL_CAP: ToolsListCap = ToolsListCap {
    product: Product::Foxhound,
    profile: ProfileName::Full,
    bytes: 253_000,
    tokens: 64_000,
};

impl ToolsListCap {
    pub(super) fn resolve(&self) -> ResolvedProfile {
        ResolvedProfile::for_product(self.product, self.profile)
    }

    fn check_plain(&self) -> Result<(), String> {
        self.check(&self.resolve().list_tools())
    }

    pub(super) fn check(&self, tools: &[rmcp::model::Tool]) -> Result<(), String> {
        // Verify tools_list_wire_bytes matches rmcp's ListToolsResult serialization exactly.
        let rmcp_bytes = serde_json::to_vec(&rmcp::model::ListToolsResult::with_all_items(
            tools.to_vec(),
        ))
        .expect("rmcp ListToolsResult serializes")
        .len();
        assert_eq!(
            crate::projection::tools_list_wire_bytes(tools),
            rmcp_bytes,
            "tools_list_wire_bytes must match rmcp ListToolsResult wire bytes"
        );

        let (bytes, tokens) = check_tools_list_caps(tools, self.bytes, self.tokens)
            .map_err(|err| format!("{:?}/{}: {err}", self.product, self.profile.as_str()))?;
        assert!(bytes > 0 && tokens > 0);
        assert_eq!(bytes, rmcp_bytes);
        Ok(())
    }
}

fn check_tools_list_caps(
    tools: &[rmcp::model::Tool],
    max_bytes: usize,
    max_o200k_tokens: usize,
) -> Result<(usize, usize), String> {
    let wire_json = crate::projection::tools_list_wire_json(tools);
    let wire_bytes = wire_json.len();
    let bpe = tiktoken_rs::o200k_base_singleton();
    let tokens = bpe.encode_ordinary(&wire_json).len();
    if wire_bytes > max_bytes {
        return Err(format!(
            "tools/list wire bytes {wire_bytes} exceeded cap {max_bytes}"
        ));
    }
    if tokens > max_o200k_tokens {
        return Err(format!(
            "tools/list o200k_base tokens {tokens} exceeded cap {max_o200k_tokens}"
        ));
    }
    Ok((wire_bytes, tokens))
}

fn refuses_oversized_browser_tools(bytes: usize, tokens: usize) -> bool {
    let mut tools = BROWSER_CAP.resolve().list_tools().to_vec();
    let filler = "oversized tool description filler token ".repeat(2_000);
    tools[0].description = Some(std::borrow::Cow::Owned(filler));
    check_tools_list_caps(&tools, bytes, tokens).is_err()
}

#[test]
fn browser_tools_list_stays_within_ceilings() {
    BROWSER_CAP.check_plain().expect("Browser fits its budget");
}

#[test]
fn crawl_tools_list_stays_within_ceilings() {
    CRAWL_CAP.check_plain().expect("Crawl fits its budget");
}

#[test]
fn full_tools_list_stays_within_ceilings() {
    FULL_CAP.check_plain().expect("Full fits its budget");
}

// Keep the exact Quality register witness in addition to the individual cases.
#[test]
fn per_profile_tools_list_byte_and_o200k_token_caps_enforce_and_fail_closed() {
    let profiles = [
        BROWSER_CAP.check_plain(),
        CRAWL_CAP.check_plain(),
        FULL_CAP.check_plain(),
    ];
    let refused = [
        refuses_oversized_browser_tools(BROWSER_CAP.bytes, BROWSER_CAP.tokens),
        refuses_oversized_browser_tools(BROWSER_CAP.bytes, usize::MAX),
        refuses_oversized_browser_tools(usize::MAX, BROWSER_CAP.tokens),
    ];
    assert_eq!(
        (profiles, refused),
        ([Ok(()), Ok(()), Ok(())], [true, true, true]),
        "ordinary profiles (browser, crawl, full) and oversized input (both, bytes, tokens)"
    );
}

#[test]
fn oversized_descriptions_fail_with_both_browser_caps_enabled() {
    assert!(refuses_oversized_browser_tools(
        BROWSER_CAP.bytes,
        BROWSER_CAP.tokens
    ));
}

#[test]
fn oversized_descriptions_breach_the_browser_byte_cap_alone() {
    assert!(
        refuses_oversized_browser_tools(BROWSER_CAP.bytes, usize::MAX),
        "oversized tool description must breach tools/list byte cap"
    );
}

#[test]
fn oversized_descriptions_breach_the_browser_token_cap_alone() {
    assert!(
        refuses_oversized_browser_tools(usize::MAX, BROWSER_CAP.tokens),
        "oversized tool description must breach tools/list o200k_base token cap"
    );
}

#[test]
fn clean_link_strips_credentials_query_and_fragment() {
    let link = build_clean_link(
        Some("https://user:pass@example.test:8443/old?token=abc#sec"),
        "/runs/r1/sessions/s1/pages/p1",
    );
    assert_eq!(
        link,
        "https://example.test:8443/runs/r1/sessions/s1/pages/p1"
    );
}

/// Covers: `story:11-222`
#[test]
fn first_profile_tools_list_is_a_snapshot() {
    let profile = ResolvedProfile::for_product(Product::Collie, ProfileName::Browser);
    let summary: Vec<Value> = profile
        .list_tools()
        .iter()
        .map(|tool| {
            let projected = profile.get(tool.name.as_ref()).expect("listed tool exists");
            json!({
                "name": tool.name,
                "operation": projected.operation,
                "annotations": tool.annotations,
                "input_schema_type": tool.input_schema.get("type"),
            })
        })
        .collect();
    insta::assert_snapshot!(
        "browser_profile_tools_list",
        serde_json::to_string_pretty(&summary).unwrap()
    );
}

fn empty_schema(_generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({
        "type": "object",
        "properties": {}
    })
}

fn fixture_operation(
    name: &'static str,
    description: &'static str,
    class: goodfetch_protocol::catalog::OperationClass,
    deprecated: Option<goodfetch_protocol::catalog::Deprecation>,
) -> goodfetch_protocol::catalog::Operation {
    use goodfetch_protocol::catalog::{
        Operation, OperationKind, ProtocolVersion, Reach, Stability,
    };
    Operation {
        name,
        description,
        class,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: empty_schema,
        result: empty_schema,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Stable,
        deprecated,
        arrived_in: ProtocolVersion { major: 0, minor: 1 },
    }
}

/// Covers: `story:11-183`, `story:11-226`
#[test]
fn projection_rejects_invalid_names_long_descriptions_and_live_view_grants() {
    use goodfetch_protocol::catalog::{OperationClass, Product};
    use goodfetch_protocol::entries::operations_of;

    use crate::profiles::is_mcp_eligible;
    use crate::projection::{
        MAX_DESCRIPTION_CHARS, ProjectionViolation, description_for, validate_operation,
    };

    for product in [Product::Collie, Product::Foxhound] {
        for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
            assert_eq!(
                validate_operation(op),
                Ok(()),
                "eligible operation `{}` failed MCP projection validation",
                op.name
            );
            if op.deprecated.is_none() {
                assert_eq!(
                    description_for(op),
                    op.description.trim(),
                    "MCP description must equal the catalog/SDK docstring text for `{}`",
                    op.name
                );
            }
        }
    }

    let too_long_name = fixture_operation(
        "very_long_namespace.very_long_member_name_exceeding_39",
        "Valid description.",
        OperationClass::Read,
        None,
    );
    assert!(matches!(
        validate_operation(&too_long_name),
        Err(ProjectionViolation::InvalidToolName { .. })
    ));

    let bad_chars_name = fixture_operation(
        "page.Bad-Name",
        "Valid description.",
        OperationClass::Read,
        None,
    );
    assert!(matches!(
        validate_operation(&bad_chars_name),
        Err(ProjectionViolation::InvalidToolName { .. })
    ));

    let long_desc: &'static str = Box::leak("a".repeat(MAX_DESCRIPTION_CHARS + 1).into_boxed_str());
    let too_long_desc = fixture_operation("page.verbose", long_desc, OperationClass::Read, None);
    assert_eq!(
        validate_operation(&too_long_desc),
        Err(ProjectionViolation::DescriptionTooLong {
            operation: "page.verbose".to_owned(),
            chars: MAX_DESCRIPTION_CHARS + 1,
        })
    );

    // Issue #1014: Live view grant entries are refused on the MCP surface.
    for grant_op in [
        "live_view.grant",
        "session.grant_live_view",
        "session.revoke_live_view",
    ] {
        let live_view_grant = fixture_operation(
            grant_op,
            "Grants or revokes a Live view channel.",
            OperationClass::Effect,
            None,
        );
        assert_eq!(
            validate_operation(&live_view_grant),
            Err(ProjectionViolation::LiveViewGrantNotAllowed {
                operation: grant_op.to_owned(),
            })
        );
        assert!(
            !is_mcp_eligible(&live_view_grant),
            "{grant_op} must be excluded from every MCP profile"
        );
    }
}

/// Covers: `story:11-226`, `story:11-232`
#[test]
fn annotations_follow_operation_class_and_open_world_rule() {
    use goodfetch_protocol::catalog::{OperationClass, Product};
    use goodfetch_protocol::entries::operations_of;

    use crate::profiles::is_mcp_eligible;
    use crate::projection::{annotations_for, is_open_world};

    for product in [Product::Collie, Product::Foxhound] {
        for op in operations_of(product).filter(|op| is_mcp_eligible(op)) {
            let ann = annotations_for(op);
            let expected_open_world = is_open_world(op);
            assert_eq!(
                ann.open_world_hint,
                Some(expected_open_world),
                "{}",
                op.name
            );
            match op.class {
                OperationClass::Read => {
                    assert_eq!(ann.read_only_hint, Some(true), "{}", op.name);
                    assert_eq!(ann.destructive_hint, None, "{}", op.name);
                    assert_eq!(ann.idempotent_hint, None, "{}", op.name);
                }
                OperationClass::IdempotentWrite => {
                    assert_eq!(ann.read_only_hint, Some(false), "{}", op.name);
                    assert_eq!(ann.destructive_hint, Some(false), "{}", op.name);
                    assert_eq!(ann.idempotent_hint, Some(true), "{}", op.name);
                }
                OperationClass::Effect => {
                    assert_eq!(ann.read_only_hint, Some(false), "{}", op.name);
                    assert_eq!(ann.destructive_hint, Some(true), "{}", op.name);
                    assert_eq!(ann.idempotent_hint, Some(false), "{}", op.name);
                }
            }
        }
    }

    // Verify wire delivery over in-memory rmcp client for all 3 classes + openWorldHint.
    test_runtime().block_on(async {
        let (client, _recorder, tasks) = start_in_memory(None, hello_only_engine).await;

        let list = client.list_tools(None).await.expect("list_tools");
        let by_name = |name: &str| {
            list.tools
                .iter()
                .find(|t| t.name == name)
                .unwrap_or_else(|| panic!("tool `{name}` missing from browser profile"))
        };

        let page_goto = by_name("page_goto")
            .annotations
            .as_ref()
            .expect("page_goto annotations");
        assert_eq!(page_goto.read_only_hint, Some(false));
        assert_eq!(page_goto.destructive_hint, Some(true));
        assert_eq!(page_goto.idempotent_hint, Some(false));
        assert_eq!(page_goto.open_world_hint, Some(true));

        let run_start = by_name("run_start")
            .annotations
            .as_ref()
            .expect("run_start annotations");
        assert_eq!(run_start.read_only_hint, Some(false));
        assert_eq!(run_start.destructive_hint, Some(false));
        assert_eq!(run_start.idempotent_hint, Some(true));
        assert_eq!(run_start.open_world_hint, Some(false));

        let page_read = by_name("page_read")
            .annotations
            .as_ref()
            .expect("page_read annotations");
        assert_eq!(page_read.read_only_hint, Some(true));
        assert_eq!(page_read.open_world_hint, Some(false));

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `story:11-226`
#[test]
fn deprecated_fixture_entry_sets_prefix_and_schema_flag() {
    use goodfetch_protocol::catalog::{Deprecation, Operation, OperationClass, ProtocolVersion};

    static DEPRECATED_OP: Operation = Operation {
        name: "page.open_legacy",
        description: "Navigates a page to a URL.",
        class: OperationClass::Effect,
        kind: goodfetch_protocol::catalog::OperationKind::RoundTrip,
        reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
        params: empty_schema,
        result: empty_schema,
        events: &[],
        cancellable: true,
        input: None,
        bound: None,
        stability: goodfetch_protocol::catalog::Stability::Stable,
        deprecated: Some(Deprecation {
            since: ProtocolVersion { major: 1, minor: 0 },
            replacement: Some("page.goto"),
            earliest_removal: ProtocolVersion { major: 2, minor: 0 },
            note: "Use page.goto instead.",
        }),
        arrived_in: ProtocolVersion { major: 0, minor: 1 },
    };

    test_runtime().block_on(async {
        let profile = ResolvedProfile::from_operations("fixture".to_owned(), vec![&DEPRECATED_OP]);
        let (client, _recorder, tasks) =
            start_in_memory_with_profile(Product::Collie, profile, None, hello_only_engine).await;

        let list = client.list_tools(None).await.expect("list_tools");
        assert_eq!(list.tools.len(), 1);
        let tool = &list.tools[0];
        assert_eq!(tool.name, "page_open_legacy");
        let desc = tool.description.as_deref().expect("description");
        assert!(
            desc.starts_with("Deprecated: use `page_goto`, removed in 2"),
            "unexpected deprecated description: {desc}"
        );
        assert_eq!(
            tool.input_schema.get("deprecated"),
            Some(&json!(true)),
            "deprecated fixture inputSchema must set deprecated: true"
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `story:11-185`, `story:11-232`
#[test]
fn per_profile_tools_list_bytes_and_named_workload_results_are_snapshots() {
    use crate::projection::tools_list_wire_bytes;

    let mut profile_sizes = Map::new();
    for (product_label, product) in [("collie", Product::Collie), ("foxhound", Product::Foxhound)] {
        let mut per_profile = Map::new();
        for &profile_name in ProfileName::for_product(product) {
            let resolved = ResolvedProfile::for_product(product, profile_name);
            let tools = resolved.list_tools();
            let bytes = tools_list_wire_bytes(&tools);
            per_profile.insert(
                profile_name.as_str().to_owned(),
                json!({
                    "tool_count": tools.len(),
                    "tools_list_bytes": bytes,
                }),
            );
        }
        profile_sizes.insert(product_label.to_owned(), Value::Object(per_profile));
    }

    insta::assert_snapshot!(
        "profile_tools_list_bytes",
        serde_json::to_string_pretty(&Value::Object(profile_sizes)).unwrap()
    );

    // Named workloads from issue #1360 exercised end-to-end through `McpServer`
    // over in-memory `rmcp` so `tool_result_wire_bytes` measures real MCP tool
    // call responses rather than isolated JSON literals.
    let workload_sizes = measure_named_mcp_workloads();

    insta::assert_snapshot!(
        "workload_tool_result_bytes",
        serde_json::to_string_pretty(&Value::Object(workload_sizes)).unwrap()
    );
}

static OP_ARIA_SNAPSHOT: goodfetch_protocol::catalog::Operation =
    goodfetch_protocol::catalog::Operation {
        name: "page.aria_snapshot",
        description: "Returns the page's ARIA snapshot.",
        class: goodfetch_protocol::catalog::OperationClass::Read,
        kind: goodfetch_protocol::catalog::OperationKind::Query,
        reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
        params: empty_schema,
        result: empty_schema,
        events: &[],
        cancellable: true,
        input: None,
        bound: None,
        stability: goodfetch_protocol::catalog::Stability::Stable,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
    };

static OP_SUCCESS_CHECK: goodfetch_protocol::catalog::Operation =
    goodfetch_protocol::catalog::Operation {
        name: "success_check.evaluate",
        description: "Evaluates success checks for a Run.",
        class: goodfetch_protocol::catalog::OperationClass::Read,
        kind: goodfetch_protocol::catalog::OperationKind::Query,
        reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
        params: empty_schema,
        result: empty_schema,
        events: &[],
        cancellable: true,
        input: None,
        bound: None,
        stability: goodfetch_protocol::catalog::Stability::Stable,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
    };

static OP_CODE_MODE: goodfetch_protocol::catalog::Operation =
    goodfetch_protocol::catalog::Operation {
        name: "code_mode.run",
        description: "Executes a sandboxed Code mode program.",
        class: goodfetch_protocol::catalog::OperationClass::Effect,
        kind: goodfetch_protocol::catalog::OperationKind::RoundTrip,
        reach: goodfetch_protocol::catalog::Reach::AllSurfaces,
        params: empty_schema,
        result: empty_schema,
        events: &[],
        cancellable: true,
        input: None,
        bound: None,
        stability: goodfetch_protocol::catalog::Stability::Stable,
        deprecated: None,
        arrived_in: goodfetch_protocol::catalog::ProtocolVersion { major: 0, minor: 1 },
    };

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end fixture executing all 6 named MCP workloads from issue #1360"
)]
fn measure_named_mcp_workloads() -> serde_json::Map<String, Value> {
    use crate::projection::tool_result_wire_bytes;
    use goodfetch_protocol::run::{Lifecycle, RunId, RunStarted, StartedAs};
    let run_started_payload = serde_json::to_value(RunStarted {
        run_id: RunId::parse("run-01j00000000000000000000001").unwrap(),
        started_as: StartedAs::New,
        lifecycle: Lifecycle::Running,
        needs: Product::Collie,
    })
    .unwrap();

    let mut ops = crate::profiles::profile_operations(Product::Collie, ProfileName::Browser);
    ops.push(&OP_ARIA_SNAPSHOT);
    ops.push(&OP_SUCCESS_CHECK);
    ops.push(&OP_CODE_MODE);
    let profile = ResolvedProfile::from_operations("workload-measure".to_owned(), ops);

    test_runtime().block_on(async {
        let run_started_for_engine = run_started_payload.clone();
        let (client, _recorder, tasks) = start_in_memory_with_profile(
            Product::Collie,
            profile,
            None,
            move |stream| async move {
                let (read, mut writer) = tokio::io::split(stream);
                let mut reader = BufReader::new(read);
                let mut line = String::new();
                let mut aria_calls: u32 = 0;
                while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                    let msg: Message = serde_json::from_str(line.trim()).unwrap();
                    line.clear();
                    if let Message::Request(req) = msg {
                        match req.method.as_str() {
                            "hello" => write_line(&mut writer, &hello_ok(&req.id)).await,
                            "events.subscribe" => {
                                write_line(
                                    &mut writer,
                                    &json!({"jsonrpc": "2.0", "id": req.id, "result": {}}),
                                )
                                .await;
                            }
                            "run.start" => {
                                write_line(
                                    &mut writer,
                                    &json!({"jsonrpc": "2.0", "id": req.id, "result": run_started_for_engine}),
                                )
                                .await;
                            }
                            "page.goto" => {
                                write_line(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req.id,
                                        "result": {
                                            "url": "https://shop.test/products/1",
                                            "status": 200,
                                            "title": "Product 1 — Shop"
                                        }
                                    }),
                                )
                                .await;
                            }
                            "page.aria_snapshot" => {
                                aria_calls += 1;
                                let result = if aria_calls == 1 {
                                    json!({
                                        "mode": "ai",
                                        "generation": 1,
                                        "incremental": false,
                                        "tree": "- main:\n  - heading \"Product 1\" [ref=e1]\n  - button \"Add to cart\" [ref=e2]"
                                    })
                                } else {
                                    json!({
                                        "mode": "ai",
                                        "generation": 2,
                                        "incremental": true,
                                        "diff": "@@ e2 @@\n- button \"Add to cart\" [ref=e2]\n+ button \"Added\" [ref=e2]"
                                    })
                                };
                                write_line(
                                    &mut writer,
                                    &json!({"jsonrpc": "2.0", "id": req.id, "result": result}),
                                )
                                .await;
                            }
                            "success_check.evaluate" => {
                                write_line(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req.id,
                                        "result": {
                                            "passed": true,
                                            "checks": [
                                                { "name": "cart_count", "passed": true, "observed": 1 }
                                            ]
                                        }
                                    }),
                                )
                                .await;
                            }
                            "code_mode.run" => {
                                write_line(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req.id,
                                        "result": {
                                            "ok": true,
                                            "value": { "title": "Product 1 — Shop", "price": 1999 },
                                            "logs": ["navigated to /products/1"]
                                        }
                                    }),
                                )
                                .await;
                            }
                            "page.formats" => {
                                write_line(
                                    &mut writer,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req.id,
                                        "result": {
                                            "mime_type": "image/png",
                                            "data": "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
                                            "resource_uri": "goodfetch://runs/run-01j00000000000000000000001/artifacts/shot-1.png",
                                            "width": 1280,
                                            "height": 720
                                        }
                                    }),
                                )
                                .await;
                            }
                            other => panic!("unexpected method `{other}`"),
                        }
                    }
                }
            },
        )
        .await;

        let calls: [(&str, &str, Value); 7] = [
            ("run_start", "run_start", json!({})),
            (
                "page_goto",
                "page_goto",
                json!({ "page": "page-1", "url": "https://shop.test/products/1" }),
            ),
            (
                "page_screenshot",
                "page_formats",
                json!({ "page": "page-1", "formats": ["screenshot"] }),
            ),
            (
                "aria_snapshot_ai_first",
                "page_aria_snapshot",
                json!({ "page": "page-1", "mode": "ai" }),
            ),
            (
                "aria_snapshot_ai_second",
                "page_aria_snapshot",
                json!({ "page": "page-1", "mode": "ai" }),
            ),
            (
                "success_check_evaluate",
                "success_check_evaluate",
                json!({ "run_id": "run-01j00000000000000000000001" }),
            ),
            (
                "code_mode_run",
                "code_mode_run",
                json!({ "program": "return { title: 'Product 1' };" }),
            ),
        ];

        let mut sizes = Map::new();
        for (label, tool_name, args) in calls {
            let result = client
                .call_tool(
                    CallToolRequestParams::new(tool_name)
                        .with_arguments(args.as_object().cloned().unwrap_or_default()),
                )
                .await
                .unwrap_or_else(|err| panic!("workload `{label}` failed: {err}"));
            sizes.insert(
                label.to_owned(),
                json!({
                    "wire_bytes": tool_result_wire_bytes(&result),
                    "is_error": result.is_error,
                    "content_blocks": result.content.len(),
                }),
            );
        }

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
        sizes
    })
}

/// Covers: `story:11-223`, `story:11-224`, `story:11-225`, `mcp-profile:browser`, `mcp-profile:agent`, `mcp-profile:run`, `mcp-profile:code`, `mcp-profile:full`
#[test]
fn every_profile_projection_is_a_snapshot_and_identical_in_foxhound() {
    use crate::projection::tools_list_wire_bytes;

    for profile_name in ProfileName::ALL {
        let collie = ResolvedProfile::for_product(Product::Collie, profile_name);
        let foxhound = ResolvedProfile::for_product(Product::Foxhound, profile_name);

        let collie_tools = collie.list_tools();
        let foxhound_tools = foxhound.list_tools();

        let collie_bytes = tools_list_wire_bytes(&collie_tools);
        let snapshot_value = json!({
            "profile": profile_name.as_str(),
            "tools_list_bytes": collie_bytes,
            "tools": collie_tools.iter().map(|tool| {
                let p = collie.get(tool.name.as_ref()).expect("listed tool exists");
                json!({
                    "name": tool.name,
                    "operation": p.operation,
                    "description": tool.description,
                    "annotations": tool.annotations,
                    "input_schema_keys": tool.input_schema.get("properties")
                        .and_then(Value::as_object)
                        .map(|m| m.keys().cloned().collect::<Vec<_>>())
                        .unwrap_or_default(),
                })
            }).collect::<Vec<_>>(),
        });
        insta::assert_snapshot!(
            format!("profile_{}", profile_name.as_str()),
            serde_json::to_string_pretty(&snapshot_value).unwrap()
        );

        match profile_name {
            ProfileName::Browser | ProfileName::Agent | ProfileName::Run | ProfileName::Code => {
                // Collie's profiles are byte-for-byte identical in Foxhound's server (ADRs 0090, 0095).
                assert_eq!(
                    serde_json::to_vec(&collie_tools).unwrap(),
                    serde_json::to_vec(&foxhound_tools).unwrap(),
                    "profile `{}` must be identical in Collie and Foxhound",
                    profile_name.as_str()
                );
            }
            ProfileName::Full => {
                // Foxhound's `full` contains every Collie `full` tool identically (ADR 0094).
                for tool in collie_tools.iter() {
                    let found = foxhound_tools
                        .iter()
                        .find(|t| t.name == tool.name)
                        .unwrap_or_else(|| {
                            panic!(
                                "Collie full tool `{}` missing from Foxhound full",
                                tool.name
                            )
                        });
                    assert_eq!(
                        serde_json::to_value(tool).unwrap(),
                        serde_json::to_value(found).unwrap(),
                        "Collie full tool `{}` must match identically in Foxhound full",
                        tool.name
                    );
                }
            }
            ProfileName::Crawl | ProfileName::Data => {
                unreachable!("ProfileName::ALL contains only Collie profiles");
            }
        }
    }

    // `code` profile offers zero per-operation tools (until #1375 adds code_mode_run)
    // and serves cleanly over rmcp in-memory.
    test_runtime().block_on(async {
        let (client, _recorder, tasks) = start_in_memory_with_profile(
            Product::Collie,
            ResolvedProfile::for_product(Product::Collie, ProfileName::Code),
            None,
            hello_only_engine,
        )
        .await;
        let list = client.list_tools(None).await.expect("list_tools");
        assert!(
            list.tools.is_empty(),
            "code profile must offer no per-operation tools, got: {:?}",
            list.tools
                .iter()
                .map(|t| t.name.as_ref())
                .collect::<Vec<_>>()
        );
        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// `effect.open` and `effect.close` are SDK-only (ADR 0106) and must never
/// appear on any MCP profile (including `code` mode).
/// Covers: `story:11-137`
#[test]
fn effect_open_and_close_never_appear_on_any_mcp_profile() {
    for product in [Product::Collie, Product::Foxhound] {
        for profile_name in ProfileName::ALL {
            let resolved = ResolvedProfile::for_product(product, profile_name);
            for tool in resolved.list_tools().iter() {
                let projected = resolved
                    .get(tool.name.as_ref())
                    .expect("listed tool exists");
                assert!(
                    projected.operation != "effect.open" && projected.operation != "effect.close",
                    "`{}` leaked into {:?} `{}` MCP profile",
                    projected.operation,
                    product,
                    profile_name.as_str()
                );
            }
        }
    }
}

/// Cookies and page Web Storage operations are SDK-only (ADR 0092; issue 1317)
/// and must never appear on any MCP profile (including Code mode), and
/// `is_mcp_eligible` refuses them even if marked `Reach::AllSurfaces`.
/// Covers: `story:11-100`
#[test]
fn cookies_and_storage_never_appear_on_any_mcp_profile_or_code_mode() {
    use goodfetch_protocol::catalog::{Operation, OperationClass, OperationKind, Reach, Stability};
    use goodfetch_protocol::mcp_projection::is_mcp_eligible;
    use goodfetch_protocol::page::storage::{
        PAGE_LOCAL_STORAGE, PAGE_SESSION_STORAGE, SESSION_ADD_COOKIES, SESSION_CLEAR_COOKIES,
        SESSION_COOKIES,
    };

    const SDK_STORAGE_OPS: [&str; 5] = [
        "session.cookies",
        "session.add_cookies",
        "session.clear_cookies",
        "page.local_storage",
        "page.session_storage",
    ];

    for op in [
        &SESSION_COOKIES,
        &SESSION_ADD_COOKIES,
        &SESSION_CLEAR_COOKIES,
        &PAGE_LOCAL_STORAGE,
        &PAGE_SESSION_STORAGE,
    ] {
        assert!(
            !is_mcp_eligible(op),
            "`{}` must not be MCP-eligible",
            op.name
        );
        let synthetic = Operation {
            name: op.name,
            description: op.description,
            class: OperationClass::Read,
            kind: OperationKind::RoundTrip,
            reach: Reach::AllSurfaces,
            params: op.params,
            result: op.result,
            events: &[],
            cancellable: false,
            input: None,
            bound: None,
            stability: Stability::Experimental,
            deprecated: None,
            arrived_in: op.arrived_in,
        };
        assert!(
            !is_mcp_eligible(&synthetic),
            "SDK_ONLY / KEPT_OFF_OPERATIONS guard must refuse `{}` even if marked AllSurfaces",
            op.name
        );
    }

    for product in [Product::Collie, Product::Foxhound] {
        for profile_name in ProfileName::ALL {
            let resolved = ResolvedProfile::for_product(product, profile_name);
            for tool in resolved.list_tools().iter() {
                let projected = resolved
                    .get(tool.name.as_ref())
                    .expect("listed tool exists");
                assert!(
                    !SDK_STORAGE_OPS.contains(&projected.operation),
                    "`{}` leaked into {:?} `{}` MCP profile",
                    projected.operation,
                    product,
                    profile_name.as_str()
                );
            }
        }
    }
}

/// Covers: `story:11-225`, `story:11-230`, `story:11-235`
#[test]
fn no_kept_off_or_foxhound_operation_appears_and_classes_match_catalog() {
    use std::collections::{BTreeMap, BTreeSet};

    use goodfetch_protocol::catalog::{Reach, SDK_ONLY};
    use goodfetch_protocol::entries::operations_of;

    use crate::profiles::KEPT_OFF_OPERATIONS;
    use crate::projection::{annotations_for, is_live_view_grant};

    let collie_ops: BTreeSet<&str> = operations_of(Product::Collie).map(|o| o.name).collect();
    let all_ops: BTreeMap<&str, _> = operations_of(Product::Foxhound)
        .map(|o| (o.name, o))
        .collect();

    for product in [Product::Collie, Product::Foxhound] {
        for profile_name in ProfileName::ALL {
            let resolved = ResolvedProfile::for_product(product, profile_name);
            for tool in resolved.list_tools().iter() {
                let projected = resolved
                    .get(tool.name.as_ref())
                    .expect("listed tool exists");
                let op = all_ops.get(projected.operation).unwrap_or_else(|| {
                    panic!("unknown catalog operation `{}`", projected.operation)
                });

                assert_eq!(
                    op.reach,
                    Reach::AllSurfaces,
                    "person-only or sdk-only `{}` leaked into `{}`",
                    op.name,
                    profile_name.as_str()
                );
                assert!(
                    !KEPT_OFF_OPERATIONS.contains(&op.name),
                    "kept-off `{}` leaked into `{}`",
                    op.name,
                    profile_name.as_str()
                );
                assert!(
                    !SDK_ONLY.contains(&op.name),
                    "SDK-only `{}` leaked into `{}`",
                    op.name,
                    profile_name.as_str()
                );
                assert!(
                    !is_live_view_grant(op.name),
                    "Live view grant `{}` leaked into `{}`",
                    op.name,
                    profile_name.as_str()
                );

                // No Foxhound-only entry on any Collie profile or on Foxhound's Collie profiles.
                if product == Product::Collie || profile_name != ProfileName::Full {
                    assert!(
                        collie_ops.contains(op.name),
                        "Foxhound-only `{}` leaked into {:?} `{}`",
                        op.name,
                        product,
                        profile_name.as_str()
                    );
                }

                // Granting parameter `accept_plugin_change` is stripped from `run_start` and `recipe_start`.
                if matches!(op.name, "run.start" | "recipe.start") {
                    let props = projected
                        .tool
                        .input_schema
                        .get("properties")
                        .and_then(Value::as_object);
                    assert!(
                        props.is_none_or(|m| !m.contains_key("accept_plugin_change")),
                        "`{}` must omit `accept_plugin_change` from inputSchema",
                        op.name
                    );
                }

                // Each surface's operations map to catalog operations of the same class.
                assert_eq!(
                    projected.class, op.class,
                    "class mismatch for `{}`",
                    op.name
                );
                assert_eq!(
                    projected.tool.annotations,
                    Some(annotations_for(op)),
                    "annotations mismatch for `{}`",
                    op.name
                );
            }
        }
    }
}

async fn read_text_resource(
    client: &rmcp::service::RunningService<RoleClient, RecordingClient>,
    uri: &str,
) -> (String, Option<String>) {
    let read = client
        .read_resource(rmcp::model::ReadResourceRequestParams::new(uri.to_owned()))
        .await
        .expect("read_resource");
    match &read.contents[0] {
        rmcp::model::ResourceContents::TextResourceContents {
            text, mime_type, ..
        } => (text.clone(), mime_type.clone()),
        other => panic!("expected text resource for `{uri}`, got {other:?}"),
    }
}

/// Covers: `story:11-234`
#[test]
fn resources_and_skills_served_over_mcp_with_verified_digests() {
    use rmcp::model::{GetSkillRequestParams, SkillResources};

    use crate::resources::{
        EmbeddedDoc, EmbeddedSkillFile, LLMS_TXT_URI, ResourceStore, SKILL_TREE_DIGEST_META_KEY,
        skill_tree_digest,
    };

    let skill_md = b"---\nname: goodfetch-collie\ndescription: \"Drive a real browser with goodfetch-collie.\"\n---\n# goodfetch-collie\n\nStart a Run.\n";
    let expected_tree_digest = skill_tree_digest([("SKILL.md", skill_md.as_slice())].into_iter());
    let store = ResourceStore::from_embedded(
        Product::Collie,
        "0.1.0",
        vec![EmbeddedDoc {
            page: "runs.md".to_owned(),
            title: "Runs".to_owned(),
            markdown: "# Runs\n\nEvery action runs inside a Run.\n".to_owned(),
        }],
        vec![EmbeddedSkillFile {
            path: "goodfetch-collie/SKILL.md".to_owned(),
            contents: skill_md.to_vec(),
        }],
    );

    test_runtime().block_on(async {
        let (client, _recorder, tasks) = start_in_memory_with_options(
            Product::Collie,
            ResolvedProfile::for_product(Product::Collie, ProfileName::Code),
            store,
            None,
            hello_only_engine,
        )
        .await;

        let tools = client.list_tools(None).await.expect("list_tools");
        assert_eq!(tools.tools.len(), 0);

        let resources = client.list_resources(None).await.expect("list_resources");
        assert!(
            resources
                .resources
                .iter()
                .any(|r| r.uri == LLMS_TXT_URI && r.mime_type.as_deref() == Some("text/markdown"))
        );
        assert!(resources.resources.iter().any(|r| {
            r.uri == "goodfetch://docs/runs.md" && r.mime_type.as_deref() == Some("text/markdown")
        }));

        let (llms_text, _) = read_text_resource(&client, LLMS_TXT_URI).await;
        assert!(llms_text.contains("0.1.0") && llms_text.contains("goodfetch://docs/runs.md"));

        let (runs_text, runs_mime) = read_text_resource(&client, "goodfetch://docs/runs.md").await;
        assert_eq!(runs_mime.as_deref(), Some("text/markdown"));
        assert!(runs_text.contains("Every action runs inside a Run."));

        let skills = client.list_skills(None).await.expect("list_skills");
        assert_eq!(skills.skills.len(), 1);
        let listed = &skills.skills[0];
        listed.validate().expect("SEP-2640 skill validation");
        assert_eq!(listed.name(), "goodfetch-collie");
        assert_eq!(
            listed
                .meta
                .as_ref()
                .and_then(|m| m.get(SKILL_TREE_DIGEST_META_KEY))
                .and_then(Value::as_str),
            Some(expected_tree_digest.as_str())
        );

        let fetched = client
            .get_skill(GetSkillRequestParams::new(listed.uri.clone()))
            .await
            .expect("get_skill");
        assert_eq!(fetched.skill, *listed);

        let SkillResources::Files(ref manifest_files) = fetched.skill.resources else {
            panic!("expected static file manifest with digests");
        };
        assert_ne!(manifest_files.len(), 0);
        for entry in manifest_files {
            assert!(entry.digest.starts_with("sha256:"));
            let (text, _) = read_text_resource(&client, &entry.uri).await;
            entry
                .verify(text.as_bytes())
                .expect("skill file bytes must match manifest digest");
        }

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[derive(Clone, Default)]
struct RecordingRefusals {
    reasons: Arc<Mutex<Vec<goodfetch_protocol::audit::RefusalReason>>>,
}

impl transports::HttpRefusalRecorder for RecordingRefusals {
    fn record(
        &self,
        reason: goodfetch_protocol::audit::RefusalReason,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        self.reasons.lock().unwrap().push(reason);
        Box::pin(std::future::ready(()))
    }
}

struct ScriptedSessionConnector {
    tasks: TaskTracker,
    next_session: Arc<std::sync::atomic::AtomicUsize>,
    per_session_limit: usize,
    hold_method: Option<&'static str>,
    held_tx: Option<mpsc::Sender<usize>>,
    cancelled_sessions: Arc<Mutex<Vec<usize>>>,
    cancel_notify: Arc<tokio::sync::Notify>,
    release_held: Arc<tokio::sync::Notify>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "test actor receives explicit synchronization handles for deterministic coordination"
)]
async fn run_scripted_session_actor(
    engine_stream: tokio::io::DuplexStream,
    session_num: usize,
    limit: usize,
    hold_method: Option<&'static str>,
    held_tx: Option<mpsc::Sender<usize>>,
    cancelled_sessions: Arc<Mutex<Vec<usize>>>,
    cancel_notify: Arc<tokio::sync::Notify>,
    release_held: Arc<tokio::sync::Notify>,
) {
    let (read_half, mut write_half) = tokio::io::split(engine_stream);
    let mut lines = BufReader::new(read_half).lines();

    let Message::Request(hello_req) = read_message(&mut lines).await else {
        return;
    };
    write_line(&mut write_half, &hello_ok(&hello_req.id)).await;

    let mut calls = 0usize;
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Message>(&line) else {
            continue;
        };
        match message {
            Message::Request(req) if req.method == "events.subscribe" => {}
            Message::Notification(notif) if notif.method == "$/cancel" => {
                cancelled_sessions.lock().unwrap().push(session_num);
                cancel_notify.notify_waiters();
            }
            Message::Request(req) if hold_method == Some(req.method.as_str()) => {
                if let Some(tx) = &held_tx {
                    let _ = tx.try_send(session_num);
                }
                let cancel_fut = async {
                    while let Ok(Some(next_line)) = lines.next_line().await {
                        if let Ok(Message::Notification(notif)) =
                            serde_json::from_str::<Message>(&next_line)
                            && notif.method == "$/cancel"
                        {
                            cancelled_sessions.lock().unwrap().push(session_num);
                            cancel_notify.notify_waiters();
                            return true;
                        }
                    }
                    false
                };
                tokio::select! {
                    biased;
                    cancelled = cancel_fut => {
                        if cancelled {
                            break;
                        }
                    }
                    () = release_held.notified() => {
                        write_line(
                            &mut write_half,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": req.id,
                                "result": {
                                    "run_id": format!("held-session-{session_num}"),
                                    "lifecycle": "finished"
                                }
                            }),
                        )
                        .await;
                    }
                }
            }
            Message::Request(req) => {
                calls += 1;
                let reply = if calls > limit {
                    json!({
                        "jsonrpc": "2.0",
                        "id": req.id,
                        "error": {
                            "code": -32000,
                            "message": "Per-connection limit reached",
                            "data": {
                                "code": "limit_exceeded",
                                "retryable": false,
                                "details": {
                                    "fix": "Raise the limit with `goodfetch-collie usage raise`."
                                }
                            }
                        }
                    })
                } else {
                    json!({
                        "jsonrpc": "2.0",
                        "id": req.id,
                        "result": {
                            "run_id": format!("run-session-{session_num}-call-{calls}")
                        }
                    })
                };
                write_line(&mut write_half, &reply).await;
            }
            _ => {}
        }
    }
}

impl crate::engine::EngineConnector for ScriptedSessionConnector {
    fn connect(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<EngineLink, crate::engine::EngineLinkError>>
                + Send
                + '_,
        >,
    > {
        let session_num = self
            .next_session
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let (client_stream, engine_stream) = tokio::io::duplex(DUPLEX_BUF_BYTES);

        self.tasks.spawn(run_scripted_session_actor(
            engine_stream,
            session_num,
            self.per_session_limit,
            self.hold_method,
            self.held_tx.clone(),
            Arc::clone(&self.cancelled_sessions),
            Arc::clone(&self.cancel_notify),
            Arc::clone(&self.release_held),
        ));

        Box::pin(async move {
            let (link, _) = EngineLink::connect(
                client_stream,
                EngineLinkConfig {
                    product: Product::Collie,
                    product_version: ProductVersion::parse("0.1.0").unwrap(),
                    token: None,
                    live_view_base_url: None,
                    redirect_dialer: None,
                    connect_timeout: None,
                },
            )
            .await?;
            Ok(link)
        })
    }
}

/// Covers: `story:11-220`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Streamable HTTP refusal matrix verifies missing, wrong, query-string tokens, foreign Host/Origin, and rmcp client access"
)]
fn streamable_http_refuses_missing_wrong_query_token_and_foreign_host_or_origin() {
    use goodfetch_protocol::audit::RefusalReason;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use secrecy::SecretString;
    use tokio_util::sync::CancellationToken;

    let rt = test_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let token = transports::new_launch_token().expect("OS random token");
        assert_eq!(token.len(), 64);

        let refusals = Arc::new(RecordingRefusals::default());
        let cancellation = CancellationToken::new();
        let connector = crate::engine::SharedEngineConnector::new(ScriptedSessionConnector {
            tasks: tasks.clone(),
            next_session: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            per_session_limit: 10,
            hold_method: None,
            held_tx: None,
            cancelled_sessions: Arc::new(Mutex::new(Vec::new())),
            cancel_notify: Arc::new(tokio::sync::Notify::new()),
            release_held: Arc::new(tokio::sync::Notify::new()),
        });
        let options = ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
            resources: crate::resources::ResourceStore::default(),
            continuation: None,
        };
        let bound = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: transports::DEFAULT_HTTP_BIND.parse().unwrap(),
                auth: transports::HttpAuth::LaunchToken(SecretString::from(token.clone())),
                tls: transports::HttpTls::Plain,
                refusals: Some(transports::SharedRefusalRecorder::new(RecordingRefusals {
                    reasons: Arc::clone(&refusals.reasons),
                })),
                cancellation: cancellation.clone(),
            },
            options,
            connector,
        )
        .await
        .expect("bind loopback MCP HTTP");
        assert!(bound.local_addr().ip().is_loopback());
        let url = bound.url().to_owned();
        assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp"));

        tasks.spawn(async move {
            let _ = bound.serve().await;
        });

        let http = test_http_client(&[]);
        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "http-refusal-test", "version": "1.0.0" }
            }
        });

        // 1. Missing token -> 401 + WWW-Authenticate: Bearer
        let resp = http
            .post(&url)
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        assert_eq!(resp.headers().get("www-authenticate").unwrap(), "Bearer");

        // 2. Wrong token -> 401
        let resp = http
            .post(&url)
            .header("Authorization", "Bearer deadbeef")
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // 3. Token in query string only -> 401
        let resp = http
            .post(format!("{url}?access_token={token}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // 4. Token in query string even with valid Authorization header -> 401
        let resp = http
            .post(format!("{url}?token={token}"))
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // 5. Foreign Host -> 403
        let resp = http
            .post(&url)
            .header("Host", "foreign.invalid")
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);

        // 6. Foreign Origin -> 403
        let resp = http
            .post(&url)
            .header("Origin", "https://foreign.invalid")
            .header("Authorization", format!("Bearer {token}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 403);

        let recorded = refusals.reasons.lock().unwrap().clone();
        assert_eq!(
            recorded,
            vec![
                RefusalReason::TokenMissing,
                RefusalReason::TokenWrong,
                RefusalReason::TokenMissing,
                RefusalReason::TokenWrong,
                RefusalReason::HostForeign,
                RefusalReason::OriginForeign,
            ]
        );

        // 7. Valid rmcp Streamable HTTP client connects, lists tools, and calls a tool.
        let transport = StreamableHttpClientTransport::with_client(
            http,
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
        );
        let client = ().serve(transport).await.expect("rmcp http initialized");
        let tools = client.list_all_tools().await.expect("list_all_tools");
        assert!(tools.iter().any(|t| t.name == "run_start"));
        let result = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("call run_start");
        assert_ne!(result.is_error, Some(true));
        assert_eq!(
            result.structured_content.as_ref().unwrap()["run_id"],
            "run-session-1-call-1"
        );

        let _ = client.cancel().await;
        cancellation.cancel();
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `story:11-231`
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies per-session Limit isolation and independent cancellation across two concurrent Streamable HTTP sessions"
)]
fn streamable_http_two_concurrent_sessions_keep_independent_limits_and_cancellation() {
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use secrecy::SecretString;
    use tokio_util::sync::CancellationToken;

    let rt = test_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let token = transports::new_launch_token().expect("OS random token");
        let cancellation = CancellationToken::new();
        let cancelled_sessions = Arc::new(Mutex::new(Vec::new()));
        let cancel_notify = Arc::new(tokio::sync::Notify::new());
        let (held_tx, mut held_rx) = mpsc::channel(4);
        let release_held = Arc::new(tokio::sync::Notify::new());
        let connector = crate::engine::SharedEngineConnector::new(ScriptedSessionConnector {
            tasks: tasks.clone(),
            next_session: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            per_session_limit: 1,
            hold_method: Some("run.finish"),
            held_tx: Some(held_tx),
            cancelled_sessions: Arc::clone(&cancelled_sessions),
            cancel_notify: Arc::clone(&cancel_notify),
            release_held: Arc::clone(&release_held),
        });
        let options = ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
            resources: crate::resources::ResourceStore::default(),
            continuation: None,
        };
        let bound = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: transports::DEFAULT_HTTP_BIND.parse().unwrap(),
                auth: transports::HttpAuth::LaunchToken(SecretString::from(token.clone())),
                tls: transports::HttpTls::Plain,
                refusals: None,
                cancellation: cancellation.clone(),
            },
            options,
            connector,
        )
        .await
        .expect("bind loopback MCP HTTP");
        let url = bound.url().to_owned();

        tasks.spawn(async move {
            let _ = bound.serve().await;
        });

        let client_a = ()
            .serve(StreamableHttpClientTransport::with_client(
                test_http_client(&[]),
                StreamableHttpClientTransportConfig::with_uri(url.clone())
                    .auth_header(token.clone()),
            ))
            .await
            .expect("client A initialized");

        let client_b = ()
            .serve(StreamableHttpClientTransport::with_client(
                test_http_client(&[]),
                StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
            ))
            .await
            .expect("client B initialized");

        // 1. Session A spends its allowance (1 call), then hits `limit_exceeded`.
        let a_ok = client_a
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("session A call 1");
        assert_ne!(a_ok.is_error, Some(true));
        let a_limit = client_a
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("session A call 2 returns isError");
        assert_eq!(a_limit.is_error, Some(true));
        assert_eq!(
            a_limit.structured_content.as_ref().unwrap()["code"],
            "limit_exceeded"
        );

        // 2. Session B keeps its own independent allowance: its first call succeeds,
        // and only its second call hits its own limit.
        let b_ok = client_b
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("session B call 1");
        assert_ne!(b_ok.is_error, Some(true));
        assert_ne!(
            a_ok.structured_content.as_ref().unwrap()["run_id"],
            b_ok.structured_content.as_ref().unwrap()["run_id"],
            "each session must use its own engine Connection"
        );
        let b_limit = client_b
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("session B call 2 returns isError");
        assert_eq!(b_limit.is_error, Some(true));
        assert_eq!(
            b_limit.structured_content.as_ref().unwrap()["code"],
            "limit_exceeded"
        );

        // 3. Independent cancellation: both sessions start a held `run_finish` call;
        // session A cancels via PeerRequestOptions timeout while session B completes.
        let mut args_a = Map::new();
        args_a.insert("run_id".to_owned(), Value::String("r-a".to_owned()));
        let mut args_b = Map::new();
        args_b.insert("run_id".to_owned(), Value::String("r-b".to_owned()));

        let peer_a = client_a.peer().clone();
        let peer_b = client_b.peer().clone();
        let handle_a = peer_a
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(
                    CallToolRequestParams::new("run_finish").with_arguments(args_a),
                )),
                PeerRequestOptions::no_options(),
            )
            .await
            .expect("send request A");
        let handle_b = peer_b
            .send_cancellable_request(
                ClientRequest::CallToolRequest(CallToolRequest::new(
                    CallToolRequestParams::new("run_finish").with_arguments(args_b),
                )),
                PeerRequestOptions::no_options(),
            )
            .await
            .expect("send request B");

        // Wait until both held calls reach their respective engine connections, then cancel A only.
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut arrived = std::collections::BTreeSet::new();
            while arrived.len() < 2 {
                let session = held_rx.recv().await.expect("held session channel open");
                arrived.insert(session);
            }
        })
        .await
        .expect("both held calls reached their engine connections");
        handle_a.cancel(None).await.expect("cancel request A");

        // Wait until $/cancel reaches session A's engine actor.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let notified = cancel_notify.notified();
                if !cancelled_sessions.lock().unwrap().is_empty() {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("session A's engine Connection must receive $/cancel");
        assert_eq!(
            cancelled_sessions.lock().unwrap().as_slice(),
            &[1],
            "only session A's engine Connection should receive $/cancel"
        );
        release_held.notify_waiters();

        let res_b = handle_b
            .await_response()
            .await
            .expect("session B call completes unaffected");
        let rmcp::model::ServerResult::CallToolResult(tool_b) = res_b else {
            panic!("expected CallToolResult");
        };
        assert_ne!(tool_b.is_error, Some(true));
        assert_eq!(
            tool_b.structured_content.as_ref().unwrap()["run_id"],
            "held-session-2"
        );

        let _ = client_a.cancel().await;
        let _ = client_b.cancel().await;
        cancellation.cancel();
        tasks.close();
        tasks.wait().await;
    });
}

#[expect(
    clippy::disallowed_methods,
    reason = "unit test builds a reqwest client with explicit ring rustls config"
)]
fn test_http_client(extra_roots: &[rustls::pki_types::CertificateDer<'static>]) -> reqwest::Client {
    let mut roots = rustls::RootCertStore::empty();
    for cert in extra_roots {
        roots.add(cert.clone()).unwrap();
    }
    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(crate::oauth::ring_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .no_proxy()
        .build()
        .unwrap()
}

/// Local OAuth 2.1 authorization server stub serving RFC 8414 metadata and a
/// JWKS with both Ed25519 (`EdDSA`) and P-256 (`ES256`) signing keys.
struct LocalAuthServerStub {
    issuer: String,
    ed_key: ed25519_dalek::SigningKey,
    ed_kid: String,
    ec_key: p256::ecdsa::SigningKey,
    ec_kid: String,
    cancellation: tokio_util::sync::CancellationToken,
}

impl LocalAuthServerStub {
    #[expect(
        clippy::disallowed_types,
        reason = "test authorization server stub opens a loopback TCP listener"
    )]
    async fn start(tasks: &TaskTracker) -> Self {
        use bytes::Bytes;
        use data_encoding::BASE64URL_NOPAD;
        use http::{Request, Response, StatusCode, header};
        use http_body_util::Full;
        use hyper::body::Incoming;
        use hyper_util::rt::TokioIo;
        use std::convert::Infallible;

        let ed_key = ed25519_dalek::SigningKey::from_bytes(&[0x42u8; 32]);
        let ed_x = BASE64URL_NOPAD.encode(ed_key.verifying_key().as_bytes());
        let ed_kid = "stub-ed25519-1".to_owned();

        let p256_key = p256::ecdsa::SigningKey::from_slice(&[0x24u8; 32]).unwrap();
        let p256_point = p256_key.verifying_key().to_sec1_point(false);
        let p256_x = BASE64URL_NOPAD.encode(p256_point.x().unwrap().as_slice());
        let p256_y = BASE64URL_NOPAD.encode(p256_point.y().unwrap().as_slice());
        let p256_kid = "stub-es256-1".to_owned();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let issuer = format!("http://{addr}");
        let metadata = Arc::new(
            serde_json::to_vec(&json!({
                "issuer": issuer,
                "jwks_uri": format!("{issuer}/jwks.json"),
            }))
            .unwrap(),
        );
        let jwks = Arc::new(
            serde_json::to_vec(&json!({
                "keys": [
                    { "kty": "OKP", "crv": "Ed25519", "kid": ed_kid, "use": "sig", "alg": "EdDSA", "x": ed_x },
                    { "kty": "EC", "crv": "P-256", "kid": p256_kid, "use": "sig", "alg": "ES256", "x": p256_x, "y": p256_y }
                ]
            }))
            .unwrap(),
        );
        let cancellation = tokio_util::sync::CancellationToken::new();
        let stop = cancellation.clone();
        let conn_tasks = tasks.clone();
        tasks.spawn(async move {
            loop {
                let accepted = tokio::select! {
                    () = stop.cancelled() => break,
                    res = listener.accept() => res,
                };
                let Ok((stream, _)) = accepted else { break };
                let (metadata, jwks) = (Arc::clone(&metadata), Arc::clone(&jwks));
                conn_tasks.spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(stream),
                            hyper::service::service_fn(move |req: Request<Incoming>| {
                                let (metadata, jwks) = (Arc::clone(&metadata), Arc::clone(&jwks));
                                async move {
                                    let (status, body) = match req.uri().path() {
                                        "/.well-known/oauth-authorization-server" => {
                                            (StatusCode::OK, (*metadata).clone())
                                        }
                                        "/jwks.json" => (StatusCode::OK, (*jwks).clone()),
                                        _ => (StatusCode::NOT_FOUND, b"{}".to_vec()),
                                    };
                                    let mut resp = Response::new(Full::new(Bytes::from(body)));
                                    *resp.status_mut() = status;
                                    resp.headers_mut().insert(
                                        header::CONTENT_TYPE,
                                        http::HeaderValue::from_static("application/json"),
                                    );
                                    Ok::<_, Infallible>(resp)
                                }
                            }),
                        )
                        .await;
                });
            }
        });

        Self {
            issuer,
            ed_key,
            ed_kid,
            ec_key: p256_key,
            ec_kid: p256_kid,
            cancellation,
        }
    }

    fn sign_eddsa(&self, claims: &Value) -> String {
        use data_encoding::BASE64URL_NOPAD;
        use ed25519_dalek::Signer as _;
        let header = json!({ "alg": "EdDSA", "typ": "JWT", "kid": self.ed_kid });
        let input = format!(
            "{}.{}",
            BASE64URL_NOPAD.encode(header.to_string().as_bytes()),
            BASE64URL_NOPAD.encode(claims.to_string().as_bytes())
        );
        let sig = self.ed_key.sign(input.as_bytes());
        format!("{input}.{}", BASE64URL_NOPAD.encode(&sig.to_bytes()))
    }

    fn sign_es256(&self, claims: &Value) -> String {
        use data_encoding::BASE64URL_NOPAD;
        use p256::ecdsa::signature::Signer as _;
        let header = json!({ "alg": "ES256", "typ": "JWT", "kid": self.ec_kid });
        let input = format!(
            "{}.{}",
            BASE64URL_NOPAD.encode(header.to_string().as_bytes()),
            BASE64URL_NOPAD.encode(claims.to_string().as_bytes())
        );
        let sig: p256::ecdsa::Signature = self.ec_key.sign(input.as_bytes());
        format!("{input}.{}", BASE64URL_NOPAD.encode(&sig.to_bytes()))
    }
}

struct RecordingEngineConnector {
    tasks: TaskTracker,
    recorded_wire: Arc<Mutex<Vec<String>>>,
}

impl crate::engine::EngineConnector for RecordingEngineConnector {
    fn connect(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = Result<crate::engine::EngineLink, crate::engine::EngineLinkError>,
                > + Send
                + '_,
        >,
    > {
        let tasks = self.tasks.clone();
        let recorded = Arc::clone(&self.recorded_wire);
        Box::pin(async move {
            let (client_io, engine_io) = tokio::io::duplex(64 * 1024);
            let (engine_read, mut engine_write) = tokio::io::split(engine_io);
            let (client_read, client_write) = tokio::io::split(client_io);

            tasks.spawn(async move {
                use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
                let mut lines = BufReader::new(engine_read).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    recorded.lock().unwrap().push(line.clone());
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                    let Some(id) = msg.get("id").cloned() else {
                        continue;
                    };
                    let reply = match method {
                        "hello" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "protocol_version": goodfetch_protocol::catalog::PROTOCOL_VERSION.to_string(),
                                "product": "collie",
                                "product_version": "0.1.0",
                                "engine_instance": "attached",
                                "max_calls_in_flight": 16,
                                "timeouts": []
                            }
                        }),
                        "run.start" => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "run_id": "run-oauth-verified" }
                        }),
                        other => json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32001,
                                "message": format!("unexpected method {other}"),
                                "data": {
                                    "code": "method_not_found",
                                    "group": "program",
                                    "retryable": false
                                }
                            }
                        }),
                    };
                    let mut out = serde_json::to_vec(&reply).unwrap();
                    out.push(b'\n');
                    if engine_write.write_all(&out).await.is_err() {
                        break;
                    }
                    let _ = engine_write.flush().await;
                }
            });

            let (link, _hello) = crate::engine::EngineLink::connect_split(
                client_read,
                client_write,
                crate::engine::EngineLinkConfig {
                    product: Product::Collie,
                    product_version: goodfetch_protocol::connection::ProductVersion::parse("0.1.0")
                        .unwrap(),
                    token: Some("internal-engine-only-token".to_owned()),
                    live_view_base_url: None,
                    redirect_dialer: None,
                    connect_timeout: None,
                },
            )
            .await?;
            Ok(link)
        })
    }
}

/// Covers: `story:11-221`, `setting:mcp.oauth.issuer`, `setting:mcp.oauth.audience`
#[test]
fn oauth_config_validates_issuer_and_audience_and_builds_rfc9728_metadata() {
    use crate::oauth::OAuthConfig;

    let bad_issuer = OAuthConfig::new("http://auth.example.com", "https://mcp.example.com/mcp")
        .expect_err("non-loopback HTTP issuer must be refused");
    assert_eq!(bad_issuer.key, "mcp.oauth.issuer");

    let empty_issuer = OAuthConfig::new("", "https://mcp.example.com/mcp").unwrap_err();
    assert_eq!(empty_issuer.key, "mcp.oauth.issuer");

    let fragment_aud = OAuthConfig::new(
        "https://auth.example.com",
        "https://mcp.example.com/mcp#frag",
    )
    .unwrap_err();
    assert_eq!(fragment_aud.key, "mcp.oauth.audience");

    let config = OAuthConfig::new("https://auth.example.com", "https://mcp.example.com/mcp")
        .expect("valid HTTPS OAuth config");
    let metadata = config.protected_resource_metadata();
    assert_eq!(metadata.resource, "https://mcp.example.com/mcp");
    assert_eq!(
        metadata.authorization_servers,
        vec!["https://auth.example.com"]
    );
    assert_eq!(metadata.bearer_methods_supported, vec!["header"]);
    assert_eq!(
        config.resource_metadata_url(),
        "https://mcp.example.com/.well-known/oauth-protected-resource/mcp"
    );
    assert!(config.matches_metadata_path("/.well-known/oauth-protected-resource"));
    assert!(config.matches_metadata_path("/.well-known/oauth-protected-resource/mcp"));
}

/// Covers: `story:11-221`, `setting:mcp.oauth.issuer`, `setting:mcp.oauth.audience`
#[test]
#[expect(
    clippy::disallowed_types,
    reason = "integration test opens one raw plain TCP socket to prove the TLS listener refuses plaintext with tls_required"
)]
#[expect(
    clippy::too_many_lines,
    reason = "verifies TLS enforcement, RFC 9728 metadata, issuer/audience/exp/missing/signature rejections, rmcp HTTPS client, and no token passthrough"
)]
fn remote_mcp_tls_and_oauth_enforces_metadata_audience_issuer_exp_and_no_passthrough() {
    use crate::oauth::{OAuthConfig, OAuthResourceServer};
    use goodfetch_protocol::audit::RefusalReason;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_util::sync::CancellationToken;

    let rt = test_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let stub = LocalAuthServerStub::start(&tasks).await;

        // Generate a self-signed TLS certificate for `localhost` / `127.0.0.1`.
        let key_pair = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .unwrap()
        .self_signed(&key_pair)
        .unwrap();
        let cert_der = cert.der().clone();
        let key_der = rustls::pki_types::PrivateKeyDer::Pkcs8(
            rustls::pki_types::PrivatePkcs8KeyDer::from(key_pair.serialize_der()),
        );
        let server_tls = rustls::ServerConfig::builder_with_provider(Arc::new(
            crate::oauth::ring_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)
        .unwrap();
        let tls_acceptor = transports::SharedTlsAcceptor::new(transports::StaticTlsAcceptor(
            tokio_rustls::TlsAcceptor::from(Arc::new(server_tls)),
        ));

        let fixed_now: u64 = 1_800_000_000;
        let audience = "https://mcp.remote.test/mcp";
        let oauth_config = OAuthConfig::new(&stub.issuer, audience).unwrap();
        let fetcher =
            crate::oauth::SharedOAuthMetadataFetcher::new(transports::HttpOAuthFetcher::new(&[]));
        let oauth = Arc::new(OAuthResourceServer::new(
            oauth_config,
            fetcher,
            crate::oauth::EpochSecondsClock::new(move || fixed_now),
        ));

        let refusals = Arc::new(RecordingRefusals::default());
        let recorded_wire = Arc::new(Mutex::new(Vec::new()));
        let connector = crate::engine::SharedEngineConnector::new(RecordingEngineConnector {
            tasks: tasks.clone(),
            recorded_wire: Arc::clone(&recorded_wire),
        });
        let options = ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
            resources: crate::resources::ResourceStore::default(),
            continuation: None,
        };
        let cancellation = CancellationToken::new();
        let bound = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: "0.0.0.0:0".parse().unwrap(),
                auth: transports::HttpAuth::OAuth(Arc::clone(&oauth)),
                tls: transports::HttpTls::Direct(tls_acceptor),
                refusals: Some(transports::SharedRefusalRecorder::new(RecordingRefusals {
                    reasons: Arc::clone(&refusals.reasons),
                })),
                cancellation: cancellation.clone(),
            },
            options,
            connector,
        )
        .await
        .expect("bind remote TLS + OAuth MCP server");
        let port = bound.local_addr().port();
        assert!(bound.url().starts_with("https://"));

        tasks.spawn(async move {
            let _ = bound.serve().await;
        });

        // 1. Plaintext HTTP attempt on the TLS listener is closed unanswered with `tls_required`.
        let mut plain = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        plain
            .write_all(b"GET /mcp HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut buf = [0u8; 16];
        match plain.read(&mut buf).await {
            Ok(0) => {}
            Err(err) if err.kind() == std::io::ErrorKind::ConnectionReset => {}
            other => panic!("TLS listener must close plaintext connection unanswered, got {other:?}"),
        }

        let https = test_http_client(&[cert_der]);
        let base = format!("https://localhost:{port}");
        let mcp_url = format!("{base}/mcp");

        // 2. RFC 9728 Protected Resource Metadata is served without auth and names issuer + audience.
        for path in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-protected-resource/mcp",
        ] {
            let resp = https.get(format!("{base}{path}")).send().await.unwrap();
            assert_eq!(resp.status(), 200, "metadata path {path}");
            let meta: Value = resp.json().await.unwrap();
            assert_eq!(meta["resource"], audience);
            assert_eq!(meta["authorization_servers"], json!([stub.issuer]));
            assert_eq!(meta["bearer_methods_supported"], json!(["header"]));
        }

        let init_body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-11-25",
                "capabilities": {},
                "clientInfo": { "name": "oauth-test", "version": "1.0.0" }
            }
        });

        // 3. Missing token -> 401 with RFC 9728 `resource_metadata` in WWW-Authenticate.
        let resp = https
            .post(&mcp_url)
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);
        let www_auth = resp
            .headers()
            .get("www-authenticate")
            .unwrap()
            .to_str()
            .unwrap();
        assert!(
            www_auth.contains("resource_metadata=\"https://mcp.remote.test/.well-known/oauth-protected-resource/mcp\""),
            "unexpected WWW-Authenticate: {www_auth}"
        );

        // 4. Token from another issuer -> 401.
        let wrong_iss = stub.sign_eddsa(&json!({
            "iss": "https://other-issuer.invalid",
            "aud": audience,
            "exp": fixed_now + 600,
            "sub": "user-1"
        }));
        let resp = https
            .post(&mcp_url)
            .header("Authorization", format!("Bearer {wrong_iss}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // 5. Token of another audience -> 401.
        let wrong_aud = stub.sign_eddsa(&json!({
            "iss": stub.issuer,
            "aud": "https://other-service.invalid/mcp",
            "exp": fixed_now + 600,
            "sub": "user-1"
        }));
        let resp = https
            .post(&mcp_url)
            .header("Authorization", format!("Bearer {wrong_aud}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // 6. Expired token -> 401.
        let expired = stub.sign_eddsa(&json!({
            "iss": stub.issuer,
            "aud": audience,
            "exp": fixed_now - 1,
            "sub": "user-1"
        }));
        let resp = https
            .post(&mcp_url)
            .header("Authorization", format!("Bearer {expired}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // 7. `alg: none` token -> 401.
        let alg_none = format!(
            "{}.{}.sig",
            data_encoding::BASE64URL_NOPAD.encode(b"{\"alg\":\"none\",\"typ\":\"JWT\"}"),
            data_encoding::BASE64URL_NOPAD.encode(
                json!({ "iss": stub.issuer, "aud": audience, "exp": fixed_now + 600 })
                    .to_string()
                    .as_bytes()
            )
        );
        let resp = https
            .post(&mcp_url)
            .header("Authorization", format!("Bearer {alg_none}"))
            .header("Accept", "application/json, text/event-stream")
            .json(&init_body)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401);

        // 8. Valid EdDSA token -> rmcp Streamable HTTP client succeeds over HTTPS.
        let valid_eddsa = stub.sign_eddsa(&json!({
            "iss": stub.issuer,
            "aud": audience,
            "exp": fixed_now + 600,
            "sub": "agent-client"
        }));
        let client_ed = ()
            .serve(StreamableHttpClientTransport::with_client(
                https.clone(),
                StreamableHttpClientTransportConfig::with_uri(mcp_url.clone())
                    .auth_header(valid_eddsa.clone()),
            ))
            .await
            .expect("rmcp HTTPS client with valid EdDSA token");
        let started = client_ed
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("run_start with EdDSA token");
        assert_ne!(started.is_error, Some(true));
        let _ = client_ed.cancel().await;

        // 9. Valid ES256 token with array `aud` -> rmcp HTTPS client succeeds.
        let valid_es256 = stub.sign_es256(&json!({
            "iss": stub.issuer,
            "aud": ["https://other.example.test", audience],
            "exp": fixed_now + 600,
            "sub": "agent-client-ec"
        }));
        let p256_client = ()
            .serve(StreamableHttpClientTransport::with_client(
                https,
                StreamableHttpClientTransportConfig::with_uri(mcp_url)
                    .auth_header(valid_es256.clone()),
            ))
            .await
            .expect("rmcp HTTPS client with valid ES256 token");
        let tools = p256_client.list_all_tools().await.expect("list_all_tools");
        assert!(tools.iter().any(|t| t.name == "run_start"));
        let _ = p256_client.cancel().await;

        // 10. Prove NO OAuth bearer token (or any segment of it) ever reached the engine.
        let wire_messages = recorded_wire.lock().unwrap().clone();
        assert!(
            wire_messages.iter().any(|line| line.contains("\"hello\"")),
            "engine must have received hello"
        );
        assert!(
            wire_messages.iter().any(|line| line.contains("\"run.start\"")),
            "engine must have received run.start"
        );
        for token in [&valid_eddsa, &valid_es256] {
            for segment in std::iter::once(token.as_str()).chain(token.split('.')) {
                assert!(
                    wire_messages.iter().all(|line| !line.contains(segment)),
                    "OAuth token segment leaked into engine wire message: {wire_messages:?}"
                );
            }
        }

        // Verify Audit refusals recorded TlsRequired + TokenMissing + TokenWrong.
        let reasons = refusals.reasons.lock().unwrap().clone();
        assert!(reasons.contains(&RefusalReason::TlsRequired));
        assert!(reasons.contains(&RefusalReason::TokenMissing));
        assert!(reasons.contains(&RefusalReason::TokenWrong));

        stub.cancellation.cancel();
        cancellation.cancel();
        tasks.close();
        tasks.wait().await;
    });
}

/// Regression test for S5: `EngineLinkConfig`'s `Debug` redacts `token`.
#[test]
fn engine_link_config_debug_redacts_token() {
    let secret = "gf_super_secret_daemon_token_canary_987654321";
    let config = EngineLinkConfig {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        token: Some(secret.to_owned()),
        live_view_base_url: Some("http://127.0.0.1:7601".to_owned()),
        redirect_dialer: None,
        connect_timeout: None,
    };
    let rendered = format!("{config:?}");
    assert!(
        !rendered.contains(secret),
        "EngineLinkConfig Debug leaked secret token: {rendered}"
    );
    assert!(
        rendered.contains("[redacted]"),
        "EngineLinkConfig Debug should show redaction marker: {rendered}"
    );
}

/// Regression test for S8: `connection_lost` maps to `ErrorGroup::Unavailable` (`-32006`),
/// not `InternalError` (`-32603`).
#[test]
fn dropped_engine_connection_returns_unavailable_connection_lost_code() {
    use goodfetch_protocol::catalog::ErrorGroup;

    let rt = test_runtime();
    rt.block_on(async {
        let (client, _recorder, tasks) = start_in_memory(None, |stream| async move {
            let (read, mut writer) = tokio::io::split(stream);
            let mut reader = BufReader::new(read);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                let msg: Message = serde_json::from_str(line.trim()).unwrap();
                line.clear();
                if let Message::Request(req) = msg {
                    match req.method.as_str() {
                        "hello" => write_line(&mut writer, &hello_ok(&req.id)).await,
                        "events.subscribe" => {
                            write_line(
                                &mut writer,
                                &json!({"jsonrpc": "2.0", "id": req.id, "result": {}}),
                            )
                            .await;
                        }
                        "run.start" => {
                            // Drop connection abruptly while call is in flight.
                            return;
                        }
                        _ => {}
                    }
                }
            }
        })
        .await;

        let result = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("tool error returns CallToolResult");
        assert_eq!(result.is_error, Some(true));
        let structured = result
            .structured_content
            .as_ref()
            .expect("structuredContent");
        assert_eq!(structured["code"], "connection_lost");
        assert_eq!(structured["group"], ErrorGroup::Unavailable.as_str());
        assert_eq!(structured["retryable"], true);

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Regression test for S3: `HttpOAuthFetcher` reads >32 KiB multi-chunk HTTP/1.1
/// responses without deadlocking `conn` against `into_body().collect()`.
#[test]
fn http_oauth_fetcher_reads_large_chunked_jwks_without_deadlock() {
    use crate::oauth::OAuthMetadataFetcher as _;

    let rt = test_runtime();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Build a ~40 KiB JSON JWKS payload split across multiple HTTP/1.1 chunks.
        let mut keys = Vec::new();
        for i in 0..80 {
            keys.push(json!({
                "kty": "OKP",
                "crv": "Ed25519",
                "kid": format!("large-key-{i:03}"),
                "x": "A".repeat(440),
            }));
        }
        let body = serde_json::to_vec(&json!({ "keys": keys })).unwrap();
        assert!(body.len() > 32 * 1024, "payload must exceed 32 KiB: {}", body.len());

        let tasks = TaskTracker::new();
        tasks.spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let header = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
            socket.write_all(header.as_bytes()).await.unwrap();
            for chunk in body.chunks(2048) {
                let prefix = format!("{:x}\r\n", chunk.len());
                socket.write_all(prefix.as_bytes()).await.unwrap();
                socket.write_all(chunk).await.unwrap();
                socket.write_all(b"\r\n").await.unwrap();
                socket.flush().await.unwrap();
            }
            socket.write_all(b"0\r\n\r\n").await.unwrap();
            socket.flush().await.unwrap();
        });

        let fetcher = transports::HttpOAuthFetcher::new(&[]);
        let jwks_doc = tokio::time::timeout(
            Duration::from_secs(5),
            fetcher.fetch_json(format!("http://{addr}/jwks.json")),
        )
        .await
        .expect("large chunked JWKS fetch must not deadlock")
        .expect("large chunked JWKS fetch must succeed");
        assert_eq!(jwks_doc["keys"].as_array().unwrap().len(), 80);
        tasks.close();
        tasks.wait().await;
    });
}

/// The public verifier should make one issuer request when overlapping
/// verifications hit either refresh boundary.
#[test]
fn oauth_shares_refreshes_at_the_unknown_key_cooldown_and_cache_expiry() {
    use crate::oauth::{
        EpochSecondsClock, OAuthConfig, OAuthMetadataFetcher, OAuthResourceServer,
        SharedOAuthMetadataFetcher, TokenRejection,
    };
    use data_encoding::BASE64URL_NOPAD;
    use ed25519_dalek::{Signer as _, SigningKey};
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    struct Counted {
        docs: StaticJwksFetcher,
        reads: Arc<AtomicUsize>,
    }

    impl OAuthMetadataFetcher for Counted {
        fn fetch_json(
            &self,
            url: String,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<Value, String>> + Send + '_>> {
            Box::pin(async move {
                if url.ends_with("/jwks.json") {
                    self.reads.fetch_add(1, Ordering::Relaxed);
                    tokio::task::yield_now().await;
                }
                self.docs.fetch_json(url).await
            })
        }
    }

    let issuer = "https://keys.issuer.test";
    let audience = "https://mcp.remote.test/mcp";
    let key = SigningKey::from_bytes(&[0x42; 32]);
    let sign = |kid: &str| {
        let header = json!({ "alg": "EdDSA", "kid": kid });
        let claims = json!({ "iss": issuer, "aud": audience, "exp": 2000 });
        let encode = |value: &Value| BASE64URL_NOPAD.encode(value.to_string().as_bytes());
        let signed = format!("{}.{}", encode(&header), encode(&claims));
        let signature = key.sign(signed.as_bytes());
        format!("{signed}.{}", BASE64URL_NOPAD.encode(&signature.to_bytes()))
    };
    let known = sign("current");
    let unknown = sign("rotated");
    let time = Arc::new(AtomicU64::new(1000));
    let clock = Arc::clone(&time);
    let reads = Arc::new(AtomicUsize::new(0));
    let fetcher = Counted {
        docs: StaticJwksFetcher {
            issuer: issuer.to_owned(),
            jwks: json!({"keys": [{
                "kty": "OKP", "crv": "Ed25519", "kid": "current",
                "x": BASE64URL_NOPAD.encode(key.verifying_key().as_bytes()),
            }]}),
        },
        reads: Arc::clone(&reads),
    };
    let server = OAuthResourceServer::new(
        OAuthConfig::new(issuer, audience).unwrap(),
        SharedOAuthMetadataFetcher::new(fetcher),
        EpochSecondsClock::new(move || clock.load(Ordering::Relaxed)),
    );
    test_runtime().block_on(async {
        server.verify_bearer(&known).await.unwrap();
        time.store(999, Ordering::Relaxed);
        assert_eq!(
            server.verify_bearer(&unknown).await,
            Err(TokenRejection::InvalidSignature)
        );
        time.store(1009, Ordering::Relaxed);
        assert_eq!(
            server.verify_bearer(&unknown).await,
            Err(TokenRejection::InvalidSignature)
        );
        assert_eq!(reads.load(Ordering::Relaxed), 1);

        time.store(1010, Ordering::Relaxed);
        let (first, second) = tokio::join!(
            server.verify_bearer(&unknown),
            server.verify_bearer(&unknown)
        );
        assert_eq!(first, Err(TokenRejection::InvalidSignature));
        assert_eq!(second, Err(TokenRejection::InvalidSignature));
        assert_eq!(reads.load(Ordering::Relaxed), 2);

        time.store(1309, Ordering::Relaxed);
        server.verify_bearer(&known).await.unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), 2);
        time.store(1310, Ordering::Relaxed);
        let (first, second) =
            tokio::join!(server.verify_bearer(&known), server.verify_bearer(&known));
        first.unwrap();
        second.unwrap();
        assert_eq!(reads.load(Ordering::Relaxed), 3);
    });
}

struct StaticJwksFetcher {
    issuer: String,
    jwks: Value,
}

impl crate::oauth::OAuthMetadataFetcher for StaticJwksFetcher {
    fn fetch_json(
        &self,
        url: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + '_>>
    {
        Box::pin(async move {
            if url.contains("jwks") {
                Ok(self.jwks.clone())
            } else {
                Ok(json!({
                    "issuer": self.issuer,
                    "jwks_uri": format!("{}/jwks.json", self.issuer),
                }))
            }
        })
    }
}

fn sign_rs256_jwt(pkcs1_b64: &str, kid: &str, claims: &Value) -> String {
    use data_encoding::{BASE64, BASE64URL_NOPAD};
    use rustls::SignatureScheme;
    use rustls::pki_types::PrivateKeyDer;

    let der = BASE64.decode(pkcs1_b64.as_bytes()).unwrap();
    let provider = crate::oauth::ring_provider();
    let key = provider
        .key_provider
        .load_private_key(PrivateKeyDer::Pkcs1(der.into()))
        .unwrap();
    let signer = key
        .choose_scheme(&[SignatureScheme::RSA_PKCS1_SHA256])
        .expect("RS256 signer");
    let header = BASE64URL_NOPAD.encode(
        serde_json::to_vec(&json!({ "alg": "RS256", "typ": "JWT", "kid": kid }))
            .unwrap()
            .as_slice(),
    );
    let payload = BASE64URL_NOPAD.encode(serde_json::to_vec(claims).unwrap().as_slice());
    let signing_input = format!("{header}.{payload}");
    let sig = signer.sign(signing_input.as_bytes()).unwrap();
    format!("{signing_input}.{}", BASE64URL_NOPAD.encode(&sig))
}

/// Coverage for S12: `verify_rs256` and `encode_rsa_public_key_der` with real
/// RSA-2048 keys (valid token, wrong signature, tampered payload, wrong key/kid).
#[test]
fn oauth_verifies_rs256_and_rejects_tampered_or_wrong_key() {
    use crate::oauth::{
        EpochSecondsClock, OAuthConfig, OAuthResourceServer, SharedOAuthMetadataFetcher,
        TokenRejection,
    };
    use data_encoding::BASE64URL_NOPAD;

    const RSA_K1_PKCS8_B64: &str = "MIIEowIBAAKCAQEAkre1N8y5cpV2303DY7heCvsRoTcSxMD1HXNljS7MD3LFV8l0UN24t/poMYLBo66iO77c/jgnN7LBSmi4F+nObG/lMQa5z4LdthPOpWnmSP18uHfNO9FhI0iis/5w4sMD5L+db1lu9NHJlxcD/MC25h4dQleRRaW6nKW5n3kYl/kTFXVTGj9g9UQBXqX2O3iPfApHT7hetoy0TUo/zeml3cw39qj4UnPjkZ1u3oL+R3hrj60m1v9Hg4anhmMvibSs67C6y0jJBrpjm70i3ckGMbLWFhrs+/+xrLQ738KMIvWcJ0ngG3gkxOM2/8nlxgap8qV5Rpkhjdurs6JOVFA9QwIDAQABAoIBAB7a2JcMDGIPEclDathxYQGxLFN5qA5NwB658nze/xYunlbobHhHML4sQLZM19lK9B5ZdNNXztOVWbYC0NhimMFQRORrFC+SR3svrjE2VLI78PtAYp52WZXYhDMTSv09Yve73mmY5s9AwULvmayRgMVjRub5UHlTsauY5LEnf+cRrn7r5tbUstidcvsS93JQMz1CIuf/Sw4LisGticSxkqa4luWperTcUBFec2Se8M/llka3Ff+FYEFsrjj1PqIO9EHoGz19HzXAxJUBk0vyxny8qrraFiT6/6r6b6cD/1641jWclGiUbTxnrhPIqsApraiw8fxfDVp1qwNMPAs8g00CgYEAyeIlolJu5olaN8bCBW5tBOq2BxnjByK61Mpo9+0Hzyy9gqcdmKL6qbCh69JXMCPjbTMUf5Yv1g1Id+soQ4+twnerEWCG9hZV5mxSPmU3hCUAYxeXGJ+W9UBixdmstOMbNVgmAZLEKMfIx0Cp7Cz1nLAcDieTIkQj36zPwpnKkfUCgYEAugvqykwZhK2RXOMNXGMkH5SjPCF45Z4xFqnaR35NWXVYkRFQSDqmdw8jowM2TQqeu4tecAVDdlnCrG6nCn0Tgzqvk5mJ/GrvzvZygvcAjjcsb7cqT5Tc7Ld3wj6FPf+N7ryWnIvAlySMHIZzQuxMnRB8iK0gD+JEow/Ma1OJN1cCgYB7KAalW3xkDu6GkC3UemTvVu/srRIeTEWFgmU+uc7FyBlkFuarMuGPmz1sS0j9CSe4eizLGKfeAQRwg3hwnrn1pGMrmqM6hK2qf/I8NisD5j6yNLXsQ48n1jtrTztYriLvC/NDinE4H4iQZRZECblb+ONkjyfnA4KO9TFZGdDF8QKBgQCWCghXD1pBEw05IO9kg5vdUCz40HHElHg4M9ESeTx+GdHMZG8fYRVgzTfLPkrrhNYQn8wQgV4vsyH5l99k6Qv0eD6ixV9vzvoJKd2d2v96sepHSit4NLCawzd00qD4KAHZ+ANqypYODm5kjtWjshfzTxlvzFcgGDWMX7BXGe5+TwKBgFCM83YaC9Z/Pif+2QGBFqiDPcIUS/rG/Fn6WF1Fvv9091MVSi83FO0pqSmHyNhbZf+IixvnQyjIiFs29r/0LniNDi4tk1kEjHoWfxlAT/Vv/u/zIxuJUcExTPcR4NxNhaHPwluev5ZglUHes18odjqmjiU68Sx25rzwNJy8xWkb";
    const RSA_K1_N: &str = "kre1N8y5cpV2303DY7heCvsRoTcSxMD1HXNljS7MD3LFV8l0UN24t_poMYLBo66iO77c_jgnN7LBSmi4F-nObG_lMQa5z4LdthPOpWnmSP18uHfNO9FhI0iis_5w4sMD5L-db1lu9NHJlxcD_MC25h4dQleRRaW6nKW5n3kYl_kTFXVTGj9g9UQBXqX2O3iPfApHT7hetoy0TUo_zeml3cw39qj4UnPjkZ1u3oL-R3hrj60m1v9Hg4anhmMvibSs67C6y0jJBrpjm70i3ckGMbLWFhrs-_-xrLQ738KMIvWcJ0ngG3gkxOM2_8nlxgap8qV5Rpkhjdurs6JOVFA9Qw";
    const RSA_K1_E: &str = "AQAB";
    const RSA_K2_PKCS8_B64: &str = "MIIEowIBAAKCAQEA1OBc45zsAF8uHgnpiY1oNyEpENMnzztC83CB+s7HVXLY+mRnqzbONbRBAs2ig7AXnzgGCekws0IclzNkwtM7Uu6PsC3ds2zemEe2mvdrvLRgfr/VBBV/acIEilhiQZiCjwhNBQ5mMUEy7xGLBGO7AyFH+YX1jHxnzndrsVh78qHCr1sKW/s1OohoFvvjdyVxLsUOe8D3FBtvEsOJdjajSKGQb/gqaR1mYEGJDbfFYXGRI+sZbj0x6PjXFiaMQzmFVgj9qbtrEG955P04ZY2XXFFhkcQ5L2/+mmGY2jIcl94f0RzRg6Dnz9CpeP799n68mWm2RC0gQBCvg0PjqETPfQIDAQABAoIBAAng6IaafVwuDoyPzrHWqU+nnwl8FwSXni2AWtPJ/TeSpw2Fk8b++dZFqV+pLcG5LftyRNt4Yg1rg7qjhKlC1qWsUugs1LUzF+hOqaNq2GnPIAw5uDeijMFaYs4NuG+NVX+wNazGpIjkGuo7sO0Q+Lh2NqoWZJTyn/mVkp6N+eCCOgJfJU9wPALhaxh9d+McuU+NQcwuJNP4fqbZsZg18im7eLp81gw2wmqcE6/nlbAcCYtv6/Qf2vNtYkwsmfRFw2zpX86OAHgYzLn31H3rVa7US6jRTwJTBDR4PnScB25IlGMEyTNCvcaCf3nWRy+DLhfazD0FZ9booGfvhkG8NrkCgYEA8R1OFbwQQvyrekw8i2njisw9gp45w5q+zx0igLVoyfE+dU4hNijqIM2L9eIOzo17+APsxR8R32zpiFHq4Y7D+HcObk4Z4ovtcPpVfy8hWDd5e394W5Cn8rRabotIffFYq+tqajoOQfd49OQhRF6kZ9O28nLTzlTCtAYGh8LGW9kCgYEA4gTE8uRZWOJuzsfmr3uU52SQpmg2fyjcyxzY04/fmYVgwJq7XMsFyOYF3/DG8a1IWePU4cNTuGXZ69V6AmJ+4IxVuaQqJhYsO3valxRN2b1/iTdF94kFElFw1VhSDr8Zi8C6p8MgtnLd10afz8qJvq8Fpjlg0sl9Y5aqqo7bvkUCgYEAzsNamrjTGR6jzhRiNwtu3S+X79LPpjWlOua5F7Z5TfNapC2DvXYIkGizhP99wxMBJAX5nHCwWvCCsyvMR/CtjPxLm7vN5sAntaJ2fsJjzcqEmqsNAzhhTXfrtLAsUhQM/iC6+K0gXOFjEF4xSPf/9ClR0Uc26tE0xjwEjZcxksECgYBjlOxdhCSll+Zwbv0BtjZuGQ3uc54HOq7FQul5lTtUPcLaOZJxmPXshQRznXdaBhoJmOszqUbayO1SDhWatWDneI1QpLb5Xu2QK8qspAKE/AwUHelS3ekBICbRqP9GhgYwX/MddUiVelipv/ErsTYtcJnRmhhB5wq69Sguy5Cf7QKBgGEtup9HaIETss8DObfRZtyCy9o8PAu8J68GccPzRP5jlHNEs6yJ6l9W4SIwIOaU7uaqL6vNRDNF6Q0AXPSAxoySQtYtt/IewiEVJvubllHO0P1DggJO3JcrE5HNwwkSN5PpCEaQ8vQeU1DoJq5wao9krzwT9+ZZ49e88FnEzP7N";
    let sign_rs256 = sign_rs256_jwt;

    let issuer = "https://rs256.issuer.test";
    let audience = "https://mcp.remote.test/mcp";
    let fixed_now: u64 = 1_800_000_000;
    let config = OAuthConfig::new(issuer, audience).unwrap();
    let fetcher = SharedOAuthMetadataFetcher::new(StaticJwksFetcher {
        issuer: issuer.to_owned(),
        jwks: json!({
            "keys": [{
                "kty": "RSA",
                "kid": "rsa-key-1",
                "alg": "RS256",
                "use": "sig",
                "n": RSA_K1_N,
                "e": RSA_K1_E,
            }]
        }),
    });
    let server =
        OAuthResourceServer::new(config, fetcher, EpochSecondsClock::new(move || fixed_now));

    let claims = json!({
        "iss": issuer,
        "aud": audience,
        "exp": fixed_now + 600,
        "sub": "rsa-user"
    });
    let valid_token = sign_rs256(RSA_K1_PKCS8_B64, "rsa-key-1", &claims);

    test_runtime().block_on(async {
        // 1. Valid RS256 token passes.
        let verified = server
            .verify_bearer(&valid_token)
            .await
            .expect("valid RS256 token must verify");
        assert_eq!(verified.subject.as_deref(), Some("rsa-user"));

        // 2. Tampered payload fails signature verification.
        let parts: Vec<&str> = valid_token.split('.').collect();
        let tampered_payload = BASE64URL_NOPAD.encode(
            serde_json::to_vec(&json!({
                "iss": issuer,
                "aud": audience,
                "exp": fixed_now + 600,
                "sub": "attacker"
            }))
            .unwrap()
            .as_slice(),
        );
        let tampered = format!("{}.{tampered_payload}.{}", parts[0], parts[2]);
        assert_eq!(
            server.verify_bearer(&tampered).await,
            Err(TokenRejection::InvalidSignature)
        );

        // 3. Corrupted signature fails.
        let mut sig_bytes = BASE64URL_NOPAD.decode(parts[2].as_bytes()).unwrap();
        sig_bytes[0] ^= 0xff;
        let wrong_sig = format!(
            "{}.{}.{}",
            parts[0],
            parts[1],
            BASE64URL_NOPAD.encode(&sig_bytes)
        );
        assert_eq!(
            server.verify_bearer(&wrong_sig).await,
            Err(TokenRejection::InvalidSignature)
        );

        // 4. Token signed by a different RSA key (same kid) fails.
        let wrong_key = sign_rs256(RSA_K2_PKCS8_B64, "rsa-key-1", &claims);
        assert_eq!(
            server.verify_bearer(&wrong_key).await,
            Err(TokenRejection::InvalidSignature)
        );

        // 5. Token with an unknown kid fails.
        let unknown_kid = sign_rs256(RSA_K1_PKCS8_B64, "unknown-kid", &claims);
        assert_eq!(
            server.verify_bearer(&unknown_kid).await,
            Err(TokenRejection::InvalidSignature)
        );
    });
}

/// Coverage for P14: `HttpTls::Upstream` / `trusts_proxy` / `Authorities::forwarded`
/// admits `X-Forwarded-Proto: https` + `X-Forwarded-Host` from a trusted proxy
/// and refuses untrusted peers or plain `X-Forwarded-Proto: http`.
#[test]
fn streamable_http_upstream_tls_honors_trusted_proxy_headers_and_refuses_untrusted() {
    use goodfetch_protocol::daemon::TrustedProxy;
    use secrecy::SecretString;
    use tokio_util::sync::CancellationToken;

    let rt = test_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let token = transports::new_launch_token().expect("OS random token");
        let cancellation = CancellationToken::new();
        let connector = crate::engine::SharedEngineConnector::new(ScriptedSessionConnector {
            tasks: tasks.clone(),
            next_session: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            per_session_limit: 5,
            hold_method: None,
            held_tx: None,
            cancelled_sessions: Arc::new(Mutex::new(Vec::new())),
            cancel_notify: Arc::new(tokio::sync::Notify::new()),
            release_held: Arc::new(tokio::sync::Notify::new()),
        });
        let options = ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
            resources: crate::resources::ResourceStore::default(),
            continuation: None,
        };

        // 1. Server trusting loopback (127.0.0.1/32) as its upstream TLS-terminating proxy.
        let trusted_proxy = TrustedProxy::parse("127.0.0.1/32").unwrap();
        let bound_trusted = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                auth: transports::HttpAuth::LaunchToken(SecretString::from(token.clone())),
                tls: transports::HttpTls::Upstream(vec![trusted_proxy]),
                refusals: None,
                cancellation: cancellation.clone(),
            },
            options.clone(),
            connector.clone(),
        )
        .await
        .expect("bind upstream TLS MCP server (trusted)");
        let trusted_url = bound_trusted.url().to_owned();
        tasks.spawn(async move {
            let _ = bound_trusted.serve().await;
        });

        // 2. Server trusting only 10.0.0.1/32 (so our 127.0.0.1 peer is NOT trusted).
        let other_proxy = TrustedProxy::parse("10.0.0.1/32").unwrap();
        let bound_untrusted = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: "127.0.0.1:0".parse().unwrap(),
                auth: transports::HttpAuth::LaunchToken(SecretString::from(token.clone())),
                tls: transports::HttpTls::Upstream(vec![other_proxy]),
                refusals: None,
                cancellation: cancellation.clone(),
            },
            options,
            connector,
        )
        .await
        .expect("bind upstream TLS MCP server (untrusted)");
        let untrusted_url = bound_untrusted.url().to_owned();
        tasks.spawn(async move {
            let _ = bound_untrusted.serve().await;
        });

        let _ = crate::oauth::ring_provider().install_default();
        let http = reqwest::Client::new();

        assert_eq!(
            post_forwarded_mcp_init(&http, &trusted_url, &token, "https").await,
            200,
            "trusted upstream proxy forwarded Host/Origin must be admitted"
        );
        assert_eq!(
            post_forwarded_mcp_init(&http, &trusted_url, &token, "http").await,
            403,
            "X-Forwarded-Proto: http must not admit forwarded Host"
        );
        assert_eq!(
            post_forwarded_mcp_init(&http, &untrusted_url, &token, "https").await,
            403,
            "untrusted peer must not have forwarded headers trusted"
        );

        cancellation.cancel();
        tasks.close();
        tasks.wait().await;
    });
}

async fn post_forwarded_mcp_init(
    http: &reqwest::Client,
    url: &str,
    token: &str,
    forwarded_proto: &str,
) -> reqwest::StatusCode {
    let init_body = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": { "name": "upstream-proxy-test", "version": "1.0.0" }
        }
    });
    http.post(url)
        .header("Host", "mcp.edge.example")
        .header("Origin", "https://mcp.edge.example")
        .header("X-Forwarded-Proto", forwarded_proto)
        .header("X-Forwarded-Host", "mcp.edge.example")
        .header("Authorization", format!("Bearer {token}"))
        .header("Accept", "application/json, text/event-stream")
        .json(&init_body)
        .send()
        .await
        .unwrap()
        .status()
}

/// Covers: `story:11-1134`, `mcp-profile:crawl`, `mcp-profile:data`
#[expect(
    clippy::too_many_lines,
    reason = "verifies snapshots, invariants, and per-profile membership across crawl, data, and full"
)]
#[test]
fn foxhound_profiles_projection_snapshots_and_invariants() {
    use std::collections::BTreeSet;

    use goodfetch_protocol::catalog::{Reach, SDK_ONLY};
    use goodfetch_protocol::entries::operations_of;

    use crate::profiles::{KEPT_OFF_OPERATIONS, OMITTED_HANDLER_PARAMS};
    use crate::projection::{
        MAX_DESCRIPTION_CHARS, MAX_TOOL_NAME_CHARS, is_live_view_grant, is_valid_tool_name,
        tools_list_wire_bytes, validate_operation,
    };

    // Collie never serves Foxhound-only profiles.
    assert_eq!(
        ResolvedProfile::for_product(Product::Collie, ProfileName::Crawl)
            .list_tools()
            .len(),
        0
    );
    assert_eq!(
        ResolvedProfile::for_product(Product::Collie, ProfileName::Data)
            .list_tools()
            .len(),
        0
    );
    assert_eq!(
        ProfileName::default_for(Product::Foxhound),
        ProfileName::Crawl
    );
    assert_eq!(
        ProfileName::default_for(Product::Collie),
        ProfileName::Browser
    );

    let all_ops: std::collections::BTreeMap<&str, _> = operations_of(Product::Foxhound)
        .map(|o| (o.name, o))
        .collect();

    for profile_name in [ProfileName::Crawl, ProfileName::Data, ProfileName::Full] {
        let resolved = ResolvedProfile::for_product(Product::Foxhound, profile_name);
        let tools = resolved.list_tools();
        let names: BTreeSet<&str> = tools.iter().map(|t| t.name.as_ref()).collect();

        for tool in tools.iter() {
            assert!(
                is_valid_tool_name(tool.name.as_ref()),
                "invalid MCP tool name `{}`",
                tool.name
            );
            assert!(tool.name.chars().count() <= MAX_TOOL_NAME_CHARS);
            let desc = tool.description.as_deref().unwrap_or_default();
            assert!(
                !desc.is_empty() && desc.chars().count() <= MAX_DESCRIPTION_CHARS,
                "invalid MCP description length for `{}`: {}",
                tool.name,
                desc.chars().count()
            );
            let projected = resolved.get(tool.name.as_ref()).expect("listed tool");
            let op = all_ops[projected.operation];
            validate_operation(op).expect("projected Foxhound op passes validate_operation");
            assert_eq!(op.reach, Reach::AllSurfaces);
            assert!(!KEPT_OFF_OPERATIONS.contains(&op.name));
            assert!(!SDK_ONLY.contains(&op.name));
            assert!(!is_live_view_grant(op.name));
        }

        // Kept-off Foxhound entries never appear on any profile.
        for forbidden in [
            "run_erase",
            "dataset_erase",
            "run_add_seeds",
            "export_save_as",
            "export_stream",
            "static_export_save_as",
            "crawl_serve",
            "crawl_request_push",
            "plugin_add",
            "usage_raise",
            "page_lend",
            "session_grant_live_view",
            "session_revoke_live_view",
        ] {
            assert!(
                !names.contains(forbidden),
                "forbidden `{forbidden}` appeared in Foxhound `{}`",
                profile_name.as_str()
            );
        }

        let snapshot_value = json!({
            "product": "foxhound",
            "profile": profile_name.as_str(),
            "tools_list_bytes": tools_list_wire_bytes(&tools),
            "tools": tools.iter().map(|tool| {
                let p = resolved.get(tool.name.as_ref()).expect("listed tool exists");
                json!({
                    "name": tool.name,
                    "operation": p.operation,
                    "annotations": tool.annotations,
                    "input_schema_keys": tool.input_schema.get("properties")
                        .and_then(Value::as_object)
                        .map(|m| m.keys().cloned().collect::<Vec<_>>())
                        .unwrap_or_default(),
                })
            }).collect::<Vec<_>>(),
        });
        insta::assert_snapshot!(
            format!("foxhound_profile_{}", profile_name.as_str()),
            serde_json::to_string_pretty(&snapshot_value).unwrap()
        );
    }

    // Specific membership assertions for `crawl`, `data`, and `full`.
    let crawl = ResolvedProfile::for_product(Product::Foxhound, ProfileName::Crawl);
    for expected in [
        "crawl_start",
        "run_outcomes",
        "run_failed_requests",
        "run_retry_failed",
        "run_records",
        "run_rejected_records",
        "run_export",
        "run_add_seed",
        "run_report",
        "page_goto",
    ] {
        assert!(
            crawl.get(expected).is_some(),
            "`crawl` missing `{expected}`"
        );
    }
    let crawl_start_props = crawl
        .get("crawl_start")
        .unwrap()
        .tool
        .input_schema
        .get("properties")
        .and_then(Value::as_object)
        .unwrap();
    for &(_, omitted) in OMITTED_HANDLER_PARAMS {
        assert!(
            !crawl_start_props.contains_key(omitted),
            "crawl_start inputSchema must omit handler param `{omitted}`"
        );
    }

    let data = ResolvedProfile::for_product(Product::Foxhound, ProfileName::Data);
    for expected in [
        "run_records",
        "run_rejected_records",
        "run_export",
        "dataset_query",
        "run_list",
        "run_report",
        "dataset_list",
    ] {
        assert!(data.get(expected).is_some(), "`data` missing `{expected}`");
    }
    for absent in [
        "crawl_start",
        "page_goto",
        "sink_deliver",
        "run_retry_failed",
    ] {
        assert!(
            data.get(absent).is_none(),
            "`data` must not include `{absent}`"
        );
    }

    let full = ResolvedProfile::for_product(Product::Foxhound, ProfileName::Full);
    for expected in ["sink_list", "sink_probe", "sink_deliver", "dataset_query"] {
        assert!(full.get(expected).is_some(), "`full` missing `{expected}`");
    }
}

/// Covers: `story:11-1134`, `mcp-profile:crawl`, `mcp-profile:data`
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end in-memory fake engine test snapshotting crawl_start, run_records, run_outcomes, and dataset_query"
)]
#[test]
fn foxhound_crawl_start_records_outcomes_and_dataset_query_results_snapshot() {
    use crate::projection::tool_result_wire_bytes;

    let sizes = test_runtime().block_on(async {
        let (client, _recorder, tasks) = start_in_memory_with_profile(
            Product::Foxhound,
            ResolvedProfile::for_product(Product::Foxhound, ProfileName::Full),
            None,
            |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                let Message::Request(hello) = read_message(&mut lines).await else {
                    panic!("expected hello");
                };
                assert_eq!(hello.params.as_ref().unwrap()["needs"], "foxhound");
                write_line(
                    &mut w,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": hello.id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.1.0",
                            "engine_instance": "01testfoxhoundengine00000"
                        }
                    }),
                )
                .await;

                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let msg: Message = serde_json::from_str(&line).unwrap();
                    let Message::Request(req) = msg else {
                        continue;
                    };
                    match req.method.as_str() {
                        "events.subscribe" => {}
                        "crawl.start" => {
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req.id,
                                    "result": {
                                        "run_id": "run_crawl_01",
                                        "resumed": false,
                                        "reusing_recording": false
                                    }
                                }),
                            )
                            .await;
                        }
                        "run.records" => {
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "$/record",
                                    "params": {
                                        "id": req.id,
                                        "record": {
                                            "number": 1,
                                            "value": { "url": "https://shop.test/p/1", "title": "Widget" },
                                            "request_id": "req_1",
                                            "url": "https://shop.test/p/1",
                                            "committed_at": "2026-11-29T00:00:00Z",
                                            "provenance": { "request_id": "req_1" }
                                        }
                                    }
                                }),
                            )
                            .await;
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req.id,
                                    "result": { "count": 1, "last": 1 }
                                }),
                            )
                            .await;
                        }
                        "run.outcomes" => {
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req.id,
                                    "result": {
                                        "items": [
                                            {
                                                "request_id": "req_1",
                                                "url": "https://shop.test/p/1",
                                                "label": "page",
                                                "outcome": "succeeded",
                                                "attempts": 1
                                            }
                                        ],
                                        "total": 1
                                    }
                                }),
                            )
                            .await;
                        }
                        "dataset.query" => {
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req.id,
                                    "result": {
                                        "columns": [
                                            { "name": "title", "type": "VARCHAR" }
                                        ],
                                        "rows": [["Widget"]],
                                        "total": 1
                                    }
                                }),
                            )
                            .await;
                        }
                        other => panic!("unexpected engine method `{other}`"),
                    }
                }
            },
        )
        .await;

        let info = client.peer_info().expect("server info");
        assert_eq!(
            info.server_info.as_ref().expect("server_info").name,
            "goodfetch-foxhound"
        );

        let mut results = Map::new();
        let calls: &[(&str, Value)] = &[
            (
                "crawl_start",
                json!({
                    "seeds": [{ "url": "https://shop.test/p/1", "label": "page" }],
                    "extraction": { "formats": ["markdown"] }
                }),
            ),
            (
                "run_records",
                json!({ "run_id": "run_crawl_01", "dataset": "pages" }),
            ),
            ("run_outcomes", json!({ "run_id": "run_crawl_01" })),
            (
                "dataset_query",
                json!({
                    "sql": "SELECT value->>'title' AS title FROM records('run_crawl_01')",
                    "runs": ["run_crawl_01"]
                }),
            ),
        ];

        for (tool_name, args) in calls {
            let result = client
                .call_tool(
                    CallToolRequestParams::new(*tool_name)
                        .with_arguments(args.as_object().cloned().unwrap_or_default()),
                )
                .await
                .unwrap_or_else(|err| panic!("tool `{tool_name}` failed: {err}"));
            assert_ne!(result.is_error, Some(true), "tool `{tool_name}` errored: {result:?}");
            results.insert(
                (*tool_name).to_owned(),
                json!({
                    "wire_bytes": tool_result_wire_bytes(&result),
                    "structured": result.structured_content,
                }),
            );
        }

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
        results
    });

    insta::assert_snapshot!(
        "foxhound_workload_tool_result_bytes",
        serde_json::to_string_pretty(&sizes).unwrap()
    );
}

/// Covers: `story:11-1134`, `mcp-profile:crawl`
#[test]
fn crawl_start_rejects_handler_bearing_inputs_without_reaching_engine() {
    test_runtime().block_on(async {
        let engine_calls = Arc::new(Mutex::new(0usize));
        let engine_calls_clone = Arc::clone(&engine_calls);

        let (client, _recorder, tasks) = start_in_memory_with_profile(
            Product::Foxhound,
            ResolvedProfile::for_product(Product::Foxhound, ProfileName::Crawl),
            None,
            move |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                let Message::Request(hello) = read_message(&mut lines).await else {
                    panic!("expected hello");
                };
                write_line(
                    &mut w,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": hello.id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.1.0",
                            "engine_instance": "01testfoxhoundengine00000"
                        }
                    }),
                )
                .await;
                while let Some(line) = lines.next_line().await.unwrap() {
                    if let Ok(Message::Request(req)) = serde_json::from_str::<Message>(&line)
                        && req.method == "crawl.start"
                    {
                        *engine_calls_clone.lock().unwrap() += 1;
                    }
                }
            },
        )
        .await;

        let bad_inputs = [
            json!({
                "seeds": [{ "url": "https://shop.test/", "label": "page" }],
                "extraction": { "formats": ["markdown"] },
                "hooks": [{ "stage": "before_request", "name": "my-hook" }]
            }),
            json!({
                "seeds": [{ "url": "https://shop.test/", "label": "item" }],
                "labels": { "item": {} }
            }),
            json!({
                "seeds": [{ "url": "https://shop.test/", "label": "page" }]
            }),
        ];

        for args in bad_inputs {
            let result = client
                .call_tool(
                    CallToolRequestParams::new("crawl_start")
                        .with_arguments(args.as_object().cloned().unwrap()),
                )
                .await
                .expect("call_tool returns isError result");
            assert_eq!(result.is_error, Some(true), "expected refusal for {args}");
            assert_eq!(
                result.structured_content.as_ref().unwrap()["code"],
                "invalid_params"
            );
        }

        assert_eq!(
            *engine_calls.lock().unwrap(),
            0,
            "handler-bearing crawl_start inputs must never reach the engine"
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `story:11-1134`, `mcp-profile:crawl`, `mcp-profile:data`
#[expect(
    clippy::too_many_lines,
    reason = "verifies under-cap resource_link, export.stream read_resource, and over-cap omission"
)]
#[test]
fn run_export_returns_resource_link_under_cap_and_reads_via_export_stream() {
    use crate::server::EXPORT_RESOURCE_MAX_BYTES;

    let payload_bytes = b"[{\"title\":\"Widget\"}]\n".to_vec();
    let payload_b64 = data_encoding::BASE64.encode(&payload_bytes);
    let payload_len = payload_bytes.len() as u64;

    test_runtime().block_on(async {
        let (client, _recorder, tasks) = start_in_memory_with_profile(
            Product::Foxhound,
            ResolvedProfile::for_product(Product::Foxhound, ProfileName::Data),
            None,
            move |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                let Message::Request(hello) = read_message(&mut lines).await else {
                    panic!("expected hello");
                };
                write_line(
                    &mut w,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": hello.id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.1.0",
                            "engine_instance": "01testfoxhoundengine00000"
                        }
                    }),
                )
                .await;

                while let Some(line) = lines.next_line().await.unwrap() {
                    let Ok(Message::Request(req)) = serde_json::from_str::<Message>(&line) else {
                        continue;
                    };
                    match req.method.as_str() {
                        "events.subscribe" => {}
                        "run.export" => {
                            let dataset = req.params.as_ref().unwrap()["dataset"].as_str().unwrap();
                            let (export_id, size) = if dataset == "huge" {
                                ("run_1.export-1-bbbb", EXPORT_RESOURCE_MAX_BYTES + 1)
                            } else {
                                ("run_1.export-1-aaaa", payload_len)
                            };
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req.id,
                                    "result": {
                                        "export_id": export_id,
                                        "format": "json",
                                        "compression": "none",
                                        "records": 1,
                                        "last_number": 1,
                                        "size": size,
                                        "sha256": "0".repeat(64),
                                        "run_epoch": 1
                                    }
                                }),
                            )
                            .await;
                        }
                        "export.stream" => {
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "method": "$/chunk",
                                    "params": {
                                        "id": req.id,
                                        "offset": 0,
                                        "data": payload_b64
                                    }
                                }),
                            )
                            .await;
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req.id,
                                    "result": {
                                        "size": payload_len,
                                        "sha256": "0".repeat(64),
                                        "run_epoch": 1
                                    }
                                }),
                            )
                            .await;
                        }
                        other => panic!("unexpected method `{other}`"),
                    }
                }
            },
        )
        .await;

        // 1. Under size cap: returns Export descriptor + resource_link readable via resources/read.
        let small = client
            .call_tool(
                CallToolRequestParams::new("run_export").with_arguments(
                    json!({ "run_id": "run_1", "dataset": "pages", "format": "json" })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .expect("small run_export");
        assert_ne!(small.is_error, Some(true));
        let link = small
            .content
            .iter()
            .find_map(ContentBlock::as_resource_link)
            .expect("under-cap run_export includes a resource_link");
        assert_eq!(link.uri, "goodfetch://exports/run_1.export-1-aaaa");
        assert_eq!(link.mime_type.as_deref(), Some("application/json"));

        let (read_text, read_mime) = read_text_resource(&client, &link.uri).await;
        assert_eq!(read_mime.as_deref(), Some("application/json"));
        assert_eq!(read_text, "[{\"title\":\"Widget\"}]\n");

        // 2. Over size cap: returns Export descriptor without a resource_link.
        let huge = client
            .call_tool(
                CallToolRequestParams::new("run_export").with_arguments(
                    json!({ "run_id": "run_1", "dataset": "huge", "format": "json" })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .expect("huge run_export");
        assert_ne!(huge.is_error, Some(true));
        assert!(
            huge.content
                .iter()
                .all(|block| block.as_resource_link().is_none()),
            "over-cap run_export must omit resource_link"
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// Covers: `story:11-1134`, `mcp-profile:crawl`, `mcp-profile:data`
#[expect(
    clippy::too_many_lines,
    reason = "verifies --code-mode tool registration, profile-trimmed declarations, and engine dispatch"
)]
#[test]
fn code_mode_flag_adds_code_mode_run_and_trims_declarations_to_profile() {
    use crate::profiles::{CODE_MODE_TOOL_NAME, code_mode_declarations};
    use crate::resources::{CODE_MODE_DECLARATIONS_URI, ResourceStore};

    let data_profile = ResolvedProfile::for_product(Product::Foxhound, ProfileName::Data)
        .with_code_mode(Product::Foxhound, ProfileName::Data);
    assert!(data_profile.get(CODE_MODE_TOOL_NAME).is_some());

    let mut store = ResourceStore::default();
    store.insert_code_mode_declarations(code_mode_declarations(
        Product::Foxhound,
        ProfileName::Data,
    ));

    test_runtime().block_on(async {
        let (client, _recorder, tasks) = start_in_memory_with_options(
            Product::Foxhound,
            data_profile,
            store,
            None,
            |engine_io| async move {
                let (r, mut w) = tokio::io::split(engine_io);
                let mut lines = BufReader::new(r).lines();
                let Message::Request(hello) = read_message(&mut lines).await else {
                    panic!("expected hello");
                };
                write_line(
                    &mut w,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": hello.id,
                        "result": {
                            "protocol_version": "0.1",
                            "product": "foxhound",
                            "product_version": "0.1.0",
                            "engine_instance": "01testfoxhoundengine00000"
                        }
                    }),
                )
                .await;
                let req = read_tool_request(&mut lines).await;
                assert_eq!(req.method, "code_mode.run");
                let allowed = req.params.as_ref().unwrap()["allowed_operations"]
                    .as_array()
                    .expect("allowed_operations array");
                assert!(allowed.iter().any(|v| v == "dataset.query"));
                assert!(allowed.iter().any(|v| v == "run.records"));
                assert!(!allowed.iter().any(|v| v == "crawl.start"));
                assert!(!allowed.iter().any(|v| v == "sink.deliver"));
                assert!(!allowed.iter().any(|v| v == "run.erase"));
                write_line(
                    &mut w,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": req.id,
                        "result": { "result": { "rows": 1 }, "console": [], "calls": 1 }
                    }),
                )
                .await;
            },
        )
        .await;

        let tools = client.list_tools(None).await.expect("list_tools");
        assert!(tools.tools.iter().any(|t| t.name == CODE_MODE_TOOL_NAME));

        let (decls, mime) = read_text_resource(&client, CODE_MODE_DECLARATIONS_URI).await;
        assert_eq!(mime.as_deref(), Some("text/typescript"));
        assert!(
            decls.contains("dataset.query"),
            "missing dataset.query in {decls}"
        );
        assert!(
            decls.contains("run.records"),
            "missing run.records in {decls}"
        );
        assert!(
            !decls.contains("crawl.start"),
            "data decls leaked crawl.start"
        );
        assert!(
            !decls.contains("sink.deliver"),
            "data decls leaked sink.deliver"
        );
        assert!(!decls.contains("page.lend"), "decls leaked page.lend");
        assert!(
            !decls.contains("session.grant_live_view"),
            "decls leaked session.grant_live_view"
        );
        assert!(
            !decls.contains("session.revoke_live_view"),
            "decls leaked session.revoke_live_view"
        );
        assert!(!decls.contains("run.erase"), "decls leaked run.erase");
        assert!(
            !decls.contains("run.add_seeds"),
            "decls leaked run.add_seeds"
        );

        let ran = client
            .call_tool(
                CallToolRequestParams::new(CODE_MODE_TOOL_NAME).with_arguments(
                    json!({ "run_id": "run_1", "program": "return { rows: 1 };" })
                        .as_object()
                        .cloned()
                        .unwrap(),
                ),
            )
            .await
            .expect("code_mode_run");
        assert_ne!(ran.is_error, Some(true));

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });

    // `code` profile declarations expose all eligible Foxhound operations (`full`)
    // and never any kept-off or granting entry, spelling every member with ADR 0099's `naming::camel`.
    let code_decls = code_mode_declarations(Product::Foxhound, ProfileName::Code);
    assert!(code_decls.contains("crawl.start"));
    assert!(code_decls.contains("dataset.query"));
    assert!(code_decls.contains("sink.deliver"));
    for op in goodfetch_protocol::mcp_projection::code_mode_operations(
        Product::Foxhound,
        ProfileName::Code,
    ) {
        let member = op.name.split_once('.').map_or(op.name, |(_, m)| m);
        let expected = format!(
            "{}(params?: Record<string, unknown>)",
            goodfetch_protocol::naming::camel(member)
        );
        assert!(
            code_decls.contains(&expected),
            "missing ADR 0099 camel member `{expected}` for `{}`",
            op.name
        );
    }
    assert!(!code_decls.contains("run.erase"));
    assert!(!code_decls.contains("run.add_seeds"));
    assert!(!code_decls.contains("page.lend"));
    assert!(!code_decls.contains("session.grant_live_view"));
    assert!(!code_decls.contains("session.revoke_live_view"));
    assert!(!code_decls.contains("plugin.add"));
}

async fn make_negotiation_server(tasks: &TaskTracker) -> McpServer {
    let (mcp_engine_side, fake_engine_side) = tokio::io::duplex(64 * 1024);
    tasks.spawn(hello_only_engine(fake_engine_side));
    let (link, _hello) = EngineLink::connect(
        mcp_engine_side,
        EngineLinkConfig {
            product: Product::Collie,
            product_version: ProductVersion::parse("0.1.0").unwrap(),
            token: None,
            live_view_base_url: None,
            redirect_dialer: None,
            connect_timeout: None,
        },
    )
    .await
    .expect("engine link hello succeeded");
    McpServer::new(
        ServerOptions {
            product: Product::Collie,
            version: "0.1.0".to_owned(),
            profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
            resources: crate::resources::ResourceStore::default(),
            continuation: None,
        },
        link,
    )
}

async fn exchange_single_mcp_request(request: &Value) -> Value {
    let tasks = TaskTracker::new();
    let server = make_negotiation_server(&tasks).await;
    let (client_read, server_write) = tokio::io::duplex(64 * 1024);
    let (server_read, mut client_write) = tokio::io::duplex(64 * 1024);
    tasks.spawn(async move {
        let _ = transports::serve_io(server, server_read, server_write).await;
    });

    write_line(&mut client_write, request).await;

    let mut lines = BufReader::new(client_read).lines();
    let reply_line = lines.next_line().await.unwrap().expect("JSON-RPC reply");
    let reply: Value = serde_json::from_str(&reply_line).unwrap();
    drop(client_write);

    tasks.close();
    tasks.wait().await;
    reply
}

/// Covers: `story:11-233`
#[test]
fn supported_mcp_revisions_list_all_four_in_order() {
    use rmcp::ServerHandler as _;

    let supported: Vec<&str> = crate::revisions::SUPPORTED
        .iter()
        .map(rmcp::model::ProtocolVersion::as_str)
        .collect();
    assert_eq!(
        supported,
        vec!["2025-03-26", "2025-06-18", "2025-11-25", "2026-07-28"]
    );

    let rt = test_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let server = make_negotiation_server(&tasks).await;
        assert_eq!(
            server.supported_protocol_versions().as_ref(),
            crate::revisions::SUPPORTED
        );
        server.shutdown().await;
        tasks.close();
        tasks.wait().await;
    });
}

fn initialize_request(requested: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": requested,
            "capabilities": {},
            "clientInfo": { "name": "test-negotiation", "version": "1.0.0" }
        }
    })
}

/// Covers: `story:11-233`
#[test]
fn initialize_with_older_unsupported_revision_falls_back_to_default_handshake_version() {
    let reply = test_runtime().block_on(exchange_single_mcp_request(&initialize_request(
        "2024-11-05",
    )));
    assert_eq!(
        reply["result"]["protocolVersion"],
        crate::revisions::DEFAULT_HANDSHAKE_VERSION.as_str(),
        "reply: {reply}"
    );
}

/// Covers: `story:11-233`
#[test]
fn initialize_with_unknown_newer_revision_falls_back_to_default_handshake_version() {
    let reply = test_runtime().block_on(exchange_single_mcp_request(&initialize_request(
        "2099-01-01",
    )));
    assert_eq!(
        reply["result"]["protocolVersion"],
        crate::revisions::DEFAULT_HANDSHAKE_VERSION.as_str(),
        "reply: {reply}"
    );
}

/// Covers: `story:11-233`
#[test]
fn tools_list_without_meta_version_returns_invalid_params() {
    let reply = test_runtime().block_on(exchange_single_mcp_request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {},
    })));
    assert_eq!(
        reply["error"]["code"],
        json!(rmcp::model::ErrorCode::INVALID_PARAMS.0),
        "reply: {reply}"
    );
}

/// Covers: `story:11-233`
#[test]
fn tools_list_with_stale_meta_version_returns_unsupported_protocol_version() {
    let reply = test_runtime().block_on(exchange_single_mcp_request(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2024-11-05",
                "io.modelcontextprotocol/clientCapabilities": {},
                "io.modelcontextprotocol/clientInfo": { "name": "test-negotiation", "version": "1.0.0" }
            }
        },
    })));
    assert_eq!(
        reply["error"]["code"],
        json!(rmcp::model::ErrorCode::UNSUPPORTED_PROTOCOL_VERSION.0),
        "reply: {reply}"
    );
}

/// MCP `error_tool_result` projects `session_persistence_failed` as a
/// non-retryable `unavailable` tool error preserving `input_dispatched`,
/// `recovery_confirmed`, `stage`, and `saved_identity_retained`, distinct from
/// pre-input refusals (`session_not_savable`, `domain_not_allowed`; #4785).
#[test]
fn session_persistence_failed_projects_in_mcp_without_retry_flag() {
    use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
    use goodfetch_protocol::page::SessionId;
    use goodfetch_protocol::page::session::{
        DOMAIN_NOT_ALLOWED, SESSION_NOT_SAVABLE, SESSION_PERSISTENCE_FAILED,
        SessionPersistenceFailedDetails, SessionPersistenceStage,
    };

    let details = SessionPersistenceFailedDetails {
        session_id: SessionId("run-1/session-1".to_owned()),
        operation: "page.mouse.click".to_owned(),
        stage: SessionPersistenceStage::Capture,
        input_dispatched: true,
        recovery_confirmed: false,
        saved_identity_retained: Some("acct-main".to_owned()),
        fix: "Do not repeat `page.mouse.click`; verify the outcome at the site.".to_owned(),
    };
    let details_map = serde_json::to_value(&details)
        .unwrap()
        .as_object()
        .cloned()
        .unwrap();
    let error = ErrorObject {
        code: SESSION_PERSISTENCE_FAILED.group.json_rpc_class(),
        message: "Session state persistence failed after `page.mouse.click`.".to_owned(),
        data: ErrorData {
            code: SESSION_PERSISTENCE_FAILED.name.to_owned(),
            retryable: SESSION_PERSISTENCE_FAILED.retryable,
            details: details_map,
        },
    };

    let tool_result = crate::projection::error_tool_result(&error, Some("page.mouse.click"));
    assert_eq!(tool_result.is_error, Some(true));
    let structured = tool_result
        .structured_content
        .as_ref()
        .expect("structuredContent present");
    assert_eq!(structured["code"], "session_persistence_failed");
    assert_eq!(structured["group"], "unavailable");
    assert_eq!(structured["retryable"], false);
    assert_eq!(structured["stage"], "capture");
    assert_eq!(structured["input_dispatched"], true);
    assert_eq!(structured["recovery_confirmed"], false);
    assert_eq!(structured["saved_identity_retained"], "acct-main");
    let first_text = tool_result.content[0]
        .as_text()
        .expect("text content block");
    assert!(
        first_text
            .text
            .starts_with("Do not repeat `page.mouse.click`;"),
        "fix must lead text block: {}",
        first_text.text
    );

    // Pre-input refusals stay distinct under their own codes and groups.
    let refusal = ErrorObject {
        code: DOMAIN_NOT_ALLOWED.group.json_rpc_class(),
        message: "Domain refused before input.".to_owned(),
        data: ErrorData {
            code: DOMAIN_NOT_ALLOWED.name.to_owned(),
            retryable: DOMAIN_NOT_ALLOWED.retryable,
            details: serde_json::Map::new(),
        },
    };
    let refusal_result =
        crate::projection::error_tool_result(&refusal, Some("session.add_cookies"));
    assert_eq!(
        refusal_result.structured_content.as_ref().unwrap()["code"],
        "domain_not_allowed"
    );
    assert_eq!(
        refusal_result.structured_content.as_ref().unwrap()["group"],
        "refused"
    );
    assert_ne!(SESSION_NOT_SAVABLE.name, SESSION_PERSISTENCE_FAILED.name);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end passages selection, resolve, and passage_invalid verification"
)]
fn page_formats_mcp_tool_forwards_passages_selection_resolve_and_projects_passage_invalid() {
    use goodfetch_protocol::page::passages::PASSAGE_INVALID;

    let rt = test_runtime();
    rt.block_on(async {
        let digest = "b".repeat(64);
        let extraction_id = "dom_smoothie@0.15.0:main:retry:v1";
        let citation = json!({
            "source_sha256": digest,
            "extraction": extraction_id,
            "start": 0,
            "end": 11,
            "unit": "utf8_bytes",
            "page": 1,
            "excerpt": "Hello world",
        });
        let selection = json!({
            "query": "hello",
            "rank": "keyword",
            "max_tokens": 120,
            "token_count": "exact",
            "numbered_links": true,
        });
        let expected_result = json!({
            "url": "https://example.test/page",
            "base_url": "https://example.test/page",
            "main_content": "found",
            "passages": {
                "source_sha256": digest,
                "extraction": {
                    "id": extraction_id,
                    "extractor": "dom_smoothie",
                    "extractor_version": "0.15.0",
                    "content": "main",
                    "readability": "retry",
                    "rules_version": "v1",
                    "main_content_source": "extractor",
                },
                "passages": [{
                    "citation": citation,
                    "kind": "paragraph",
                    "heading_path": ["Intro"],
                    "page": 1,
                    "excerpt": "Hello world",
                    "score": 10000,
                }],
            },
            "resolved": {
                "source_sha256": digest,
                "extraction": {
                    "id": extraction_id,
                    "extractor": "dom_smoothie",
                    "extractor_version": "0.15.0",
                    "content": "main",
                    "readability": "retry",
                    "rules_version": "v1",
                    "main_content_source": "extractor",
                },
                "heading_path": ["Intro"],
                "page": 1,
                "unit": "utf8_bytes",
                "start": 0,
                "end": 11,
                "excerpt": "Hello world",
            },
        });

        let citation_engine = citation.clone();
        let selection_engine = selection.clone();
        let result_engine = expected_result.clone();
        let (client, _recorder, tasks) = start_in_memory(None, move |engine_io| async move {
            let (r, mut w) = tokio::io::split(engine_io);
            let mut lines = BufReader::new(r).lines();
            let Message::Request(hello) = read_message(&mut lines).await else {
                panic!("expected hello");
            };
            write_line(&mut w, &hello_ok(&hello.id)).await;

            // Call 1: page.formats with passages + selection + resolve succeeds
            let req1 = read_tool_request(&mut lines).await;
            assert_eq!(req1.method, "page.formats");
            let params1 = req1.params.expect("page.formats params");
            assert_eq!(params1["page_id"], "page_1");
            assert_eq!(params1["formats"], json!({ "passages": true }));
            assert_eq!(params1["selection"], selection_engine);
            assert_eq!(params1["resolve"], citation_engine);
            write_line(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req1.id,
                    "result": result_engine,
                }),
            )
            .await;

            // Call 2: page.formats resolve fails with typed PASSAGE_INVALID
            let req2 = read_tool_request(&mut lines).await;
            assert_eq!(req2.method, "page.formats");
            write_line(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req2.id,
                    "error": {
                        "code": PASSAGE_INVALID.group.json_rpc_class(),
                        "message": "Passage citation extraction does not match.",
                        "data": {
                            "code": PASSAGE_INVALID.name,
                            "retryable": PASSAGE_INVALID.retryable,
                            "reason": "extraction_mismatch",
                            "message": "expected dom_smoothie@0.15.0:main:retry:v1",
                            "fix": "Re-extract passages from the current page before resolving."
                        }
                    }
                }),
            )
            .await;

            let _ = lines.next_line().await;
        })
        .await;

        let ok_args = json!({
            "page_id": "page_1",
            "formats": { "passages": true },
            "selection": selection,
            "resolve": citation,
        })
        .as_object()
        .cloned()
        .unwrap();
        let ok_res = client
            .call_tool(CallToolRequestParams::new("page_formats").with_arguments(ok_args))
            .await
            .expect("page_formats succeeded");
        assert_ne!(ok_res.is_error, Some(true));
        assert_eq!(ok_res.structured_content, Some(expected_result.clone()));
        let first_text = ok_res
            .content
            .first()
            .and_then(|block| block.as_text())
            .expect("JSON text block");
        let parsed_text: Value = serde_json::from_str(&first_text.text).unwrap();
        assert_eq!(parsed_text, expected_result);

        let err_args = json!({
            "page_id": "page_1",
            "formats": {},
            "resolve": citation,
        })
        .as_object()
        .cloned()
        .unwrap();
        let err_res = client
            .call_tool(CallToolRequestParams::new("page_formats").with_arguments(err_args))
            .await
            .expect("PASSAGE_INVALID projected as MCP tool error");
        assert_eq!(err_res.is_error, Some(true));
        let structured = err_res
            .structured_content
            .expect("error structuredContent present");
        assert_eq!(structured["code"], "passage_invalid");
        assert_eq!(structured["group"], "program");
        assert_eq!(structured["retryable"], false);
        assert_eq!(structured["operation"], "page.formats");
        assert_eq!(structured["reason"], "extraction_mismatch");
        let err_text = err_res
            .content
            .first()
            .and_then(|block| block.as_text())
            .expect("error text block");
        assert!(
            err_text
                .text
                .starts_with("Re-extract passages from the current page before resolving."),
            "fix must lead text block: {}",
            err_text.text
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

/// MCP `page_formats` (`tables.expand_grid`), `page_locate_text`, and
/// `page_suggest_related` forward all options and project typed
/// `text_pattern_invalid`, `snapshot_stale`, and `suggestion_example_invalid`
/// errors with structured details and `fix` leading the text block (Spec #4756).
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end table grids and selector forwarding and error projection verification"
)]
fn table_grids_and_selector_mcp_tools_forward_params_and_project_typed_errors() {
    use goodfetch_protocol::page::selectors::{
        SNAPSHOT_STALE, SUGGESTION_EXAMPLE_INVALID, TEXT_PATTERN_INVALID,
    };

    let rt = test_runtime();
    rt.block_on(async {
        let formats_result = json!({
            "url": "https://example.test/prices",
            "base_url": "https://example.test/prices",
            "tables": [{
                "caption": "European Prices",
                "header_rows": [["Country", "Price"]],
                "body_rows": [["France", "100 EUR"]],
                "table_index": 0,
                "grid": {
                    "status": "expanded",
                    "grid": {
                        "row_count": 2,
                        "col_count": 2,
                        "sections": [
                            { "kind": "head", "start_row": 0, "row_count": 1 },
                            { "kind": "body", "start_row": 1, "row_count": 1 }
                        ],
                        "cells": [],
                        "rows": []
                    }
                }
            }, {
                "caption": "Oversized",
                "header_rows": [],
                "body_rows": [],
                "table_index": 1,
                "grid": {
                    "status": "refused",
                    "refusal": {
                        "kind": "excessive_area",
                        "required_rows": 500,
                        "required_cols": 50,
                        "required_area": 25000,
                        "max_rows": 100,
                        "max_cols": 50,
                        "max_area": 1024
                    }
                }
            }]
        });
        let locate_result = json!({
            "revision": "rev-1",
            "matches": [{
                "element_index": 7,
                "tag": "span",
                "text": "$19.99",
                "matched_text": "$19.99",
                "selector": {
                    "kind": "unique",
                    "selector": "#catalog > article:nth-of-type(1) > span.price"
                }
            }],
            "nodes_visited": 18,
            "limits": {
                "max_nodes_visited": 20000,
                "max_depth": 64,
                "max_matches": 5,
                "max_node_text_bytes": 16384,
                "max_selector_depth": 8,
                "max_selector_candidates": 32,
                "allow_positional_selectors": false
            }
        });
        let suggest_result = json!({
            "revision": "rev-1",
            "example": {
                "element_index": 7,
                "tag": "span",
                "text": "$19.99",
                "is_example": true
            },
            "suggestions": [{
                "selector": "#catalog > article.card > span.price",
                "total_matched": 3,
                "members": [{
                    "element_index": 7,
                    "tag": "span",
                    "text": "$19.99",
                    "is_example": true
                }],
                "members_truncated": true,
                "heterogeneous_parents": false,
                "container_signatures": ["article.card"]
            }],
            "ambiguity": {
                "is_ambiguous": false,
                "distinct_group_count": 1
            },
            "candidates_evaluated": 6,
            "omitted_unreproducible": 0,
            "limits": {
                "max_nodes_visited": 20000,
                "max_suggestions": 3,
                "max_members_per_suggestion": 1,
                "max_candidates_evaluated": 64,
                "max_ancestor_depth": 8,
                "max_node_text_bytes": 16384,
                "include_singleton": false
            }
        });

        let formats_engine = formats_result.clone();
        let locate_engine = locate_result.clone();
        let suggest_engine = suggest_result.clone();

        let (client, _recorder, tasks) = start_in_memory(None, move |engine_io| async move {
            let (r, mut w) = tokio::io::split(engine_io);
            let mut lines = BufReader::new(r).lines();
            let Message::Request(hello) = read_message(&mut lines).await else {
                panic!("expected hello");
            };
            write_line(&mut w, &hello_ok(&hello.id)).await;

            // 1. page_formats with tables.expand_grid
            let req1 = read_tool_request(&mut lines).await;
            assert_eq!(req1.method, "page.formats");
            let params1 = req1.params.expect("page.formats params");
            assert_eq!(params1["page_id"], "page_1");
            assert_eq!(
                params1["formats"],
                json!({
                    "tables": {
                        "expand_grid": true,
                        "max_area": 1024,
                        "overflow_policy": "refuse"
                    }
                })
            );
            write_line(
                &mut w,
                &json!({ "jsonrpc": "2.0", "id": req1.id, "result": formats_engine }),
            )
            .await;

            // 2. page_locate_text success
            let req2 = read_tool_request(&mut lines).await;
            assert_eq!(req2.method, "page.locate_text");
            let params2 = req2.params.expect("page.locate_text params");
            assert_eq!(params2["page_id"], "page_1");
            assert_eq!(
                params2["query"],
                json!({ "kind": "regex", "pattern": r"\$[0-9]+\.[0-9]{2}" })
            );
            assert_eq!(params2["scope"], "#catalog");
            assert_eq!(params2["max_matches"], 5);
            assert_eq!(params2["allow_positional_selectors"], false);
            write_line(
                &mut w,
                &json!({ "jsonrpc": "2.0", "id": req2.id, "result": locate_engine }),
            )
            .await;

            // 3. page_locate_text -> text_pattern_invalid
            let req3 = read_tool_request(&mut lines).await;
            assert_eq!(req3.method, "page.locate_text");
            write_line(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req3.id,
                    "error": {
                        "code": TEXT_PATTERN_INVALID.group.json_rpc_class(),
                        "message": "Invalid regex pattern.",
                        "data": {
                            "code": TEXT_PATTERN_INVALID.name,
                            "retryable": TEXT_PATTERN_INVALID.retryable,
                            "pattern": "[unterminated",
                            "reason": "unclosed character class",
                            "fix": "Supply a valid Rust regular expression pattern."
                        }
                    }
                }),
            )
            .await;

            // 4. page_suggest_related success
            let req4 = read_tool_request(&mut lines).await;
            assert_eq!(req4.method, "page.suggest_related");
            let params4 = req4.params.expect("page.suggest_related params");
            assert_eq!(params4["page_id"], "page_1");
            assert_eq!(
                params4["example"],
                json!({
                    "revision": "rev-1",
                    "locator": {
                        "kind": "selector",
                        "selector": "#catalog > article:nth-of-type(1) > span.price"
                    }
                })
            );
            assert_eq!(params4["subtree_scope"], "#catalog");
            assert_eq!(params4["max_suggestions"], 3);
            write_line(
                &mut w,
                &json!({ "jsonrpc": "2.0", "id": req4.id, "result": suggest_engine }),
            )
            .await;

            // 5. page_suggest_related -> suggestion_example_invalid
            let req5 = read_tool_request(&mut lines).await;
            assert_eq!(req5.method, "page.suggest_related");
            write_line(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req5.id,
                    "error": {
                        "code": SUGGESTION_EXAMPLE_INVALID.group.json_rpc_class(),
                        "message": "Example selector is ambiguous.",
                        "data": {
                            "code": SUGGESTION_EXAMPLE_INVALID.name,
                            "retryable": SUGGESTION_EXAMPLE_INVALID.retryable,
                            "reason": "ambiguous_example",
                            "selector": "span.price",
                            "scope": "#catalog",
                            "match_count": 4,
                            "fix": "Pass a unique example selector from page_locate_text."
                        }
                    }
                }),
            )
            .await;

            // 6. page_suggest_related -> snapshot_stale (retryable)
            let req6 = read_tool_request(&mut lines).await;
            assert_eq!(req6.method, "page.suggest_related");
            write_line(
                &mut w,
                &json!({
                    "jsonrpc": "2.0",
                    "id": req6.id,
                    "error": {
                        "code": SNAPSHOT_STALE.group.json_rpc_class(),
                        "message": "Snapshot revision changed.",
                        "data": {
                            "code": SNAPSHOT_STALE.name,
                            "retryable": SNAPSHOT_STALE.retryable,
                            "expected": "rev-1",
                            "actual": "rev-2",
                            "fix": "Re-run page_locate_text to refresh the snapshot revision."
                        }
                    }
                }),
            )
            .await;

            let _ = lines.next_line().await;
        })
        .await;

        // 1. page_formats expand_grid
        let fmt_res = client
            .call_tool(
                CallToolRequestParams::new("page_formats").with_arguments(
                    json!({
                        "page_id": "page_1",
                        "formats": {
                            "tables": {
                                "expand_grid": true,
                                "max_area": 1024,
                                "overflow_policy": "refuse"
                            }
                        }
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .expect("page_formats succeeded");
        assert_ne!(fmt_res.is_error, Some(true));
        assert_eq!(fmt_res.structured_content, Some(formats_result.clone()));

        // 2. page_locate_text success
        let loc_res = client
            .call_tool(
                CallToolRequestParams::new("page_locate_text").with_arguments(
                    json!({
                        "page_id": "page_1",
                        "query": { "kind": "regex", "pattern": r"\$[0-9]+\.[0-9]{2}" },
                        "scope": "#catalog",
                        "max_matches": 5,
                        "allow_positional_selectors": false
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .expect("page_locate_text succeeded");
        assert_ne!(loc_res.is_error, Some(true));
        assert_eq!(loc_res.structured_content, Some(locate_result.clone()));

        // 3. page_locate_text -> text_pattern_invalid
        let bad_pat = client
            .call_tool(
                CallToolRequestParams::new("page_locate_text").with_arguments(
                    json!({
                        "page_id": "page_1",
                        "query": { "kind": "regex", "pattern": "[unterminated" }
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .expect("text_pattern_invalid projected");
        assert_eq!(bad_pat.is_error, Some(true));
        let bad_pat_sc = bad_pat.structured_content.expect("structuredContent");
        assert_eq!(bad_pat_sc["code"], "text_pattern_invalid");
        assert_eq!(bad_pat_sc["group"], "program");
        assert_eq!(bad_pat_sc["retryable"], false);
        assert_eq!(bad_pat_sc["operation"], "page.locate_text");
        assert_eq!(bad_pat_sc["pattern"], "[unterminated");
        assert!(
            bad_pat.content[0]
                .as_text()
                .expect("text")
                .text
                .starts_with("Supply a valid Rust regular expression pattern.")
        );

        // 4. page_suggest_related success
        let sug_res = client
            .call_tool(
                CallToolRequestParams::new("page_suggest_related").with_arguments(
                    json!({
                        "page_id": "page_1",
                        "example": {
                            "revision": "rev-1",
                            "locator": {
                                "kind": "selector",
                                "selector": "#catalog > article:nth-of-type(1) > span.price"
                            }
                        },
                        "subtree_scope": "#catalog",
                        "max_suggestions": 3
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .expect("page_suggest_related succeeded");
        assert_ne!(sug_res.is_error, Some(true));
        assert_eq!(sug_res.structured_content, Some(suggest_result.clone()));

        // 5. page_suggest_related -> suggestion_example_invalid
        let bad_ex = client
            .call_tool(
                CallToolRequestParams::new("page_suggest_related").with_arguments(
                    json!({
                        "page_id": "page_1",
                        "example": {
                            "revision": "rev-1",
                            "locator": { "kind": "selector", "selector": "span.price" }
                        },
                        "subtree_scope": "#catalog"
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .expect("suggestion_example_invalid projected");
        assert_eq!(bad_ex.is_error, Some(true));
        let bad_ex_sc = bad_ex.structured_content.expect("structuredContent");
        assert_eq!(bad_ex_sc["code"], "suggestion_example_invalid");
        assert_eq!(bad_ex_sc["group"], "page");
        assert_eq!(bad_ex_sc["retryable"], false);
        assert_eq!(bad_ex_sc["operation"], "page.suggest_related");
        assert_eq!(bad_ex_sc["reason"], "ambiguous_example");
        assert_eq!(bad_ex_sc["match_count"], 4);
        assert!(
            bad_ex.content[0]
                .as_text()
                .expect("text")
                .text
                .starts_with("Pass a unique example selector from page_locate_text.")
        );

        // 6. page_suggest_related -> snapshot_stale
        let stale = client
            .call_tool(
                CallToolRequestParams::new("page_suggest_related").with_arguments(
                    json!({
                        "page_id": "page_1",
                        "example": {
                            "revision": "rev-1",
                            "locator": { "kind": "element", "element_index": 7 }
                        }
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                ),
            )
            .await
            .expect("snapshot_stale projected");
        assert_eq!(stale.is_error, Some(true));
        let stale_sc = stale.structured_content.expect("structuredContent");
        assert_eq!(stale_sc["code"], "snapshot_stale");
        assert_eq!(stale_sc["group"], "page");
        assert_eq!(stale_sc["retryable"], true);
        assert_eq!(stale_sc["operation"], "page.suggest_related");
        assert_eq!(stale_sc["expected"], "rev-1");
        assert_eq!(stale_sc["actual"], "rev-2");
        assert!(
            stale.content[0]
                .as_text()
                .expect("text")
                .text
                .starts_with("Re-run page_locate_text to refresh the snapshot revision.")
        );

        let _ = client.cancel().await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies stateful and stateless 2026-07-28 Streamable HTTP reconnect with zero replay and shared-link isolation"
)]
fn streamable_http_stateful_and_stateless_reconnect_preserve_isolation() {
    use std::collections::VecDeque;

    use rmcp::model::ProtocolVersion;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use secrecy::SecretString;
    use tokio_util::sync::CancellationToken;

    enum HttpConnMode {
        DropAfterOne {
            drop_signal: CancellationToken,
            dropped: Arc<tokio::sync::Notify>,
        },
        Serve {
            generation: &'static str,
        },
    }

    struct ReconnectHttpConnector {
        tasks: TaskTracker,
        modes: crate::sync::Mutex<VecDeque<HttpConnMode>>,
        connects: Arc<crate::sync::AtomicUsize>,
        methods_seen: Arc<crate::sync::Mutex<Vec<Vec<String>>>>,
        opened_links: Arc<crate::sync::Mutex<Vec<crate::engine::EngineLink>>>,
    }

    impl crate::engine::EngineConnector for ReconnectHttpConnector {
        fn connect(
            &self,
        ) -> std::pin::Pin<
            Box<
                dyn Future<
                        Output = Result<crate::engine::EngineLink, crate::engine::EngineLinkError>,
                    > + Send
                    + '_,
            >,
        > {
            let tasks = self.tasks.clone();
            let mode = self.modes.lock().pop_front().expect("http mode");
            let connects = Arc::clone(&self.connects);
            let methods_seen = Arc::clone(&self.methods_seen);
            let opened_links = Arc::clone(&self.opened_links);
            Box::pin(async move {
                let idx = connects.fetch_add(1, crate::sync::Ordering::SeqCst);
                let slot = {
                    let mut seen = methods_seen.lock();
                    let slot = seen.len();
                    seen.push(Vec::new());
                    slot
                };
                let (mcp_io, eng_io) = tokio::io::duplex(64 * 1024);
                tasks.spawn(async move {
                    let (r, mut w) = tokio::io::split(eng_io);
                    let mut lines = BufReader::new(r).lines();
                    let Message::Request(hello) = read_message(&mut lines).await else {
                        panic!("expected hello");
                    };
                    write_line(
                        &mut w,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": hello.id,
                            "result": {
                                "protocol_version": "0.1",
                                "product": "collie",
                                "product_version": "0.1.0",
                                "engine_instance": format!("01httpreconn{idx:012}")
                            }
                        }),
                    )
                    .await;
                    match mode {
                        HttpConnMode::DropAfterOne {
                            drop_signal,
                            dropped,
                        } => {
                            let req1 = read_tool_request(&mut lines).await;
                            methods_seen.lock()[slot].push(req1.method.clone());
                            write_line(
                                &mut w,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": req1.id,
                                    "result": { "run_id": format!("gen1-{idx}") }
                                }),
                            )
                            .await;
                            // Wait for second call (held in flight) or signal, then drop socket without replying.
                            tokio::select! {
                                () = drop_signal.cancelled() => {}
                                maybe_line = lines.next_line() => {
                                    if let Ok(Some(text)) = maybe_line
                                        && let Ok(Message::Request(req2)) = serde_json::from_str(&text)
                                    {
                                        methods_seen.lock()[slot].push(req2.method);
                                    }
                                }
                            }
                            drop(w);
                            drop(lines);
                            dropped.notify_waiters();
                        }
                        HttpConnMode::Serve { generation } => {
                            while let Some(line) = lines.next_line().await.ok().flatten() {
                                let Ok(Message::Request(req)) = serde_json::from_str(&line) else {
                                    continue;
                                };
                                if req.method == "events.subscribe" {
                                    continue;
                                }
                                methods_seen.lock()[slot].push(req.method.clone());
                                write_line(
                                    &mut w,
                                    &json!({
                                        "jsonrpc": "2.0",
                                        "id": req.id,
                                        "result": { "run_id": generation }
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                });
                let config = EngineLinkConfig {
                    product: Product::Collie,
                    product_version: ProductVersion::parse("0.1.0").unwrap(),
                    token: None,
                    live_view_base_url: None,
                    redirect_dialer: None,
                    connect_timeout: None,
                };
                let (link, _) = crate::engine::EngineLink::connect(mcp_io, config).await?;
                opened_links.lock().push(link.clone());
                Ok(link)
            })
        }
    }

    let rt = test_runtime();
    rt.block_on(async {
        let tasks = TaskTracker::new();
        let token = transports::new_launch_token().expect("token");
        let cancellation = CancellationToken::new();
        let stateful_drop = CancellationToken::new();
        let stateful_dropped = Arc::new(tokio::sync::Notify::new());
        let stateless_drop = CancellationToken::new();
        let stateless_dropped = Arc::new(tokio::sync::Notify::new());
        let connects = Arc::new(crate::sync::AtomicUsize::new(0));
        let methods_seen = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let opened_links = Arc::new(crate::sync::Mutex::new(Vec::new()));
        let connector = crate::engine::SharedEngineConnector::new(ReconnectHttpConnector {
            tasks: tasks.clone(),
            modes: crate::sync::Mutex::new(VecDeque::from([
                HttpConnMode::DropAfterOne {
                    drop_signal: stateful_drop.clone(),
                    dropped: Arc::clone(&stateful_dropped),
                },
                HttpConnMode::Serve {
                    generation: "stateful-reconnected",
                },
                HttpConnMode::DropAfterOne {
                    drop_signal: stateless_drop.clone(),
                    dropped: Arc::clone(&stateless_dropped),
                },
                HttpConnMode::Serve {
                    generation: "stateless-reconnected",
                },
            ])),
            connects: Arc::clone(&connects),
            methods_seen: Arc::clone(&methods_seen),
            opened_links: Arc::clone(&opened_links),
        });
        let bound = transports::BoundHttpServer::bind(
            transports::HttpServerConfig {
                bind: transports::DEFAULT_HTTP_BIND.parse().unwrap(),
                auth: transports::HttpAuth::LaunchToken(SecretString::from(token.clone())),
                tls: transports::HttpTls::Plain,
                refusals: None,
                cancellation: cancellation.clone(),
            },
            ServerOptions {
                product: Product::Collie,
                version: "0.1.0".to_owned(),
                profile: ResolvedProfile::for_product(Product::Collie, ProfileName::Browser),
                resources: crate::resources::ResourceStore::default(),
                continuation: None,
            },
            connector,
        )
        .await
        .expect("bind HTTP");
        let url = bound.url().to_owned();
        tasks.spawn(async move {
            let _ = bound.serve().await;
        });

        // 1. Stateful session: call 1 succeeds, call 2 drops in flight -> connection_lost,
        //    call 3 on SAME session reconnects cleanly without replaying call 2.
        let client = ()
            .serve(StreamableHttpClientTransport::with_client(
                test_http_client(&[]),
                StreamableHttpClientTransportConfig::with_uri(url.clone())
                    .auth_header(token.clone()),
            ))
            .await
            .expect("stateful client init");

        let ok1 = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("stateful call 1");
        assert_eq!(ok1.structured_content.unwrap()["run_id"], "gen1-0");

        let dropped = client
            .call_tool(CallToolRequestParams::new("run_start").with_arguments(Map::new()))
            .await
            .expect("stateful call 2 returns typed error");
        assert_eq!(dropped.is_error, Some(true));
        assert_eq!(dropped.structured_content.unwrap()["code"], "connection_lost");

        let ok2 = client
            .call_tool(CallToolRequestParams::new("run_report").with_arguments(Map::new()))
            .await
            .expect("stateful call 3 reconnects");
        assert_ne!(ok2.is_error, Some(true));
        assert_eq!(
            ok2.structured_content.unwrap()["run_id"],
            "stateful-reconnected"
        );
        assert_eq!(methods_seen.lock()[1], vec!["run.report".to_owned()]);

        // 2. Stateless 2026-07-28 HTTP: POST 1 succeeds, link drops, POST 2 reconnects shared link.
        let http = test_http_client(&[]);
        let post_stateless = |method_tool: &'static str| {
            let http = http.clone();
            let url = url.clone();
            let token = token.clone();
            async move {
                let resp = http
                    .post(&url)
                    .header("Authorization", format!("Bearer {token}"))
                    .header("Accept", "application/json, text/event-stream")
                    .header(
                        "MCP-Protocol-Version",
                        ProtocolVersion::V_2026_07_28.as_str(),
                    )
                    .header("Mcp-Method", "tools/call")
                    .header("Mcp-Name", method_tool)
                    .json(&json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "tools/call",
                        "params": {
                            "name": method_tool,
                            "arguments": {},
                            "_meta": {
                                "io.modelcontextprotocol/protocolVersion": ProtocolVersion::V_2026_07_28.as_str(),
                                "io.modelcontextprotocol/clientCapabilities": {},
                                "io.modelcontextprotocol/clientInfo": { "name": "stateless-reconn", "version": "1.0.0" }
                            }
                        }
                    }))
                    .send()
                    .await
                    .expect("stateless HTTP POST");
                assert_eq!(resp.status(), 200);
                let text = resp.text().await.unwrap();
                serde_json::from_str::<Value>(&text).unwrap_or_else(|_| {
                    text.lines()
                        .find_map(|line| {
                            line.strip_prefix("data:")
                                .and_then(|d| serde_json::from_str::<Value>(d.trim()).ok())
                        })
                        .expect("JSON or SSE payload")
                })
            }
        };

        let s1 = post_stateless("run_start").await;
        assert_eq!(s1["result"]["structuredContent"]["run_id"], "gen1-2");
        let stateless_link = opened_links.lock()[2].clone();
        let dropped_wait = stateless_dropped.notified();
        stateless_drop.cancel();
        dropped_wait.await;
        while !stateless_link.is_closed() {
            tokio::task::yield_now().await;
        }

        let s2 = post_stateless("run_report").await;
        assert_ne!(s2["result"]["isError"], json!(true), "{s2}");
        assert_eq!(
            s2["result"]["structuredContent"]["run_id"],
            "stateless-reconnected"
        );
        assert_eq!(connects.load(crate::sync::Ordering::SeqCst), 4);
        assert_eq!(methods_seen.lock()[3], vec!["run.report".to_owned()]);

        let _ = client.cancel().await;
        cancellation.cancel();
        tasks.close();
        tasks.wait().await;
    });
}
