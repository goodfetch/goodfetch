//! `open_run(run_id)`, `RunView`, Key-value store `keys()` & schema-typed
//! values (`schemars` + hand-written JSON Schema), and `Checkpoint` /
//! `RunTrace` `save_as(path)` + `stream()` (ADRs 0082, 0102, 0103 and 0116;
//! issue 1284): the `run-view-and-copies` client conformance case played
//! against the Scripted engine as a Daemon.

use std::path::Path;

use goodfetch_collie_client::schemars::{self, JsonSchema};
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    ClientConnection, Connection, ConnectionRuntime, Error, ErrorCode, RunView, Schema, StoredBytes,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::{DaemonEndpoint, HelloParams};
use goodfetch_protocol::run::{Lifecycle, RunId};
use goodfetch_test_support::{
    RuntimeFile, TestEnv, Tool, case_logs, engine_script, real_time_runtime, reported_address,
    tools,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::scripted_daemon::daemon_hello;
use crate::start::{code_group_retryable, failure};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct Book {
    title: String,
    pages: u32,
}

/// Compile-time proof: a generic function typed with `&impl Connection` calls
/// `open_run` on either Product.
#[expect(
    dead_code,
    reason = "compile-time proof of Connection::open_run trait member"
)]
fn open_from_connection(connection: &impl Connection, run_id: &RunId) -> Result<RunView, Error> {
    connection.open_run(run_id)
}

async fn collect_chunks(mut stream: goodfetch_collie_client::EventStream<Vec<u8>>) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        out.extend_from_slice(&chunk.unwrap());
    }
    out
}

async fn collect_strings(mut stream: goodfetch_collie_client::EventStream<String>) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(item) = stream.next().await {
        out.push(item.unwrap());
    }
    out
}

struct Played {
    schema_refused: Error,
    live_keys: Vec<String>,
    cp_saved: Vec<u8>,
    cp_streamed: Vec<u8>,
    trace_saved: Vec<u8>,
    trace_streamed: Vec<u8>,
    finished_progress_last: bool,
    finished_report_id: String,
    finished_trace_location: Option<String>,
    finished_book: Option<Book>,
    finished_manual: Option<Value>,
    finished_bytes: Option<StoredBytes>,
    finished_keys: Vec<String>,
    interrupted_lifecycle: Lifecycle,
    interrupted_error: Error,
    missing_error: Error,
}

async fn play_views(
    connection: &ClientConnection,
    book_schema: &Schema<Book>,
    manual_schema: &Schema<Value>,
) -> (
    bool,
    String,
    Option<String>,
    Option<Book>,
    Option<Value>,
    Option<StoredBytes>,
    Vec<String>,
    Lifecycle,
    Error,
    Error,
) {
    let finished_id = RunId::parse("finished-run").unwrap();
    let finished_view = connection.open_run(&finished_id).unwrap();
    let mut finished_progress = finished_view.progress();
    let mut finished_progress_last = false;
    while let Some(item) = finished_progress.next().await {
        finished_progress_last = item.unwrap().last;
    }
    let finished_report = finished_view.report().await.unwrap();
    let finished_trace = finished_view.trace().await.unwrap();
    let finished_kv = finished_view.key_value_store();
    let finished_book = finished_kv.get_with("item-a", book_schema).await.unwrap();
    let finished_manual = finished_kv
        .get_with("item-json", manual_schema)
        .await
        .unwrap();
    let finished_bytes = finished_kv.get_bytes("item-bin").await.unwrap();
    let finished_keys = collect_strings(finished_kv.keys(Some("item-"))).await;
    finished_view.close();

    let interrupted_id = RunId::parse("interrupted-run").unwrap();
    let interrupted_view = connection.open_run(&interrupted_id).unwrap();
    let mut interrupted_progress = interrupted_view.progress();
    let mut interrupted_lifecycle = Lifecycle::Running;
    while let Some(item) = interrupted_progress.next().await {
        interrupted_lifecycle = item.unwrap().lifecycle;
    }
    let interrupted_error = failure(interrupted_view.report().await);
    interrupted_view.close();

    let missing_id = RunId::parse("missing-run").unwrap();
    let missing_view = connection.open_run(&missing_id).unwrap();
    let missing_error = failure(missing_view.report().await);
    missing_view.close();

    (
        finished_progress_last,
        finished_report.run_id.as_str().to_owned(),
        finished_trace.map(|t| t.location().to_owned()),
        finished_book,
        finished_manual,
        finished_bytes,
        finished_keys,
        interrupted_lifecycle,
        interrupted_error,
        missing_error,
    )
}

async fn played(endpoint: DaemonEndpoint, hello: HelloParams, dir: &Path) -> Played {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        hello,
    )
    .await
    .unwrap();

    let run = connection.start().await.unwrap();
    let kv = run.key_value_store();

    let book_schema = Schema::<Book>::derived();
    let manual_schema = Schema::json(json!({
        "type": "object",
        "required": ["kind", "count"],
        "properties": {
            "kind": { "type": "string" },
            "count": { "type": "integer", "minimum": 1 }
        }
    }))
    .unwrap();

    // Schema refusal happens locally before sending anything on the wire.
    let schema_refused = failure(
        kv.set_with(
            "bad-manual",
            &json!({ "kind": "manual", "count": 0 }),
            &manual_schema,
        )
        .await,
    );

    kv.set_with(
        "item-a",
        &Book {
            title: "Dune".to_owned(),
            pages: 412,
        },
        &book_schema,
    )
    .await
    .unwrap();
    kv.set_with(
        "item-json",
        &json!({ "kind": "manual", "count": 2 }),
        &manual_schema,
    )
    .await
    .unwrap();
    kv.set_bytes("item-bin", b"hello".to_vec(), "application/octet-stream")
        .await
        .unwrap();
    let live_keys = collect_strings(kv.keys(Some("item-"))).await;

    let checkpoint = run.checkpoint().await.unwrap();
    let cp_path = dir.join("nested").join("cp.sqlite");
    checkpoint.save_as(&cp_path).await.unwrap();
    let cp_streamed = collect_chunks(checkpoint.stream()).await;

    let trace = run.trace().await.unwrap().expect("trace present");
    let trace_path = dir.join("nested").join("trace.zip");
    trace.save_as(&trace_path).await.unwrap();
    let trace_streamed = collect_chunks(trace.stream()).await;

    run.finish().await.unwrap();

    let (
        finished_progress_last,
        finished_report_id,
        finished_trace_location,
        finished_book,
        finished_manual,
        finished_bytes,
        finished_keys,
        interrupted_lifecycle,
        interrupted_error,
        missing_error,
    ) = play_views(&connection, &book_schema, &manual_schema).await;

    connection.close().await.unwrap();

    Played {
        schema_refused,
        live_keys,
        cp_saved: read_saved(&cp_path),
        cp_streamed,
        trace_saved: read_saved(&trace_path),
        trace_streamed,
        finished_progress_last,
        finished_report_id,
        finished_trace_location,
        finished_book,
        finished_manual,
        finished_bytes,
        finished_keys,
        interrupted_lifecycle,
        interrupted_error,
        missing_error,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the tiny saved files after the Run finishes"
)]
fn read_saved(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test writes the Scripted engine's script and reads its runtime file before any async worker runs"
)]
fn scripted_daemon_with_save_paths(
    env: &TestEnv,
    script: &str,
    hello: &HelloParams,
    out_dir: &Path,
) -> (goodfetch_test_support::Process, DaemonEndpoint) {
    let cp_path = out_dir.join("nested").join("cp.sqlite");
    let trace_path = out_dir.join("nested").join("trace.zip");
    let text = std::fs::read_to_string(engine_script(script))
        .unwrap()
        .replace(
            &serde_json::to_string("/work/out/cp.sqlite").unwrap(),
            &serde_json::to_string(&cp_path.to_string_lossy()).unwrap(),
        )
        .replace(
            &serde_json::to_string("/work/out/trace.zip").unwrap(),
            &serde_json::to_string(&trace_path.to_string_lossy()).unwrap(),
        );
    let mut played: Value = serde_json::from_str(&text).unwrap();
    played["steps"][0]["expect"]["params"] = serde_json::to_value(hello).unwrap();
    let path = env.folder().join("script.json");
    std::fs::write(&path, serde_json::to_vec(&played).unwrap()).unwrap();
    let scripted = tools()
        .unwrap()
        .path(Tool::ScriptedEngine)
        .unwrap()
        .to_owned();
    let mut command = env.process_command(scripted);
    command
        .arg("--script")
        .arg(&path)
        .args(["--mode", "socket"])
        .stderr(std::process::Stdio::null());
    let process = env.spawn(&mut command).unwrap();
    let reported = reported_address(&mut process.child()).unwrap();
    let runtime_file = reported.line["runtime_file"].as_str().unwrap();
    let found = RuntimeFile::read(runtime_file.as_ref()).unwrap();
    let endpoint = serde_json::from_value(serde_json::to_value(found.endpoint).unwrap()).unwrap();
    (process, endpoint)
}

