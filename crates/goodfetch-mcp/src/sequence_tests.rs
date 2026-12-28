//! Paused-clock integration tests for MCP bounded sequence collection
//! (`run.records` truncation + `export.stream` collection-time byte cap)
//! against an engine obeying real `CancelMode::Abort` semantics (spec #5112,
//! ticket #5120).

use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{CancelledBy, ProductVersion, cancelled_call};
use goodfetch_protocol::jsonrpc::{
    ErrorData, ErrorObject, Message, Request, RequestId, TraceContext,
};
use serde_json::{Map, Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, ReadHalf, WriteHalf,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::engine::{CallMeta, EngineLink, EngineLinkConfig};

fn run_paused<F, Fut>(body: F)
where
    F: FnOnce(TaskTracker) -> Fut,
    Fut: Future<Output = ()>,
{
    let runtime = goodfetch_runtime::current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("paused runtime builds");
    runtime.block_on(async move {
        let tasks = TaskTracker::new();
        body(tasks.clone()).await;
        tasks.close();
        tasks.wait().await;
    });
}

async fn await_handle<T>(handle: &mut JoinHandle<T>, label: &str) -> T {
    for _ in 0..800 {
        if handle.is_finished() {
            return handle.await.expect("spawned task should not panic");
        }
        tokio::task::yield_now().await;
    }
    panic!("timed out waiting (800 yields) for {label}");
}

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

    async fn try_next_line_once(&mut self) -> Option<std::io::Result<Option<String>>> {
        let mut fut = Box::pin(self.lines.next_line());
        std::future::poll_fn(|cx| match Pin::new(&mut fut).poll(cx) {
            Poll::Ready(val) => Poll::Ready(Some(val)),
            Poll::Pending => Poll::Ready(None),
        })
        .await
    }

    async fn read_message(&mut self) -> Message {
        for _ in 0..800 {
            if let Some(outcome) = self.try_next_line_once().await {
                let line = outcome
                    .expect("engine read error")
                    .expect("engine stream closed unexpectedly");
                return serde_json::from_str(&line).expect("valid JSON-RPC message");
            }
            tokio::task::yield_now().await;
        }
        panic!("expected a JSON-RPC message from MCP link, but none arrived within 800 yields");
    }

    async fn try_read_message(&mut self) -> Option<Message> {
        for _ in 0..40 {
            if let Some(outcome) = self.try_next_line_once().await {
                return outcome.expect("engine read error").map(|line| {
                    serde_json::from_str::<Message>(&line).expect("valid JSON-RPC message")
                });
            }
            tokio::task::yield_now().await;
        }
        None
    }

    async fn read_request(&mut self) -> Request {
        match self.read_message().await {
            Message::Request(req) => req,
            other => panic!("expected JSON-RPC request, got {other:?}"),
        }
    }

    async fn expect_credit(&mut self, id: &RequestId, expected_credits: u64) {
        let Message::Notification(notif) = self.read_message().await else {
            panic!("expected $/credit notification");
        };
        assert_eq!(notif.method, "$/credit");
        let params = notif.params.expect("$/credit params");
        assert_eq!(params["id"], json!(id));
        assert_eq!(params["credits"], expected_credits);
    }

    async fn expect_cancel(&mut self, id: &RequestId) {
        let Message::Notification(notif) = self.read_message().await else {
            panic!("expected $/cancel notification");
        };
        assert_eq!(notif.method, "$/cancel");
        let params = notif.params.expect("$/cancel params");
        assert_eq!(params["id"], json!(id));
    }

    async fn assert_no_message(&mut self, context: &str) {
        if let Some(msg) = self.try_read_message().await {
            panic!("expected no engine message ({context}), got {msg:?}");
        }
    }

    async fn write_json(&mut self, value: &Value) {
        let mut bytes = serde_json::to_vec(value).expect("JSON serializes");
        bytes.push(b'\n');
        self.write.write_all(&bytes).await.expect("write ok");
        self.write.flush().await.expect("flush ok");
    }

    async fn reply_hello(&mut self, id: &RequestId, max_calls_in_flight: Option<u64>) {
        let mut result = Map::new();
        result.insert("protocol_version".to_owned(), json!("0.1"));
        result.insert("product".to_owned(), json!("foxhound"));
        result.insert("product_version".to_owned(), json!("0.1.0"));
        result.insert("engine_instance".to_owned(), json!("01seqtestengine00000"));
        if let Some(cap) = max_calls_in_flight {
            result.insert("max_calls_in_flight".to_owned(), json!(cap));
        }
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": Value::Object(result),
        }))
        .await;
    }

    async fn send_record(&mut self, id: &RequestId, record: Value) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/record",
            "params": { "id": id, "record": record },
        }))
        .await;
    }

    async fn send_chunk(&mut self, id: &RequestId, offset: u64, data: &str) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "method": "$/chunk",
            "params": { "id": id, "offset": offset, "data": data },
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

    async fn reply_error(&mut self, id: &RequestId, error: &ErrorObject) {
        self.write_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": error,
        }))
        .await;
    }
}

