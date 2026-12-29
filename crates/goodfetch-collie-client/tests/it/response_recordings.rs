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
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, ErrorCode, StartDispatch};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::connection::{DeadlineExceededDetails, HelloParams, WaitedFor};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::run::{Lifecycle, RUN_START, Recording, RunStartParams, RunStarted};
use goodfetch_test_support::{
    RuntimeFile, TestEnv, Tool, case_logs, engine_script, real_time_runtime, reported_address,
    tools,
};
use serde_json::{Value, json};

use crate::scripted_daemon::daemon_hello;

const SCRIPT: &str = "sdk-rust/run/response-recordings-daemon.json";
const RAW_FINISH_SCRIPT: &str = "sdk-rust/run/response-recordings-raw-finish.json";
const RAW_STOP_SCRIPT: &str = "sdk-rust/run/response-recordings-raw-stop.json";
const RAW_ABORT_SCRIPT: &str = "sdk-rust/run/response-recordings-raw-abort.json";
const REPORT_SETTLEMENT_SCRIPT: &str = "sdk-rust/run/response-recordings-report-settlement.json";

#[expect(
    clippy::disallowed_methods,
    reason = "the test writes the Scripted engine's script and reads its runtime file before any async worker runs"
)]
fn spawn_scripted_daemon_json(
    env: &TestEnv,
    played: &Value,
) -> (goodfetch_test_support::Process, DaemonEndpoint) {
    let path = env.folder().join("script.json");
    std::fs::write(&path, serde_json::to_vec(played).unwrap()).unwrap();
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

fn scripted_daemon_from_steps(
    env: &TestEnv,
    hello: &HelloParams,
    extra_steps: Vec<Value>,
) -> (goodfetch_test_support::Process, DaemonEndpoint) {
    let mut steps = vec![
        json!({
            "expect": {
                "method": "hello",
                "params": serde_json::to_value(hello).unwrap(),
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
    ];
    steps.extend(extra_steps);
    spawn_scripted_daemon_json(
        env,
        &json!({
            "description": "inline scripted daemon for response recording lifecycle tests",
            "steps": steps,
        }),
    )
}

fn run_start_steps(run_id: &str, record_path: &Path) -> [Value; 2] {
    [
        json!({
            "expect": {
                "method": "run.start",
                "params": {
                    "recording": { "mode": "record", "path": record_path.to_string_lossy() }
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
    let (verdict, completeness) = if lifecycle == "finished" {
        ("verified", "complete")
    } else {
        ("needs_review", "incomplete")
    };
    json!({
        "run_id": run_id,
        "kind": "collie",
        "lifecycle": lifecycle,
        "verdict": verdict,
        "completeness": completeness,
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

fn save_recording_steps(req_id: u64, run_id: &str, filename: &str) -> [Value; 5] {
    [
        json!({
            "expect": {
                "method": "recording.save_as",
                "params": {
                    "run_id": run_id,
                    "filename": filename
                }
            }
        }),
        json!({ "expect": { "method": "$/credit", "params": { "id": req_id, "credits": 16 } } }),
        json!({
            "send": {
                "notification": {
                    "method": "$/chunk",
                    "params": { "id": req_id, "offset": 0, "data": "V0FSQy8xLjENCg==" }
                }
            }
        }),
        json!({ "expect": { "method": "$/credit", "params": { "id": req_id, "credits": 1 } } }),
        json!({
            "reply": {
                "result": {
                    "size": 10,
                    "digest": "0000000000000000000000000000000000000000000000000000000000000010",
                    "written": false
                }
            }
        }),
    ]
}

fn deadline_exceeded_reply(operation: &str, key: &str) -> Value {
    json!({
        "reply": {
            "error": {
                "code": -32005,
                "message": format!("The call's deadline passed before `{operation}` ended."),
                "data": {
                    "code": "deadline_exceeded",
                    "retryable": true,
                    "operation": operation,
                    "limit": {
                        "key": key,
                        "value": 5000,
                        "layer": "run",
                        "origin": "argument"
                    },
                    "elapsed": 5000,
                    "waited_for": "Run's end"
                }
            }
        }
    })
}

fn progress_reply(run_id: &str, position: u64, lifecycle: &str, last: bool) -> Value {
    json!({
        "reply": {
            "result": {
                "run_id": run_id,
                "position": position,
                "at": "2026-10-22T06:00:00Z",
                "lifecycle": lifecycle,
                "writer": if lifecycle == "running" { "live" } else { "none" },
                "epoch": 1,
                "pauses": [],
                "last": last
            }
        }
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the Scripted engine's script before any async worker runs"
)]
fn scripted_daemon_with_replacements(
    env: &TestEnv,
    script: &str,
    hello: &HelloParams,
    replacements: &[(&str, &Path)],
) -> (goodfetch_test_support::Process, DaemonEndpoint) {
    let mut text = std::fs::read_to_string(engine_script(script)).unwrap();
    for (placeholder, path) in replacements {
        text = text.replace(
            &serde_json::to_string(placeholder).unwrap(),
            &serde_json::to_string(&path.to_string_lossy()).unwrap(),
        );
    }
    let mut played: Value = serde_json::from_str(&text).unwrap();
    played["steps"][0]["expect"]["params"] = serde_json::to_value(hello).unwrap();
    spawn_scripted_daemon_json(env, &played)
}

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
    scripted_daemon_with_replacements(
        env,
        script,
        hello,
        &[
            ("/work/out/input.warc", &input_path),
            ("/work/out/saved.warc", &saved_path),
            ("/work/out/saved-view.warc", &view_path),
            ("/work/out/auto-saved.warc", &auto_saved_path),
            ("/work/out/auto-closed.warc", &auto_closed_path),
        ],
    )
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

#[derive(Clone, Copy)]
enum ClientMode {
    Async,
    Blocking,
}

#[expect(
    clippy::disallowed_methods,
    reason = "test fixture file assertion in an integration test"
)]
fn read_recording(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap()
}

#[rstest::rstest]
#[case::async_finish(ClientMode::Async, "run.finish", RAW_FINISH_SCRIPT)]
#[case::async_stop(ClientMode::Async, "run.stop", RAW_STOP_SCRIPT)]
#[case::async_abort(ClientMode::Async, "run.abort", RAW_ABORT_SCRIPT)]
#[case::blocking_finish(ClientMode::Blocking, "run.finish", RAW_FINISH_SCRIPT)]
#[case::blocking_stop(ClientMode::Blocking, "run.stop", RAW_STOP_SCRIPT)]
#[case::blocking_abort(ClientMode::Blocking, "run.abort", RAW_ABORT_SCRIPT)]
fn raw_run_endings_save_recording_atomically_across_async_and_blocking(
    #[case] mode: ClientMode,
    #[case] method: &str,
    #[case] script: &str,
) {
    let runtime = real_time_runtime();
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let hello = daemon_hello();
    let out_path = work.path().join("recording.warc");

    let (process, endpoint) = scripted_daemon_with_replacements(
        &env,
        script,
        &hello,
        &[("/work/out/recording.warc", &out_path)],
    );

    match mode {
        ClientMode::Async => {
            runtime.block_on(async {
                let (connection, _) = ClientConnection::open(
                    ConnectionRuntime::driven(tokio::runtime::Handle::current()),
                    &Network::Os,
                    &Endpoint::Daemon(endpoint),
                    hello,
                )
                .await
                .unwrap();

                let run = connection
                    .start()
                    .recording(Recording::record(out_path.to_string_lossy()))
                    .await
                    .unwrap();
                run.call(method).await.unwrap();
                assert_eq!(read_recording(&out_path), SAMPLE_WARC);
                run.close().await.unwrap();
                connection.close().await.unwrap();
            });
        }
        ClientMode::Blocking => {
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
            let blocking_conn = blocking::ClientConnection::from(connection);
            let run = blocking_conn
                .start()
                .recording(Recording::record(out_path.to_string_lossy()))
                .send()
                .unwrap();
            run.call(method).send().unwrap();
            assert_eq!(read_recording(&out_path), SAMPLE_WARC);
            run.close().unwrap();
            blocking_conn.close().unwrap();
        }
    }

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

    let (process, endpoint) = scripted_daemon_with_replacements(
        &env,
        REPORT_SETTLEMENT_SCRIPT,
        &hello,
        &[
            ("/work/out/raw-report.warc", &raw_report_path),
            ("/work/out/typed-report.warc", &typed_report_path),
        ],
    );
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

    let wait_finish_path = work.path().join("wait-finish.warc");
    let wait_abort_path = work.path().join("wait-abort.warc");
    let terminal_resources_path = work.path().join("terminal-resources.warc");
    let terminal_internal_path = work.path().join("terminal-internal.warc");
    let presend_path = work.path().join("presend.warc");

    let mut steps = Vec::new();
    // Run 1 (ids 2..=5): wait-only deadline_exceeded on run.finish writes nothing and keeps
    // publication armed until the subsequent run.finish confirms `finished`.
    steps.extend(run_start_steps("run-wait-finish", &wait_finish_path));
    steps.push(json!({
        "expect": {
            "method": "run.finish",
            "params": { "_meta": { "raw": true }, "run_id": "run-wait-finish" }
        }
    }));
    steps.push(deadline_exceeded_reply("run.finish", "timeout.run"));
    steps.push(json!({
        "expect": {
            "method": "run.finish",
            "params": { "_meta": { "raw": true }, "run_id": "run-wait-finish" }
        }
    }));
    steps.push(json!({ "reply": { "result": run_report_value("run-wait-finish", "finished") } }));
    steps.extend(save_recording_steps(
        5,
        "run-wait-finish",
        "wait-finish.warc",
    ));

    // Run 2 (ids 6..=9): wait-only deadline_exceeded on raw run.abort writes nothing and keeps
    // publication armed until run.close()'s run.abort confirms `stopped`.
    steps.extend(run_start_steps("run-wait-abort", &wait_abort_path));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "_meta": { "raw": true }, "run_id": "run-wait-abort" }
        }
    }));
    steps.push(deadline_exceeded_reply("run.abort", "timeout.close"));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "run_id": "run-wait-abort" }
        }
    }));
    steps.push(json!({ "reply": { "result": run_report_value("run-wait-abort", "stopped") } }));
    steps.extend(save_recording_steps(9, "run-wait-abort", "wait-abort.warc"));

    // Run 3 (ids 10..=14): genuine terminal engine failure (`resources_exhausted`) triggers
    // best-effort publication; when the write fails (`file_write_failed`), a RunWarning is
    // reported and the Run's own `resources_exhausted` error keeps precedence.
    let resources_path_str = terminal_resources_path.to_string_lossy().into_owned();
    steps.extend(run_start_steps(
        "run-terminal-resources",
        &terminal_resources_path,
    ));
    steps.push(json!({
        "expect": {
            "method": "run.finish",
            "params": { "_meta": { "raw": true }, "run_id": "run-terminal-resources" }
        }
    }));
    steps.push(json!({
        "reply": {
            "error": {
                "code": -32004,
                "message": "The Run ran out of storage.",
                "data": {
                    "code": "resources_exhausted",
                    "retryable": false,
                    "operation": "run.finish",
                    "resource": "storage"
                }
            }
        }
    }));
    steps.push(json!({
        "expect": {
            "method": "recording.save_as",
            "params": {
                "run_id": "run-terminal-resources",
                "filename": "terminal-resources.warc"
            }
        }
    }));
    steps
        .push(json!({ "expect": { "method": "$/credit", "params": { "id": 12, "credits": 16 } } }));
    steps.push(json!({
        "reply": {
            "error": {
                "code": -32004,
                "message": "storage full",
                "data": {
                    "code": "file_write_failed",
                    "retryable": false,
                    "side": "engine",
                    "reason": "no_space",
                    "path": resources_path_str
                }
            }
        }
    }));
    steps.push(json!({
        "expect": {
            "method": "recording.report_write_failure",
            "params": {
                "run_id": "run-terminal-resources",
                "code": "file_write_failed",
                "message": "storage full",
                "path": resources_path_str,
                "details": {
                    "side": "engine",
                    "reason": "no_space",
                    "path": resources_path_str
                }
            }
        }
    }));
    steps.push(json!({ "reply": { "result": { "run_id": "run-terminal-resources" } } }));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "run_id": "run-terminal-resources" }
        }
    }));
    steps.push(
        json!({ "reply": { "result": run_report_value("run-terminal-resources", "failed") } }),
    );

    // Run 4 (ids 15..=18): genuine terminal `internal` failure on raw run.abort attempts
    // publication once, preserves `internal` over `recording_invalid`, and never re-runs on close.
    steps.extend(run_start_steps(
        "run-terminal-internal",
        &terminal_internal_path,
    ));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "_meta": { "raw": true }, "run_id": "run-terminal-internal" }
        }
    }));
    steps.push(json!({
        "reply": {
            "error": {
                "code": -32007,
                "message": "internal engine failure",
                "data": {
                    "code": "internal",
                    "retryable": false,
                    "operation": "run.abort"
                }
            }
        }
    }));
    steps.push(json!({
        "expect": {
            "method": "recording.save_as",
            "params": {
                "run_id": "run-terminal-internal",
                "filename": "terminal-internal.warc"
            }
        }
    }));
    steps
        .push(json!({ "expect": { "method": "$/credit", "params": { "id": 17, "credits": 16 } } }));
    steps.push(json!({
        "reply": {
            "error": {
                "code": -32001,
                "message": "The Response recording could not be read.",
                "data": {
                    "code": "recording_invalid",
                    "retryable": false,
                    "operation": "recording.save_as",
                    "recording": "terminal-internal.warc",
                    "reason": "the recording file could not be read"
                }
            }
        }
    }));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "run_id": "run-terminal-internal" }
        }
    }));
    steps.push(
        json!({ "reply": { "result": run_report_value("run-terminal-internal", "failed") } }),
    );

    // Run 5 (ids 19..=21): pre-send raw validation refusals keep recording armed until finish.
    steps.extend(run_start_steps("run-presend", &presend_path));
    steps.push(json!({
        "expect": {
            "method": "run.finish",
            "params": { "_meta": { "raw": true }, "run_id": "run-presend" }
        }
    }));
    steps.push(json!({ "reply": { "result": run_report_value("run-presend", "finished") } }));
    steps.extend(save_recording_steps(21, "run-presend", "presend.warc"));

    let (process, endpoint) = scripted_daemon_from_steps(&env, &hello, steps);
    runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            hello,
        )
        .await
        .unwrap();

        // Run 1: wait-only deadline_exceeded on run.finish writes nothing and stays armed.
        let run1 = connection
            .start()
            .recording(Recording::record(wait_finish_path.to_string_lossy()))
            .await
            .unwrap();
        let err1 = run1.call("run.finish").await.unwrap_err();
        assert_eq!(err1.code(), ErrorCode::DEADLINE_EXCEEDED);
        let details1 = err1
            .details::<DeadlineExceededDetails>()
            .expect("deadline_exceeded carries typed DeadlineExceededDetails");
        assert_eq!(details1.waited_for, WaitedFor::RUN_END);
        assert_eq!(details1.elapsed, 5000);
        assert_eq!(details1.limit.key, "timeout.run");
        assert!(
            !wait_finish_path.exists(),
            "wait-only deadline_exceeded on run.finish must write nothing"
        );
        run1.call("run.finish").await.unwrap();
        assert_eq!(std::fs::read(&wait_finish_path).unwrap(), SAMPLE_WARC);
        run1.close().await.unwrap();

        // Run 2: wait-only deadline_exceeded on raw run.abort writes nothing and stays armed.
        let run2 = connection
            .start()
            .recording(Recording::record(wait_abort_path.to_string_lossy()))
            .await
            .unwrap();
        let err2 = run2.call("run.abort").await.unwrap_err();
        assert_eq!(err2.code(), ErrorCode::DEADLINE_EXCEEDED);
        let details2 = err2
            .details::<DeadlineExceededDetails>()
            .expect("deadline_exceeded carries typed DeadlineExceededDetails");
        assert_eq!(details2.waited_for, WaitedFor::RUN_END);
        assert_eq!(details2.elapsed, 5000);
        assert_eq!(details2.limit.key, "timeout.close");
        assert!(
            !wait_abort_path.exists(),
            "wait-only deadline_exceeded on run.abort must write nothing"
        );
        run2.close().await.unwrap();
        assert_eq!(std::fs::read(&wait_abort_path).unwrap(), SAMPLE_WARC);

        // Run 3: terminal resources_exhausted keeps error precedence over write failure + RunWarning.
        let run3 = connection
            .start()
            .recording(Recording::record(terminal_resources_path.to_string_lossy()))
            .await
            .unwrap();
        let err3 = run3.call("run.finish").await.unwrap_err();
        assert_eq!(err3.code(), ErrorCode::RESOURCES_EXHAUSTED);
        assert!(!terminal_resources_path.exists());
        run3.close().await.unwrap();

        // Run 4: terminal internal keeps error precedence over recording_invalid and disarms.
        let run4 = connection
            .start()
            .recording(Recording::record(terminal_internal_path.to_string_lossy()))
            .await
            .unwrap();
        let err4 = run4.call("run.abort").await.unwrap_err();
        assert_eq!(err4.code(), ErrorCode::INTERNAL);
        assert!(!terminal_internal_path.exists());
        run4.close().await.unwrap();

        // Run 5: pre-send raw validation refusals must leave recording settlement armed.
        let invalid_params = ErrorCode::new("invalid_params").unwrap();
        let run5 = connection
            .start()
            .recording(Recording::record(presend_path.to_string_lossy()))
            .await
            .unwrap();
        let non_obj = run5.call("run.finish").params(json!(42)).await.unwrap_err();
        assert_eq!(non_obj.code(), invalid_params);
        let wrong_ns = run5.call("page.reload").await.unwrap_err();
        assert_eq!(wrong_ns.code(), invalid_params);
        let own_param = run5
            .call("run.finish")
            .params(json!({ "run_id": "other" }))
            .await
            .unwrap_err();
        assert_eq!(own_param.code(), invalid_params);
        let own_meta = run5
            .call("run.finish")
            .params(json!({ "_meta": {} }))
            .await
            .unwrap_err();
        assert_eq!(own_meta.code(), invalid_params);
        let timeout_conflict = run5
            .call("run.finish")
            .params(json!({ "timeout": 500 }))
            .timeout(Duration::from_millis(500))
            .await
            .unwrap_err();
        assert_eq!(timeout_conflict.code(), invalid_params);
        assert!(!presend_path.exists());

        run5.call("run.finish").await.unwrap();
        assert_eq!(std::fs::read(&presend_path).unwrap(), SAMPLE_WARC);
        run5.close().await.unwrap();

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
fn terminal_progress_then_close_publishes_non_detached_once_and_skips_detached() {
    let runtime = real_time_runtime();
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let hello = daemon_hello();

    let non_detached_path = work.path().join("progress-close.warc");
    let detached_path = work.path().join("progress-detached.warc");

    let mut steps = Vec::new();
    // Run 1 (ids 2..=5): non-detached Run observes terminal run.progress, then close() publishes
    // once without sending run.abort.
    steps.extend(run_start_steps("run-progress-close", &non_detached_path));
    steps.push(json!({
        "expect": {
            "method": "run.progress",
            "params": { "run_id": "run-progress-close" }
        }
    }));
    steps.push(progress_reply("run-progress-close", 1, "running", false));
    steps.push(json!({
        "expect": {
            "method": "run.progress",
            "params": { "run_id": "run-progress-close", "after": 1 }
        }
    }));
    steps.push(progress_reply("run-progress-close", 2, "finished", true));
    steps.extend(save_recording_steps(
        5,
        "run-progress-close",
        "progress-close.warc",
    ));

    // Run 2 (ids 6..=7): detached Run observes terminal run.progress, then close() writes nothing
    // and sends neither run.abort nor recording.save_as.
    steps.extend(run_start_steps("run-progress-detached", &detached_path));
    steps.push(json!({
        "expect": {
            "method": "run.progress",
            "params": { "run_id": "run-progress-detached" }
        }
    }));
    steps.push(progress_reply("run-progress-detached", 1, "finished", true));

    let (process, endpoint) = scripted_daemon_from_steps(&env, &hello, steps);
    runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            hello,
        )
        .await
        .unwrap();

        let run = connection
            .start()
            .recording(Recording::record(non_detached_path.to_string_lossy()))
            .await
            .unwrap();
        let mut progress = run.progress();
        let first = progress.next().await.unwrap().unwrap();
        assert_eq!(first.lifecycle, Lifecycle::Running);
        assert!(!non_detached_path.exists());
        let last = progress.next().await.unwrap().unwrap();
        assert_eq!(last.lifecycle, Lifecycle::Finished);
        assert!(last.last);
        assert!(
            !non_detached_path.exists(),
            "run.progress itself does not publish; close() publishes once"
        );
        drop(progress);

        run.close().await.unwrap();
        assert_eq!(std::fs::read(&non_detached_path).unwrap(), SAMPLE_WARC);
        run.close().await.unwrap();

        let (detached, ()) = connection
            .start_held_with_recording(
                RUN_START.name,
                Some(Recording::record(detached_path.to_string_lossy())),
                true,
                StartDispatch::default(),
                |recording, recording_bytes| RunStartParams {
                    recording,
                    recording_bytes,
                    ..RunStartParams::default()
                },
                |started: RunStarted| (started, ()),
            )
            .await
            .unwrap();
        let mut detached_progress = detached.progress();
        let detached_last = detached_progress.next().await.unwrap().unwrap();
        assert_eq!(detached_last.lifecycle, Lifecycle::Finished);
        drop(detached_progress);

        detached.close().await.unwrap();
        assert!(
            !detached_path.exists(),
            "detached Run close() must not publish automatic recording"
        );

        connection.close().await.unwrap();
    });

    let status = process.child().wait().unwrap();
    assert!(status.success(), "scripted daemon exited with {status}");
}