// Covers: story:11-130, operation:run.trace, operation:checkpoint.save_as, operation:checkpoint.stream, operation:trace.save_as, operation:trace.stream, operation:key_value_store.keys
#[test]
fn run_view_and_copies_on_a_daemon() {
    let env = TestEnv::new();
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "run-view-and-copies",
        RustMode::Daemon,
    )
    .unwrap();
    let hello = daemon_hello();
    let (daemon, endpoint) = scripted_daemon_with_save_paths(
        &env,
        "sdk-rust/run/run-view-and-copies.json",
        &hello,
        env.home(),
    );
    let result = real_time_runtime().block_on(played(endpoint, hello, env.home()));
    let status = daemon.child().wait().unwrap();
    assert!(status.success(), "scripted daemon exited with {status}");

    case.check(
        "hand-written JSON Schema rejects invalid value locally with value_invalid",
        || {
            assert_eq!(
                code_group_retryable(&result.schema_refused),
                (ErrorCode::VALUE_INVALID, ErrorGroup::Program, false)
            );
        },
    );
    case.check(
        "KV keys() yields prefixed keys in order on live Run and RunView",
        || {
            assert_eq!(result.live_keys, vec!["item-a", "item-bin", "item-json"]);
            assert_eq!(
                result.finished_keys,
                vec!["item-a", "item-bin", "item-json"]
            );
        },
    );
    case.check(
        "Checkpoint.save_as and RunTrace.save_as write whole and stream() delivers the same bytes",
        || {
            assert_eq!(result.cp_saved, b"cp-bytes!!");
            assert_eq!(result.cp_streamed, b"cp-bytes!!");
            assert_eq!(result.trace_saved, b"trace-bytes!");
            assert_eq!(result.trace_streamed, b"trace-bytes!");
        },
    );
    case.check(
        "RunView on finished Run reads progress, report, trace, schemars & JSON Schema KV values, and bytes",
        || {
            assert!(result.finished_progress_last);
            assert_eq!(result.finished_report_id, "finished-run");
            assert_eq!(
                result.finished_trace_location.as_deref(),
                Some("/engine/finished-trace.zip")
            );
            assert_eq!(
                result.finished_book,
                Some(Book {
                    title: "Dune".to_owned(),
                    pages: 412,
                })
            );
            assert_eq!(
                result.finished_manual,
                Some(json!({ "kind": "manual", "count": 2 }))
            );
            assert_eq!(
                result.finished_bytes.as_ref().map(|b| (b.content.as_slice(), b.content_type.as_str())),
                Some((b"hello".as_slice(), "application/octet-stream"))
            );
        },
    );
    case.check(
        "RunView on interrupted Run raises run_interrupted and unknown ID raises run_not_found",
        || {
            assert_eq!(result.interrupted_lifecycle, Lifecycle::Stopped);
            assert_eq!(
                code_group_retryable(&result.interrupted_error),
                (ErrorCode::RUN_INTERRUPTED, ErrorGroup::Unavailable, false)
            );
            assert_eq!(
                code_group_retryable(&result.missing_error),
                (ErrorCode::RUN_NOT_FOUND, ErrorGroup::Program, false)
            );
        },
    );
}