async fn connect_link(
    tasks: &TaskTracker,
    max_calls_in_flight: Option<u64>,
) -> (EngineLink, FakeEngine) {
    let (mcp_io, engine_io) = tokio::io::duplex(64 * 1024);
    let mut engine = FakeEngine::new(engine_io);
    let config = EngineLinkConfig {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("0.1.0").unwrap(),
        token: None,
        live_view_base_url: None,
        redirect_dialer: None,
        connect_timeout: None,
    };
    let conn = tasks.spawn(EngineLink::connect(mcp_io, config));
    let hello = engine.read_request().await;
    assert_eq!(hello.method, "hello");
    engine.reply_hello(&hello.id, max_calls_in_flight).await;
    let (link, _) = conn.await.expect("connect task ok").expect("connect ok");
    (link, engine)
}

fn obj(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        other => panic!("expected JSON object, got {other}"),
    }
}

fn custom_error(code: &str, message: &str) -> ErrorObject {
    ErrorObject {
        code: -32001,
        message: message.to_owned(),
        data: ErrorData {
            code: code.to_owned(),
            retryable: false,
            details: Map::new(),
        },
    }
}

fn cancellable_meta() -> CallMeta {
    CallMeta {
        cancellable: true,
        timeout_setting: None,
    }
}

fn spawn_records(
    tasks: &TaskTracker,
    link: &EngineLink,
    dataset: &str,
    cap: usize,
    cancel: CancellationToken,
) -> JoinHandle<Result<Value, ErrorObject>> {
    let link = link.clone();
    let args = obj(json!({ "run_id": "run-1", "dataset": dataset }));
    tasks.spawn(async move {
        link.call_records_with_cap(
            args,
            TraceContext::default(),
            None,
            cancellable_meta(),
            cancel,
            cap,
        )
        .await
    })
}

fn spawn_export(
    tasks: &TaskTracker,
    link: &EngineLink,
    export_id: &str,
    max_bytes: u64,
    cancel: CancellationToken,
) -> JoinHandle<Result<Vec<u8>, ErrorObject>> {
    let link = link.clone();
    let export_id = export_id.to_owned();
    tasks.spawn(async move {
        link.stream_export(&export_id, max_bytes, TraceContext::default(), cancel)
            .await
    })
}

fn spawn_report(tasks: &TaskTracker, link: &EngineLink) -> JoinHandle<Result<Value, ErrorObject>> {
    let link = link.clone();
    tasks.spawn(async move {
        link.call(
            "run.report",
            obj(json!({ "run_id": "run-1" })),
            TraceContext::default(),
            None,
            cancellable_meta(),
            CancellationToken::new(),
        )
        .await
    })
}

