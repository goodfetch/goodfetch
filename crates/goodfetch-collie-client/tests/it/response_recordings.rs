//! Response recordings over a Daemon transport (ADRs 0105 and 0116; issue 1291):
//! the `response-recordings-daemon` client conformance case played by the
//! Scripted engine as the Daemon.
//! Proves:
//! - Replay mode reads the WARC file on the program's machine and sends its
//!   Base64 bytes in `recording_bytes` on `run.start` (so a Daemon works as a
//!   local engine does), and an unreadable file raises `recording_invalid`.
//! - `save_recording(path)` on `Run` and `RunView` streams `$/chunk` bytes
//!   under `$/credit` and writes the file atomically on the program's machine.

use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Duration;

use goodfetch_collie_client::blocking;
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::connection::HelloParams;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::run::Recording;
use goodfetch_test_support::{
    RuntimeFile, TestEnv, Tool, case_logs, engine_script, real_time_runtime, reported_address,
    tools,
};
use serde_json::{Value, json};

use crate::scripted_daemon::daemon_hello;

const SCRIPT: &str = "sdk-rust/run/response-recordings-daemon.json";

#[expect(
    clippy::disallowed_methods,
    reason = "the test writes the Scripted engine's script and reads its runtime file before any async worker runs"
)]
fn scripted_daemon_with_paths(
    env: &TestEnv,
    script: &str,
    hello: &HelloParams,
    out_dir: &Path,
) -> (goodfetch_test_support::Process, DaemonEndpoint) {
    let input_path = out_dir.join("input.warc");
    let saved_path = out_dir.join("saved.warc");
    let view_path = out_dir.join("saved-view.warc");
    let auto_saved_path = out_dir.join("auto-saved.warc");
    let auto_closed_path = out_dir.join("auto-closed.warc");
    let text = std::fs::read_to_string(engine_script(script))
        .unwrap()
        .replace(
            &serde_json::to_string("/work/out/input.warc").unwrap(),
            &serde_json::to_string(&input_path.to_string_lossy()).unwrap(),
        )
        .replace(
            &serde_json::to_string("/work/out/saved.warc").unwrap(),
            &serde_json::to_string(&saved_path.to_string_lossy()).unwrap(),
        )
        .replace(
            &serde_json::to_string("/work/out/saved-view.warc").unwrap(),
            &serde_json::to_string(&view_path.to_string_lossy()).unwrap(),
        )
        .replace(
            &serde_json::to_string("/work/out/auto-saved.warc").unwrap(),
            &serde_json::to_string(&auto_saved_path.to_string_lossy()).unwrap(),
        )
        .replace(
            &serde_json::to_string("/work/out/auto-closed.warc").unwrap(),
            &serde_json::to_string(&auto_closed_path.to_string_lossy()).unwrap(),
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

/// The `response-recordings-daemon` client conformance case, played by the
/// Scripted engine as the Daemon.
/// Covers: `story:11-161`, `story:11-162`
#[expect(
    clippy::disallowed_methods,
    reason = "test fixture setup and file assertions in an integration test"
)]
#[test]
fn response_recordings_daemon_uploads_replay_bytes_and_streams_save_recording() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "response-recordings-daemon",
        RustMode::Daemon,
    )
    .unwrap();
    let runtime = real_time_runtime();
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let replay_file = work.path().join("input.warc");
    std::fs::write(&replay_file, b"WARC/1.1\r\n").unwrap();
    let hello = daemon_hello();
    let (process, endpoint) = scripted_daemon_with_paths(&env, SCRIPT, &hello, work.path());

    runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            hello,
        )
        .await
        .unwrap();

        // Unreadable replay file raises recording_invalid before sending anything.
        let missing = work.path().join("missing.warc");
        let missing_err = connection
            .start()
            .recording(Recording::replay(missing.to_string_lossy()))
            .await
            .unwrap_err();
        assert_eq!(
            missing_err.code(),
            ErrorCode::new("recording_invalid").unwrap()
        );

        // Replay start sends Base64 recording_bytes over the Daemon connection.
        let run = connection
            .start()
            .recording(Recording::replay(replay_file.to_string_lossy()))
            .await
            .unwrap();
        let out_path = work.path().join("saved.warc");
        let saved = run.save_recording(&out_path).await.unwrap();
        assert!(!saved.written);
        assert_eq!(std::fs::read(&out_path).unwrap(), b"WARC/1.1\r\n");

        let view = connection.open_run(run.id()).unwrap();
        let out_path2 = work.path().join("saved-view.warc");
        let saved2 = view.save_recording(&out_path2).await.unwrap();
        assert!(!saved2.written);
        assert_eq!(std::fs::read(&out_path2).unwrap(), b"WARC/1.1\r\n");
        view.close();

        run.finish().await.unwrap();

        // Daemon mode="record" auto-saves atomically on finish (and never re-saves on close).
        let auto_saved = work.path().join("auto-saved.warc");
        let rec_run = connection
            .start()
            .recording(Recording::record(auto_saved.to_string_lossy()))
            .await
            .unwrap();
        rec_run.finish().await.unwrap();
        rec_run.close().await.unwrap();
        assert_eq!(std::fs::read(&auto_saved).unwrap(), b"WARC/1.1\r\n");

        // Daemon mode="record" also auto-saves atomically on close (after run.abort).
        let auto_closed = work.path().join("auto-closed.warc");
        let closed_run = connection
            .start()
            .recording(Recording::record(auto_closed.to_string_lossy()))
            .await
            .unwrap();
        closed_run.close().await.unwrap();
        assert_eq!(std::fs::read(&auto_closed).unwrap(), b"WARC/1.1\r\n");

        connection.close().await.unwrap();
    });
    let status = process.child().wait().unwrap();
    case.check("the Daemon played its script through", || {
        assert!(status.success(), "scripted daemon exited with {status}");
    });
}