/// Covers: `error:token_not_authorized`
#[test]
fn inspect_and_stop_runs_cover_mixed_outcomes_continuity_cancel_and_no_resend() {
    use std::pin::Pin;
    use std::time::Duration;

    use goodfetch_collie_client::transport::{Dial, ExposedDaemon, Link};
    use goodfetch_collie_client::{
        InspectRunOutcome, InspectRunsOptions, SelectionCancel, StopRunOutcome, StopRunTarget,
        StopRunsOptions,
    };
    use goodfetch_protocol::run::{Completeness, Presence, RunInstance, RunUsage, Verdict};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
    use tokio::sync::mpsc;
    use tokio_util::task::TaskTracker;

    use crate::connection::{hello, reply, said};

    struct TestDialer(mpsc::Sender<DuplexStream>);

    impl Dial for TestDialer {
        fn dial(
            &self,
        ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Link>> + Send + '_>> {
            let (client, peer) = tokio::io::duplex(32_768);
            let sent = self.0.try_send(peer).map_err(std::io::Error::other);
            Box::pin(async move {
                sent?;
                let (reader, writer) = tokio::io::split(client);
                Ok(Link::new(reader, writer))
            })
        }
    }

    fn json_reply(id: i64, result: &Value) -> Vec<u8> {
        let mut bytes =
            serde_json::to_vec(&json!({ "jsonrpc": "2.0", "id": id, "result": result })).unwrap();
        bytes.push(b'\n');
        bytes
    }

    fn json_error(id: i64, code: &str, group: &str, message: &str) -> Vec<u8> {
        let mut bytes = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32000,
                "message": message,
                "data": {
                    "code": code,
                    "group": group,
                    "retryable": false
                }
            }
        }))
        .unwrap();
        bytes.push(b'\n');
        bytes
    }

    goodfetch_test_support::runtime().block_on(async {
        let (dial_tx, mut dial_rx) = mpsc::channel::<DuplexStream>(64);
        let dialer = TestDialer(dial_tx);

        let (seen_tx, mut seen_rx) = mpsc::channel::<(String, Value)>(64);
        let (stop_in_flight_tx, mut stop_in_flight_rx) = mpsc::channel::<()>(4);
        let tasks = TaskTracker::new();

        let peer = tasks.spawn(async move {
            let p1 = dial_rx.recv().await.expect("first link dialed");
            let (p1_r, mut p1_w) = tokio::io::split(p1);
            let mut lines1 = BufReader::new(p1_r).lines();

            // 1. Greet link 1.
            let hello_line = lines1.next_line().await.unwrap().unwrap();
            let hello_resp = reply(&hello_line, &said());
            p1_w.write_all(&hello_resp).await.unwrap();

            // Drive link 1 until we drop the link on `run-drop-reply`.
            while let Some(line) = lines1.next_line().await.unwrap() {
                let req: Value = serde_json::from_str(&line).unwrap();
                let Some(id) = req.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                let method = req["method"].as_str().unwrap().to_owned();
                let params = req["params"].clone();
                let _ = seen_tx.try_send((method.clone(), params.clone()));

                let response: Vec<u8> = match method.as_str() {
                    "run.list" => {
                        let include_report = params
                            .get("include_report")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let mut result = json!({
                            "runs": [
                                {
                                    "run_id": "run-active",
                                    "location": "runs/run-active",
                                    "kind": "collie",
                                    "needs": "collie",
                                    "tags": [],
                                    "lifecycle": "running",
                                    "verdict": null,
                                    "completeness": null,
                                    "started_at": "2026-12-16T00:00:00Z",
                                    "ended_at": null,
                                    "owner": null,
                                    "presence": "present",
                                    "progress_message": null,
                                    "stop_reason": null,
                                    "replayed": false,
                                    "run_instance": "0123456789abcdef0123456789abcdef"
                                },
                                {
                                    "run_id": "run-finished",
                                    "location": "runs/run-finished",
                                    "kind": "collie",
                                    "needs": "collie",
                                    "tags": [],
                                    "lifecycle": "finished",
                                    "verdict": "verified",
                                    "completeness": "complete",
                                    "started_at": "2026-12-16T00:00:00Z",
                                    "ended_at": "2026-12-16T00:01:00Z",
                                    "owner": null,
                                    "presence": "present",
                                    "progress_message": null,
                                    "stop_reason": null,
                                    "replayed": false,
                                    "run_instance": "fedcba9876543210fedcba9876543210"
                                },
                                {
                                    "run_id": "run-erased",
                                    "location": "runs/run-erased",
                                    "kind": "collie",
                                    "needs": "collie",
                                    "tags": [],
                                    "lifecycle": "stopped",
                                    "verdict": "needs_review",
                                    "completeness": "incomplete",
                                    "started_at": "2026-12-16T00:00:00Z",
                                    "ended_at": "2026-12-16T00:02:00Z",
                                    "owner": null,
                                    "presence": "erased",
                                    "progress_message": null,
                                    "stop_reason": null,
                                    "replayed": false
                                }
                            ]
                        });
                        if include_report {
                            result["reports"] = json!({
                                "run-finished": {
                                    "status": "available",
                                    "report": {
                                        "run_id": "run-finished",
                                        "lifecycle": "finished",
                                        "verdict": "verified",
                                        "completeness": "complete",
                                        "started_at": "2026-12-16T00:00:00Z",
                                        "ended_at": "2026-12-16T00:01:00Z",
                                        "usage": serde_json::to_value(RunUsage::default()).unwrap(),
                                        "future_field": "kept-raw"
                                    }
                                },
                                "run-erased": {
                                    "status": "unavailable",
                                    "error": {
                                        "code": -32002,
                                        "message": "token lacks permission",
                                        "data": {
                                            "code": "token_not_authorized",
                                            "retryable": false
                                        }
                                    }
                                }
                            });
                        }
                        json_reply(id, &result)
                    }
                    "run.report" => {
                        panic!("inspect_runs must never call run.report (ADR 0102)");
                    }
                    "run.stop" => {
                        let run_id = params["run_id"].as_str().unwrap();
                        if run_id == "run-drop-reply" {
                            // Drop link 1 without answering so reconnect happens!
                            drop(p1_w);
                            drop(lines1);
                            break;
                        }
                        if run_id == "run-cancel-in-flight" {
                            let _ = stop_in_flight_tx.send(()).await;
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                        if run_id == "run-conflict" {
                            json_error(id, "run_conflict", "program", "run instance replaced")
                        } else if run_id == "run-denied" {
                            json_error(
                                id,
                                "token_not_authorized",
                                "refused",
                                "read-only token cannot stop",
                            )
                        } else {
                            json_reply(
                                id,
                                &json!({
                                    "run_id": run_id,
                                    "lifecycle": "stopped",
                                    "verdict": "needs_review",
                                    "completeness": "incomplete",
                                    "started_at": "2026-12-16T00:00:00Z",
                                    "ended_at": "2026-12-16T00:03:00Z",
                                    "usage": serde_json::to_value(RunUsage::default()).unwrap()
                                }),
                            )
                        }
                    }
                    _ => json_reply(id, &json!({})),
                };
                p1_w.write_all(&response).await.unwrap();
            }

            // Link 2: greet after reconnect and record anything sent.
            let Some(p2) = dial_rx.recv().await else {
                return;
            };
            let (p2_r, mut p2_w) = tokio::io::split(p2);
            let mut lines2 = BufReader::new(p2_r).lines();
            if let Ok(Some(hello2)) = lines2.next_line().await {
                let resp = reply(&hello2, &said());
                let _ = p2_w.write_all(&resp).await;
            }
            while let Ok(Some(line)) = lines2.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                if let Some(id) = req.get("id").and_then(Value::as_i64) {
                    let method = req["method"].as_str().unwrap().to_owned();
                    let params = req["params"].clone();
                    let _ = seen_tx.try_send((method, params));
                    let resp = json_reply(id, &json!({}));
                    let _ = p2_w.write_all(&resp).await;
                }
            }
        });

        let endpoint = Endpoint::Exposed(ExposedDaemon {
            host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into(),
            port: 7878,
            authority: "127.0.0.1:7878".to_owned(),
            tls: false,
            ca_file: None,
        });
        let network = Network::in_memory(dialer);
        let (connection, _said) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &network,
            &endpoint,
            hello(),
        )
        .await
        .expect("connect over in-memory dialer");

        // 1. Empty inspect_runs and stop_runs send 0 wire calls.
        assert!(
            connection
                .inspect_runs(&[], InspectRunsOptions::new())
                .await
                .is_empty()
        );
        assert!(
            connection
                .stop_runs(Vec::<StopRunTarget>::new(), StopRunsOptions::new())
                .await
                .is_empty()
        );
        assert!(seen_rx.try_recv().is_err());

        // 2. Mixed inspect_runs with include_report=true.
        let r_active = RunId::parse("run-active").unwrap();
        let r_finished = RunId::parse("run-finished").unwrap();
        let r_erased = RunId::parse("run-erased").unwrap();
        let r_missing = RunId::parse("run-unknown").unwrap();
        let inspected = connection
            .inspect_runs(
                &[
                    r_active.clone(),
                    r_finished.clone(),
                    r_erased.clone(),
                    r_missing.clone(),
                ],
                InspectRunsOptions::new().include_report(true),
            )
            .await;
        assert_eq!(inspected.len(), 4);
        assert!(matches!(
            &inspected[0],
            InspectRunOutcome::Inspected { row, report: None, .. }
            if row.lifecycle == Lifecycle::Running && row.presence == Presence::Present
        ));
        assert!(matches!(
            &inspected[1],
            InspectRunOutcome::Inspected { row, report: Some(report), .. }
            if row.lifecycle == Lifecycle::Finished
                && row.verdict == Some(Verdict::Verified)
                && row.completeness == Some(Completeness::Complete)
                && report.run_id == r_finished
                && report.raw()["future_field"] == "kept-raw"
        ));
        assert!(matches!(
            &inspected[2],
            InspectRunOutcome::Denied { error, .. }
            if error.code() == ErrorCode::TOKEN_NOT_AUTHORIZED
        ));
        assert!(matches!(&inspected[3], InspectRunOutcome::NotFound { .. }));

        // 3. stop_runs with continuity token, continuity mismatch, and authorization refusal.
        let inst = RunInstance::parse("0123456789abcdef0123456789abcdef").unwrap();
        let stopped = connection
            .stop_runs(
                vec![
                    StopRunTarget::new(r_active.clone()).expected_instance(inst.clone()),
                    StopRunTarget::new(RunId::parse("run-conflict").unwrap())
                        .expected_instance(inst),
                    StopRunTarget::new(RunId::parse("run-denied").unwrap()),
                ],
                StopRunsOptions::new(),
            )
            .await;
        assert!(matches!(&stopped[0], StopRunOutcome::Stopped { .. }));
        assert!(matches!(
            &stopped[1],
            StopRunOutcome::Refused {
                continuity_failed: true,
                error,
                ..
            } if error.code() == ErrorCode::RUN_CONFLICT
        ));
        assert!(matches!(
            &stopped[2],
            StopRunOutcome::Refused {
                continuity_failed: false,
                error,
                ..
            } if error.code() == ErrorCode::TOKEN_NOT_AUTHORIZED
        ));

        // 4. Midway cancellation distinguishes Stopped vs Uncertain (in-flight) vs Unsent.
        let cancel = SelectionCancel::new();
        let cancel_trigger = cancel.clone();
        let canceller = tasks.spawn(async move {
            let _ = stop_in_flight_rx.recv().await;
            cancel_trigger.cancel();
        });
        let cancelled_outcomes = connection
            .stop_runs(
                vec![
                    StopRunTarget::new(RunId::parse("run-ok-before-cancel").unwrap()),
                    StopRunTarget::new(RunId::parse("run-cancel-in-flight").unwrap()),
                    StopRunTarget::new(RunId::parse("run-unsent-after-cancel").unwrap()),
                ],
                StopRunsOptions::new().cancel(cancel),
            )
            .await;
        canceller.await.unwrap();
        assert!(matches!(
            &cancelled_outcomes[0],
            StopRunOutcome::Stopped { .. }
        ));
        assert!(matches!(
            &cancelled_outcomes[1],
            StopRunOutcome::Uncertain { error, .. }
            if error.code() == ErrorCode::CALL_CANCELLED
        ));
        assert!(matches!(
            &cancelled_outcomes[2],
            StopRunOutcome::Unsent { .. }
        ));

        // 5. Dropped stop reply triggers reconnect, but resend=false prevents wire replay!
        let drop_outcomes = connection
            .stop_runs(
                vec![StopRunTarget::new(RunId::parse("run-drop-reply").unwrap())],
                StopRunsOptions::new(),
            )
            .await;
        assert!(matches!(
            &drop_outcomes[0],
            StopRunOutcome::Uncertain { error, .. }
            if error.code() == ErrorCode::CONNECTION_LOST
        ));
        // Let reconnect settle and verify `run-drop-reply` was sent strictly ONCE.
        tokio::time::advance(Duration::from_millis(500)).await;
        tokio::task::yield_now().await;
        {
            let mut methods = Vec::new();
            while let Ok(entry) = seen_rx.try_recv() {
                methods.push(entry);
            }
            let drop_sends = methods
                .iter()
                .filter(|(m, p)| m == "run.stop" && p["run_id"] == "run-drop-reply")
                .count();
            assert_eq!(drop_sends, 1, "no automatic transport resend on stop_runs");
            let unsent_sends = methods
                .iter()
                .filter(|(m, p)| m == "run.stop" && p["run_id"] == "run-unsent-after-cancel")
                .count();
            assert_eq!(unsent_sends, 0, "unsent target must not be sent");
            let report_sends = methods.iter().filter(|(m, _)| m == "run.report").count();
            assert_eq!(
                report_sends, 0,
                "inspect_runs must send zero run.report calls"
            );
            let list_sends = methods.iter().filter(|(m, _)| m == "run.list").count();
            assert_eq!(list_sends, 1, "4 runs must fit in one run.list batch");
            let start_sends = methods
                .iter()
                .filter(|(m, _)| m.rsplit('.').next() == Some("start"))
                .count();
            assert_eq!(start_sends, 0, "inspect/stop must issue zero starts");
        }

        connection.close().await.unwrap();
        peer.abort();
        tasks.close();
        tasks.wait().await;
    });
}