#[test]
fn call_records_over_cap_returns_truncated_records_when_engine_aborts_with_call_cancelled() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(1)).await;

        let mut call = spawn_records(&tasks, &link, "items", 2, CancellationToken::new());
        let req = engine.read_request().await;
        assert_eq!(req.method, "run.records");
        engine.expect_credit(&req.id, 32).await;

        engine
            .send_record(&req.id, json!({ "number": 10, "value": { "k": "a" } }))
            .await;
        engine.expect_credit(&req.id, 1).await;
        engine
            .send_record(&req.id, json!({ "number": 11, "value": { "k": "b" } }))
            .await;
        engine.expect_credit(&req.id, 1).await;

        // 3rd record crosses cap 2: sends one $/cancel and stops granting credits.
        engine
            .send_record(&req.id, json!({ "number": 12, "value": { "k": "c" } }))
            .await;
        engine.expect_cancel(&req.id).await;

        // Additional in-flight record before abort is ignored (no duplicate $/cancel or credit).
        engine
            .send_record(&req.id, json!({ "number": 13, "value": { "k": "d" } }))
            .await;
        engine
            .assert_no_message("no duplicate $/cancel or $/credit after truncation")
            .await;

        // Engine obeys real CancelMode::Abort and answers call_cancelled.
        engine
            .reply_error(
                &req.id,
                &cancelled_call(CancelledBy::Client, "aborted by $/cancel"),
            )
            .await;

        let result = await_handle(&mut call, "call_records over cap")
            .await
            .expect("truncated call_records must succeed instead of failing with call_cancelled");
        assert_eq!(result["count"], 2);
        assert_eq!(result["last"], 11);
        assert_eq!(result["truncated"], true);
        let records = result["records"].as_array().expect("records array");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["number"], 10);
        assert_eq!(records[1]["number"], 11);

        // Verify the in-flight slot (cap 1) is cleanly freed for the next call.
        let mut next = spawn_report(&tasks, &link);
        let report_req = engine.read_request().await;
        assert_eq!(report_req.method, "run.report");
        engine
            .reply_ok(&report_req.id, json!({ "run_id": "run-1" }))
            .await;
        let report = await_handle(&mut next, "follow-up run.report")
            .await
            .expect("follow-up call succeeds");
        assert_eq!(report["run_id"], "run-1");

        link.close().await;
    });
}

#[test]
fn call_records_raced_response_after_truncation_preserves_capped_count_last_and_flag() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(4)).await;

        // Case 1: numbered records -> `count` and `last` reflect kept records, not engine totals.
        let mut call = spawn_records(&tasks, &link, "items", 2, CancellationToken::new());
        let req = engine.read_request().await;
        engine.expect_credit(&req.id, 32).await;
        engine
            .send_record(&req.id, json!({ "number": 1, "value": {} }))
            .await;
        engine.expect_credit(&req.id, 1).await;
        engine
            .send_record(&req.id, json!({ "number": 2, "value": {} }))
            .await;
        engine.expect_credit(&req.id, 1).await;
        engine
            .send_record(&req.id, json!({ "number": 3, "value": {} }))
            .await;
        engine.expect_cancel(&req.id).await;
        engine
            .reply_ok(&req.id, json!({ "count": 3, "last": 3 }))
            .await;

        let result = await_handle(&mut call, "raced response numbered")
            .await
            .expect("raced response succeeds");
        assert_eq!(result["count"], 2);
        assert_eq!(result["last"], 2);
        assert_eq!(result["truncated"], true);
        assert_eq!(result["records"].as_array().unwrap().len(), 2);

        // Case 2: unnumbered records -> stale engine `last` is stripped rather than misleading.
        let mut call2 = spawn_records(&tasks, &link, "items", 1, CancellationToken::new());
        let req2 = engine.read_request().await;
        engine.expect_credit(&req2.id, 32).await;
        engine
            .send_record(&req2.id, json!({ "title": "first" }))
            .await;
        engine.expect_credit(&req2.id, 1).await;
        engine
            .send_record(&req2.id, json!({ "title": "second" }))
            .await;
        engine.expect_cancel(&req2.id).await;
        engine
            .reply_ok(&req2.id, json!({ "count": 2, "last": 2 }))
            .await;

        let result2 = await_handle(&mut call2, "raced response unnumbered")
            .await
            .expect("raced response unnumbered succeeds");
        assert_eq!(result2["count"], 1);
        assert!(result2.get("last").is_none());
        assert_eq!(result2["truncated"], true);
        assert_eq!(result2["records"], json!([{ "title": "first" }]));

        link.close().await;
    });
}