const SAMPLE_WARC: &[u8] = b"WARC/1.1\r\n";
const SAMPLE_WARC_BASE64: &str = "V0FSQy8xLjENCg==";
const SAMPLE_DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000010";

#[expect(
    clippy::disallowed_methods,
    reason = "the test writes an inline Scripted engine script and reads its runtime file before async work runs"
)]
fn spawn_inline_scripted_daemon(
    env: &TestEnv,
    steps: &[Value],
) -> (goodfetch_test_support::Process, DaemonEndpoint) {
    let script = json!({
        "description": "inline response-recordings Daemon script",
        "steps": steps,
    });
    let path = env.folder().join("inline-script.json");
    std::fs::write(&path, serde_json::to_vec(&script).unwrap()).unwrap();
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

fn hello_steps(hello: &HelloParams) -> Vec<Value> {
    vec![
        json!({
            "expect": {
                "method": "hello",
                "params": serde_json::to_value(hello).unwrap()
            }
        }),
        json!({
            "reply": {
                "result": {
                    "protocol_version": "0.1",
                    "product": "collie",
                    "product_version": "0.0.0",
                    "engine_instance": "0123456789abcdef"
                }
            }
        }),
    ]
}

fn start_record_steps(run_id: &str, path: &Path) -> Vec<Value> {
    vec![
        json!({
            "expect": {
                "method": "run.start",
                "params": {
                    "recording": {
                        "mode": "record",
                        "path": path.to_string_lossy()
                    }
                }
            }
        }),
        json!({
            "reply": {
                "result": {
                    "run_id": run_id,
                    "lifecycle": "running",
                    "needs": "collie",
                    "started_as": "new"
                }
            }
        }),
    ]
}

fn run_report_value(run_id: &str, lifecycle: &str) -> Value {
    json!({
        "run_id": run_id,
        "kind": "collie",
        "lifecycle": lifecycle,
        "verdict": if lifecycle == "finished" { "verified" } else { "needs_review" },
        "completeness": if lifecycle == "finished" { "complete" } else { "incomplete" },
        "started_at": "2026-10-22T06:00:00Z",
        "ended_at": "2026-10-22T06:00:01Z",
        "usage": {
            "model": {
                "calls": 0,
                "tokens": 0,
                "input_tokens": 0,
                "cache_read_tokens": 0,
                "cache_write_tokens": 0,
                "output_tokens": 0,
                "reasoning_tokens": 0,
                "price": null
            },
            "browser_time": 0,
            "proxy_bytes": 0,
            "requests": 0
        }
    })
}

fn save_recording_steps(call_id: u64, run_id: &str, filename: &str) -> Vec<Value> {
    vec![
        json!({
            "expect": {
                "method": "recording.save_as",
                "params": {
                    "run_id": run_id,
                    "filename": filename
                }
            }
        }),
        json!({
            "expect": {
                "method": "$/credit",
                "params": { "id": call_id, "credits": 16 }
            }
        }),
        json!({
            "send": {
                "notification": {
                    "method": "$/chunk",
                    "params": { "id": call_id, "offset": 0, "data": SAMPLE_WARC_BASE64 }
                }
            }
        }),
        json!({
            "expect": {
                "method": "$/credit",
                "params": { "id": call_id, "credits": 1 }
            }
        }),
        json!({
            "reply": {
                "result": {
                    "size": SAMPLE_WARC.len(),
                    "digest": SAMPLE_DIGEST,
                    "written": false
                }
            }
        }),
    ]
}

fn raw_run_call_steps(method: &str, run_id: &str, lifecycle: &str) -> Vec<Value> {
    vec![
        json!({
            "expect": {
                "method": method,
                "params": {
                    "_meta": { "raw": true },
                    "run_id": run_id
                }
            }
        }),
        json!({
            "reply": {
                "result": run_report_value(run_id, lifecycle)
            }
        }),
    ]
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file assertions in an integration test"
)]
#[test]
fn raw_run_endings_save_recording_atomically_across_async_and_blocking() {
    let runtime = real_time_runtime();
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let hello = daemon_hello();

    let cases = [
        (
            "raw-async-finish",
            "run.finish",
            "finished",
            "async-finish.warc",
        ),
        ("raw-async-stop", "run.stop", "stopped", "async-stop.warc"),
        (
            "raw-async-abort",
            "run.abort",
            "stopped",
            "async-abort.warc",
        ),
        (
            "raw-block-finish",
            "run.finish",
            "finished",
            "block-finish.warc",
        ),
        ("raw-block-stop", "run.stop", "stopped", "block-stop.warc"),
        (
            "raw-block-abort",
            "run.abort",
            "stopped",
            "block-abort.warc",
        ),
    ];
    let mut steps = hello_steps(&hello);
    let mut next_id = 2_u64;
    for (run_id, method, lifecycle, filename) in cases {
        let out_path = work.path().join(filename);
        steps.extend(start_record_steps(run_id, &out_path));
        next_id += 1; // run.start
        steps.extend(raw_run_call_steps(method, run_id, lifecycle));
        next_id += 1; // raw ending
        steps.extend(save_recording_steps(next_id, run_id, filename));
        next_id += 1; // recording.save_as
    }

    let (process, endpoint) = spawn_inline_scripted_daemon(&env, &steps);
    let one = NonZeroUsize::MIN;
    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let (connection, _) = runtime
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            hello,
        ))
        .unwrap();

    // Async raw endings: each saves atomically once; subsequent close() does not double-save.
    runtime.block_on(async {
        for (_, method, _, filename) in &cases[..3] {
            let out_path = work.path().join(filename);
            let run = connection
                .start()
                .recording(Recording::record(out_path.to_string_lossy()))
                .await
                .unwrap();
            run.call(method).await.unwrap();
            assert_eq!(std::fs::read(&out_path).unwrap(), SAMPLE_WARC);
            run.close().await.unwrap();
        }
    });

    // Blocking raw endings: each saves atomically once; subsequent close() does not double-save.
    let blocking_conn = blocking::ClientConnection::from(connection);
    for (_, method, _, filename) in &cases[3..] {
        let out_path = work.path().join(filename);
        let run = blocking_conn
            .start()
            .recording(Recording::record(out_path.to_string_lossy()))
            .send()
            .unwrap();
        run.call(method).send().unwrap();
        assert_eq!(std::fs::read(&out_path).unwrap(), SAMPLE_WARC);
        run.close().unwrap();
    }
    blocking_conn.close().unwrap();

    let status = process.child().wait().unwrap();
    assert!(status.success(), "scripted daemon exited with {status}");
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file assertions in an integration test"
)]
#[test]
fn run_report_settles_recording_only_when_lifecycle_ended() {
    let runtime = real_time_runtime();
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let hello = daemon_hello();

    let raw_report_path = work.path().join("raw-report.warc");
    let typed_report_path = work.path().join("typed-report.warc");

    let mut steps = hello_steps(&hello);
    // Run 1 (raw report): id 2 start, id 3 interim running report (no save),
    // id 4 ended report -> id 5 recording.save_as.
    steps.extend(start_record_steps("run-raw-report", &raw_report_path));
    steps.extend(raw_run_call_steps(
        "run.report",
        "run-raw-report",
        "running",
    ));
    steps.extend(raw_run_call_steps(
        "run.report",
        "run-raw-report",
        "finished",
    ));
    steps.extend(save_recording_steps(5, "run-raw-report", "raw-report.warc"));

    // Run 2 (typed report): id 6 start, id 7 interim running report (no save),
    // id 8 ended report -> id 9 recording.save_as.
    steps.extend(start_record_steps("run-typed-report", &typed_report_path));
    steps.push(json!({
        "expect": { "method": "run.report", "params": { "run_id": "run-typed-report" } }
    }));
    steps.push(json!({
        "reply": { "result": run_report_value("run-typed-report", "running") }
    }));
    steps.push(json!({
        "expect": { "method": "run.report", "params": { "run_id": "run-typed-report" } }
    }));
    steps.push(json!({
        "reply": { "result": run_report_value("run-typed-report", "stopped") }
    }));
    steps.extend(save_recording_steps(
        9,
        "run-typed-report",
        "typed-report.warc",
    ));

    let (process, endpoint) = spawn_inline_scripted_daemon(&env, &steps);
    runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            hello,
        )
        .await
        .unwrap();

        let raw_run = connection
            .start()
            .recording(Recording::record(raw_report_path.to_string_lossy()))
            .await
            .unwrap();
        let interim = raw_run.call("run.report").await.unwrap();
        assert_eq!(interim["lifecycle"], "running");
        assert!(
            !raw_report_path.exists(),
            "interim running raw run.report must not consume recording settlement"
        );
        let ended = raw_run.call("run.report").await.unwrap();
        assert_eq!(ended["lifecycle"], "finished");
        assert_eq!(std::fs::read(&raw_report_path).unwrap(), SAMPLE_WARC);
        raw_run.close().await.unwrap();

        let typed_run = connection
            .start()
            .recording(Recording::record(typed_report_path.to_string_lossy()))
            .await
            .unwrap();
        let interim_typed = typed_run.report().await.unwrap();
        assert_eq!(
            interim_typed.lifecycle,
            goodfetch_protocol::run::Lifecycle::Running
        );
        assert!(
            !typed_report_path.exists(),
            "interim running typed run.report must not consume recording settlement"
        );
        let ended_typed = typed_run.report().await.unwrap();
        assert_eq!(
            ended_typed.lifecycle,
            goodfetch_protocol::run::Lifecycle::Stopped
        );
        assert_eq!(std::fs::read(&typed_report_path).unwrap(), SAMPLE_WARC);
        typed_run.close().await.unwrap();

        connection.close().await.unwrap();
    });

    let status = process.child().wait().unwrap();
    assert!(status.success(), "scripted daemon exited with {status}");
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file assertions in an integration test"
)]
#[test]
fn raw_ending_failure_preserves_error_precedence_and_presend_refusal_keeps_recording_armed() {
    let runtime = real_time_runtime();
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let hello = daemon_hello();

    let failed_save_ok_path = work.path().join("failed-save-ok.warc");
    let failed_save_err_path = work.path().join("failed-save-err.warc");
    let presend_path = work.path().join("presend.warc");

    let mut steps = hello_steps(&hello);
    // Run 1: id 2 start, id 3 raw run.finish fails with deadline_exceeded,
    // id 4 best-effort recording.save_as succeeds, id 5 close() sends run.abort (no second save).
    steps.extend(start_record_steps("run-fail-save-ok", &failed_save_ok_path));
    steps.push(json!({
        "expect": {
            "method": "run.finish",
            "params": { "_meta": { "raw": true }, "run_id": "run-fail-save-ok" }
        }
    }));
    steps.push(json!({
        "reply": {
            "error": {
                "code": -32005,
                "message": "The call's deadline passed before the Run finished.",
                "data": { "code": "deadline_exceeded", "retryable": true }
            }
        }
    }));
    steps.extend(save_recording_steps(
        4,
        "run-fail-save-ok",
        "failed-save-ok.warc",
    ));
    steps.push(json!({
        "expect": { "method": "run.abort", "params": { "run_id": "run-fail-save-ok" } }
    }));
    steps.push(json!({
        "reply": { "result": run_report_value("run-fail-save-ok", "stopped") }
    }));

    // Run 2: id 6 start, id 7 raw run.abort fails with deadline_exceeded,
    // id 8 best-effort recording.save_as also fails with recording_invalid (must NOT mask Run error),
    // id 9 close() sends run.abort (no second save).
    steps.extend(start_record_steps(
        "run-fail-save-err",
        &failed_save_err_path,
    ));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "_meta": { "raw": true }, "run_id": "run-fail-save-err" }
        }
    }));
    steps.push(json!({
        "reply": {
            "error": {
                "code": -32005,
                "message": "The call's deadline passed before the Run aborted.",
                "data": { "code": "deadline_exceeded", "retryable": true }
            }
        }
    }));
    steps.push(json!({
        "expect": {
            "method": "recording.save_as",
            "params": { "run_id": "run-fail-save-err", "filename": "failed-save-err.warc" }
        }
    }));
    steps.push(json!({
        "expect": {
            "method": "$/credit",
            "params": { "id": 8, "credits": 16 }
        }
    }));
    steps.push(json!({
        "reply": {
            "error": {
                "code": -32004,
                "message": "Recording is invalid.",
                "data": { "code": "recording_invalid", "retryable": false }
            }
        }
    }));
    steps.push(json!({
        "expect": { "method": "run.abort", "params": { "run_id": "run-fail-save-err" } }
    }));
    steps.push(json!({
        "reply": { "result": run_report_value("run-fail-save-err", "stopped") }
    }));

    // Run 3: id 10 start, pre-send invalid raw calls send nothing, then id 11 valid raw run.finish
    // -> id 12 recording.save_as succeeds.
    steps.extend(start_record_steps("run-presend", &presend_path));
    steps.extend(raw_run_call_steps("run.finish", "run-presend", "finished"));
    steps.extend(save_recording_steps(12, "run-presend", "presend.warc"));

    let (process, endpoint) = spawn_inline_scripted_daemon(&env, &steps);
    runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            hello,
        )
        .await
        .unwrap();

        // Run 1: failed raw ending saves recording best-effort while returning Run's error.
        let run1 = connection
            .start()
            .recording(Recording::record(failed_save_ok_path.to_string_lossy()))
            .await
            .unwrap();
        let err1 = run1.call("run.finish").await.unwrap_err();
        assert_eq!(err1.code(), ErrorCode::DEADLINE_EXCEEDED);
        assert_eq!(std::fs::read(&failed_save_ok_path).unwrap(), SAMPLE_WARC);
        run1.close().await.unwrap();

        // Run 2: failed raw ending where best-effort save also fails keeps Run's error precedence.
        let run2 = connection
            .start()
            .recording(Recording::record(failed_save_err_path.to_string_lossy()))
            .await
            .unwrap();
        let err2 = run2.call("run.abort").await.unwrap_err();
        assert_eq!(err2.code(), ErrorCode::DEADLINE_EXCEEDED);
        assert!(!failed_save_err_path.exists());
        run2.close().await.unwrap();

        // Run 3: pre-send raw validation refusals must leave recording settlement armed.
        let invalid_params = ErrorCode::new("invalid_params").unwrap();
        let run3 = connection
            .start()
            .recording(Recording::record(presend_path.to_string_lossy()))
            .await
            .unwrap();
        let non_obj = run3.call("run.finish").params(json!(42)).await.unwrap_err();
        assert_eq!(non_obj.code(), invalid_params);
        let wrong_ns = run3.call("page.reload").await.unwrap_err();
        assert_eq!(wrong_ns.code(), invalid_params);
        let own_param = run3
            .call("run.finish")
            .params(json!({ "run_id": "other" }))
            .await
            .unwrap_err();
        assert_eq!(own_param.code(), invalid_params);
        let own_meta = run3
            .call("run.finish")
            .params(json!({ "_meta": {} }))
            .await
            .unwrap_err();
        assert_eq!(own_meta.code(), invalid_params);
        let timeout_conflict = run3
            .call("run.finish")
            .params(json!({ "timeout": 500 }))
            .timeout(Duration::from_millis(500))
            .await
            .unwrap_err();
        assert_eq!(timeout_conflict.code(), invalid_params);
        assert!(!presend_path.exists());

        run3.call("run.finish").await.unwrap();
        assert_eq!(std::fs::read(&presend_path).unwrap(), SAMPLE_WARC);
        run3.close().await.unwrap();

        connection.close().await.unwrap();
    });

    let status = process.child().wait().unwrap();
    assert!(status.success(), "scripted daemon exited with {status}");
}