struct BlockingTestDialer(tokio::sync::mpsc::Sender<tokio::io::DuplexStream>);

impl goodfetch_collie_client::transport::Dial for BlockingTestDialer {
    fn dial(
        &self,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<
                    Output = std::io::Result<goodfetch_collie_client::transport::Link>,
                > + Send
                + '_,
        >,
    > {
        let (client, peer) = tokio::io::duplex(32_768);
        let sent = self.0.try_send(peer).map_err(std::io::Error::other);
        Box::pin(async move {
            sent?;
            let (reader, writer) = tokio::io::split(client);
            Ok(goodfetch_collie_client::transport::Link::new(
                reader, writer,
            ))
        })
    }
}

struct BlockingTestConn(goodfetch_collie_client::blocking::ClientConnection);

impl goodfetch_collie_client::blocking::Connection for BlockingTestConn {
    fn start(&self) -> goodfetch_collie_client::blocking::Start {
        self.0.start()
    }

    fn start_recipe(&self, recipe: &str) -> goodfetch_collie_client::blocking::HandlerlessStart {
        self.0.start_recipe(recipe)
    }

    fn start_catalog_run(
        &self,
        target: goodfetch_protocol::run::CatalogTarget,
    ) -> goodfetch_collie_client::blocking::HandlerlessStart {
        self.0.start_catalog_run(target)
    }

    fn open_run(
        &self,
        run_id: &RunId,
    ) -> Result<goodfetch_collie_client::blocking::RunView, Error> {
        self.0.open_run(run_id)
    }

    fn schedules(&self) -> goodfetch_collie_client::blocking::Schedules {
        unreachable!("unused in blocking selection test")
    }

    fn identities(&self) -> goodfetch_collie_client::blocking::Identities {
        unreachable!("unused in blocking selection test")
    }

    fn call(&self, operation: &str) -> goodfetch_collie_client::blocking::RawCall {
        self.0.raw_call(operation)
    }

    fn explain_settings(
        &self,
    ) -> goodfetch_collie_client::blocking::Query<
        goodfetch_protocol::settings::SettingsExplanation,
        goodfetch_protocol::settings::ConfigExplainParams,
    > {
        self.0.explain_settings()
    }

    fn convert(
        &self,
        params: &goodfetch_protocol::convert::ConvertParams,
    ) -> goodfetch_collie_client::blocking::Call<goodfetch_protocol::convert::ConvertResult> {
        self.0.convert(params)
    }

