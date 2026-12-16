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

#[test]
fn inspect_and_stop_runs_cover_mixed_outcomes_continuity_cancel_and_no_resend() {
    use std::pin::Pin;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use goodfetch_collie_client::transport::{Dial, ExposedDaemon, Link};
    use goodfetch_collie_client::{
        InspectRunOutcome, InspectRunsOptions, SelectionCancel, StopRunOutcome, StopRunTarget,
        StopRunsOptions,
    };
    use goodfetch_protocol::run::{Completeness, Presence, RunInstance, RunUsage, Verdict};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
    use tokio::sync::mpsc;

    use crate::connection::{hello, reply, said};

    #[derive(Clone)]
    struct TestDialer {
        links: Arc<Mutex<Vec<Link>>>,
    }

    impl Dial for TestDialer {
        fn dial(
            &self,
        ) -> Pin<Box<dyn std::future::Future<Output = std::io::Result<Link>> + Send + '_>> {
            let links = Arc::clone(&self.links);
            Box::pin(async move {
                let mut guard = links.lock().unwrap();
                if guard.is_empty() {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionRefused,
                        "no more test links",
                    ))
                } else {
                    Ok(guard.remove(0))
                }
            })
        }
    }

    fn json_reply(id: i64, result: Value) -> Vec<u8> {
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
        let (c1, p1) = tokio::io::duplex(32_768);
        let (c2, p2) = tokio::io::duplex(32_768);
        let (c1_r, c1_w) = tokio::io::split(c1);
        let (c2_r, c2_w) = tokio::io::split(c2);

        let dialer = TestDialer {
            links: Arc::new(Mutex::new(vec![
                Link::new(c1_r, c1_w),
                Link::new(c2_r, c2_w),
            ])),
        };

        let seen_methods: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_for_peer = Arc::clone(&seen_methods);
        let (stop_in_flight_tx, mut stop_in_flight_rx) = mpsc::channel::<()>(4);

        let peer = tokio::spawn(async move {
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
                seen_for_peer
                    .lock()
                    .unwrap()
                    .push((method.clone(), params.clone()));

                let response: Vec<u8> = match method.as_str() {
                    "run.list" => json_reply(
                        id,
                        json!({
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
                        }),
                    ),
                    "run.report" => {
                        let run_id = params["run_id"].as_str().unwrap();
                        if run_id == "run-erased" {
                            json_error(
                                id,
                                "token_not_authorized",
                                "refused",
                                "token lacks permission",
                            )
                        } else {
                            json_reply(
                                id,
                                json!({
                                    "run_id": run_id,
                                    "lifecycle": "finished",
                                    "verdict": "verified",
                                    "completeness": "complete",
                                    "started_at": "2026-12-16T00:00:00Z",
                                    "ended_at": "2026-12-16T00:01:00Z",
                                    "usage": serde_json::to_value(RunUsage::default()).unwrap()
                                }),
                            )
                        }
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
                                json!({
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
                    _ => json_reply(id, json!({})),
                };
                p1_w.write_all(&response).await.unwrap();
            }

            // Link 2: greet after reconnect and record anything sent.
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
                    seen_for_peer.lock().unwrap().push((method.clone(), params));
                    let resp = json_reply(id, json!({}));
                    let _ = p2_w.write_all(&resp).await;
                }
            }
        });

        let endpoint = Endpoint::Exposed(ExposedDaemon {
            host: "127.0.0.1".to_owned(),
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
        assert!(seen_methods.lock().unwrap().is_empty());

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
        let canceller = tokio::spawn(async move {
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
            let methods = seen_methods.lock().unwrap();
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
            let start_sends = methods
                .iter()
                .filter(|(m, _)| m.ends_with(".start"))
                .count();
            assert_eq!(start_sends, 0, "inspect/stop must issue zero starts");
        }

        connection.close().await.unwrap();
        peer.abort();
    });
}