#[test]
fn call_records_exact_cap_completes_without_truncation_or_cancel() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(4)).await;

        let mut call = spawn_records(&tasks, &link, "items", 2, CancellationToken::new());
        let req = engine.read_request().await;
        engine.expect_credit(&req.id, 32).await;
        engine
            .send_record(&req.id, json!({ "number": 1, "value": { "a": 1 } }))
            .await;
        engine.expect_credit(&req.id, 1).await;
        engine
            .send_record(&req.id, json!({ "number": 2, "value": { "a": 2 } }))
            .await;
        engine.expect_credit(&req.id, 1).await;
        engine
            .assert_no_message("exact cap must not send $/cancel")
            .await;
        engine
            .reply_ok(&req.id, json!({ "count": 2, "last": 2 }))
            .await;

        let result = await_handle(&mut call, "exact cap")
            .await
            .expect("exact cap succeeds");
        assert_eq!(result["count"], 2);
        assert_eq!(result["last"], 2);
        assert!(result.get("truncated").is_none());
        assert_eq!(result["records"].as_array().unwrap().len(), 2);

        link.close().await;
    });
}

#[test]
fn call_records_caller_cancel_before_cap_and_concurrent_cancel_after_local_cancel() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(1)).await;

        // Subcase A: caller cancels before reaching cap -> returns call_cancelled, sends one $/cancel.
        let cancel_a = CancellationToken::new();
        let mut call_a = spawn_records(&tasks, &link, "items", 5, cancel_a.clone());
        let req_a = engine.read_request().await;
        engine.expect_credit(&req_a.id, 32).await;
        engine
            .send_record(&req_a.id, json!({ "number": 1, "value": {} }))
            .await;
        engine.expect_credit(&req_a.id, 1).await;

        cancel_a.cancel();
        let err_a = await_handle(&mut call_a, "caller cancel before cap")
            .await
            .expect_err("caller cancel returns error");
        assert_eq!(err_a.data.code, "call_cancelled");
        engine.expect_cancel(&req_a.id).await;
        engine
            .reply_error(
                &req_a.id,
                &cancelled_call(CancelledBy::Client, "caller cancelled"),
            )
            .await;

        // Subcase B: local truncation sends $/cancel first; concurrent caller cancel MUST NOT
        // send a duplicate $/cancel and slot frees cleanly once engine replies call_cancelled.
        let cancel_b = CancellationToken::new();
        let mut call_b = spawn_records(&tasks, &link, "items", 1, cancel_b.clone());
        let req_b = engine.read_request().await;
        engine.expect_credit(&req_b.id, 32).await;
        engine
            .send_record(&req_b.id, json!({ "number": 1, "value": {} }))
            .await;
        engine.expect_credit(&req_b.id, 1).await;
        engine
            .send_record(&req_b.id, json!({ "number": 2, "value": {} }))
            .await;
        engine.expect_cancel(&req_b.id).await;

        let mut waiting = spawn_report(&tasks, &link);
        cancel_b.cancel();
        let err_b = await_handle(&mut call_b, "concurrent caller cancel")
            .await
            .expect_err("cancelled caller gets call_cancelled");
        assert_eq!(err_b.data.code, "call_cancelled");
        engine
            .assert_no_message("concurrent caller cancel after local cancel must not duplicate $/cancel or dispatch queued call early")
            .await;

        engine
            .reply_error(&req_b.id, &cancelled_call(CancelledBy::Client, "aborted"))
            .await;
        let waiting_req = engine.read_request().await;
        assert_eq!(waiting_req.method, "run.report");
        engine
            .reply_ok(&waiting_req.id, json!({ "run_id": "run-1" }))
            .await;
        let report = await_handle(&mut waiting, "queued report after slot release")
            .await
            .expect("queued report succeeds");
        assert_eq!(report["run_id"], "run-1");

        link.close().await;
    });
}