    fn close(&self) -> Result<(), Error> {
        self.0.close()
    }
}

fn blocking_json_reply(id: i64, result: &Value) -> Vec<u8> {
    let mut bytes =
        serde_json::to_vec(&json!({ "jsonrpc": "2.0", "id": id, "result": result })).unwrap();
    bytes.push(b'\n');
    bytes
}

#[test]
fn blocking_inspect_runs_cancels_promptly_mid_report() {
    use std::time::Duration;

    use goodfetch_collie_client::blocking::{self, Connection as BlockingConnection};
    use goodfetch_collie_client::transport::ExposedDaemon;
    use goodfetch_collie_client::{InspectRunOutcome, InspectRunsOptions, SelectionCancel};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
    use tokio::sync::{mpsc, oneshot};
    use tokio_util::task::TaskTracker;

    use crate::connection::{hello, reply, said};

    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let handle = runtime.handle().clone();
    let (dial_tx, mut dial_rx) = mpsc::channel::<DuplexStream>(8);
    let (report_seen_tx, report_seen_rx) = oneshot::channel::<()>();
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let tasks = TaskTracker::new();

    let peer = tasks.spawn_on(
        async move {
            let p1 = dial_rx.recv().await.expect("link dialed");
            let (p1_r, mut p1_w) = tokio::io::split(p1);
            let mut lines = BufReader::new(p1_r).lines();

            let hello_line = lines.next_line().await.unwrap().unwrap();
            p1_w.write_all(&reply(&hello_line, &said())).await.unwrap();

            let mut report_seen_tx = Some(report_seen_tx);
            let mut release_rx = Some(release_rx);
            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let Some(id) = req.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                let method = req["method"].as_str().unwrap();
                let response = match method {
                    "run.list" => {
                        assert_eq!(req["params"]["include_report"], json!(true));
                        if let Some(tx) = report_seen_tx.take() {
                            let _ = tx.send(());
                        }
                        if let Some(rx) = release_rx.take() {
                            let _ = tokio::time::timeout(Duration::from_millis(400), rx).await;
                        }
                        blocking_json_reply(
                            id,
                            &json!({
                                "runs": [
                                    {
                                        "run_id": "run-hanging",
                                        "location": "runs/run-hanging",
                                        "kind": "collie",
                                        "needs": "collie",
                                        "tags": [],
                                        "lifecycle": "finished",
                                        "verdict": "verified",
                                        "completeness": "complete",
                                        "started_at": "2026-12-16T00:00:00Z",
                                        "ended_at": "2026-12-16T00:01:00Z",
                                        "owner": null,
                                        "presence": "present",
                                        "progress_message": null,
                                        "stop_reason": null,
                                        "replayed": false
                                    },
                                    {
                                        "run_id": "run-after",
                                        "location": "runs/run-after",
                                        "kind": "collie",
                                        "needs": "collie",
                                        "tags": [],
                                        "lifecycle": "finished",
                                        "verdict": "verified",
                                        "completeness": "complete",
                                        "started_at": "2026-12-16T00:00:00Z",
                                        "ended_at": "2026-12-16T00:01:00Z",
                                        "owner": null,
                                        "presence": "present",
                                        "progress_message": null,
                                        "stop_reason": null,
                                        "replayed": false
                                    }
                                ]
                            }),
                        )
                    }
                    "run.report" => {
                        panic!("blocking::inspect_runs must never call run.report (ADR 0102)");
                    }
                    _ => blocking_json_reply(id, &json!({})),
                };
                if p1_w.write_all(&response).await.is_err() {
                    break;
                }
            }
        },
        &handle,
    );

    let endpoint = Endpoint::Exposed(ExposedDaemon {
        host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into(),
        port: 7878,
        authority: "127.0.0.1:7878".to_owned(),
        tls: false,
        ca_file: None,
    });
    let network = Network::in_memory(BlockingTestDialer(dial_tx));
    let (async_conn, _said) = runtime
        .block_on(ClientConnection::open(
            ConnectionRuntime::driven(handle.clone()),
            &network,
            &endpoint,
            hello(),
        ))
        .expect("connect over in-memory dialer");
    let blocking_conn = BlockingTestConn(blocking::ClientConnection::from(async_conn));

    let cancel = SelectionCancel::new();
    let cancel_trigger = cancel.clone();
    let canceller = tasks.spawn_on(
        async move {
            let _ = report_seen_rx.await;
            cancel_trigger.cancel();
        },
        &handle,
    );

    let r_hanging = RunId::parse("run-hanging").unwrap();
    let r_after = RunId::parse("run-after").unwrap();
    let outcomes = blocking::inspect_runs(
        &blocking_conn,
        &[r_hanging.clone(), r_after.clone()],
        InspectRunsOptions::new()
            .include_report(true)
            .cancel(cancel),
    );
    let _ = release_tx.send(());

    assert_eq!(outcomes.len(), 2);
    assert!(
        matches!(&outcomes[0], InspectRunOutcome::Cancelled { run_id } if run_id == &r_hanging),
        "in-flight run.report must cancel promptly, got {:?}",
        outcomes[0]
    );
    assert!(
        matches!(&outcomes[1], InspectRunOutcome::Cancelled { run_id } if run_id == &r_after),
        "subsequent run must cancel without running, got {:?}",
        outcomes[1]
    );

