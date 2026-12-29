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
use goodfetch_protocol::connection::{DeadlineExceededDetails, HelloParams, WaitedFor};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::run::Recording;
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
const RAW_FAILURE_PRECEDENCE_SCRIPT: &str =
    "sdk-rust/run/response-recordings-raw-failure-precedence.json";

#[expect(
    clippy::disallowed_methods,
    reason = "the test writes the Scripted engine's script and reads its runtime file before any async worker runs"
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

    let failed_save_ok_path = work.path().join("failed-save-ok.warc");
    let failed_save_err_path = work.path().join("failed-save-err.warc");
    let presend_path = work.path().join("presend.warc");

    let (process, endpoint) = scripted_daemon_with_replacements(
        &env,
        RAW_FAILURE_PRECEDENCE_SCRIPT,
        &hello,
        &[
            ("/work/out/failed-save-ok.warc", &failed_save_ok_path),
            ("/work/out/failed-save-err.warc", &failed_save_err_path),
            ("/work/out/presend.warc", &presend_path),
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

        // Run 1: failed raw ending saves recording best-effort while returning Run's error.
        let run1 = connection
            .start()
            .recording(Recording::record(failed_save_ok_path.to_string_lossy()))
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
        let details2 = err2
            .details::<DeadlineExceededDetails>()
            .expect("deadline_exceeded carries typed DeadlineExceededDetails");
        assert_eq!(details2.waited_for, WaitedFor::RUN_END);
        assert_eq!(details2.elapsed, 5000);
        assert_eq!(details2.limit.key, "timeout.close");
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