#[test]
fn close_writes_nothing_on_non_terminal_abort_failure_and_transport_loss() {
    let runtime = real_time_runtime();
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let hello = daemon_hello();

    let deadline_path = work.path().join("close-deadline.warc");
    let in_use_path = work.path().join("close-in-use.warc");
    let lost_path = work.path().join("close-lost.warc");

    let mut steps = Vec::new();
    // Run 1 (ids 2..=3): close()'s run.abort fails with wait-only deadline_exceeded -> 0 write.
    steps.extend(run_start_steps("run-close-deadline", &deadline_path));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "run_id": "run-close-deadline" }
        }
    }));
    steps.push(deadline_exceeded_reply("run.abort", "timeout.close"));

    // Run 2 (ids 4..=5): close()'s run.abort fails with non-terminal run_in_use -> 0 write.
    steps.extend(run_start_steps("run-close-in-use", &in_use_path));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "run_id": "run-close-in-use" }
        }
    }));
    steps.push(json!({
        "reply": {
            "error": {
                "code": -32002,
                "message": "Another engine holds the Run's writer lock.",
                "data": {
                    "code": "run_in_use",
                    "retryable": true,
                    "operation": "run.abort"
                }
            }
        }
    }));

    // Run 3 (ids 6..=7): close()'s run.abort loses the transport before any reply -> 0 write.
    steps.extend(run_start_steps("run-close-lost", &lost_path));
    steps.push(json!({
        "expect": {
            "method": "run.abort",
            "params": { "run_id": "run-close-lost" }
        }
    }));
    steps.push(json!({ "close": {} }));

    let (process, endpoint) = scripted_daemon_from_steps(&env, &hello, steps);
    runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint),
            hello,
        )
        .await
        .unwrap();

        let run1 = connection
            .start()
            .recording(Recording::record(deadline_path.to_string_lossy()))
            .await
            .unwrap();
        let err1 = run1.close().await.unwrap_err();
        assert_eq!(err1.code(), ErrorCode::DEADLINE_EXCEEDED);
        assert!(
            !deadline_path.exists(),
            "non-terminal deadline_exceeded on close()'s run.abort must write nothing"
        );

        let run2 = connection
            .start()
            .recording(Recording::record(in_use_path.to_string_lossy()))
            .await
            .unwrap();
        let err2 = run2.close().await.unwrap_err();
        assert_eq!(err2.code(), ErrorCode::RUN_IN_USE);
        assert!(
            !in_use_path.exists(),
            "non-terminal run_in_use on close()'s run.abort must write nothing"
        );

        let run3 = connection
            .start()
            .recording(Recording::record(lost_path.to_string_lossy()))
            .await
            .unwrap();
        run3.close().await.unwrap();
        assert!(
            !lost_path.exists(),
            "transport loss on close()'s run.abort must write nothing"
        );

        connection.close().await.unwrap();
    });

    let status = process.child().wait().unwrap();
    assert!(status.success(), "scripted daemon exited with {status}");
}