#[test]
fn call_records_propagates_non_cancel_engine_errors_and_connection_loss_untouched() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(4)).await;

        // dataset_unknown before any record.
        let mut call1 = spawn_records(&tasks, &link, "missing", 2, CancellationToken::new());
        let req1 = engine.read_request().await;
        engine.expect_credit(&req1.id, 32).await;
        engine
            .reply_error(
                &req1.id,
                &custom_error("dataset_unknown", "unknown dataset"),
            )
            .await;
        let err1 = await_handle(&mut call1, "dataset_unknown")
            .await
            .expect_err("dataset_unknown propagates");
        assert_eq!(err1.data.code, "dataset_unknown");

        // dataset_gap even after local truncation raced with engine error.
        let mut call2 = spawn_records(&tasks, &link, "items", 1, CancellationToken::new());
        let req2 = engine.read_request().await;
        engine.expect_credit(&req2.id, 32).await;
        engine
            .send_record(&req2.id, json!({ "number": 1, "value": {} }))
            .await;
        engine.expect_credit(&req2.id, 1).await;
        engine
            .send_record(&req2.id, json!({ "number": 2, "value": {} }))
            .await;
        engine.expect_cancel(&req2.id).await;
        engine
            .reply_error(&req2.id, &custom_error("dataset_gap", "retention gap"))
            .await;
        let err2 = await_handle(&mut call2, "dataset_gap")
            .await
            .expect_err("dataset_gap propagates untouched");
        assert_eq!(err2.data.code, "dataset_gap");

        // connection_lost when transport drops even after local truncation.
        let mut call3 = spawn_records(&tasks, &link, "items", 1, CancellationToken::new());
        let req3 = engine.read_request().await;
        engine.expect_credit(&req3.id, 32).await;
        engine
            .send_record(&req3.id, json!({ "number": 1, "value": {} }))
            .await;
        engine.expect_credit(&req3.id, 1).await;
        engine
            .send_record(&req3.id, json!({ "number": 2, "value": {} }))
            .await;
        engine.expect_cancel(&req3.id).await;
        drop(engine);

        let err3 = await_handle(&mut call3, "connection_lost")
            .await
            .expect_err("connection_lost propagates untouched");
        assert_eq!(err3.data.code, "connection_lost");

        link.close().await;
    });
}

#[test]
fn stream_export_accepts_many_small_chunks_within_max_bytes_without_chunk_count_heuristic() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(4)).await;

        // 80 chunks of 1 byte each (80 bytes total, exact max_bytes = 80).
        // Previously failed after ~5 chunks due to the `max_chunks` heuristic.
        let mut call = spawn_export(
            &tasks,
            &link,
            "exp-small-chunks",
            80,
            CancellationToken::new(),
        );
        let req = engine.read_request().await;
        assert_eq!(req.method, "export.stream");
        assert_eq!(req.params.unwrap()["export_id"], "exp-small-chunks");
        engine.expect_credit(&req.id, 32).await;

        let mut expected = Vec::with_capacity(80);
        for idx in 0..80_u8 {
            expected.push(idx);
            let encoded = data_encoding::BASE64.encode(&[idx]);
            engine.send_chunk(&req.id, u64::from(idx), &encoded).await;
            engine.expect_credit(&req.id, 1).await;
        }
        engine
            .assert_no_message("exact max_bytes must not send $/cancel")
            .await;
        engine.reply_ok(&req.id, json!({ "size": 80 })).await;

        let bytes = await_handle(&mut call, "stream_export many small chunks")
            .await
            .expect("many small chunks within max_bytes must succeed");
        assert_eq!(bytes, expected);

        link.close().await;
    });
}