    blocking_conn.close().unwrap();
    peer.abort();
    runtime.block_on(async {
        let _ = canceller.await;
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn blocking_start_selection_enforces_max_concurrency_cancel_authorize_detached_no_resend_and_stale_review()
 {
    use std::time::Duration;

    use goodfetch_collie_client::blocking::{self, Connection as BlockingConnection};
    use goodfetch_collie_client::transport::ExposedDaemon;
    use goodfetch_collie_client::{
        DispatchDecision, RunSelection, SelectedRunSpec, SelectionCancel, StartOutcome,
        StartSelectionOptions, UnsentReason,
    };
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
    use tokio::sync::{mpsc, oneshot};
    use tokio_util::task::TaskTracker;

    use crate::connection::{hello, reply, said};

    struct UntouchedConn;

    impl BlockingConnection for UntouchedConn {
        fn start(&self) -> blocking::Start {
            panic!("must not touch connection on stale, empty, or pre-cancelled review");
        }

        fn start_recipe(&self, _recipe: &str) -> blocking::HandlerlessStart {
            panic!("must not touch connection on stale, empty, or pre-cancelled review");
        }

        fn start_catalog_run(
            &self,
            _target: goodfetch_protocol::run::CatalogTarget,
        ) -> blocking::HandlerlessStart {
            panic!("must not touch connection on stale, empty, or pre-cancelled review");
        }

        fn open_run(&self, _run_id: &RunId) -> Result<blocking::RunView, Error> {
            panic!("must not touch connection");
        }

        fn schedules(&self) -> blocking::Schedules {
            panic!("must not touch connection");
        }

        fn identities(&self) -> blocking::Identities {
            panic!("must not touch connection");
        }

        fn call(&self, _operation: &str) -> blocking::RawCall {
            panic!("must not touch connection");
        }

        fn explain_settings(
            &self,
        ) -> blocking::Query<
            goodfetch_protocol::settings::SettingsExplanation,
            goodfetch_protocol::settings::ConfigExplainParams,
        > {
            panic!("must not touch connection");
        }

        fn convert(
            &self,
            _params: &goodfetch_protocol::convert::ConvertParams,
        ) -> blocking::Call<goodfetch_protocol::convert::ConvertResult> {
            panic!("must not touch connection");
        }

        fn close(&self) -> Result<(), Error> {
            panic!("must not touch connection");
        }
    }

    // 1. Empty, stale, and pre-cancelled reviews return without touching the Connection.
    let empty_sel = RunSelection::new();
    let empty_review = empty_sel.review();
    assert!(
        blocking::start_selection(
            &UntouchedConn,
            &empty_sel,
            &empty_review,
            StartSelectionOptions::new().max_concurrency(2),
        )
        .unwrap()
        .is_empty()
    );

    let mut stale_sel = RunSelection::new();
    stale_sel.add(SelectedRunSpec::run());
    let stale_review = stale_sel.review();
    stale_sel.add(SelectedRunSpec::recipe("other").detached(true));
    let stale_err = blocking::start_selection(
        &UntouchedConn,
        &stale_sel,
        &stale_review,
        StartSelectionOptions::new(),
    )
    .unwrap_err();
    assert_eq!(stale_err.code().as_str(), "invalid_params");

    let fresh_review = stale_sel.review();
    let pre_cancel = SelectionCancel::new();
    pre_cancel.cancel();
    let pre_cancelled = blocking::start_selection(
        &UntouchedConn,
        &stale_sel,
        &fresh_review,
        StartSelectionOptions::new()
            .max_concurrency(2)
            .cancel(pre_cancel),
    )
    .unwrap();
    assert_eq!(pre_cancelled.len(), 2);
    assert!(pre_cancelled.iter().all(|outcome| {
        matches!(
            outcome,
            StartOutcome::Unsent {
                reason: UnsentReason::Cancelled,
                error: None,
                ..
            }
        )
    }));

    // Prepare selections for phases 2 (concurrency + authorize + detached), 3 (cancel), and 4 (no_resend).
    let mut conc_sel = RunSelection::new();
    conc_sel.add(SelectedRunSpec::run().label("run-a"));
    conc_sel.add(
        SelectedRunSpec::recipe("checkout")
            .detached(true)
            .label("recipe-b"),
    );
    conc_sel.add(SelectedRunSpec::run().label("denied-c"));
    let conc_review = conc_sel.review();
    let conc_ids: Vec<String> = conc_review
        .planned()
        .iter()
        .map(|entry| entry.run_id.as_str().to_owned())
        .collect();

    let mut cancel_sel = RunSelection::new();
    for index in 0..4 {
        cancel_sel.add(SelectedRunSpec::run().label(format!("cancel-{index}")));
    }
    let cancel_review = cancel_sel.review();
    let cancel_ids: Vec<String> = cancel_review
        .planned()
        .iter()
        .map(|entry| entry.run_id.as_str().to_owned())
        .collect();

    let mut drop_sel = RunSelection::new();
    drop_sel.add(SelectedRunSpec::run().label("drop-no-resend"));
    let drop_review = drop_sel.review();
    let drop_run_id = drop_review.planned()[0].run_id.as_str().to_owned();

    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let handle = runtime.handle().clone();
    let (dial_tx, mut dial_rx) = mpsc::channel::<DuplexStream>(8);
    let (cancel_ready_tx, cancel_ready_rx) = oneshot::channel::<()>();
    let (relinked_tx, relinked_rx) = oneshot::channel::<()>();
    let (seen_tx, mut seen_rx) = mpsc::channel::<(String, Value)>(64);
    let tasks = TaskTracker::new();

    let peer_conc_ids = conc_ids.clone();
    let peer_cancel_ids = cancel_ids.clone();
    let peer_drop_id = drop_run_id.clone();
    let peer = tasks.spawn_on(
        async move {
            let p1 = dial_rx.recv().await.expect("link 1 dialed");
            let (p1_r, mut p1_w) = tokio::io::split(p1);
            let mut lines1 = BufReader::new(p1_r).lines();

            let hello_line = lines1.next_line().await.unwrap().unwrap();
            p1_w.write_all(&reply(&hello_line, &said())).await.unwrap();

            let mut conc_held: Vec<(i64, String)> = Vec::new();
            let mut cancel_in_flight = 0usize;
            let mut cancel_ready_tx = Some(cancel_ready_tx);

            while let Ok(Some(line)) = lines1.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let Some(id) = req.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                let method = req["method"].as_str().unwrap().to_owned();
                let params = req["params"].clone();
                if matches!(
                    method.as_str(),
                    "run.start" | "recipe.start" | "catalog_run.start"
                ) {
                    let _ = seen_tx.try_send((method.clone(), params.clone()));
                }

                let run_id = params["run_id"].as_str().unwrap_or_default().to_owned();
                if peer_conc_ids.contains(&run_id) {
                    // Hold the first request until BOTH concurrent starts arrive before replying.
                    conc_held.push((id, run_id));
                    if conc_held.len() == 2 {
                        for (held_id, held_run_id) in conc_held.drain(..) {
                            let resp = blocking_json_reply(
                                held_id,
                                &json!({
                                    "run_id": held_run_id,
                                    "started_as": "new",
                                    "lifecycle": "running",
                                    "needs": "collie"
                                }),
                            );
                            if p1_w.write_all(&resp).await.is_err() {
                                break;
                            }
                        }
                    }
                    continue;
                }

                if peer_cancel_ids.contains(&run_id) {
                    cancel_in_flight += 1;
                    if cancel_in_flight == 2
                        && let Some(tx) = cancel_ready_tx.take()
                    {
                        let _ = tx.send(());
                    }
                    // Never reply; cancellation must abort both in-flight starts and prevent queued ones.
                    continue;
                }

                if run_id == peer_drop_id {
                    // Drop link 1 without answering so reconnect happens; no_resend must suppress replay.
                    drop(p1_w);
                    drop(lines1);
                    break;
                }

                let resp = blocking_json_reply(id, &json!({}));
                if p1_w.write_all(&resp).await.is_err() {
                    break;
                }
            }

            // Link 2: greet after reconnect and record any replayed start.
            let Some(p2) = dial_rx.recv().await else {
                return;
            };
            let (p2_r, mut p2_w) = tokio::io::split(p2);
            let mut lines2 = BufReader::new(p2_r).lines();
            if let Ok(Some(hello2)) = lines2.next_line().await {
                let _ = p2_w.write_all(&reply(&hello2, &said())).await;
                let _ = relinked_tx.send(());
            }
            while let Ok(Some(line)) = lines2.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let Some(id) = req.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                let method = req["method"].as_str().unwrap().to_owned();
                let params = req["params"].clone();
                if matches!(
                    method.as_str(),
                    "run.start" | "recipe.start" | "catalog_run.start"
                ) {
                    let _ = seen_tx.try_send((method, params));
                }
                let _ = p2_w.write_all(&blocking_json_reply(id, &json!({}))).await;
            }
        },
        &handle,
    );

    let endpoint = Endpoint::Exposed(ExposedDaemon {
        host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into(),
        port: 7878,
        authority: "127.0.0.1:7878".to_owned(),
        tls: false,
        ca_file: None,
    });
    let network = Network::in_memory(BlockingTestDialer(dial_tx));
    let (async_conn, _said) = runtime
        .block_on(ClientConnection::open(
            ConnectionRuntime::driven(handle.clone()),
            &network,
            &endpoint,
            hello(),
        ))
        .expect("connect over in-memory dialer");
    let blocking_conn = BlockingTestConn(blocking::ClientConnection::from(async_conn));

    // 2. max_concurrency > 1 dispatches entry 0 and entry 1 simultaneously, preserves detached, and honors authorize.
    let conc_outcomes = blocking::start_selection(
        &blocking_conn,
        &conc_sel,
        &conc_review,
        StartSelectionOptions::new()
            .max_concurrency(2)
            .dispatch_timeout(Duration::from_secs(2))
            .authorize(|planned| {
                if planned.spec.label.as_deref() == Some("denied-c") {
                    DispatchDecision::permission_revoked("permission revoked before dispatch")
                } else {
                    DispatchDecision::allow()
                }
            }),
    )
    .expect("concurrent blocking start_selection");
    assert_eq!(conc_outcomes.len(), 3);
    assert!(
        matches!(&conc_outcomes[0], StartOutcome::Started { position: 0, .. }),
        "entry 0 must start concurrently, got {:?}",
        conc_outcomes[0]
    );
    assert!(
        matches!(&conc_outcomes[1], StartOutcome::Started { position: 1, .. }),
        "entry 1 (detached recipe) must start concurrently, got {:?}",
        conc_outcomes[1]
    );
    assert!(
        matches!(
            &conc_outcomes[2],
            StartOutcome::Unsent {
                position: 2,
                reason: UnsentReason::PermissionRevoked { .. },
                error: None,
                ..
            }
        ),
        "entry 2 must be denied unsent by authorize, got {:?}",
        conc_outcomes[2]
    );
    let mut recorded: Vec<(String, Value)> = Vec::new();
    let drain_seen = |rx: &mut mpsc::Receiver<(String, Value)>, out: &mut Vec<(String, Value)>| {
        while let Ok(entry) = rx.try_recv() {
            out.push(entry);
        }
    };
    drain_seen(&mut seen_rx, &mut recorded);
    assert!(
        recorded.iter().any(|(method, params)| {
            method == "recipe.start"
                && params["run_id"] == conc_ids[1]
                && params["detached"] == json!(true)
        }),
        "detached recipe.start must preserve detached=true: {recorded:?}"
    );
    assert!(
        !recorded
            .iter()
            .any(|(_, params)| params["run_id"] == conc_ids[2]),
        "denied entry must produce zero wire sends: {recorded:?}"
    );

    // 3. SelectionCancel aborts in-flight starts as Uncertain and semaphore-waiting entries as Unsent::Cancelled.
    let cancel = SelectionCancel::new();
    let cancel_trigger = cancel.clone();
    let canceller = tasks.spawn_on(
        async move {
            let ready = tokio::time::timeout(Duration::from_secs(2), cancel_ready_rx).await;
            cancel_trigger.cancel();
            ready
                .expect("both in-flight starts should reach peer within 2s")
                .expect("peer should signal cancel_ready");
        },
        &handle,
    );
    let cancel_outcomes = blocking::start_selection(
        &blocking_conn,
        &cancel_sel,
        &cancel_review,
        StartSelectionOptions::new()
            .max_concurrency(2)
            .cancel(cancel),
    )
    .expect("cancelled blocking start_selection");
    runtime
        .block_on(canceller)
        .expect("canceller task should finish without panicking");
    assert_eq!(cancel_outcomes.len(), 4);
    let cancel_uncertain = cancel_outcomes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome,
                StartOutcome::Uncertain { error, .. }
                if error.code() == ErrorCode::CALL_CANCELLED
            )
        })
        .count();
    let cancel_unsent = cancel_outcomes
        .iter()
        .filter(|outcome| {
            matches!(
                outcome,
                StartOutcome::Unsent {
                    reason: UnsentReason::Cancelled,
                    error: None,
                    ..
                }
            )
        })
        .count();
    assert_eq!(
        (cancel_uncertain, cancel_unsent),
        (2, 2),
        "expected 2 in-flight Uncertain + 2 semaphore-waiting Unsent::Cancelled, got {cancel_outcomes:?}"
    );
    drain_seen(&mut seen_rx, &mut recorded);
    let sent_cancel_ids = recorded
        .iter()
        .filter(|(_, params)| {
            params["run_id"]
                .as_str()
                .is_some_and(|id| cancel_ids.iter().any(|expected| expected == id))
        })
        .count();
    assert_eq!(
        sent_cancel_ids, 2,
        "semaphore-waiting cancelled entries must send zero wire requests"
    );

    // 4. Dropped reply triggers reconnect, but no_resend keeps wire sends at strictly 1 and classifies Uncertain.
    let drop_outcomes = blocking::start_selection(
        &blocking_conn,
        &drop_sel,
        &drop_review,
        StartSelectionOptions::new().max_concurrency(2),
    )
    .expect("dropped blocking start_selection");
    assert_eq!(drop_outcomes.len(), 1);
    assert!(
        matches!(
            &drop_outcomes[0],
            StartOutcome::Uncertain { error, .. }
            if error.code() == ErrorCode::CONNECTION_LOST
        ),
        "dropped start must be Uncertain(CONNECTION_LOST), got {:?}",
        drop_outcomes[0]
    );
    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), relinked_rx)
            .await
            .expect("reconnect should complete within 2s")
            .expect("peer should signal relink");
        tokio::task::yield_now().await;
    });
    drain_seen(&mut seen_rx, &mut recorded);
    let drop_sends = recorded
        .iter()
        .filter(|(_, params)| params["run_id"] == drop_run_id)
        .count();
    assert_eq!(
        drop_sends, 1,
        "no_resend must prevent replaying dropped start after reconnect"
    );

    // Drop handles from phase 2 before closing connection cleanly.
    drop(conc_outcomes);
    blocking_conn.close().unwrap();
    peer.abort();
    runtime.block_on(async {
        tasks.close();
        tasks.wait().await;
    });
}