#[test]
fn close_after_terminal_progress_succeeds_without_writing_when_connection_closed() {
    let runtime = real_time_runtime();
    let env = TestEnv::new();
    let work = tempfile::tempdir().unwrap();
    let hello = daemon_hello();

    // Case 1: peer closes transport after terminal `run.progress` (so `connection.is_closed()`
    // or `is_ended_by_close()` holds before `run.close()` runs) -> `run.close()` returns `Ok(())`
    // without writing anything.
    let closed_before_path = work.path().join("ended-closed-before.warc");
    let mut steps1 = Vec::new();
    steps1.extend(run_start_steps(
        "run-ended-closed-before",
        &closed_before_path,
    ));
    steps1.push(json!({
        "expect": {
            "method": "run.progress",
            "params": { "run_id": "run-ended-closed-before" }
        }
    }));
    steps1.push(progress_reply(
        "run-ended-closed-before",
        1,
        "finished",
        true,
    ));
    steps1.push(json!({ "close": {} }));

    let (process1, endpoint1) = scripted_daemon_from_steps(&env, &hello, steps1);
    runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint1),
            hello.clone(),
        )
        .await
        .unwrap();

        let run = connection
            .start()
            .recording(Recording::record(closed_before_path.to_string_lossy()))
            .await
            .unwrap();
        let mut progress = run.progress();
        let last = progress.next().await.unwrap().unwrap();
        assert_eq!(last.lifecycle, Lifecycle::Finished);
        assert!(last.last);
        drop(progress);

        // Wait until the peer close settles on the client connection so `run.close()` observes
        // a closed/lost connection on `State::Ended`.
        let probe = run.call("run.progress").await.unwrap_err();
        assert!(
            matches!(
                probe.code(),
                ErrorCode::CLOSED | ErrorCode::CONNECTION_LOST | ErrorCode::ENGINE_EXITED
            ),
            "expected connection loss after peer close, got {probe:?}"
        );

        run.close()
            .await
            .expect("close on State::Ended must succeed when connection is already closed");
        assert!(
            !closed_before_path.exists(),
            "close on closed connection must write nothing"
        );
        connection.close().await.unwrap();
    });
    let status1 = process1.child().wait().unwrap();
    assert!(status1.success(), "scripted daemon 1 exited with {status1}");

    // Case 2: peer accepts `recording.save_as` during `run.close()` on `State::Ended` and drops
    // the connection mid-stream (`error.is_ended_by_close()`) -> `run.close()` returns `Ok(())`
    // without writing anything.
    let closed_mid_path = work.path().join("ended-closed-mid.warc");
    let mut steps2 = Vec::new();
    steps2.extend(run_start_steps("run-ended-closed-mid", &closed_mid_path));
    steps2.push(json!({
        "expect": {
            "method": "run.progress",
            "params": { "run_id": "run-ended-closed-mid" }
        }
    }));
    steps2.push(progress_reply("run-ended-closed-mid", 1, "finished", true));
    steps2.push(json!({
        "expect": {
            "method": "recording.save_as",
            "params": {
                "run_id": "run-ended-closed-mid",
                "filename": "ended-closed-mid.warc"
            }
        }
    }));
    steps2
        .push(json!({ "expect": { "method": "$/credit", "params": { "id": 4, "credits": 16 } } }));
    steps2.push(json!({ "close": {} }));

    let (process2, endpoint2) = scripted_daemon_from_steps(&env, &hello, steps2);
    runtime.block_on(async {
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::Os,
            &Endpoint::Daemon(endpoint2),
            hello,
        )
        .await
        .unwrap();

        let run = connection
            .start()
            .recording(Recording::record(closed_mid_path.to_string_lossy()))
            .await
            .unwrap();
        let mut progress = run.progress();
        let last = progress.next().await.unwrap().unwrap();
        assert_eq!(last.lifecycle, Lifecycle::Finished);
        assert!(last.last);
        drop(progress);

        run.close()
            .await
            .expect("close on State::Ended must suppress is_ended_by_close()");
        assert!(
            !closed_mid_path.exists(),
            "connection drop during recording.save_as must write nothing"
        );
        connection.close().await.unwrap();
    });
    let status2 = process2.child().wait().unwrap();
    assert!(status2.success(), "scripted daemon 2 exited with {status2}");
}