#[test]
fn stream_export_over_cap_cancels_immediately_and_returns_invalid_params_on_abort_or_raced_ok() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(1)).await;

        // Subcase A: Engine obeys CancelMode::Abort and answers call_cancelled -> invalid_params.
        let mut call_a = spawn_export(
            &tasks,
            &link,
            "exp-over-abort",
            10,
            CancellationToken::new(),
        );
        let req_a = engine.read_request().await;
        engine.expect_credit(&req_a.id, 32).await;
        engine
            .send_chunk(&req_a.id, 0, &data_encoding::BASE64.encode(b"123456"))
            .await;
        engine.expect_credit(&req_a.id, 1).await;
        // 6 + 5 = 11 > 10 -> immediate $/cancel, no credit.
        engine
            .send_chunk(&req_a.id, 6, &data_encoding::BASE64.encode(b"78901"))
            .await;
        engine.expect_cancel(&req_a.id).await;
        // Extra in-flight chunk ignored without duplicate $/cancel or credit.
        engine
            .send_chunk(&req_a.id, 11, &data_encoding::BASE64.encode(b"xyz"))
            .await;
        engine
            .assert_no_message("no duplicate $/cancel or credit after export over-cap")
            .await;
        engine
            .reply_error(
                &req_a.id,
                &cancelled_call(CancelledBy::Client, "export aborted"),
            )
            .await;

        let err_a = await_handle(&mut call_a, "export over cap abort")
            .await
            .expect_err("over-cap export returns invalid_params");
        assert_eq!(err_a.data.code, "invalid_params");
        assert!(
            err_a.message.contains("10 bytes"),
            "unexpected message: {}",
            err_a.message
        );

        // Subcase B: Engine races Message::Response after $/cancel -> still invalid_params.
        let mut call_b = spawn_export(&tasks, &link, "exp-over-race", 10, CancellationToken::new());
        let req_b = engine.read_request().await;
        engine.expect_credit(&req_b.id, 32).await;
        engine
            .send_chunk(&req_b.id, 0, &data_encoding::BASE64.encode(b"01234567890"))
            .await;
        engine.expect_cancel(&req_b.id).await;
        engine.reply_ok(&req_b.id, json!({ "size": 11 })).await;

        let err_b = await_handle(&mut call_b, "export over cap raced response")
            .await
            .expect_err("over-cap export with raced response still returns invalid_params");
        assert_eq!(err_b.data.code, "invalid_params");
        assert!(err_b.message.contains("10 bytes"));

        link.close().await;
    });
}

#[test]
fn stream_export_invalid_base64_cancels_immediately_and_surfaces_decode_error() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(4)).await;

        // Subcase A: Engine replies call_cancelled after $/cancel -> decode error surfaces.
        let mut call_a = spawn_export(
            &tasks,
            &link,
            "exp-bad-b64-abort",
            1024,
            CancellationToken::new(),
        );
        let req_a = engine.read_request().await;
        engine.expect_credit(&req_a.id, 32).await;
        engine
            .send_chunk(&req_a.id, 0, &data_encoding::BASE64.encode(b"ok"))
            .await;
        engine.expect_credit(&req_a.id, 1).await;
        engine.send_chunk(&req_a.id, 2, "not!!valid==base64").await;
        engine.expect_cancel(&req_a.id).await;
        engine
            .assert_no_message("no credit after invalid base64")
            .await;
        engine
            .reply_error(
                &req_a.id,
                &cancelled_call(CancelledBy::Client, "aborted on bad base64"),
            )
            .await;

        let err_a = await_handle(&mut call_a, "invalid base64 abort")
            .await
            .expect_err("invalid base64 returns decode error");
        assert_eq!(err_a.data.code, "connection_lost");
        assert!(
            err_a.message.contains("invalid base64 in export chunk"),
            "unexpected message: {}",
            err_a.message
        );

        // Subcase B: Engine races Message::Response -> decode error still surfaces.
        let mut call_b = spawn_export(
            &tasks,
            &link,
            "exp-bad-b64-race",
            1024,
            CancellationToken::new(),
        );
        let req_b = engine.read_request().await;
        engine.expect_credit(&req_b.id, 32).await;
        engine.send_chunk(&req_b.id, 0, "***bad***").await;
        engine.expect_cancel(&req_b.id).await;
        engine.reply_ok(&req_b.id, json!({ "size": 9 })).await;

        let err_b = await_handle(&mut call_b, "invalid base64 raced ok")
            .await
            .expect_err("invalid base64 with raced response still returns decode error");
        assert!(err_b.message.contains("invalid base64 in export chunk"));

        // Subcase C: Non-cancel engine error (export_not_found) propagates untouched.
        let mut call_c = spawn_export(&tasks, &link, "exp-missing", 1024, CancellationToken::new());
        let req_c = engine.read_request().await;
        engine.expect_credit(&req_c.id, 32).await;
        engine
            .reply_error(
                &req_c.id,
                &custom_error("export_not_found", "no such export"),
            )
            .await;
        let err_c = await_handle(&mut call_c, "export_not_found")
            .await
            .expect_err("export_not_found propagates");
        assert_eq!(err_c.data.code, "export_not_found");

        link.close().await;
    });
}