#[test]
fn inspect_runs_batches_over_256_unique_ids_deduplicates_preserves_order_and_cancels_between_batches()
 {
    use std::sync::Arc;

    use goodfetch_collie_client::blocking::{self, Connection as BlockingConnection};
    use goodfetch_collie_client::transport::ExposedDaemon;
    use goodfetch_collie_client::{InspectRunOutcome, InspectRunsOptions, SelectionCancel};
    use goodfetch_protocol::run::{Lifecycle, Presence, RUN_LIST_REPORT_LIMIT, RunUsage};
    use goodfetch_sync::Mutex;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
    use tokio::sync::mpsc;
    use tokio_util::task::TaskTracker;

    use crate::connection::{hello, reply, said};

    let runtime = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    let handle = runtime.handle().clone();
    let (dial_tx, mut dial_rx) = mpsc::channel::<DuplexStream>(8);
    let recorded_batches: Arc<Mutex<Vec<(usize, bool)>>> = Arc::new(Mutex::new(Vec::new()));
    let cancel_on_second_batch: Arc<Mutex<Option<(usize, SelectionCancel)>>> =
        Arc::new(Mutex::new(None));
    let peer_batches = Arc::clone(&recorded_batches);
    let peer_cancel = Arc::clone(&cancel_on_second_batch);
    let tasks = TaskTracker::new();

    let peer = tasks.spawn_on(
        async move {
            let p1 = dial_rx.recv().await.expect("link dialed");
            let (p1_r, mut p1_w) = tokio::io::split(p1);
            let mut lines = BufReader::new(p1_r).lines();

            let hello_line = lines.next_line().await.unwrap().unwrap();
            p1_w.write_all(&reply(&hello_line, &said())).await.unwrap();

            while let Ok(Some(line)) = lines.next_line().await {
                let req: Value = serde_json::from_str(&line).unwrap();
                let Some(id) = req.get("id").and_then(Value::as_i64) else {
                    continue;
                };
                let method = req["method"].as_str().unwrap();
                assert_ne!(
                    method, "run.report",
                    "inspect_runs must never call run.report (ADR 0102)"
                );
                assert_eq!(method, "run.list");
                let ids: Vec<String> = req["params"]["run_ids"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v.as_str().unwrap().to_owned())
                    .collect();
                let include_report = req["params"]
                    .get("include_report")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                assert!(
                    ids.len() <= RUN_LIST_REPORT_LIMIT,
                    "batch exceeded limit: {}",
                    ids.len()
                );
                peer_batches.lock().push((ids.len(), include_report));

                let mut runs = Vec::new();
                let mut reports = serde_json::Map::new();
                for run_id in &ids {
                    if run_id == "run-not-found" {
                        continue;
                    }
                    let presence = if run_id == "run-missing" {
                        "missing"
                    } else {
                        "present"
                    };
                    runs.push(json!({
                        "run_id": run_id,
                        "location": format!("runs/{run_id}"),
                        "kind": "collie",
                        "needs": "collie",
                        "tags": [],
                        "lifecycle": "finished",
                        "verdict": "verified",
                        "completeness": "complete",
                        "started_at": "2026-12-16T00:00:00Z",
                        "ended_at": "2026-12-16T00:01:00Z",
                        "owner": null,
                        "presence": presence,
                        "progress_message": null,
                        "stop_reason": null,
                        "replayed": false
                    }));
                    if include_report {
                        if run_id == "run-corrupt" {
                            reports.insert(
                                run_id.clone(),
                                json!({
                                    "status": "unavailable",
                                    "error": {
                                        "code": -32007,
                                        "message": "corrupt run report",
                                        "data": {
                                            "code": "run_state_corrupt",
                                            "retryable": false
                                        }
                                    }
                                }),
                            );
                        } else if run_id != "run-missing" {
                            reports.insert(
                                run_id.clone(),
                                json!({
                                    "status": "available",
                                    "report": {
                                        "run_id": run_id,
                                        "lifecycle": "finished",
                                        "verdict": "verified",
                                        "completeness": "complete",
                                        "started_at": "2026-12-16T00:00:00Z",
                                        "ended_at": "2026-12-16T00:01:00Z",
                                        "usage": serde_json::to_value(RunUsage::default()).unwrap(),
                                        "extra_tag": run_id
                                    }
                                }),
                            );
                        }
                    }
                }
                let mut result = json!({ "runs": runs });
                if !reports.is_empty() {
                    result["reports"] = Value::Object(reports);
                }
                let cancel_now = {
                    let mut guard = peer_cancel.lock();
                    match guard.as_mut() {
                        Some((remaining, _)) if *remaining > 1 => {
                            *remaining -= 1;
                            None
                        }
                        Some(_) => guard.take().map(|(_, cancel)| cancel),
                        None => None,
                    }
                };
                if let Some(cancel) = cancel_now {
                    cancel.cancel();
                    continue;
                }
                let response = blocking_json_reply(id, &result);
                if p1_w.write_all(&response).await.is_err() {
                    break;
                }
            }
        },
        &handle,
    );

    let endpoint = Endpoint::Exposed(ExposedDaemon {
        host: std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into(),
        port: 7878,
        authority: "127.0.0.1:7878".to_owned(),
        tls: false,
        ca_file: None,
    });
    let network = Network::in_memory(BlockingTestDialer(dial_tx));
    let (async_conn, _said) = runtime
        .block_on(ClientConnection::open(
            ConnectionRuntime::driven(handle.clone()),
            &network,
            &endpoint,
            hello(),
        ))
        .expect("connect over in-memory dialer");
    let blocking_conn = BlockingTestConn(blocking::ClientConnection::from(async_conn.clone()));

    // Build 260 unique IDs + 3 duplicates interspersed (total 263 inputs).
    let mut input: Vec<RunId> = Vec::with_capacity(263);
    input.push(RunId::parse("run-corrupt").unwrap());
    input.push(RunId::parse("run-missing").unwrap());
    input.push(RunId::parse("run-not-found").unwrap());
    for i in 0..257 {
        input.push(RunId::parse(&format!("run-{i:03}")).unwrap());
    }
    // Repeat first, corrupt, and last IDs at the tail.
    input.push(RunId::parse("run-000").unwrap());
    input.push(RunId::parse("run-corrupt").unwrap());
    input.push(RunId::parse("run-256").unwrap());
    assert_eq!(input.len(), 263);

    // 1. Async ClientConnection::inspect_runs batches into 256 + 4 = 2 calls.
    let async_outcomes = runtime
        .block_on(async_conn.inspect_runs(&input, InspectRunsOptions::new().include_report(true)));
    assert_eq!(async_outcomes.len(), 263);
    assert_eq!(*recorded_batches.lock(), vec![(256, true), (4, true)]);
    assert!(matches!(
        &async_outcomes[0],
        InspectRunOutcome::Inspected {
            run_id,
            report: None,
            report_error: Some(err),
            ..
        } if run_id.as_str() == "run-corrupt" && err.code().as_str() == "run_state_corrupt"
    ));
    assert!(matches!(
        &async_outcomes[1],
        InspectRunOutcome::Inspected {
            run_id,
            row,
            report: None,
            report_error: None,
        } if run_id.as_str() == "run-missing" && row.presence == Presence::Missing
    ));
    assert!(matches!(
        &async_outcomes[2],
        InspectRunOutcome::NotFound { run_id } if run_id.as_str() == "run-not-found"
    ));
    assert!(matches!(
        &async_outcomes[3],
        InspectRunOutcome::Inspected {
            run_id,
            row,
            report: Some(report),
            report_error: None,
        } if run_id.as_str() == "run-000"
            && row.lifecycle == Lifecycle::Finished
            && report.raw()["extra_tag"] == "run-000"
    ));
    // Duplicates at tail preserve order and outcomes.
    assert!(matches!(
        &async_outcomes[260],
        InspectRunOutcome::Inspected {
            run_id,
            report: Some(report),
            ..
        } if run_id.as_str() == "run-000" && report.raw()["extra_tag"] == "run-000"
    ));
    assert!(matches!(
        &async_outcomes[261],
        InspectRunOutcome::Inspected {
            run_id,
            report_error: Some(err),
            ..
        } if run_id.as_str() == "run-corrupt" && err.code().as_str() == "run_state_corrupt"
    ));
    assert!(matches!(
        &async_outcomes[262],
        InspectRunOutcome::Inspected {
            run_id,
            report: Some(report),
            ..
        } if run_id.as_str() == "run-256" && report.raw()["extra_tag"] == "run-256"
    ));

    // 2. Blocking inspect_runs batches identically (256 + 4) and cancels mid-batch-2 while keeping batch-1 outcomes.
    recorded_batches.lock().clear();
    let cancel = SelectionCancel::new();
    *cancel_on_second_batch.lock() = Some((2, cancel.clone()));
    let cancelled_outcomes = blocking::inspect_runs(
        &blocking_conn,
        &input,
        InspectRunsOptions::new()
            .include_report(true)
            .cancel(cancel),
    );
    assert_eq!(cancelled_outcomes.len(), 263);
    assert_eq!(
        *recorded_batches.lock(),
        vec![(256, true), (4, true)],
        "batch 1 completes before batch 2 is cancelled mid-flight"
    );
    // Batch 1 entries keep their outcomes, including duplicate of batch-1 ID at index 260.
    assert!(matches!(
        &cancelled_outcomes[3],
        InspectRunOutcome::Inspected { run_id, report: Some(_), .. } if run_id.as_str() == "run-000"
    ));
    assert!(matches!(
        &cancelled_outcomes[260],
        InspectRunOutcome::Inspected { run_id, report: Some(_), .. } if run_id.as_str() == "run-000"
    ));
    // Batch 2 entries (unique indices 256..260 -> run-253..run-256, plus duplicate run-256 at 262) are Cancelled.
    assert!(matches!(
        &cancelled_outcomes[256],
        InspectRunOutcome::Cancelled { run_id } if run_id.as_str() == "run-253"
    ));
    assert!(matches!(
        &cancelled_outcomes[262],
        InspectRunOutcome::Cancelled { run_id } if run_id.as_str() == "run-256"
    ));

    blocking_conn.close().unwrap();
    peer.abort();
    runtime.block_on(async {
        tasks.close();
        tasks.wait().await;
    });
}