#[test]
fn stream_export_caller_cancel_before_and_after_local_cap_avoids_duplicate_cancel_and_frees_slot() {
    run_paused(|tasks| async move {
        let (link, mut engine) = connect_link(&tasks, Some(1)).await;

        // Caller cancel before cap sends one $/cancel and returns call_cancelled.
        let cancel_a = CancellationToken::new();
        let mut call_a = spawn_export(&tasks, &link, "exp-caller-cancel", 100, cancel_a.clone());
        let req_a = engine.read_request().await;
        engine.expect_credit(&req_a.id, 32).await;
        engine
            .send_chunk(&req_a.id, 0, &data_encoding::BASE64.encode(b"part"))
            .await;
        engine.expect_credit(&req_a.id, 1).await;
        cancel_a.cancel();
        let err_a = await_handle(&mut call_a, "export caller cancel")
            .await
            .expect_err("caller cancel fails");
        assert_eq!(err_a.data.code, "call_cancelled");
        engine.expect_cancel(&req_a.id).await;
        engine
            .reply_error(
                &req_a.id,
                &cancelled_call(CancelledBy::Client, "caller cancelled export"),
            )
            .await;

        // Local byte-cap cancel followed by concurrent caller cancel emits only one $/cancel
        // and frees the cap-1 slot cleanly on engine call_cancelled.
        let cancel_b = CancellationToken::new();
        let mut call_b = spawn_export(&tasks, &link, "exp-concurrent-cancel", 4, cancel_b.clone());
        let req_b = engine.read_request().await;
        engine.expect_credit(&req_b.id, 32).await;
        engine
            .send_chunk(&req_b.id, 0, &data_encoding::BASE64.encode(b"12345"))
            .await;
        engine.expect_cancel(&req_b.id).await;

        let mut waiting = spawn_report(&tasks, &link);
        cancel_b.cancel();
        let err_b = await_handle(&mut call_b, "export concurrent caller cancel")
            .await
            .expect_err("caller cancel returns call_cancelled");
        assert_eq!(err_b.data.code, "call_cancelled");
        engine
            .assert_no_message(
                "concurrent caller cancel after export cap must not duplicate $/cancel",
            )
            .await;

        engine
            .reply_error(
                &req_b.id,
                &cancelled_call(CancelledBy::Client, "export aborted"),
            )
            .await;
        let waiting_req = engine.read_request().await;
        assert_eq!(waiting_req.method, "run.report");
        engine
            .reply_ok(&waiting_req.id, json!({ "run_id": "run-1" }))
            .await;
        let report = await_handle(&mut waiting, "queued report after export slot release")
            .await
            .expect("queued report succeeds");
        assert_eq!(report["run_id"], "run-1");

        link.close().await;
    });
}
