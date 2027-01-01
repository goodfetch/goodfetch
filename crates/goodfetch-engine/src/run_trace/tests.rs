//! The Run trace's writers through their interface: each line passes
//! through the Run's `Mask` as a kept output (spec #564), which a Run whose
//! `security.redaction` is off lifts.
//! Covers: story:4-56, story:4-76
#![expect(
    clippy::disallowed_methods,
    reason = "the test reads the Run trace's files back"
)]

use std::sync::Arc;

use goodfetch_protocol::home::{
    RUN_TRACE_CDP_COMMANDS, RUN_TRACE_NOTIFICATIONS, RUN_TRACE_PROVENANCE, RUN_TRACE_REQUESTS,
    RUN_TRACE_STOPPED,
};
use goodfetch_protocol::page::events::PAGE_REQUEST_FAILED;
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::json;

use goodfetch_counted_work::{CountedWork, Row};

use super::{NotificationFailure, RequestLog, RunTrace};
use crate::mask::{Mask, Masks, Reach, Redaction};
use crate::tasks::{BlockingPolicy, TaskOwner};

fn joined(redaction: Redaction) -> Mask {
    let mask = Masks::new().for_run(redaction);
    mask.join(
        "proxy.password",
        &SecretString::from("pa ss\"w/rd>?9~"),
        Reach::Value,
    );
    mask
}

/// The Run trace of a Run whose folder is `env`'s, under `owner`, masked
/// with `redaction`, counting on `work`, its Provenance log on.
fn trace(
    owner: &Arc<TaskOwner>,
    env: &TestEnv,
    redaction: Redaction,
    work: &CountedWork,
) -> RunTrace {
    RunTrace::new(
        Arc::clone(owner),
        env.folder(),
        joined(redaction),
        work.clone(),
        true,
    )
}

#[rstest]
#[case::redaction_on(Redaction::On, "https://example.test/?p=%proxy.password%")]
#[case::redaction_off(Redaction::Off, "https://example.test/?p=pa%20ss%22w%2Frd%3E%3F9~")]
fn the_request_log_writes_a_resolved_value_only_when_its_runs_redaction_is_off(
    #[case] redaction: Redaction,
    #[case] expected_url: &str,
) {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = trace(&owner, &env, redaction, &CountedWork::default());

    goodfetch_test_support::runtime()
        .block_on(RequestLog::new(&trace).record(
            &PAGE_REQUEST_FAILED,
            &json!({ "url": "https://example.test/?p=pa%20ss%22w%2Frd%3E%3F9~" }),
        ))
        .unwrap();

    let raw = std::fs::read_to_string(env.folder().join(RUN_TRACE_REQUESTS)).unwrap();
    let line: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
    assert_eq!(line["event"], json!("page.request_failed"));
    assert_eq!(line["data"]["url"], json!(expected_url));
    assert_eq!(line["seq"], json!(1));
    assert!(
        line["timestamp"].as_str().is_some_and(|ts| !ts.is_empty()),
        "expected RFC 3339 timestamp on request log entry: {line}"
    );
}

#[rstest]
#[case::redaction_on(
    Redaction::On,
    "{\"action\":\"filled\",\"value\":\"%proxy.password%\"}\n"
)]
#[case::redaction_off(
    Redaction::Off,
    "{\"action\":\"filled\",\"value\":\"pa ss\\\"w/rd>?9~\"}\n"
)]
fn the_provenance_log_writes_a_resolved_value_only_when_its_runs_redaction_is_off(
    #[case] redaction: Redaction,
    #[case] written: &str,
) {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = trace(&owner, &env, redaction, &CountedWork::default());

    goodfetch_test_support::runtime()
        .block_on(trace.provenance(json!({ "action": "filled", "value": "pa ss\"w/rd>?9~" })))
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(env.folder().join(RUN_TRACE_PROVENANCE)).unwrap(),
        written
    );
}

#[rstest]
#[case::redaction_on(Redaction::On, "ops-%proxy.password%")]
#[case::redaction_off(Redaction::Off, "ops-pa ss\"w/rd>?9~")]
fn the_notification_failure_log_masks_secrets_and_round_trips(
    #[case] redaction: Redaction,
    #[case] expected_channel: &str,
) {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = trace(&owner, &env, redaction, &CountedWork::default());
    let failure = NotificationFailure {
        channel: "ops-pa ss\"w/rd>?9~".to_owned(),
        failure: "server_error".to_owned(),
        event_id: "run_r1_run_failed".to_owned(),
        event: "run_failed".to_owned(),
        attempt: 0,
        transient: true,
        occurred_at: std::time::SystemTime::UNIX_EPOCH,
    };

    goodfetch_test_support::runtime().block_on(async {
        trace.notification_failure(&failure).await.unwrap();
        trace
            .stop_for_storage(
                env.folder().to_path_buf(),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;
        // Entries after storage-critical stop are ignored.
        trace.notification_failure(&failure).await.unwrap();
    });

    let raw = std::fs::read_to_string(env.folder().join(RUN_TRACE_NOTIFICATIONS)).unwrap();
    let lines: Vec<&str> = raw.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "expected 1 failure line + 1 stop mark: {raw}"
    );
    let parsed: NotificationFailure = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(parsed.channel, expected_channel);
    assert_eq!(parsed.failure, "server_error");
    assert_eq!(parsed.event_id, "run_r1_run_failed");
    assert_eq!(parsed.event, "run_failed");
    assert_eq!(parsed.attempt, 0);
    assert!(parsed.transient);
    assert_eq!(parsed.occurred_at, std::time::SystemTime::UNIX_EPOCH);
}

/// The Run's one writer holds its Provenance log's file (ADR 0140's E5):
/// its folder is created and its file opened once, at the first entry, the
/// Run's work on `E5.run_file_opens`, never an entry's `E5.file_opens` or a
/// page's `F1.file_opens`, its one task is started then, on `E5.run_spawns`,
/// and each entry is on file once it is recorded, so a read straight after
/// the Call that wrote it sees it and a process killed then has written it.
#[test]
fn the_provenance_log_opens_its_file_once_and_each_entry_is_on_file_once_recorded() {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let trace = trace(&owner, &env, Redaction::On, &work);
    let runtime = goodfetch_test_support::runtime();

    let read = (1..=3)
        .map(|step| {
            runtime
                .block_on(trace.provenance(json!({ "action": "step", "step": step })))
                .unwrap();
            std::fs::read_to_string(env.folder().join(RUN_TRACE_PROVENANCE)).unwrap()
        })
        .collect::<Vec<_>>();

    assert_eq!(
        (
            read,
            [
                Row::RunTraceRunFileOpens,
                Row::RunTraceFileOpens,
                Row::PageFileOpens,
                Row::RunTraceRunSpawns,
                Row::RunTraceSpawns,
            ]
            .map(|row| work.read(row)),
        ),
        (
            vec![
                "{\"action\":\"step\",\"step\":1}\n".to_owned(),
                "{\"action\":\"step\",\"step\":1}\n{\"action\":\"step\",\"step\":2}\n".to_owned(),
                "{\"action\":\"step\",\"step\":1}\n{\"action\":\"step\",\"step\":2}\n{\"action\":\"step\",\"step\":3}\n"
                    .to_owned(),
            ],
            [2, 0, 0, 1, 0],
        )
    );
}

/// Every kind of entry goes through the Run's one writer (ADR 0140's E5): the
/// Run trace's folder is created once and each file opened once a Run, at its
/// first entry, its one task started then, all the Run's work, and no entry
/// opens, creates or spawns anything more; a CDP command's line, which no one
/// waits for, is on file once the Run ends.
#[test]
fn every_kind_of_entry_goes_through_one_writer_that_opens_each_file_once() {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let trace = trace(&owner, &env, Redaction::On, &work);
    let requests = RequestLog::new(&trace);

    goodfetch_test_support::runtime().block_on(async {
        for step in 1..=3 {
            trace
                .provenance(json!({ "action": "step", "step": step }))
                .await
                .unwrap();
            requests
                .record(&PAGE_REQUEST_FAILED, &json!({ "step": step }))
                .await
                .unwrap();
            trace.cdp_command("Page.navigate").await;
        }
        owner.stop().await;
    });

    let lines = |file: &str| {
        std::fs::read_to_string(env.folder().join(file))
            .unwrap()
            .lines()
            .count()
    };
    assert_eq!(
        (
            [
                RUN_TRACE_PROVENANCE,
                RUN_TRACE_REQUESTS,
                RUN_TRACE_CDP_COMMANDS
            ]
            .map(lines),
            [
                Row::RunTraceRunFileOpens,
                Row::RunTraceRunSpawns,
                Row::RunTraceFileOpens,
                Row::RunTraceSpawns,
                Row::InterceptedFileOpens,
                Row::CdpFileOpens,
                Row::PageFileOpens,
                Row::InterceptedEntries,
            ]
            .map(|row| work.read(row)),
        ),
        ([3, 3, 3], [4, 1, 0, 0, 0, 0, 0, 3])
    );
}

/// A request log line recorded without waiting goes to the Run's started
/// writer with no task started (`C5.spawns`); the Run's first line, before
/// any entry started the writer, goes through one task of the Run, which
/// starts it. Each is on file once the Run ends.
#[test]
fn a_line_recorded_without_waiting_starts_a_task_only_before_the_writer_started() {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let trace = trace(&owner, &env, Redaction::On, &work);
    let requests = RequestLog::new(&trace);
    let recorded = |step: u32| {
        crate::tasks::counting_starts_now(work.clone(), Row::InterceptedSpawns, || {
            requests.record_now(&PAGE_REQUEST_FAILED, &json!({ "step": step }));
        });
    };

    let spawned = goodfetch_test_support::runtime().block_on(async {
        recorded(1);
        let before_start = work.read(Row::InterceptedSpawns);
        trace.start().await.unwrap();
        recorded(2);
        recorded(3);
        owner.stop().await;
        (before_start, work.read(Row::InterceptedSpawns))
    });

    let lines = std::fs::read_to_string(env.folder().join(RUN_TRACE_REQUESTS))
        .unwrap()
        .lines()
        .count();
    assert_eq!((spawned, lines), ((1, 1), 3));
}

/// A Run whose `provenance.log` is off writes no Provenance entry and starts
/// no writer for it: nothing is opened, spawned or written (ADR 0138).
#[test]
fn a_run_with_its_provenance_log_off_writes_no_provenance_entry() {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let trace = RunTrace::new(
        Arc::clone(&owner),
        env.folder(),
        joined(Redaction::On),
        work.clone(),
        false,
    );

    goodfetch_test_support::runtime().block_on(async {
        trace.provenance(json!({ "action": "step" })).await.unwrap();
        owner.stop().await;
    });

    assert_eq!(
        (
            env.folder().join(RUN_TRACE_PROVENANCE).exists(),
            [
                Row::RunTraceRunFileOpens,
                Row::RunTraceFileOpens,
                Row::RunTraceRunSpawns,
                Row::RunTraceSpawns,
            ]
            .map(|row| work.read(row)),
        ),
        (false, [0, 0, 0, 0])
    );
}

/// With `provenance.log` off (or after storage-critical stop), `provenance_with`
/// skips invoking its builder altogether so zero formatting work occurs
/// (`E5.formatting_off == 0`, `E5.file_opens == 0`, `E5.spawns == 0`; ADR 0140,
/// #4751); when active, it formats once and writes through the one writer.
#[test]
fn provenance_with_skips_formatting_when_trace_is_inactive() {
    let off_env = TestEnv::new();
    let off_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let off_work = CountedWork::default();
    let off_trace = RunTrace::new(
        Arc::clone(&off_owner),
        off_env.folder(),
        joined(Redaction::On),
        off_work.clone(),
        false,
    );
    let mut off_formatted = 0u64;

    goodfetch_test_support::runtime().block_on(async {
        assert!(!off_trace.logs_provenance());
        off_trace
            .provenance_with(|| {
                off_formatted += 1;
                json!({ "action": "never_built" })
            })
            .await
            .unwrap();
        off_owner.stop().await;
    });

    assert_eq!(off_formatted, 0);
    assert!(!off_env.folder().join(RUN_TRACE_PROVENANCE).exists());
    assert_eq!(
        [
            Row::RunTraceRunFileOpens,
            Row::RunTraceFileOpens,
            Row::RunTraceRunSpawns,
            Row::RunTraceSpawns,
            Row::RunTraceFormattingOff,
        ]
        .map(|row| off_work.read(row)),
        [0, 0, 0, 0, 0]
    );

    let on_env = TestEnv::new();
    let on_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let on_work = CountedWork::default();
    let on_trace = trace(&on_owner, &on_env, Redaction::On, &on_work);
    let mut on_formatted = 0u64;

    goodfetch_test_support::runtime().block_on(async {
        assert!(on_trace.logs_provenance());
        on_trace
            .provenance_with(|| {
                on_formatted += 1;
                json!({ "action": "built_once", "step": 1 })
            })
            .await
            .unwrap();
        on_trace
            .stop_for_storage(
                on_env.folder().join("trace"),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;
        assert!(!on_trace.logs_provenance());
        on_trace
            .provenance_with(|| {
                on_formatted += 1;
                json!({ "action": "after_stop" })
            })
            .await
            .unwrap();
        on_owner.stop().await;
    });

    assert_eq!(on_formatted, 1);
    assert_eq!(
        [
            Row::RunTraceFileOpens,
            Row::RunTraceSpawns,
            Row::RunTraceFormattingOff,
        ]
        .map(|row| on_work.read(row)),
        [0, 0, 0]
    );
    let written = std::fs::read_to_string(on_env.folder().join(RUN_TRACE_PROVENANCE)).unwrap();
    assert!(written.contains("built_once"), "{written}");
    assert!(!written.contains("after_stop"), "{written}");
}

/// A failed diagnostic write discards the failed buffered handle, stops
/// diagnostic tracing with ADR 0031's `"no_trace"` mark (`reason: "write_failed"`),
/// preserves only flushed line counts in `trace/stopped.json`, writes a
/// best-effort stop marker to other open diagnostic logs, never reopens the
/// file or formats subsequent entries (`E5.file_opens == 0`, `E5.spawns == 0`),
/// and leaves essential WARC output unaffected (#4902; ADRs 0031 and 0122).
///
/// Covers: `row:RT-03`
#[cfg(target_os = "linux")]
#[test]
fn a_failed_diagnostic_write_stops_trace_with_no_trace_mark_and_never_reopens() {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let trace = trace(&owner, &env, Redaction::On, &work);
    let runtime = goodfetch_test_support::runtime();

    let provenance_path = env.folder().join(RUN_TRACE_PROVENANCE);
    std::fs::create_dir_all(provenance_path.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("/dev/full", &provenance_path).unwrap();

    // Write one healthy request-log entry first so it is open and flushed.
    runtime
        .block_on(RequestLog::new(&trace).record(&PAGE_REQUEST_FAILED, &json!({ "step": 1 })))
        .unwrap();

    // Now fail a diagnostic write to `provenance.jsonl` (`/dev/full`).
    let failed = runtime
        .block_on(trace.provenance(json!({ "action": "step", "step": 1 })))
        .is_err();
    assert!(failed, "write to /dev/full must fail");
    assert!(
        trace.is_stopped(),
        "diagnostic write failure must stop trace"
    );
    assert!(
        !trace.logs_provenance(),
        "logs_provenance must become false once diagnostic trace stops"
    );

    let info = trace
        .stopped_info()
        .expect("stopped_info must be populated after diagnostic write failure");
    assert_eq!(info.mark, "no_trace");
    assert_eq!(info.reason, "write_failed");
    assert_eq!(info.files.get(RUN_TRACE_REQUESTS), Some(&1));
    assert!(
        !info.files.contains_key(RUN_TRACE_PROVENANCE),
        "failed flushed provenance line must not be counted: {:?}",
        info.files
    );

    let stopped_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(env.folder().join(RUN_TRACE_STOPPED)).unwrap(),
    )
    .unwrap();
    assert_eq!(stopped_json["mark"], json!("no_trace"));
    assert_eq!(stopped_json["reason"], json!("write_failed"));
    assert_eq!(stopped_json["files"][RUN_TRACE_REQUESTS], json!(1));
    assert!(stopped_json["files"].get(RUN_TRACE_PROVENANCE).is_none());

    let request_lines: Vec<serde_json::Value> =
        std::fs::read_to_string(env.folder().join(RUN_TRACE_REQUESTS))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(
        request_lines.len(),
        2,
        "1 entry + 1 stop mark: {request_lines:?}"
    );
    assert_eq!(request_lines[1]["event"], json!("run_trace.stopped"));
    assert_eq!(request_lines[1]["mark"], json!("no_trace"));
    assert_eq!(request_lines[1]["reason"], json!("write_failed"));

    // Even after removing `/dev/full`, later diagnostic entries never reopen or format.
    std::fs::remove_file(&provenance_path).unwrap();
    runtime
        .block_on(trace.provenance_with(|| panic!("must not format provenance after stop")))
        .unwrap();
    assert!(!provenance_path.exists());
    assert_eq!(work.read(Row::RunTraceFileOpens), 0);
    assert_eq!(work.read(Row::RunTraceSpawns), 0);

    // Essential WARC output on the same actor remains unaffected.
    let warc_dir = env.folder().join("warc");
    let run_id = goodfetch_protocol::run::RunId::parse("warc-after-trace-loss").unwrap();
    runtime
        .block_on(trace.warc_configure(test_warc_config(&warc_dir, &run_id, Vec::new())))
        .unwrap();
    let committed = runtime
        .block_on(trace.warc_append(vec![test_warc_exchange("/after-trace-loss")]))
        .unwrap();
    assert_eq!(committed.len(), 1);
    assert!(committed[0].committed_length > 0);
}

/// Under `BlockingPolicy::Threads`, invoking `on_stopped` on a diagnostic
/// write failure enters the captured Tokio runtime so spawning a task on the
/// Run's owner never panics, keeps the actor alive for WARC writes, preserves
/// `write_failed` even if `stop_for_storage` races afterwards, and skips
/// post-stop serialization/counting and actor spawns.
#[cfg(target_os = "linux")]
#[test]
fn write_failure_on_threads_actor_spawns_on_stopped_safely_and_never_retries_or_overwrites() {
    let env = TestEnv::new();
    let run_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let trace_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let (hook_tx, hook_rx) = tokio::sync::oneshot::channel();
    let hook_tx = Arc::new(crate::sync::Mutex::new(Some(hook_tx)));
    let spawn_owner = Arc::clone(&run_owner);
    let on_stopped = super::OnTraceStopped::new(move |info, _gap| {
        let tx = hook_tx.lock().take();
        spawn_owner.spawn(async move {
            if let Some(tx) = tx {
                let _ = tx.send(info);
            }
        });
    });
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&trace_owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: work.clone(),
        logs_provenance: true,
        trace_keep: goodfetch_protocol::run_trace::TraceKeep::WhenNeeded,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::from_secs(1),
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: Some(on_stopped),
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let runtime = goodfetch_test_support::runtime();

    // Make `provenance.jsonl` a directory so `open_file` fails immediately and
    // verify two concurrent appends never retry `open_file` (`E5.file_opens == 0`).
    let provenance_path = env.folder().join(RUN_TRACE_PROVENANCE);
    std::fs::create_dir_all(&provenance_path).unwrap();

    let (r1, r2, hook_info, committed, intercepted_after) = runtime.block_on(async {
        let (r1, r2) = tokio::join!(
            trace.provenance(json!({ "step": 1 })),
            trace.provenance(json!({ "step": 2 })),
        );
        let hook_info = tokio::time::timeout(std::time::Duration::from_secs(5), hook_rx)
            .await
            .expect("on_stopped must complete without Tokio runtime panic")
            .unwrap();

        // A racing `stop_for_storage` must not overwrite `trace/stopped.json`.
        trace
            .stop_for_storage(
                env.folder().join("trace"),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;

        // Post-stop diagnostic helpers skip formatting, counting, and actor work.
        let before = work.read(Row::InterceptedEntries);
        RequestLog::new(&trace)
            .record(&PAGE_REQUEST_FAILED, &json!({ "step": 3 }))
            .await
            .unwrap();
        trace.setting_changed(&json!({ "key": "k" })).await.unwrap();
        trace.plugin_call(&json!({ "method": "m" })).await.unwrap();
        trace.plugin_stream(&json!({ "kind": "s" })).await.unwrap();
        trace
            .notification_failure(&NotificationFailure {
                channel: "c".to_owned(),
                failure: "timeout".to_owned(),
                event_id: "e1".to_owned(),
                event: "run_failed".to_owned(),
                attempt: 0,
                transient: true,
                occurred_at: std::time::SystemTime::UNIX_EPOCH,
            })
            .await
            .unwrap();
        let calls = trace.calls().await.unwrap();
        calls
            .write_flushed("page.open", jiff::Timestamp::UNIX_EPOCH, Ok(()))
            .await;
        let intercepted_after = work.read(Row::InterceptedEntries) - before;

        // WARC writes on the same actor still succeed (proving actor did not panic).
        let warc_dir = env.folder().join("warc");
        let run_id = goodfetch_protocol::run::RunId::parse("threads-warc").unwrap();
        trace
            .warc_configure(test_warc_config(&warc_dir, &run_id, Vec::new()))
            .await
            .unwrap();
        let committed = trace
            .warc_append(vec![test_warc_exchange("/threads-ok")])
            .await
            .unwrap();
        trace_owner.stop().await;
        run_owner.stop().await;
        (r1, r2, hook_info, committed, intercepted_after)
    });

    assert!(r1.is_err() || r2.is_err(), "at least one write must fail");
    assert_eq!(hook_info.reason, "write_failed");
    assert_eq!(work.read(Row::RunTraceFileOpens), 0);
    assert_eq!(intercepted_after, 0);
    assert_eq!(committed.len(), 1);
    assert!(committed[0].committed_length > 0);
    let stopped_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(env.folder().join(RUN_TRACE_STOPPED)).unwrap(),
    )
    .unwrap();
    assert_eq!(stopped_json["reason"], json!("write_failed"));
}

/// Calling `RunTrace::calls()` when diagnostic tracing is already stopped
/// returns a no-op `CallLog` without spawning the writer actor.
#[test]
fn calls_on_stopped_trace_does_not_spawn_writer() {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let trace = trace(&owner, &env, Redaction::On, &work);

    goodfetch_test_support::runtime().block_on(async {
        trace
            .stop_for_storage(
                env.folder().join("trace"),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;
        let calls = trace.calls().await.unwrap();
        calls
            .write_flushed("run.start", jiff::Timestamp::UNIX_EPOCH, Ok(()))
            .await;
        owner.stop().await;
    });

    assert_eq!(work.read(Row::RunTraceRunSpawns), 0);
    assert_eq!(work.read(Row::RunTraceSpawns), 0);
}

fn test_warc_exchange(path: &str) -> crate::response_recording::SanitizedExchange {
    crate::response_recording::SanitizedExchange {
        recorded_at: jiff::Timestamp::UNIX_EPOCH,
        method: "GET".to_owned(),
        url: format!("https://example.test{path}"),
        request_headers: vec![("accept".to_owned(), "text/html".to_owned())],
        request_body: Vec::new(),
        status: 200,
        response_headers: vec![("content-type".to_owned(), "text/html".to_owned())],
        response_body: format!("<h1>{path}</h1>").into_bytes(),
        truncated: false,
    }
}

fn test_warc_config(
    folder: &std::path::Path,
    run_id: &goodfetch_protocol::run::RunId,
    committed: Vec<crate::run_trace::CommittedWarcFile>,
) -> crate::run_trace::WarcOutputConfig {
    crate::run_trace::WarcOutputConfig {
        folder: folder.to_owned(),
        run_id: run_id.clone(),
        software: "Foxhound test".to_owned(),
        gzip: true,
        max_file_size: 1 << 20,
        now: std::time::SystemTime::UNIX_EPOCH,
        id_seed: 42,
        committed,
    }
}

/// WARC records written through `RunTrace` share the Run's one actor and open
/// WARC handle (0 `E5.file_opens` and 0 `E5.spawns` per record; ADR 0140 D9),
/// and a resume cuts any torn tail past `committed_length` before continuing
/// the same file (ADR 0122).
#[test]
fn warc_records_on_run_trace_cost_zero_per_record_opens_and_spawns_and_cut_back_on_resume() {
    use std::io::Write as _;

    use bytes::Bytes;
    use goodfetch_protocol::run::RunId;

    use crate::warc::{self, RecordType};

    let env = TestEnv::new();
    let warc_folder = env.folder().join("warc");
    let run_id = RunId::parse("warc-trace-unit").unwrap();

    let work = CountedWork::default();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let rt = goodfetch_test_support::runtime();
    let committed = rt.block_on(async {
        let trace = trace(&owner, &env, Redaction::On, &work);
        trace
            .warc_configure(test_warc_config(&warc_folder, &run_id, Vec::new()))
            .await
            .unwrap();
        let c1 = trace
            .warc_append(vec![test_warc_exchange("/one")])
            .await
            .unwrap();
        let c2 = trace
            .warc_append(vec![
                test_warc_exchange("/two"),
                test_warc_exchange("/three"),
            ])
            .await
            .unwrap();
        owner.stop().await;
        assert_eq!(c1.len(), 1);
        assert_eq!(c2.len(), 1);
        assert_eq!(c1[0].filename, c2[0].filename);
        assert!(c2[0].committed_length > c1[0].committed_length);
        c2
    });

    // Zero per-record file opens and zero per-record spawns (ADR 0140 D9).
    assert_eq!(work.read(Row::RunTraceFileOpens), 0);
    assert_eq!(work.read(Row::RunTraceSpawns), 0);
    assert_eq!(work.read(Row::RunTraceRunSpawns), 1);

    // Simulate a torn write past `committed_length` before resume.
    let warc_path = warc_folder.join(&committed[0].filename);
    {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&warc_path)
            .unwrap();
        f.write_all(b"TORN_UNCOMMITTED_TAIL").unwrap();
    }

    // Resume cuts back the torn tail and continues appending to the same file.
    let owner2 = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work2 = CountedWork::default();
    let resumed = rt.block_on(async {
        let trace2 = trace(&owner2, &env, Redaction::On, &work2);
        trace2
            .warc_configure(test_warc_config(&warc_folder, &run_id, committed.clone()))
            .await
            .unwrap();
        let c3 = trace2
            .warc_append(vec![test_warc_exchange("/four")])
            .await
            .unwrap();
        owner2.stop().await;
        c3
    });

    assert_eq!(resumed[0].filename, committed[0].filename);
    let parsed = warc::read(&Bytes::from(std::fs::read(&warc_path).unwrap()), 100)
        .expect("resumed WARC file must parse cleanly with no torn tail");
    let uris: Vec<&str> = parsed
        .iter()
        .filter(|r| r.record_type() == RecordType::Response)
        .filter_map(warc::Record::target_uri)
        .collect();
    assert_eq!(
        uris,
        vec![
            "https://example.test/one",
            "https://example.test/two",
            "https://example.test/three",
            "https://example.test/four",
        ]
    );
}

/// Resuming a Run whose `run_id` is a hyphen-prefix of another Run in a shared
/// `warc.folder` (`crawl` vs `crawl-2`) must delete only uncommitted files of
/// `crawl`, leaving `crawl-2`'s WARC files untouched.
#[test]
fn warc_cut_back_preserves_other_runs_sharing_hyphen_prefix() {
    use goodfetch_protocol::run::RunId;

    let env = TestEnv::new();
    let warc_folder = env.folder().join("shared-warc");
    std::fs::create_dir_all(&warc_folder).unwrap();

    let crawl = RunId::parse("crawl").unwrap();
    let crawl_2 = RunId::parse("crawl-2").unwrap();
    let other_file = warc_folder.join(crate::run_trace::warc_filename(&crawl_2, 1, true));
    let uncommitted_own = warc_folder.join(crate::run_trace::warc_filename(&crawl, 2, true));
    std::fs::write(&other_file, b"other-run-warc").unwrap();
    std::fs::write(&uncommitted_own, b"stale-uncommitted").unwrap();

    let work = CountedWork::default();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let rt = goodfetch_test_support::runtime();
    rt.block_on(async {
        let trace = trace(&owner, &env, Redaction::On, &work);
        trace
            .warc_configure(test_warc_config(&warc_folder, &crawl, Vec::new()))
            .await
            .unwrap();
        owner.stop().await;
    });

    assert!(
        other_file.exists(),
        "crawl-2-00001.warc.gz must not be deleted when resuming crawl"
    );
    assert!(
        !uncommitted_own.exists(),
        "uncommitted crawl-00002.warc.gz must be cleaned up"
    );
}

/// Resuming when a committed WARC file is missing or shorter than its
/// recorded `committed_length` returns an error instead of silently seeking
/// past EOF or proceeding with corrupt files.
#[test]
fn warc_configure_rejects_missing_or_shortened_committed_files() {
    use goodfetch_protocol::run::RunId;

    let env = TestEnv::new();
    let warc_folder = env.folder().join("warc");
    let run_id = RunId::parse("warc-missing").unwrap();
    let committed = vec![crate::run_trace::CommittedWarcFile {
        sequence: 1,
        filename: crate::run_trace::warc_filename(&run_id, 1, true),
        committed_length: 128,
    }];

    let rt = goodfetch_test_support::runtime();
    // Missing folder / file.
    let work = CountedWork::default();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let err = rt.block_on(async {
        let trace = trace(&owner, &env, Redaction::On, &work);
        let res = trace
            .warc_configure(test_warc_config(&warc_folder, &run_id, committed.clone()))
            .await;
        owner.stop().await;
        res
    });
    assert!(err.is_err(), "missing committed WARC file must error");

    // File shorter than committed_length.
    std::fs::create_dir_all(&warc_folder).unwrap();
    std::fs::write(warc_folder.join(&committed[0].filename), b"too-short").unwrap();
    let work2 = CountedWork::default();
    let owner2 = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let err2 = rt.block_on(async {
        let trace = trace(&owner2, &env, Redaction::On, &work2);
        let res = trace
            .warc_configure(test_warc_config(&warc_folder, &run_id, committed))
            .await;
        owner2.stop().await;
        res
    });
    assert!(err2.is_err(), "shortened committed WARC file must error");
}

/// `warc_rollback` truncates uncommitted bytes (including removing any newly
/// rolled-over file) so the next committed append never seals uncommitted data,
/// and a failed `warc_append` latches failure so subsequent appends fail too.
#[test]
fn warc_rollback_removes_uncommitted_tail_and_failed_append_latches() {
    use bytes::Bytes;
    use goodfetch_protocol::run::RunId;

    use crate::warc::{self, RecordType};

    let env = TestEnv::new();
    let warc_folder = env.folder().join("warc");
    let run_id = RunId::parse("warc-rollback").unwrap();

    let work = CountedWork::default();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let rt = goodfetch_test_support::runtime();
    let committed = rt.block_on(async {
        let trace = trace(&owner, &env, Redaction::On, &work);
        let mut cfg = test_warc_config(&warc_folder, &run_id, Vec::new());
        cfg.max_file_size = 1; // force rollover on the second append
        trace.warc_configure(cfg).await.unwrap();

        let c1 = trace
            .warc_append(vec![test_warc_exchange("/committed-1")])
            .await
            .unwrap();
        // Second append rolls over into seq 2, then SQLite does not commit it.
        let rolled = trace
            .warc_append(vec![test_warc_exchange("/uncommitted-rolled")])
            .await
            .unwrap();
        assert_eq!(rolled[0].sequence, 2);
        assert!(warc_folder.join(&rolled[0].filename).exists());

        trace.warc_rollback().await.unwrap();
        assert!(
            !warc_folder.join(&rolled[0].filename).exists(),
            "rolled-over uncommitted file must be removed on rollback"
        );

        // Next append rolls over cleanly into seq 2 with only the committed exchange.
        let c2 = trace
            .warc_append(vec![test_warc_exchange("/committed-2")])
            .await
            .unwrap();
        assert_eq!(c2[0].sequence, 2);
        owner.stop().await;
        (c1, c2)
    });

    let p1 = warc::read(
        &Bytes::from(std::fs::read(warc_folder.join(&committed.0[0].filename)).unwrap()),
        100,
    )
    .unwrap();
    let p2 = warc::read(
        &Bytes::from(std::fs::read(warc_folder.join(&committed.1[0].filename)).unwrap()),
        100,
    )
    .unwrap();
    let uris: Vec<&str> = p1
        .iter()
        .chain(p2.iter())
        .filter(|r| r.record_type() == RecordType::Response)
        .filter_map(warc::Record::target_uri)
        .collect();
    assert_eq!(
        uris,
        vec![
            "https://example.test/committed-1",
            "https://example.test/committed-2",
        ]
    );

    // Latched failure after an I/O error (e.g. symlink to /dev/full on Linux).
    #[cfg(target_os = "linux")]
    {
        let fail_dir = env.folder().join("warc-fail");
        std::fs::create_dir_all(&fail_dir).unwrap();
        let fail_id = RunId::parse("warc-fail").unwrap();
        let target = fail_dir.join(crate::run_trace::warc_filename(&fail_id, 1, true));

        let work_f = CountedWork::default();
        let owner_f = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
        rt.block_on(async {
            let trace_f = trace(&owner_f, &env, Redaction::On, &work_f);
            trace_f
                .warc_configure(test_warc_config(&fail_dir, &fail_id, Vec::new()))
                .await
                .unwrap();
            // Place the `/dev/full` symlink after configure (since configure cleans
            // uncommitted files belonging to `fail_id`).
            std::os::unix::fs::symlink("/dev/full", &target).unwrap();
            assert!(
                trace_f
                    .warc_append(vec![test_warc_exchange("/one")])
                    .await
                    .is_err()
            );
            // Even after removing the /dev/full symlink, latched failure rejects
            // subsequent appends until resume cuts back.
            let _ = std::fs::remove_file(&target);
            assert!(
                trace_f
                    .warc_append(vec![test_warc_exchange("/two")])
                    .await
                    .is_err()
            );
            owner_f.stop().await;
        });
    }
}

/// `fetch.transport_resend` serializes all six closed reason values and obeys
/// `E5`: when the Run trace is stopped, zero lines are written, zero files are
/// opened, zero tasks are spawned, and zero entries are counted (ADR 0118).
#[test]
fn transport_resend_logs_closed_reasons_and_does_zero_work_when_stopped() {
    use crate::run_trace::{TRANSPORT_RESEND, TransportResend, TransportResendReason};

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let work = CountedWork::default();
    let active = trace(&owner, &env, Redaction::On, &work);
    let requests = RequestLog::new(&active);
    let reasons = [
        (
            TransportResendReason::GoawayUnprocessed,
            "goaway_unprocessed",
        ),
        (TransportResendReason::RefusedStream, "refused_stream"),
        (TransportResendReason::Http11Required, "http_1_1_required"),
        (
            TransportResendReason::MisdirectedRequest421,
            "misdirected_request_421",
        ),
        (
            TransportResendReason::ReusedConnectionClosed,
            "reused_connection_closed",
        ),
        (TransportResendReason::ReusedHttp1408, "reused_http1_408"),
    ];

    goodfetch_test_support::runtime().block_on(async {
        for (reason, _) in reasons {
            requests.transport_resend(&TransportResend {
                url: "https://site.test/page".to_owned(),
                reason,
                bytes: 128,
                protocol: "h2".to_owned(),
                reused: false,
            });
        }
        owner.stop().await;
    });

    let written: Vec<serde_json::Value> =
        std::fs::read_to_string(env.folder().join(RUN_TRACE_REQUESTS))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    assert_eq!(written.len(), reasons.len());
    let mut seen_reasons = std::collections::BTreeSet::new();
    for entry in &written {
        assert_eq!(entry["event"], TRANSPORT_RESEND);
        assert_eq!(entry["data"]["bytes"], 128);
        seen_reasons.insert(entry["data"]["reason"].as_str().unwrap().to_owned());
    }
    let expected_reasons: std::collections::BTreeSet<String> = reasons
        .iter()
        .map(|(_, expected)| (*expected).to_owned())
        .collect();
    assert_eq!(seen_reasons, expected_reasons);

    // Stopped trace: zero file opens, zero spawns, zero entries (`E5`).
    let stopped_env = TestEnv::new();
    let stopped_owner = Arc::new(TaskOwner::root(BlockingPolicy::Threads));
    let stopped_work = CountedWork::default();
    let stopped_trace = trace(&stopped_owner, &stopped_env, Redaction::On, &stopped_work);
    let stopped_log = RequestLog::new(&stopped_trace);
    goodfetch_test_support::runtime().block_on(async {
        stopped_trace
            .stop_for_storage(
                stopped_env.folder().to_path_buf(),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;
        assert!(stopped_log.is_stopped());
        let sample = TransportResend {
            url: "https://site.test/off".to_owned(),
            reason: TransportResendReason::RefusedStream,
            bytes: 64,
            protocol: "h2".to_owned(),
            reused: false,
        };
        stopped_log.transport_resend(&sample);
        stopped_owner.stop().await;
    });

    assert_eq!(
        [
            Row::RunTraceRunFileOpens,
            Row::RunTraceRunSpawns,
            Row::RunTraceFileOpens,
            Row::RunTraceSpawns,
            Row::InterceptedEntries,
        ]
        .map(|row| stopped_work.read(row)),
        [0, 0, 0, 0, 0]
    );
    assert!(!stopped_env.folder().join(RUN_TRACE_REQUESTS).exists());
}

#[test]
fn timeline_segments_index_read_step_artifact_and_har_round_trip() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceKeep};

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let work = CountedWork::default();
    let trace = trace(&owner, &env, Redaction::On, &work);

    let frame_bytes = b"\xff\xd8\xff\xe0fake-jpeg-bytes";
    let dom_bytes = br#"{"documents":[{"nodes":{"nodeName":["HTML"]}}]}"#;
    let frame = super::StoredArtifact::from_bytes("image/jpeg", frame_bytes);
    let dom = super::StoredArtifact::from_bytes("application/json", dom_bytes);

    let snapshot_metas = goodfetch_test_support::runtime().block_on(async {
        trace
            .timeline_append(super::TimelineRecord {
                page_id: Some("page-1".to_owned()),
                name: Some("page.click".to_owned()),
                url: Some("https://example.test/shop".to_owned()),
                duration_ms: Some(14),
                outcome: Some("ok".to_owned()),
                frame: Some(frame.clone()),
                dom_snapshot: Some(dom.clone()),
                ..super::TimelineRecord::new(TimelineKind::Action)
            })
            .await
            .unwrap();
        trace
            .timeline_enqueue(super::TimelineRecord {
                page_id: Some("page-1".to_owned()),
                name: Some("console".to_owned()),
                url: Some("https://example.test/shop".to_owned()),
                level: Some("warning".to_owned()),
                message: Some("token=pa ss\"w/rd>?9~".to_owned()),
                ..super::TimelineRecord::new(TimelineKind::Console)
            })
            .await;
        trace
            .timeline_enqueue(super::TimelineRecord {
                page_id: Some("page-1".to_owned()),
                name: Some("network".to_owned()),
                url: Some("https://example.test/api?foo=bar&x=1".to_owned()),
                duration_ms: Some(23),
                outcome: Some("OK".to_owned()),
                status: Some(200),
                method: Some("GET".to_owned()),
                level: Some("browser".to_owned()),
                network: Some(super::NetworkTraceDetail {
                    resource_type: Some("fetch".to_owned()),
                    mime_type: Some("application/json".to_owned()),
                    body_size: Some(42),
                    tier: Some("browser".to_owned()),
                    request_headers: vec![("accept".to_owned(), "application/json".to_owned())],
                    response_headers: vec![(
                        "content-type".to_owned(),
                        "application/json".to_owned(),
                    )],
                }),
                ..super::TimelineRecord::new(TimelineKind::Network)
            })
            .await;
        RequestLog::new(&trace)
            .record(
                &PAGE_REQUEST_FAILED,
                &json!({ "url": "https://blocked.test/ad.js?tag=1", "method": "GET", "reason": "egress_refused" }),
            )
            .await
            .unwrap();
        // Non-failure transport resend note must not leak as a synthetic HAR failure.
        RequestLog::new(&trace)
            .note(
                super::TRANSPORT_RESEND,
                &json!({ "url": "https://example.test/retry", "reason": "goaway_unprocessed", "bytes": 0, "protocol": "h2", "reused": true }),
            )
            .await
            .unwrap();
        let metas = trace.flush_segments_snapshot().await.unwrap();
        owner.stop().await;
        metas
    });

    assert_eq!(snapshot_metas.len(), 1);
    assert_eq!(snapshot_metas[0].segment_id, 1);
    assert_eq!(snapshot_metas[0].entry_count, 3);
    assert_eq!(work.read(Row::RunTraceFileOpens), 0);
    assert_eq!(work.read(Row::RunTraceSpawns), 0);

    // Index into in-memory SQLite using run_trace::TABLES and read back.
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    for stmt in super::TABLES.statements {
        conn.execute(stmt, []).unwrap();
    }
    super::index::write_run_end_index(
        &conn,
        &snapshot_metas,
        &[],
        &super::TraceMetaRecord {
            keep: TraceKeep::WhenNeeded,
            no_trace: None,
            had_takeover: false,
            had_effect: false,
            retained: true,
            redaction_enabled: true,
            mask_map_digest: None,
        },
        &[],
        false,
    )
    .unwrap();
    let indexed = super::index::read_segments(&conn).unwrap();
    assert_eq!(indexed.len(), 1);
    assert!(indexed[0].closed);

    // Paged timeline read merges segments + requests.jsonl and masks secrets.
    let page1 = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &indexed,
        indexed_gaps: &[],
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(2),
        kinds: None,
    })
    .unwrap();
    assert_eq!(page1.steps.len(), 2);
    assert_eq!(page1.steps[0].kind, TimelineKind::Action);
    assert_eq!(page1.steps[1].kind, TimelineKind::Console);
    assert!(
        page1.steps[1]
            .message
            .as_deref()
            .unwrap()
            .contains("%proxy.password%")
    );
    assert_eq!(page1.next_after, Some(2));
    assert!(!page1.ended);

    let page2 = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &indexed,
        indexed_gaps: &[],
        no_trace: None,
        run_ended: true,
        after: page1.next_after,
        limit: Some(10),
        kinds: None,
    })
    .unwrap();
    assert_eq!(page2.steps.len(), 2);
    assert_eq!(page2.steps[0].kind, TimelineKind::Network);
    assert_eq!(page2.steps[1].kind, TimelineKind::Network);
    assert!(page2.ended);

    // Content-bound step artifact resolution verifies SHA-256 and fails closed on mismatch.
    let frame_handle = page1.steps[0].frame.as_ref().unwrap();
    let (ct, decoded, digest) =
        super::read_step_artifact(env.folder(), &frame_handle.handle_id, &frame_handle.digest)
            .unwrap()
            .unwrap();
    assert_eq!(ct, "image/jpeg");
    assert_eq!(decoded, frame_bytes);
    assert_eq!(digest, frame.digest);
    assert!(
        super::read_step_artifact(env.folder(), &frame_handle.handle_id, "0000bad")
            .unwrap()
            .is_none()
    );

    let dom_handle = page1.steps[0].dom_snapshot.as_ref().unwrap();
    let (dom_ct, dom_decoded, _) =
        super::read_step_artifact(env.folder(), &dom_handle.handle_id, &dom_handle.digest)
            .unwrap()
            .unwrap();
    assert_eq!(dom_ct, "application/json");
    assert_eq!(dom_decoded, dom_bytes);

    // HAR 1.2 synthesis includes both completed network and failed requests.jsonl entries,
    // parses queryString, populates RFC 3339 timestamps, and skips transport_resend notes.
    let har_bytes = super::har::build_har(env.folder()).unwrap().unwrap();
    let har: serde_json::Value = serde_json::from_slice(&har_bytes).unwrap();
    assert_eq!(har["log"]["version"], "1.2");
    let har_entries = har["log"]["entries"].as_array().unwrap();
    assert_eq!(har_entries.len(), 2, "{har}");
    assert_eq!(
        har_entries[0]["request"]["queryString"],
        json!([{ "name": "foo", "value": "bar" }, { "name": "x", "value": "1" }])
    );
    assert_eq!(
        har_entries[1]["request"]["queryString"],
        json!([{ "name": "tag", "value": "1" }])
    );
    assert_ne!(har_entries[1]["startedDateTime"], "1970-01-01T00:00:00Z");
}

#[test]
fn trace_keep_never_writes_zero_files_and_marks_no_trace() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceKeep};

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let work = CountedWork::default();
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: work.clone(),
        logs_provenance: true,
        trace_keep: TraceKeep::Never,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::from_secs(1),
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    assert!(!trace.is_timeline_active());
    assert!(trace.is_stopped());
    assert_eq!(trace.no_trace_mark().unwrap().reason, "never");

    goodfetch_test_support::runtime().block_on(async {
        trace
            .timeline_append(super::TimelineRecord {
                page_id: Some("p1".to_owned()),
                name: Some("page.click".to_owned()),
                ..super::TimelineRecord::new(TimelineKind::Action)
            })
            .await
            .unwrap();
        let metas = trace.flush_segments_snapshot().await.unwrap();
        assert_eq!(metas, Vec::new());
        owner.stop().await;
    });

    assert_eq!(work.read(Row::RunTraceRunFileOpens), 0);
    assert_eq!(work.read(Row::RunTraceRunSpawns), 0);
    assert_eq!(work.read(Row::RunTraceFileOpens), 0);
    assert_eq!(work.read(Row::RunTraceSpawns), 0);
    assert!(!env.folder().join("trace").exists());

    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &[],
        indexed_gaps: &[],
        no_trace: trace.no_trace_mark(),
        run_ended: true,
        after: None,
        limit: None,
        kinds: None,
    })
    .unwrap();
    assert_eq!(timeline.no_trace.as_ref().unwrap().mark, "no_trace");
    assert_eq!(timeline.no_trace.as_ref().unwrap().reason, "never");
    assert_eq!(timeline.steps, Vec::new());
    assert!(timeline.ended);
}

/// Resolving a Secret inside a DOM snapshot must mask the plaintext JSON
/// before Base64 encoding so `data_base64`, `size`, and `digest` stay valid
/// and `read_step_artifact` returns valid masked JSON with zero secret leak.
#[test]
fn dom_snapshot_secret_masking_preserves_valid_base64_and_digest() {
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let work = CountedWork::default();
    let mask = Masks::new().for_run(Redaction::On);
    mask.join(
        "probe_token",
        &SecretString::from("canary_secret_1026_xQ9z!7"),
        Reach::Value,
    );
    let trace = RunTrace::new(Arc::clone(&owner), env.folder(), mask, work, true);

    let dom_json = br#"{"documents":[{"strings":["canary_secret_1026_xQ9z!7"]}]}"#;
    let dom = super::StoredArtifact::from_bytes("application/json", dom_json);

    goodfetch_test_support::runtime().block_on(async {
        trace
            .timeline_append(super::TimelineRecord {
                page_id: Some("p1".to_owned()),
                name: Some("page.goto".to_owned()),
                dom_snapshot: Some(dom),
                ..super::TimelineRecord::new(TimelineKind::Action)
            })
            .await
            .unwrap();
        let _ = trace.flush_segments_snapshot().await.unwrap();
        owner.stop().await;
    });

    // Neither raw secret nor its base64 alignment appears in the segment file.
    let raw_seg = std::fs::read_to_string(env.folder().join("trace/segment-000001.jsonl")).unwrap();
    assert!(!raw_seg.contains("canary_secret_1026_xQ9z!7"), "{raw_seg}");
    assert!(
        !raw_seg.contains("Y2FuYXJ5X3NlY3JldF8xMDI2X3hROXohN"),
        "{raw_seg}"
    );

    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &[],
        indexed_gaps: &[],
        no_trace: None,
        run_ended: true,
        after: None,
        limit: None,
        kinds: None,
    })
    .unwrap();
    let handle = timeline.steps[0].dom_snapshot.as_ref().unwrap();
    let (ct, bytes, _) = super::read_step_artifact(env.folder(), &handle.handle_id, &handle.digest)
        .unwrap()
        .expect("masked DOM snapshot must decode and pass SHA-256 verification");
    assert_eq!(ct, "application/json");
    let decoded: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(
        decoded["documents"][0]["strings"][0],
        json!("%probe_token%")
    );
}

/// Live Timeline pagination never shifts, skips, or duplicates steps when
/// `trace/requests.jsonl` entries interleave with newly appended segment rows.
#[test]
fn live_timeline_pagination_stays_stable_with_interleaved_request_log() {
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = trace(&owner, &env, Redaction::On, &CountedWork::default());

    goodfetch_test_support::runtime().block_on(async {
        trace
            .timeline_append(super::TimelineRecord {
                name: Some("action-1".to_owned()),
                ..super::TimelineRecord::new(TimelineKind::Action)
            })
            .await
            .unwrap();
        RequestLog::new(&trace)
            .record(
                &PAGE_REQUEST_FAILED,
                &json!({ "url": "https://refused.test/a", "method": "GET", "reason": "egress_refused" }),
            )
            .await
            .unwrap();
        let _ = trace.flush_segments_snapshot().await.unwrap();

        let first = super::read_timeline(super::TimelineRead {
            run_folder: env.folder(),
            indexed_segments: &[],
            indexed_gaps: &[],
            no_trace: None,
            run_ended: false,
            after: None,
            limit: Some(10),
            kinds: None,
        })
        .unwrap();
        assert_eq!(first.steps.len(), 2);
        assert_eq!(first.steps[0].step_id, 1);
        assert_eq!(first.steps[0].name.as_deref(), Some("action-1"));
        assert_eq!(first.steps[1].step_id, 2);
        assert_eq!(first.steps[1].name.as_deref(), Some("page.request_failed"));
        assert_ne!(first.steps[1].timestamp, "");

        // Append a second segment record while the Run is still live.
        trace
            .timeline_append(super::TimelineRecord {
                name: Some("action-2".to_owned()),
                ..super::TimelineRecord::new(TimelineKind::Action)
            })
            .await
            .unwrap();
        let _ = trace.flush_segments_snapshot().await.unwrap();

        // Paging with `after = 2` sees only the newly appended step (`step_id == 3`).
        let second = super::read_timeline(super::TimelineRead {
            run_folder: env.folder(),
            indexed_segments: &[],
            indexed_gaps: &[],
            no_trace: None,
            run_ended: false,
            after: Some(first.steps[1].step_id),
            limit: Some(10),
            kinds: None,
        })
        .unwrap();
        assert_eq!(second.steps.len(), 1, "{second:?}");
        assert_eq!(second.steps[0].step_id, 3);
        assert_eq!(second.steps[0].name.as_deref(), Some("action-2"));

        owner.stop().await;
    });
}

/// Mirrored Browser-host Timeline records receive engine-allocated `"seq"`
/// numbers so mixed local + mirrored entries never collide on artifact handles.
#[test]
fn append_mirrored_rewrites_seq_preventing_artifact_handle_collisions() {
    use goodfetch_protocol::home::RUN_TRACE_SEGMENT_PREFIX;
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = trace(&owner, &env, Redaction::On, &CountedWork::default());

    let local_bytes = b"\xff\xd8local-effect-frame";
    let mirrored_bytes = b"\xff\xd8mirrored-browser-frame";
    let local_art = super::StoredArtifact::from_bytes("image/jpeg", local_bytes);
    let mirrored_record = super::TimelineRecord {
        seq: 1,
        timestamp: "2026-12-28T00:00:00Z".to_owned(),
        name: Some("locator.click".to_owned()),
        frame: Some(super::StoredArtifact::from_bytes(
            "image/jpeg",
            mirrored_bytes,
        )),
        ..super::TimelineRecord::new(TimelineKind::Action)
    };
    let mirrored_line = serde_json::to_vec(&mirrored_record).unwrap();

    goodfetch_test_support::runtime().block_on(async {
        trace
            .timeline_append(super::TimelineRecord {
                name: Some("effect.open".to_owned()),
                frame: Some(local_art),
                ..super::TimelineRecord::new(TimelineKind::Effect)
            })
            .await
            .unwrap();
        trace
            .append_mirrored(RUN_TRACE_SEGMENT_PREFIX, mirrored_line)
            .await
            .unwrap();
        let _ = trace.flush_segments_snapshot().await.unwrap();
        owner.stop().await;
    });

    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &[],
        indexed_gaps: &[],
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(10),
        kinds: None,
    })
    .unwrap();
    assert_eq!(timeline.steps.len(), 2);
    let h1 = timeline.steps[0].frame.as_ref().unwrap();
    let h2 = timeline.steps[1].frame.as_ref().unwrap();
    assert_ne!(
        h1.handle_id, h2.handle_id,
        "mirrored handle must not collide"
    );

    let (_, got1, _) = super::read_step_artifact(env.folder(), &h1.handle_id, &h1.digest)
        .unwrap()
        .expect("local artifact must resolve");
    let (_, got2, _) = super::read_step_artifact(env.folder(), &h2.handle_id, &h2.digest)
        .unwrap()
        .expect("mirrored artifact must resolve");
    assert_eq!(got1, local_bytes);
    assert_eq!(got2, mirrored_bytes);
}

#[test]
fn size_cap_evicts_oldest_frames_first_preserving_snapshots_and_network_with_gap_marks() {
    use goodfetch_protocol::home::RUN_TRACE_PLAN;
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let work = CountedWork::default();
    let max_size = 16 * 1024;
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: work.clone(),
        logs_provenance: true,
        trace_keep: TraceKeep::Always,
        max_size,
        frame_interval: std::time::Duration::from_secs(1),
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });

    let big_frame = super::StoredArtifact::from_bytes("image/jpeg", &vec![0xaa_u8; 3_000]);
    let small_dom = super::StoredArtifact::from_bytes(
        "application/json",
        br#"{"documents":[{"strings":["snapshot-kept"]}]}"#,
    );

    let end_snapshot = goodfetch_test_support::runtime().block_on(async {
        // Required Plan-only evidence stays outside the diagnostic cap.
        trace
            .record_plan(
                &json!({ "version": 1, "steps": ["checkout"], "secret": "pa ss\"w/rd>?9~" }),
            )
            .await
            .unwrap();

        for i in 0..8_u32 {
            trace
                .timeline_append(super::TimelineRecord {
                    page_id: Some("p1".to_owned()),
                    name: Some("frame".to_owned()),
                    frame: Some(big_frame.clone()),
                    ..super::TimelineRecord::new(TimelineKind::Frame)
                })
                .await
                .unwrap();
            trace
                .timeline_append(super::TimelineRecord {
                    page_id: Some("p1".to_owned()),
                    name: Some(format!("click-{i}")),
                    dom_snapshot: Some(small_dom.clone()),
                    frame: Some(big_frame.clone()),
                    ..super::TimelineRecord::new(TimelineKind::Action)
                })
                .await
                .unwrap();
            trace
                .timeline_append(super::TimelineRecord {
                    page_id: Some("p1".to_owned()),
                    name: Some("network".to_owned()),
                    url: Some(format!("https://example.test/item/{i}")),
                    status: Some(200),
                    method: Some("GET".to_owned()),
                    ..super::TimelineRecord::new(TimelineKind::Network)
                })
                .await
                .unwrap();
        }
        let end = trace.finalize_for_end().await.unwrap();
        owner.stop().await;
        end
    });

    // Plan-only evidence survived intact and masked.
    let plan_raw = std::fs::read_to_string(env.folder().join(RUN_TRACE_PLAN)).unwrap();
    assert!(plan_raw.contains("checkout"), "{plan_raw}");
    assert!(plan_raw.contains("%proxy.password%"), "{plan_raw}");
    assert!(!plan_raw.contains("pa ss\"w/rd>?9~"), "{plan_raw}");

    // Total diagnostic segment bytes must stay under `max_size`.
    let total_segment_bytes: u64 = end_snapshot.segments.iter().map(|s| s.bytes).sum();
    assert!(
        total_segment_bytes <= max_size,
        "expected total diagnostic bytes ({total_segment_bytes}) <= {max_size}"
    );
    assert!(
        end_snapshot
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::FramesEvicted),
        "expected FramesEvicted gap: {:?}",
        end_snapshot.gaps
    );

    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &end_snapshot.segments,
        indexed_gaps: &end_snapshot.gaps,
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(500),
        kinds: None,
    })
    .unwrap();
    // Snapshots and network steps survived while oldest frames were evicted first.
    let action_steps: Vec<_> = timeline
        .steps
        .iter()
        .filter(|s| s.kind == TimelineKind::Action)
        .collect();
    let network_steps: Vec<_> = timeline
        .steps
        .iter()
        .filter(|s| s.kind == TimelineKind::Network)
        .collect();
    assert_eq!(action_steps.len(), 8, "all 8 action steps must survive");
    assert!(
        action_steps.iter().all(|s| s.dom_snapshot.is_some()),
        "every action DOM snapshot must survive video-first eviction"
    );
    assert_eq!(network_steps.len(), 8, "all 8 network steps must survive");
    assert!(
        action_steps.first().unwrap().frame.is_none(),
        "oldest action frame must be evicted first"
    );
    assert!(
        timeline
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::FramesEvicted),
        "timeline must surface FramesEvicted gap: {:?}",
        timeline.gaps
    );
}

#[test]
fn non_video_overflow_keeps_most_recent_segments_and_marks_every_gap() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let max_size = 12 * 1024;
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: true,
        trace_keep: TraceKeep::Always,
        max_size,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });

    // Zero video/frames — only DOM snapshots and network records that exceed max_size alone.
    let dom_payload = vec![b'x'; 1_200];
    let dom = super::StoredArtifact::from_bytes("application/json", &dom_payload);

    let end_snapshot = goodfetch_test_support::runtime().block_on(async {
        for i in 1..=20_u32 {
            trace
                .timeline_append(super::TimelineRecord {
                    page_id: Some("p1".to_owned()),
                    name: Some(format!("step-{i}")),
                    url: Some(format!("https://example.test/p/{i}")),
                    dom_snapshot: Some(dom.clone()),
                    ..super::TimelineRecord::new(TimelineKind::Action)
                })
                .await
                .unwrap();
        }
        let end = trace.finalize_for_end().await.unwrap();
        owner.stop().await;
        end
    });

    let total_bytes: u64 = end_snapshot.segments.iter().map(|s| s.bytes).sum();
    assert!(
        total_bytes <= max_size,
        "non-video overflow must stay <= {max_size}, got {total_bytes}"
    );
    assert!(
        end_snapshot
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::SegmentsEvicted),
        "expected SegmentsEvicted gap: {:?}",
        end_snapshot.gaps
    );

    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &end_snapshot.segments,
        indexed_gaps: &end_snapshot.gaps,
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(500),
        kinds: None,
    })
    .unwrap();
    assert!(!timeline.steps.is_empty(), "most recent steps must survive");
    assert_eq!(
        timeline.steps.last().and_then(|s| s.name.as_deref()),
        Some("step-20"),
        "most recent step must survive eviction"
    );
    assert!(
        timeline.steps.first().and_then(|s| s.name.as_deref()) != Some("step-1"),
        "oldest segment must have been evicted"
    );
}

#[test]
fn single_oversized_entry_is_bounded_and_marked_with_oversized_gap() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let max_size = 4 * 1024;
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: true,
        trace_keep: TraceKeep::Always,
        max_size,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });

    let huge_dom = super::StoredArtifact::from_bytes("application/json", &vec![b'a'; 10_000]);

    let end_snapshot = goodfetch_test_support::runtime().block_on(async {
        trace
            .timeline_append(super::TimelineRecord {
                page_id: Some("p1".to_owned()),
                name: Some("huge-action".to_owned()),
                dom_snapshot: Some(huge_dom),
                ..super::TimelineRecord::new(TimelineKind::Action)
            })
            .await
            .unwrap();
        let end = trace.finalize_for_end().await.unwrap();
        owner.stop().await;
        end
    });

    let total_bytes: u64 = end_snapshot.segments.iter().map(|s| s.bytes).sum();
    assert!(total_bytes <= max_size, "{total_bytes} > {max_size}");
    assert!(
        end_snapshot
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::OversizedEntry
                && g.from_seq == 1
                && g.to_seq == 1),
        "expected OversizedEntry gap for seq 1: {:?}",
        end_snapshot.gaps
    );

    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &end_snapshot.segments,
        indexed_gaps: &end_snapshot.gaps,
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: None,
    })
    .unwrap();
    assert_eq!(timeline.steps.len(), 1);
    assert_eq!(timeline.steps[0].name.as_deref(), Some("huge-action"));
    assert!(timeline.steps[0].dom_snapshot.is_none());
}

#[test]
fn low_storage_stops_frames_while_keeping_dom_snapshots_and_network_and_records_gap() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: true,
        trace_keep: TraceKeep::Always,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::from_secs(1),
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });

    let frame = super::StoredArtifact::from_bytes("image/jpeg", b"\xff\xd8frame");
    let dom = super::StoredArtifact::from_bytes("application/json", br#"{"ok":true}"#);

    let end_snapshot = goodfetch_test_support::runtime().block_on(async {
        assert!(trace.is_frames_active());
        trace
            .timeline_append(super::TimelineRecord {
                name: Some("frame-before".to_owned()),
                frame: Some(frame.clone()),
                ..super::TimelineRecord::new(TimelineKind::Frame)
            })
            .await
            .unwrap();

        // Transition to low storage: frames stop, snapshots & network keep going.
        trace.set_frames_stopped_for_low_storage(true);
        assert!(!trace.is_frames_active());
        assert!(trace.is_timeline_active());

        trace
            .timeline_append(super::TimelineRecord {
                name: Some("frame-during-low".to_owned()),
                frame: Some(frame.clone()),
                ..super::TimelineRecord::new(TimelineKind::Frame)
            })
            .await
            .unwrap();
        trace
            .timeline_append(super::TimelineRecord {
                name: Some("action-during-low".to_owned()),
                frame: Some(frame.clone()),
                dom_snapshot: Some(dom.clone()),
                ..super::TimelineRecord::new(TimelineKind::Action)
            })
            .await
            .unwrap();
        trace
            .timeline_append(super::TimelineRecord {
                name: Some("network-during-low".to_owned()),
                url: Some("https://example.test/low".to_owned()),
                status: Some(200),
                ..super::TimelineRecord::new(TimelineKind::Network)
            })
            .await
            .unwrap();

        let end = trace.finalize_for_end().await.unwrap();
        owner.stop().await;
        end
    });

    assert!(
        end_snapshot
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::LowStorage),
        "expected LowStorage gap: {:?}",
        end_snapshot.gaps
    );

    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &end_snapshot.segments,
        indexed_gaps: &end_snapshot.gaps,
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: None,
    })
    .unwrap();
    assert_eq!(timeline.steps.len(), 3, "{:?}", timeline.steps);
    assert_eq!(timeline.steps[0].name.as_deref(), Some("frame-before"));
    assert_eq!(timeline.steps[1].name.as_deref(), Some("action-during-low"));
    assert!(timeline.steps[1].frame.is_none());
    assert!(timeline.steps[1].dom_snapshot.is_some());
    assert_eq!(
        timeline.steps[2].name.as_deref(),
        Some("network-during-low")
    );
}

#[test]
fn trace_keep_never_preserves_plan_only_evidence_without_diagnostic_files() {
    use goodfetch_protocol::home::RUN_TRACE_PLAN;
    use goodfetch_protocol::run_trace::TraceKeep;

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let work = CountedWork::default();
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: work.clone(),
        logs_provenance: true,
        trace_keep: TraceKeep::Never,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::from_secs(1),
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });

    goodfetch_test_support::runtime().block_on(async {
        trace
            .record_plan(&json!({ "plan": "trace-only", "steps": ["login", "submit"] }))
            .await
            .unwrap();
        owner.stop().await;
    });

    assert!(env.folder().join(RUN_TRACE_PLAN).exists());
    assert!(!env.folder().join("trace/segment-000001.jsonl").exists());
    assert_eq!(trace.no_trace_mark().unwrap().reason, "never");
    // Unretained pruning must also preserve `trace/plan.json`.
    super::cap::prune_unretained_trace(env.folder()).unwrap();
    assert!(env.folder().join(RUN_TRACE_PLAN).exists());
}

/// B1 regression: resuming after `segment-000001.jsonl` was evicted must scan
/// all surviving `segment-*.jsonl` files rather than probing only segment 1,
/// keeping segment IDs strictly monotonic, Timeline order intact, and cap
/// eviction aware of surviving prior-epoch segments.
#[test]
fn resume_after_segment_1_eviction_scans_surviving_segments_and_keeps_order_and_cap() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceKeep};

    let env = TestEnv::new();
    let max_size = 12 * 1024;
    let dom = super::StoredArtifact::from_bytes("application/json", &vec![b'd'; 1_200]);

    // Epoch 1: write enough non-video segments so `segment-000001.jsonl` is evicted.
    let epoch1_end = {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace = RunTrace::new_for_run(super::RunTraceParts {
            owner: Arc::clone(&owner),
            run_folder: env.folder(),
            mask: joined(Redaction::On),
            work: CountedWork::default(),
            logs_provenance: false,
            trace_keep: TraceKeep::Always,
            max_size,
            frame_interval: std::time::Duration::ZERO,
            initial_seq: 1,
            mirror: None,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            on_takeover: None,
            resume: None,
        });
        goodfetch_test_support::runtime().block_on(async {
            for i in 1..=20_u32 {
                trace
                    .timeline_append(super::TimelineRecord {
                        name: Some(format!("e1-step-{i}")),
                        dom_snapshot: Some(dom.clone()),
                        ..super::TimelineRecord::new(TimelineKind::Action)
                    })
                    .await
                    .unwrap();
            }
            let end = trace.finalize_for_end().await.unwrap();
            owner.stop().await;
            end
        })
    };

    assert!(
        !env.folder().join("trace/segment-000001.jsonl").exists(),
        "precondition: segment-000001.jsonl must be evicted in epoch 1"
    );
    let max_epoch1_seg_id = epoch1_end
        .segments
        .iter()
        .map(|s| s.segment_id)
        .max()
        .expect("epoch 1 must leave surviving segments");
    let max_epoch1_seq = epoch1_end
        .segments
        .iter()
        .map(|s| s.last_seq)
        .max()
        .unwrap();

    // Epoch 2: resume using lazy `ScanOnFirstWrite` (`segments: None`) to prove
    // `SegmentWriter::ensure_initialized` scans `trace/` without probing only seg 1.
    let epoch2_end = {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace = RunTrace::new_for_run(super::RunTraceParts {
            owner: Arc::clone(&owner),
            run_folder: env.folder(),
            mask: joined(Redaction::On),
            work: CountedWork::default(),
            logs_provenance: false,
            trace_keep: TraceKeep::Always,
            max_size,
            frame_interval: std::time::Duration::ZERO,
            initial_seq: max_epoch1_seq + 1,
            mirror: None,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            on_takeover: None,
            resume: Some(super::TraceResumeInit {
                segments: None,
                min_next_segment_id: 1,
                last_written_seq: max_epoch1_seq,
                ancillary_bytes: None,
                prior_gaps: epoch1_end.gaps.clone(),
                prior_stopped: None,
                had_takeover: false,
                had_effect: false,
            }),
        });
        goodfetch_test_support::runtime().block_on(async {
            for i in 1..=3_u32 {
                trace
                    .timeline_append(super::TimelineRecord {
                        name: Some(format!("e2-step-{i}")),
                        dom_snapshot: Some(dom.clone()),
                        ..super::TimelineRecord::new(TimelineKind::Action)
                    })
                    .await
                    .unwrap();
            }
            let end = trace.finalize_for_end().await.unwrap();
            owner.stop().await;
            end
        })
    };

    assert!(
        !env.folder().join("trace/segment-000001.jsonl").exists(),
        "resumed Run must never recreate evicted segment-000001.jsonl"
    );
    let max_epoch2_seg_id = epoch2_end
        .segments
        .iter()
        .map(|s| s.segment_id)
        .max()
        .unwrap();
    assert!(
        max_epoch2_seg_id > max_epoch1_seg_id,
        "epoch 2 segment ID ({max_epoch2_seg_id}) must exceed epoch 1 max ({max_epoch1_seg_id})"
    );
    let total_bytes: u64 = epoch2_end.segments.iter().map(|s| s.bytes).sum();
    assert!(
        total_bytes <= max_size,
        "resumed cap must account for surviving epoch-1 segments ({total_bytes} > {max_size})"
    );

    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &epoch2_end.segments,
        indexed_gaps: &epoch2_end.gaps,
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(500),
        kinds: None,
    })
    .unwrap();
    let step_ids: Vec<u64> = timeline.steps.iter().map(|s| s.step_id).collect();
    assert!(
        step_ids.windows(2).all(|w| w[0] < w[1]),
        "Timeline step_ids must stay strictly increasing across resume: {step_ids:?}"
    );
    assert_eq!(
        timeline.steps.last().and_then(|s| s.name.as_deref()),
        Some("e2-step-3")
    );
}

/// B2 + B7c regression:
/// - `stop_and_close` pushes the flushed non-empty active segment into
///   `completed` and emits `CriticalStorage` at `last_seq + 1` (never `1..=1`).
/// - `discard_current` after previously flushed entries preserves both the
///   flushed segment and `last_written_seq` for the `WriteFailed` gap.
/// - `stop_for_storage` when the writer never started still records
///   `CriticalStorage` in `gap_state` without starting the writer actor.
#[test]
fn stop_and_close_and_discard_current_preserve_flushed_segment_and_exact_gap_seq() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    // Part A: `storage_critical` after 3 flushed entries in active segment 1.
    let env_crit = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env_crit.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let end = goodfetch_test_support::runtime().block_on(async {
        for i in 1..=3_u32 {
            trace
                .timeline_append(super::TimelineRecord {
                    name: Some(format!("step-{i}")),
                    ..super::TimelineRecord::new(TimelineKind::Action)
                })
                .await
                .unwrap();
        }
        trace
            .stop_for_storage(
                env_crit.folder().join("trace"),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;
        let end = trace.finalize_for_end().await.unwrap();
        owner.stop().await;
        end
    });
    assert_eq!(
        end.segments.len(),
        1,
        "flushed active segment must survive stop_and_close into completed: {:?}",
        end.segments
    );
    assert_eq!(end.segments[0].segment_id, 1);
    assert_eq!(end.segments[0].first_seq, 1);
    assert_eq!(end.segments[0].last_seq, 3);
    assert_eq!(end.segments[0].entry_count, 3);
    assert!(end.segments[0].closed);
    let crit_gap = end
        .gaps
        .iter()
        .find(|g| g.reason == TraceGapReason::CriticalStorage)
        .expect("CriticalStorage gap must be recorded");
    assert_eq!(
        (crit_gap.from_seq, crit_gap.to_seq),
        (4, 4),
        "CriticalStorage gap must start at last_seq + 1 (4), not 1: {crit_gap:?}"
    );

    // Part B: `discard_current` after 3 flushed entries preserves flushed meta & seq.
    let env_disc = TestEnv::new();
    let mut writer = super::segments::SegmentWriter::new(
        super::SEGMENT_MAX_BYTES,
        super::segments::SegmentResumeMode::Fresh,
    );
    let work = CountedWork::default();
    let (mut made_dir, mut dir_tried) = (false, false);
    for seq in 1..=3_u64 {
        let line = format!("{{\"seq\":{seq}}}\n");
        writer
            .append(
                env_disc.folder(),
                &work,
                &mut made_dir,
                &mut dir_tried,
                seq,
                line.as_bytes(),
                false,
            )
            .unwrap();
    }
    writer.flush().unwrap();
    // Append seq 4 into BufWriter (unflushed), then simulate flush failure -> discard_current.
    writer
        .append(
            env_disc.folder(),
            &work,
            &mut made_dir,
            &mut dir_tried,
            4,
            b"{\"seq\":4}\n",
            false,
        )
        .unwrap();
    writer.discard_current();
    assert_eq!(writer.completed().len(), 1);
    assert_eq!(writer.completed()[0].last_seq, 3);
    assert_eq!(writer.completed()[0].entry_count, 3);
    assert_eq!(writer.last_seq(), 3);

    // Part C: `stop_for_storage` when writer never started still records CriticalStorage gap.
    let env_never_started = TestEnv::new();
    let owner_ns = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let work_ns = CountedWork::default();
    let trace_ns = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner_ns),
        run_folder: env_never_started.folder(),
        mask: joined(Redaction::On),
        work: work_ns.clone(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    goodfetch_test_support::runtime().block_on(async {
        trace_ns
            .stop_for_storage(
                env_never_started.folder().join("trace"),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;
        owner_ns.stop().await;
    });
    assert_eq!(work_ns.read(Row::RunTraceRunSpawns), 0);
    let gaps_ns = trace_ns.gaps_snapshot();
    assert!(
        gaps_ns
            .iter()
            .any(|g| g.reason == TraceGapReason::CriticalStorage
                && g.from_seq == 1
                && g.to_seq == 1),
        "CriticalStorage gap must be recorded even when writer never started: {gaps_ns:?}"
    );
}

/// B3 regression:
/// - When rollover places a visual `Frame` into the active segment and total
///   bytes exceed `max_size`, the active segment's frame MUST be evicted first
///   before evicting older non-video DOM/network segments.
/// - An oversized `TimelineKind::Frame` in `bound_timeline_record` MUST drop
///   cleanly (`BoundedRecord::Dropped`), never writing a hollow `kind: Frame,
///   frame: None` record.
#[test]
fn video_first_eviction_evicts_active_segment_frame_before_non_video_and_never_emits_hollow_frame()
{
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    // Part A: Active-segment `Frame` on rollover must go before non-video seg 1 & 2.
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let max_size = 10_000_u64; // effective_segment_max_bytes = 4096
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let dom = super::StoredArtifact::from_bytes("application/json", &vec![b'n'; 1_200]);
    let big_frame = super::StoredArtifact::from_bytes("image/jpeg", &vec![0xff_u8; 2_600]);

    let end = goodfetch_test_support::runtime().block_on(async {
        // Fill seg 1 (~3500 B) and seg 2 (~3500 B) with ONLY non-video actions (`has_frames = false`).
        for i in 1..=4_u32 {
            trace
                .timeline_append(super::TimelineRecord {
                    name: Some(format!("dom-step-{i}")),
                    dom_snapshot: Some(dom.clone()),
                    ..super::TimelineRecord::new(TimelineKind::Action)
                })
                .await
                .unwrap();
        }
        // Now append a large Frame (~3700 B) that rolls over seg 2 into active seg 3,
        // pushing total (~10700 B) over `max_size` (10000 B).
        trace
            .timeline_append(super::TimelineRecord {
                name: Some("overflow-frame".to_owned()),
                frame: Some(big_frame),
                ..super::TimelineRecord::new(TimelineKind::Frame)
            })
            .await
            .unwrap();
        let end = trace.finalize_for_end().await.unwrap();
        owner.stop().await;
        end
    });

    assert!(
        end.gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::FramesEvicted),
        "active-segment frame must be evicted with FramesEvicted: {:?}",
        end.gaps
    );
    assert!(
        end.gaps
            .iter()
            .all(|g| g.reason != TraceGapReason::SegmentsEvicted),
        "non-video segments must NOT be evicted while an active frame can go first: {:?}",
        end.gaps
    );
    let timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &end.segments,
        indexed_gaps: &end.gaps,
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: None,
    })
    .unwrap();
    let names: Vec<&str> = timeline
        .steps
        .iter()
        .filter_map(|s| s.name.as_deref())
        .collect();
    assert_eq!(
        names,
        vec!["dom-step-1", "dom-step-2", "dom-step-3", "dom-step-4"],
        "all four non-video DOM steps must survive video-first eviction"
    );

    // Part B: Oversized `TimelineKind::Frame` drops cleanly (never hollow Frame).
    let env_hollow = TestEnv::new();
    let owner_h = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace_h = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner_h),
        run_folder: env_hollow.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: 2_048,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let oversized_frame = super::StoredArtifact::from_bytes("image/jpeg", &vec![0xaa_u8; 4_000]);
    let end_h = goodfetch_test_support::runtime().block_on(async {
        trace_h
            .timeline_append(super::TimelineRecord {
                name: Some("too-big-frame".to_owned()),
                frame: Some(oversized_frame),
                ..super::TimelineRecord::new(TimelineKind::Frame)
            })
            .await
            .unwrap();
        let end = trace_h.finalize_for_end().await.unwrap();
        owner_h.stop().await;
        end
    });
    assert!(
        end_h
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::OversizedEntry
                && g.from_seq == 1
                && g.to_seq == 1),
        "expected OversizedEntry gap: {:?}",
        end_h.gaps
    );
    let timeline_h = super::read_timeline(super::TimelineRead {
        run_folder: env_hollow.folder(),
        indexed_segments: &end_h.segments,
        indexed_gaps: &end_h.gaps,
        no_trace: None,
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: None,
    })
    .unwrap();
    assert!(
        timeline_h.steps.is_empty(),
        "oversized TimelineKind::Frame must be dropped, never emitted hollow: {:?}",
        timeline_h.steps
    );
}

/// B4 regression:
/// - A cap-rewrite I/O failure mid-eviction preserves partial `CapOutcome`
///   mutations already committed to disk and transitions to `write_failed`
///   (`no_trace` + `WriteFailed` gap + `on_stopped`).
/// - An I/O error in `FlushSegments` transitions to `write_failed` immediately.
#[cfg(target_os = "linux")]
#[test]
fn cap_rewrite_and_flush_io_failures_preserve_partial_outcome_and_stop_with_write_failed() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};
    use std::os::unix::fs::symlink;

    // Part A: Partial cap rewrite failure during `finalize_for_end_with_partial`.
    let env = TestEnv::new();
    let frame = super::StoredArtifact::from_bytes("image/jpeg", &vec![0xbb_u8; 3_000]);
    let dom = super::StoredArtifact::from_bytes("application/json", br#"{"ok":true}"#);
    let epoch1 = {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace = RunTrace::new_for_run(super::RunTraceParts {
            owner: Arc::clone(&owner),
            run_folder: env.folder(),
            mask: joined(Redaction::On),
            work: CountedWork::default(),
            logs_provenance: false,
            trace_keep: TraceKeep::Always,
            max_size: 48 * 1024, // segment_max_bytes = 12 KiB -> 3 distinct segments
            frame_interval: std::time::Duration::ZERO,
            initial_seq: 1,
            mirror: None,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            on_takeover: None,
            resume: None,
        });
        goodfetch_test_support::runtime().block_on(async {
            for i in 1..=9_u32 {
                trace
                    .timeline_append(super::TimelineRecord {
                        name: Some(format!("f-{i}")),
                        frame: Some(frame.clone()),
                        dom_snapshot: Some(dom.clone()),
                        ..super::TimelineRecord::new(TimelineKind::Action)
                    })
                    .await
                    .unwrap();
            }
            let end = trace.finalize_for_end().await.unwrap();
            owner.stop().await;
            end
        })
    };
    assert!(
        epoch1.segments.len() >= 3,
        "precondition: need >= 3 segments, got {}",
        epoch1.segments.len()
    );

    // Replace segment 2 with a directory so stripping segment 1 SUCCEEDS while
    // reading segment 2 fails with `EISDIR` (even when running as root).
    let seg2_path = env.folder().join(&epoch1.segments[1].filename);
    std::fs::remove_file(&seg2_path).unwrap();
    std::fs::create_dir_all(&seg2_path).unwrap();

    let hook_called = crate::sync::Arc::new(crate::sync::AtomicBool::new(false));
    let hook_flag = crate::sync::Arc::clone(&hook_called);
    let owner2 = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace2 = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner2),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: 4 * 1024, // forces stripping seg 1, then seg 2 (which fails!)
        frame_interval: std::time::Duration::ZERO,
        initial_seq: epoch1.segments.last().unwrap().last_seq + 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: Some(super::OnTraceStopped::new(move |info, _gap| {
            assert_eq!(info.reason, "write_failed");
            hook_flag.store(true, crate::sync::Ordering::Release);
        })),
        on_segment_closed: None,
        on_takeover: None,
        resume: Some(super::TraceResumeInit {
            segments: Some(epoch1.segments.clone()),
            min_next_segment_id: epoch1.segments.last().unwrap().segment_id + 1,
            last_written_seq: epoch1.segments.last().unwrap().last_seq,
            ancillary_bytes: Some(0),
            prior_gaps: Vec::new(),
            prior_stopped: None,
            had_takeover: false,
            had_effect: false,
        }),
    });
    let (snapshot, finalize_err) = goodfetch_test_support::runtime().block_on(async {
        trace2.start().await.unwrap();
        let res = trace2.finalize_for_end_with_partial().await;
        owner2.stop().await;
        res
    });
    assert!(finalize_err.is_some(), "expected EISDIR finalize error");
    assert!(
        snapshot.cap_mutated,
        "partial CapOutcome for seg 1 must set cap_mutated=true"
    );
    assert!(
        !snapshot.segments[0].has_frames,
        "seg 1 frames stripped before seg 2 failed must be reflected in snapshot.segments"
    );
    assert!(
        snapshot
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::FramesEvicted),
        "partial FramesEvicted gap for seg 1 must be preserved: {:?}",
        snapshot.gaps
    );
    assert!(
        snapshot
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::WriteFailed),
        "WriteFailed gap must be recorded: {:?}",
        snapshot.gaps
    );
    assert!(trace2.is_stopped());
    assert_eq!(trace2.stopped_info().unwrap().reason, "write_failed");
    assert!(hook_called.load(crate::sync::Ordering::Acquire));

    // Part B: `FlushSegments` hitting `/dev/full` transitions to `write_failed`.
    let env_flush = TestEnv::new();
    let trace_dir = env_flush.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();
    symlink("/dev/full", trace_dir.join("segment-000001.jsonl")).unwrap();
    let stop_gate = super::StopGate::active();
    let gap_state = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
    let mut files = super::Files::new_shared(super::FilesParts {
        run_folder: env_flush.folder(),
        work: CountedWork::default(),
        stop_gate: stop_gate.clone(),
        gap_state: Arc::clone(&gap_state),
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        runtime: None,
        resume: None,
    });
    let (done, mut rx) = tokio::sync::oneshot::channel();
    files.write(vec![
        super::Entry::TimelineAppend {
            seq: 1,
            line: b"{\"seq\":1}\n".to_vec(),
            has_frames: false,
            written: None,
        },
        super::Entry::FlushSegments { done },
    ]);
    assert!(
        rx.try_recv().unwrap().is_err(),
        "FlushSegments to /dev/full must fail"
    );
    assert!(stop_gate.is_stopped());
    assert_eq!(stop_gate.info().unwrap().reason, "write_failed");
    assert!(
        gap_state
            .lock()
            .snapshot()
            .iter()
            .any(|g| g.reason == TraceGapReason::WriteFailed)
    );
}

/// B8 regression:
/// - `trace.max_size == 0` writes zero bytes across ALL ancillary logs and
///   segments while still writing required `trace/plan.json`, and coalesces
///   contiguous `OversizedEntry` drops into a single gap.
/// - Resuming accounts for prior-epoch on-disk ancillary bytes in `Files`.
/// - Non-contiguous gaps stay strictly bounded at `<= MAX_TRACE_GAPS`.
#[test]
fn max_size_zero_skips_ancillary_resumed_ancillary_counted_and_gaps_bounded() {
    use goodfetch_protocol::home::RUN_TRACE_PLAN;
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGap, TraceGapReason, TraceKeep};

    // Part A: `max_size == 0` leaks 0 diagnostic bytes and coalesces 50 drops into 1 gap.
    let env0 = TestEnv::new();
    let owner0 = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace0 = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner0),
        run_folder: env0.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: true,
        trace_keep: TraceKeep::Always,
        max_size: 0,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let zero_cap_end = goodfetch_test_support::runtime().block_on(async {
        trace0
            .record_plan(&json!({ "plan": "kept-under-zero-cap" }))
            .await
            .unwrap();
        RequestLog::new(&trace0)
            .record(&PAGE_REQUEST_FAILED, &json!({ "url": "https://a.test" }))
            .await
            .unwrap();
        trace0.provenance(json!({ "step": 1 })).await.unwrap();
        trace0
            .setting_changed(&json!({ "key": "k" }))
            .await
            .unwrap();
        trace0.plugin_call(&json!({ "m": 1 })).await.unwrap();
        trace0.plugin_stream(&json!({ "s": 1 })).await.unwrap();
        trace0.pause(json!({ "p": 1 })).await.unwrap();
        trace0.cdp_command("Page.navigate").await;
        let calls = trace0.calls().await.unwrap();
        calls
            .write_flushed("page.open", jiff::Timestamp::UNIX_EPOCH, Ok(()))
            .await;
        for i in 1..=50_u32 {
            trace0
                .timeline_append(super::TimelineRecord {
                    name: Some(format!("drop-{i}")),
                    ..super::TimelineRecord::new(TimelineKind::Action)
                })
                .await
                .unwrap();
        }
        let end = trace0.finalize_for_end().await.unwrap();
        owner0.stop().await;
        end
    });
    assert_eq!(
        super::total_diagnostic_trace_bytes(env0.folder()),
        0,
        "max_size=0 must leak 0 diagnostic bytes"
    );
    assert!(!env0.folder().join(RUN_TRACE_REQUESTS).exists());
    assert!(!env0.folder().join(RUN_TRACE_PROVENANCE).exists());
    assert!(env0.folder().join(RUN_TRACE_PLAN).is_file());
    assert_eq!(
        zero_cap_end.gaps.len(),
        1,
        "50 contiguous OversizedEntry drops must coalesce into 1 gap: {:?}",
        zero_cap_end.gaps
    );
    assert_eq!(zero_cap_end.gaps[0].reason, TraceGapReason::OversizedEntry);
    assert_eq!(
        (zero_cap_end.gaps[0].from_seq, zero_cap_end.gaps[0].to_seq),
        (1, 50)
    );
    assert_eq!(zero_cap_end.gaps[0].dropped_entries, Some(50));

    // Part B: Resumed Run seeds `ancillary_bytes` from prior-epoch `requests.jsonl`.
    let env_ancillary = TestEnv::new();
    let trace_dir = env_ancillary.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();
    // Simulate 6 KiB of prior-epoch ancillary `requests.jsonl`.
    let ancillary_payload = vec![b'r'; 6 * 1024];
    std::fs::write(
        env_ancillary.folder().join(RUN_TRACE_REQUESTS),
        &ancillary_payload,
    )
    .unwrap();

    let max_size = 10 * 1024_u64;
    let owner_ancillary = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace_ancillary = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner_ancillary),
        run_folder: env_ancillary.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 10,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: Some(super::TraceResumeInit {
            segments: None,
            min_next_segment_id: 1,
            last_written_seq: 9,
            ancillary_bytes: None, // force lazy disk seeding on actor
            prior_gaps: Vec::new(),
            prior_stopped: None,
            had_takeover: false,
            had_effect: false,
        }),
    });
    let dom = super::StoredArtifact::from_bytes("application/json", &vec![b'z'; 900]);
    goodfetch_test_support::runtime().block_on(async {
        for i in 1..=8_u32 {
            trace_ancillary
                .timeline_append(super::TimelineRecord {
                    name: Some(format!("ancillary-step-{i}")),
                    dom_snapshot: Some(dom.clone()),
                    ..super::TimelineRecord::new(TimelineKind::Action)
                })
                .await
                .unwrap();
        }
        let _ = trace_ancillary.finalize_for_end().await.unwrap();
        owner_ancillary.stop().await;
    });
    let total_after = super::total_diagnostic_trace_bytes(env_ancillary.folder());
    assert!(
        total_after <= max_size,
        "total diagnostic bytes ({total_after}) including prior-epoch requests.jsonl must stay <= {max_size}"
    );

    // Part C: Non-contiguous gaps stay strictly bounded <= MAX_TRACE_GAPS.
    let mut state = super::GapState::default();
    for i in 1..=600_u64 {
        let seq = i * 2;
        state.push(TraceGap {
            from_seq: seq,
            to_seq: seq,
            reason: TraceGapReason::OversizedEntry,
            dropped_entries: Some(1),
            evicted_bytes: Some(100),
            recorded_at: None,
        });
    }
    let snap = state.snapshot();
    assert!(
        snap.len() <= super::timeline::MAX_TRACE_GAPS,
        "gaps must stay bounded <= {}: got {}",
        super::timeline::MAX_TRACE_GAPS,
        snap.len()
    );
    let total_dropped: u64 = snap.iter().filter_map(|g| g.dropped_entries).sum();
    assert_eq!(total_dropped, 600);
}

/// R2-B1 (`T1a`): `trace.keep: never` combined with WARC (which starts the
/// writer actor) must NEVER fabricate `storage_critical`, write
/// `trace/stopped.json`, or emit a `CriticalStorage` gap on `finalize_for_end`.
#[test]
fn never_with_warc_finalize_does_not_fabricate_storage_critical() {
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::run_trace::TraceKeep;

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Never,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let warc_dir = env.folder().join("warc");
    let run_id = RunId::parse("t1a-never-warc").unwrap();

    let (committed, snapshot, finalize_err) = goodfetch_test_support::runtime().block_on(async {
        trace
            .warc_configure(test_warc_config(&warc_dir, &run_id, Vec::new()))
            .await
            .unwrap();
        let committed = trace
            .warc_append(vec![test_warc_exchange("/never-warc")])
            .await
            .unwrap();
        let (snapshot, err) = trace.finalize_for_end_with_partial().await;
        owner.stop().await;
        (committed, snapshot, err)
    });

    assert!(finalize_err.is_none(), "unexpected error: {finalize_err:?}");
    assert!(
        !env.folder().join(RUN_TRACE_STOPPED).exists(),
        "trace.keep=never + WARC must not create trace/stopped.json"
    );
    assert!(
        snapshot.gaps.is_empty(),
        "trace.keep=never + WARC must emit no stop gap: {:?}",
        snapshot.gaps
    );
    assert_eq!(trace.stopped_info().unwrap().reason, "never");
    assert_eq!(committed.len(), 1);
    assert!(committed[0].committed_length > 0);
}

/// R2-B1 (`T1b`): Resuming a Run whose prior epoch stopped with `write_failed`,
/// starting the actor (e.g. for WARC or `start()`), and finalizing must
/// preserve `write_failed` in `trace/stopped.json`, `stopped_info`, and gaps
/// without overwriting it with `storage_critical`.
#[test]
fn resumed_write_failed_actor_start_does_not_overwrite_with_storage_critical() {
    use goodfetch_protocol::run_trace::{TraceGap, TraceGapReason, TraceKeep};

    let env = TestEnv::new();
    let prior_stopped = super::TraceStopped {
        mark: "no_trace".to_owned(),
        reason: "write_failed".to_owned(),
        folder: env.folder().join("trace").display().to_string(),
        stopped_at: "2026-01-01T00:00:00Z".to_owned(),
        files: std::collections::BTreeMap::new(),
    };
    super::write_stopped_marker(env.folder(), &prior_stopped);

    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 5,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: Some(super::TraceResumeInit {
            segments: Some(Vec::new()),
            min_next_segment_id: 2,
            last_written_seq: 4,
            ancillary_bytes: Some(0),
            prior_gaps: vec![TraceGap {
                from_seq: 5,
                to_seq: 5,
                reason: TraceGapReason::WriteFailed,
                dropped_entries: None,
                evicted_bytes: None,
                recorded_at: Some("2026-01-01T00:00:00Z".to_owned()),
            }],
            prior_stopped: Some(prior_stopped),
            had_takeover: false,
            had_effect: false,
        }),
    });

    let (snapshot, finalize_err) = goodfetch_test_support::runtime().block_on(async {
        trace.start().await.unwrap();
        let res = trace.finalize_for_end_with_partial().await;
        owner.stop().await;
        res
    });

    assert!(finalize_err.is_none());
    let disk_stopped: super::TraceStopped = serde_json::from_str(
        &std::fs::read_to_string(env.folder().join(RUN_TRACE_STOPPED)).unwrap(),
    )
    .unwrap();
    assert_eq!(disk_stopped.reason, "write_failed");
    assert_eq!(trace.stopped_info().unwrap().reason, "write_failed");
    assert_eq!(snapshot.gaps.len(), 1, "{:?}", snapshot.gaps);
    assert_eq!(snapshot.gaps[0].reason, TraceGapReason::WriteFailed);
}

/// R2-B1 (`T1c`): `mark_stopped_for_storage` before actor start leaves the
/// stop gate pending (`StoppingForStorage`) so whether WARC starts the actor
/// before `finish_stop_for_storage` OR `finalize_for_end_with_partial` races
/// ahead on an unstarted actor, `trace/stopped.json` is written with exact
/// `stopped_at` and `CriticalStorage` is recorded once.
#[test]
fn mark_stopped_for_storage_before_actor_start_still_writes_marker_on_stop() {
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::run_trace::{TraceGapReason, TraceKeep};

    // Sub-case A: unstarted -> mark_stopped_for_storage -> warc_configure -> finish_stop_for_storage.
    let env_a = TestEnv::new();
    let owner_a = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace_a = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner_a),
        run_folder: env_a.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let trace_dir_a = env_a.folder().join("trace");
    let warc_dir_a = env_a.folder().join("warc");
    let run_id_a = RunId::parse("t1c-warc-race").unwrap();
    let stopped_at_a = trace_a
        .mark_stopped_for_storage(&trace_dir_a, std::time::SystemTime::UNIX_EPOCH)
        .expect("first mark_stopped_for_storage must claim stop");
    goodfetch_test_support::runtime().block_on(async {
        trace_a
            .warc_configure(test_warc_config(&warc_dir_a, &run_id_a, Vec::new()))
            .await
            .unwrap();
        let _ = trace_a
            .finish_stop_for_storage(trace_dir_a.clone(), stopped_at_a.clone())
            .await;
        owner_a.stop().await;
    });
    let disk_a: super::TraceStopped = serde_json::from_str(
        &std::fs::read_to_string(env_a.folder().join(RUN_TRACE_STOPPED)).unwrap(),
    )
    .unwrap();
    assert_eq!(disk_a.reason, "storage_critical");
    assert_eq!(disk_a.stopped_at, stopped_at_a);
    let crit_a: Vec<_> = trace_a
        .gaps_snapshot()
        .into_iter()
        .filter(|g| g.reason == TraceGapReason::CriticalStorage)
        .collect();
    assert_eq!(crit_a.len(), 1, "{crit_a:?}");

    // Sub-case B: unstarted -> mark_stopped_for_storage -> finalize_for_end races ahead.
    let env_b = TestEnv::new();
    let owner_b = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace_b = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner_b),
        run_folder: env_b.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let trace_dir_b = env_b.folder().join("trace");
    let stopped_at_b = trace_b
        .mark_stopped_for_storage(&trace_dir_b, std::time::SystemTime::UNIX_EPOCH)
        .expect("first mark_stopped_for_storage must claim stop");
    let (snap_b, err_b) = goodfetch_test_support::runtime().block_on(async {
        let res = trace_b.finalize_for_end_with_partial().await;
        // Marker must already be durably written BEFORE `finish_stop_for_storage` runs.
        assert!(
            env_b.folder().join(RUN_TRACE_STOPPED).is_file(),
            "finalize_for_end racing ahead of finish_stop_for_storage must write trace/stopped.json"
        );
        let (late_info, _) = trace_b
            .finish_stop_for_storage(trace_dir_b.clone(), stopped_at_b.clone())
            .await;
        assert_eq!(late_info.reason, "storage_critical");
        assert_eq!(late_info.stopped_at, stopped_at_b);
        owner_b.stop().await;
        res
    });
    assert!(err_b.is_none());
    let disk_b: super::TraceStopped = serde_json::from_str(
        &std::fs::read_to_string(env_b.folder().join(RUN_TRACE_STOPPED)).unwrap(),
    )
    .unwrap();
    assert_eq!(disk_b.reason, "storage_critical");
    assert_eq!(disk_b.stopped_at, stopped_at_b);
    let crit_b: Vec<_> = snap_b
        .gaps
        .into_iter()
        .filter(|g| g.reason == TraceGapReason::CriticalStorage)
        .collect();
    assert_eq!(crit_b.len(), 1, "{crit_b:?}");
}

/// R2-B2 (`T2a`): Trailing 0-byte or truncated segment files must NOT reset
/// `max_seq` to `0`, must NOT enter `completed` as `0..0`, and must still
/// advance `next_segment_id` past the truncated file IDs.
#[test]
fn scan_disk_resume_state_ignores_trailing_empty_and_truncated_segments() {
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();

    let encode = |seq: u64| {
        let mut rec = super::TimelineRecord::new(TimelineKind::Action);
        rec.seq = seq;
        rec.timestamp = "2026-01-01T00:00:00Z".to_owned();
        rec.name = Some(format!("step-{seq}"));
        let mut line = serde_json::to_string(&rec).unwrap();
        line.push('\n');
        line
    };
    std::fs::write(
        trace_dir.join("segment-000001.jsonl"),
        format!("{}{}{}", encode(1), encode(2), encode(3)),
    )
    .unwrap();
    std::fs::write(
        trace_dir.join("segment-000002.jsonl"),
        format!("{}{}{}", encode(4), encode(5), encode(6)),
    )
    .unwrap();
    // Trailing 0-byte and truncated partial-JSON segment files.
    std::fs::write(trace_dir.join("segment-000003.jsonl"), b"").unwrap();
    std::fs::write(
        trace_dir.join("segment-000004.jsonl"),
        b"{\"seq\":7,\"kind\":\"ac",
    )
    .unwrap();

    let disk = super::scan_disk_resume_state(env.folder());
    assert_eq!(disk.max_seq, 6, "max_seq must ignore empty/truncated tails");
    assert_eq!(
        disk.max_segment_id, 4,
        "max_segment_id must advance past empty/truncated trailing files"
    );
    assert_eq!(
        disk.segments.len(),
        2,
        "only non-empty segments belong in completed: {:?}",
        disk.segments
    );
    assert_eq!(
        (disk.segments[0].segment_id, disk.segments[1].segment_id),
        (1, 2)
    );

    // Lazy `SegmentWriter::ensure_initialized` must open `segment-000005.jsonl` at seq 7.
    let mut writer = super::segments::SegmentWriter::new(
        super::SEGMENT_MAX_BYTES,
        super::segments::SegmentResumeMode::ScanOnFirstWrite {
            min_next_segment_id: 1,
        },
    );
    let mut made = false;
    let mut tried = false;
    let line7 = encode(7).into_bytes();
    writer
        .append(
            env.folder(),
            &CountedWork::default(),
            &mut made,
            &mut tried,
            7,
            &line7,
            false,
        )
        .unwrap();
    let metas = writer.snapshot_metas().unwrap();
    assert_eq!(metas.len(), 3, "{metas:?}");
    assert_eq!(metas[2].segment_id, 5);
    assert_eq!(metas[2].filename, "trace/segment-000005.jsonl");
    assert_eq!(metas[2].first_seq, 7);
}

/// R2-B5 (`T5a`): An ancillary log failure earlier in the same mailbox batch
/// as `Entry::FinalizeForEnd` must flush, fail closed, transition to
/// `write_failed` BEFORE replying, and return `Some(err)` + `WriteFailed` gap.
#[cfg(target_os = "linux")]
#[test]
fn same_batch_ancillary_failure_is_propagated_by_finalize_for_end() {
    use goodfetch_protocol::run_trace::TraceGapReason;
    use std::os::unix::fs::symlink;

    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();
    symlink("/dev/full", env.folder().join(RUN_TRACE_REQUESTS)).unwrap();

    let stop_gate = super::StopGate::active();
    let gap_state = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
    let mut files = super::Files::new_shared(super::FilesParts {
        run_folder: env.folder(),
        work: CountedWork::default(),
        stop_gate: stop_gate.clone(),
        gap_state: Arc::clone(&gap_state),
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        runtime: None,
        resume: None,
    });
    let (done, mut rx) = tokio::sync::oneshot::channel();
    files.write(vec![
        super::Entry::Append {
            log: super::Log::Requests,
            seq: Some(1),
            line: b"{\"event\":\"page.request_failed\",\"seq\":1,\"data\":{}}\n".to_vec(),
            written: None,
        },
        super::Entry::FinalizeForEnd { done },
    ]);
    let (snapshot, err) = rx.try_recv().unwrap();
    assert!(
        err.is_some(),
        "same-batch ancillary failure must propagate to FinalizeForEnd"
    );
    assert_eq!(stop_gate.info().unwrap().reason, "write_failed");
    assert!(
        snapshot
            .gaps
            .iter()
            .any(|g| g.reason == TraceGapReason::WriteFailed && g.from_seq == 1 && g.to_seq == 1),
        "expected WriteFailed(1..=1): {:?}",
        snapshot.gaps
    );
}

/// R2-B5 (`T5b`): `Entry::FlushSegments` in the same mailbox batch after a
/// failed `Entry::TimelineAppend` (`EISDIR`) must fail closed with `Err` and
/// transition to `write_failed` instead of returning `Ok(vec![])`.
#[cfg(target_os = "linux")]
#[test]
fn flush_segments_fails_closed_after_same_batch_timeline_append_failure() {
    use goodfetch_protocol::run_trace::TraceGapReason;

    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(trace_dir.join("segment-000001.jsonl")).unwrap();

    let stop_gate = super::StopGate::active();
    let gap_state = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
    let mut files = super::Files::new_shared(super::FilesParts {
        run_folder: env.folder(),
        work: CountedWork::default(),
        stop_gate: stop_gate.clone(),
        gap_state: Arc::clone(&gap_state),
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        runtime: None,
        resume: None,
    });
    let (done, mut rx) = tokio::sync::oneshot::channel();
    files.write(vec![
        super::Entry::TimelineAppend {
            seq: 1,
            line: b"{\"seq\":1}\n".to_vec(),
            has_frames: false,
            written: None,
        },
        super::Entry::FlushSegments { done },
    ]);
    assert!(
        rx.try_recv().unwrap().is_err(),
        "FlushSegments must fail closed when batch.segments_failed is set"
    );
    assert_eq!(stop_gate.info().unwrap().reason, "write_failed");
    assert!(
        gap_state
            .lock()
            .snapshot()
            .iter()
            .any(|g| g.reason == TraceGapReason::WriteFailed)
    );
}

/// R2-B6(a) (`T6a`): `LowStorage` gaps must fold contained/overlapping spans
/// without double-counting and remain bounded at `<= MAX_TRACE_GAPS` under
/// repeated storage flapping.
#[test]
fn low_storage_gaps_fold_overlaps_and_stay_bounded_at_max_trace_gaps() {
    use goodfetch_protocol::run_trace::TraceGapReason;

    // Part 1: rollover snapshot + final extended LowStorage span merge without overlap or double-count.
    let mut state = super::GapState::default();
    state.note_low_storage_skipped(10, "2026-01-01T00:00:01Z".to_owned());
    let rollover_snapshot = state.snapshot();
    for seq in 11..=15_u64 {
        state.note_low_storage_skipped(seq, "2026-01-01T00:00:02Z".to_owned());
    }
    state.close_low_storage();
    let mut combined = rollover_snapshot;
    combined.extend(state.snapshot());
    let normalized = super::normalize_gaps(combined);
    assert_eq!(
        normalized.len(),
        1,
        "overlapping LowStorage spans must fold into 1: {normalized:?}"
    );
    assert_eq!(normalized[0].reason, TraceGapReason::LowStorage);
    assert_eq!((normalized[0].from_seq, normalized[0].to_seq), (10, 15));
    assert_eq!(normalized[0].dropped_entries, Some(6));

    // Part 2: flapping normal <-> low 400 times stays bounded <= MAX_TRACE_GAPS.
    let mut flap = super::GapState::default();
    for i in 1..=400_u64 {
        flap.note_low_storage_skipped(i * 2, "2026-01-01T00:00:03Z".to_owned());
        flap.close_low_storage();
    }
    let snap = flap.snapshot();
    assert!(
        snap.len() <= super::timeline::MAX_TRACE_GAPS,
        "LowStorage gaps must stay <= {}: got {}",
        super::timeline::MAX_TRACE_GAPS,
        snap.len()
    );
    let total_dropped: u64 = snap.iter().filter_map(|g| g.dropped_entries).sum();
    assert_eq!(total_dropped, 400);
}

/// R2-B6(b) (`T6b`): Lazy `AncillaryBytes::PendingDiskScan` must NOT
/// double-count epoch-2 flushed ancillary writes when seeding from disk.
#[test]
fn lazy_ancillary_bytes_does_not_double_count_epoch2_flushed_writes() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();

    // Prior-epoch `requests.jsonl` = 2000 B.
    std::fs::write(env.folder().join(RUN_TRACE_REQUESTS), vec![b'a'; 2_000]).unwrap();
    // Prior-epoch `segment-000001.jsonl` ~= 2000 B (1 action with ~1.4 KiB DOM).
    let dom = super::StoredArtifact::from_bytes("application/json", &vec![b'd'; 1_300]);
    let mut rec = super::TimelineRecord::new(TimelineKind::Action);
    rec.seq = 1;
    rec.timestamp = "2026-01-01T00:00:00Z".to_owned();
    rec.name = Some("prior-seg".to_owned());
    rec.dom_snapshot = Some(dom);
    let mut seg_bytes = serde_json::to_vec(&rec).unwrap();
    seg_bytes.push(b'\n');
    let seg_len = u64::try_from(seg_bytes.len()).unwrap();
    assert!(seg_len < 2_200, "precondition seg_len={seg_len}");
    std::fs::write(trace_dir.join("segment-000001.jsonl"), &seg_bytes).unwrap();

    // Epoch 2 resumes lazily (`ancillary_bytes: None`, `segments: None`) with
    // `max_size = 7500` and writes ~3000 B to `requests.jsonl` (flushed).
    // Actual total = 2000 + ~3000 + ~1900 <= 7500 -> segment 1 MUST survive!
    let max_size = 7_500_u64;
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 2,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: Some(super::TraceResumeInit {
            segments: None,
            min_next_segment_id: 2,
            last_written_seq: 1,
            ancillary_bytes: None,
            prior_gaps: Vec::new(),
            prior_stopped: None,
            had_takeover: false,
            had_effect: false,
        }),
    });
    let payload = "x".repeat(2_800);
    let end = goodfetch_test_support::runtime().block_on(async {
        RequestLog::new(&trace)
            .record(&PAGE_REQUEST_FAILED, &json!({ "url": payload }))
            .await
            .unwrap();
        let end = trace.finalize_for_end().await.unwrap();
        owner.stop().await;
        end
    });

    let total = super::total_diagnostic_trace_bytes(env.folder());
    assert!(
        total <= max_size,
        "precondition: actual total ({total}) must fit under max_size ({max_size})"
    );
    assert_eq!(
        end.segments.len(),
        1,
        "segment 1 must NOT be falsely evicted by double-counted ancillary bytes: {end:?}"
    );
    assert!(
        end.gaps
            .iter()
            .all(|g| g.reason != TraceGapReason::SegmentsEvicted),
        "no SegmentsEvicted gap expected: {:?}",
        end.gaps
    );

    // Sub-case B: unflushed buffered ancillary bytes are added exactly once when seeding.
    let env_buf = TestEnv::new();
    std::fs::create_dir_all(env_buf.folder().join("trace")).unwrap();
    std::fs::write(env_buf.folder().join(RUN_TRACE_REQUESTS), vec![b'p'; 2_000]).unwrap();
    let mut files = super::Files::new_shared(super::FilesParts {
        run_folder: env_buf.folder(),
        work: CountedWork::default(),
        stop_gate: super::StopGate::active(),
        gap_state: Arc::new(crate::sync::Mutex::new(super::GapState::default())),
        max_size: 100_000,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        runtime: None,
        resume: Some(super::ActorResumeInit {
            segments: None,
            min_next_segment_id: 1,
            last_written_seq: 0,
            ancillary_bytes: None,
        }),
    });
    files
        .append(super::Log::Requests, &vec![b'b'; 3_000])
        .unwrap();
    let buffered = files.buffered_ancillary_bytes();
    assert_eq!(buffered, 3_000);
    let seeded = files
        .ancillary_bytes
        .ensure_seeded(env_buf.folder(), buffered);
    assert_eq!(seeded, 5_000, "2000 on disk + 3000 buffered == 5000 exact");
}

/// R2-B6(c) (`T6c`): HTTP-only Runs (writing only `requests.jsonl` with zero
/// Timeline segments) must place `CriticalStorage` and `WriteFailed` stop gaps
/// at `last_flushed_request_seq + 1`, never `1..=1`.
#[test]
fn http_only_run_stop_gap_uses_flushed_request_seq() {
    use goodfetch_protocol::run_trace::{TraceGapReason, TraceKeep};

    // Part 1: 5 flushed HTTP requests -> `stop_for_storage` emits CriticalStorage(6..=6).
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });
    let requests = RequestLog::new(&trace);
    goodfetch_test_support::runtime().block_on(async {
        for i in 1..=5_u32 {
            requests
                .record(
                    &PAGE_REQUEST_FAILED,
                    &json!({ "url": format!("https://example.test/{i}") }),
                )
                .await
                .unwrap();
        }
        trace
            .stop_for_storage(
                env.folder().join("trace"),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;
        owner.stop().await;
    });
    let gaps = trace.gaps_snapshot();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].reason, TraceGapReason::CriticalStorage);
    assert_eq!((gaps[0].from_seq, gaps[0].to_seq), (6, 6));

    // Part 2 (Linux): 5 flushed HTTP requests, then 6th write fails on `/dev/full` -> WriteFailed(6..=6).
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::symlink;

        let env2 = TestEnv::new();
        let owner2 = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace2 = RunTrace::new_for_run(super::RunTraceParts {
            owner: Arc::clone(&owner2),
            run_folder: env2.folder(),
            mask: joined(Redaction::On),
            work: CountedWork::default(),
            logs_provenance: true,
            trace_keep: TraceKeep::Always,
            max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
            frame_interval: std::time::Duration::ZERO,
            initial_seq: 1,
            mirror: None,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            on_takeover: None,
            resume: None,
        });
        let req2 = RequestLog::new(&trace2);
        std::fs::create_dir_all(env2.folder().join("trace")).unwrap();
        symlink("/dev/full", env2.folder().join(RUN_TRACE_PROVENANCE)).unwrap();
        goodfetch_test_support::runtime().block_on(async {
            for i in 1..=5_u32 {
                req2.record(
                    &PAGE_REQUEST_FAILED,
                    &json!({ "url": format!("https://example.test/{i}") }),
                )
                .await
                .unwrap();
            }
            let _ = trace2.provenance(json!({ "step": 6 })).await;
            owner2.stop().await;
        });
        let gaps2 = trace2.gaps_snapshot();
        assert_eq!(gaps2.len(), 1, "{gaps2:?}");
        assert_eq!(gaps2[0].reason, TraceGapReason::WriteFailed);
        assert_eq!((gaps2[0].from_seq, gaps2[0].to_seq), (6, 6));

        // Part 3 (Linux): 6th HTTP request itself failing on `/dev/full` must NOT
        // advance `last_flushed_request_seq` past 5 -> WriteFailed(6..=6).
        let env3 = TestEnv::new();
        std::fs::create_dir_all(env3.folder().join("trace")).unwrap();
        symlink("/dev/full", env3.folder().join(RUN_TRACE_REQUESTS)).unwrap();
        let stop_gate3 = super::StopGate::active();
        let gap_state3 = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
        let mut files3 = super::Files::new_shared(super::FilesParts {
            run_folder: env3.folder(),
            work: CountedWork::default(),
            stop_gate: stop_gate3.clone(),
            gap_state: Arc::clone(&gap_state3),
            max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            runtime: None,
            resume: Some(super::ActorResumeInit {
                segments: Some(Vec::new()),
                min_next_segment_id: 1,
                last_written_seq: 5,
                ancillary_bytes: Some(0),
            }),
        });
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        files3.write(vec![super::Entry::Append {
            log: super::Log::Requests,
            seq: Some(6),
            line: b"{\"event\":\"page.request_failed\",\"seq\":6,\"data\":{}}\n".to_vec(),
            written: Some(tx),
        }]);
        assert!(rx.try_recv().unwrap().is_err());
        assert_eq!(stop_gate3.info().unwrap().reason, "write_failed");
        let gaps3 = gap_state3.lock().snapshot();
        assert_eq!(gaps3.len(), 1, "{gaps3:?}");
        assert_eq!(gaps3[0].reason, TraceGapReason::WriteFailed);
        assert_eq!((gaps3[0].from_seq, gaps3[0].to_seq), (6, 6));
    }
}

/// R2-B6(d) (`T6d`): Resuming with a tighter `trace.max_size` and finishing
/// without ever writing a new entry (actor never started) must still enforce
/// `max_size` on prior segments with zero actor spawns (`RunTraceRunSpawns == 0`).
#[test]
fn resumed_unstarted_run_enforces_tighter_max_size_on_finalize() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    let env = TestEnv::new();
    let frame = super::StoredArtifact::from_bytes("image/jpeg", &vec![0xcc_u8; 3_000]);
    let dom = super::StoredArtifact::from_bytes("application/json", br#"{"ok":true}"#);
    let epoch1 = {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace = RunTrace::new_for_run(super::RunTraceParts {
            owner: Arc::clone(&owner),
            run_folder: env.folder(),
            mask: joined(Redaction::On),
            work: CountedWork::default(),
            logs_provenance: false,
            trace_keep: TraceKeep::Always,
            max_size: 48 * 1024,
            frame_interval: std::time::Duration::ZERO,
            initial_seq: 1,
            mirror: None,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            on_takeover: None,
            resume: None,
        });
        goodfetch_test_support::runtime().block_on(async {
            for i in 1..=9_u32 {
                trace
                    .timeline_append(super::TimelineRecord {
                        name: Some(format!("f-{i}")),
                        frame: Some(frame.clone()),
                        dom_snapshot: Some(dom.clone()),
                        ..super::TimelineRecord::new(TimelineKind::Action)
                    })
                    .await
                    .unwrap();
            }
            let end = trace.finalize_for_end().await.unwrap();
            owner.stop().await;
            end
        })
    };
    assert!(epoch1.segments.len() >= 3);
    assert!(super::total_diagnostic_trace_bytes(env.folder()) > 20 * 1024);

    let work2 = CountedWork::default();
    let owner2 = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace2 = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner2),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: work2.clone(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: 4 * 1024,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: epoch1.segments.last().unwrap().last_seq + 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: Some(super::TraceResumeInit {
            segments: Some(epoch1.segments.clone()),
            min_next_segment_id: epoch1.segments.last().unwrap().segment_id + 1,
            last_written_seq: epoch1.segments.last().unwrap().last_seq,
            ancillary_bytes: Some(0),
            prior_gaps: Vec::new(),
            prior_stopped: None,
            had_takeover: false,
            had_effect: false,
        }),
    });
    let (snapshot, err) = goodfetch_test_support::runtime().block_on(async {
        let res = trace2.finalize_for_end_with_partial().await;
        owner2.stop().await;
        res
    });
    assert!(err.is_none());
    assert!(
        snapshot.cap_mutated,
        "tighter max_size must mutate segments"
    );
    assert!(
        super::total_diagnostic_trace_bytes(env.folder()) <= 4 * 1024,
        "total bytes must be <= 4 KiB, got {}",
        super::total_diagnostic_trace_bytes(env.folder())
    );
    assert!(
        snapshot.gaps.iter().any(|g| matches!(
            g.reason,
            TraceGapReason::FramesEvicted | TraceGapReason::SegmentsEvicted
        )),
        "expected eviction gap: {:?}",
        snapshot.gaps
    );
    assert_eq!(work2.read(Row::RunTraceRunSpawns), 0);
}

/// R3-B1 (Repro 1A): Same-batch `[Append(Requests, seq=1, written=Some(tx)),
/// TimelineAppend(seq=2), FlushSegments]` where both hit `/dev/full` must drain
/// `flush_touched` + `discard_failed` before `stop_on_write_failure_now()` so
/// `tx` gets `Err` (never a false `Ok(())`) and `WriteFailed(1..=1)` is recorded.
#[cfg(target_os = "linux")]
#[test]
fn flush_segments_entry_drains_failing_ancillary_writes_before_stop() {
    use goodfetch_protocol::run_trace::TraceGapReason;
    use std::os::unix::fs::symlink;

    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();
    symlink("/dev/full", env.folder().join(RUN_TRACE_REQUESTS)).unwrap();
    symlink("/dev/full", trace_dir.join("segment-000001.jsonl")).unwrap();

    let stop_gate = super::StopGate::active();
    let gap_state = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
    let mut files = super::Files::new_shared(super::FilesParts {
        run_folder: env.folder(),
        work: CountedWork::default(),
        stop_gate: stop_gate.clone(),
        gap_state: Arc::clone(&gap_state),
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        runtime: None,
        resume: None,
    });
    let (req_tx, mut req_rx) = tokio::sync::oneshot::channel();
    let (seg_tx, mut seg_rx) = tokio::sync::oneshot::channel();
    let (flush_tx, mut flush_rx) = tokio::sync::oneshot::channel();
    files.write(vec![
        super::Entry::Append {
            log: super::Log::Requests,
            seq: Some(1),
            line: b"{\"event\":\"page.request_failed\",\"seq\":1,\"data\":{}}\n".to_vec(),
            written: Some(req_tx),
        },
        super::Entry::TimelineAppend {
            seq: 2,
            line: b"{\"seq\":2,\"kind\":\"action\",\"timestamp\":\"2026-01-01T00:00:00Z\"}\n"
                .to_vec(),
            has_frames: false,
            written: Some(seg_tx),
        },
        super::Entry::FlushSegments { done: flush_tx },
    ]);

    assert!(
        req_rx.try_recv().unwrap().is_err(),
        "Requests append to /dev/full must fail instead of returning false Ok(())"
    );
    assert!(seg_rx.try_recv().unwrap().is_err());
    assert!(flush_rx.try_recv().unwrap().is_err());
    assert_eq!(stop_gate.info().unwrap().reason, "write_failed");
    let gaps = gap_state.lock().snapshot();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].reason, TraceGapReason::WriteFailed);
    assert_eq!((gaps[0].from_seq, gaps[0].to_seq), (1, 1));
}

/// R3-B1 (Repro 1B): Same-batch `[Append(Requests, seq=1), failing
/// TimelineAppend(seq=2), FlushSegments]` with a healthy `requests.jsonl` must
/// flush `seq=1` BEFORE `stop_on_write_failure_now()` so `stopped.json`
/// counts `requests.jsonl: 1` and `WriteFailed(2..=2)` never collides with step 1.
#[test]
fn flush_segments_entry_flushes_healthy_requests_before_write_failed_stop_gap() {
    use goodfetch_protocol::run_trace::TraceGapReason;

    // Case 1: TimelineAppend fails immediately on open (EISDIR) -> hits `batch.segments_failed` arm.
    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(trace_dir.join("segment-000001.jsonl")).unwrap();

    let stop_gate = super::StopGate::active();
    let gap_state = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
    let mut files = super::Files::new_shared(super::FilesParts {
        run_folder: env.folder(),
        work: CountedWork::default(),
        stop_gate: stop_gate.clone(),
        gap_state: Arc::clone(&gap_state),
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        runtime: None,
        resume: None,
    });
    let (req_tx, mut req_rx) = tokio::sync::oneshot::channel();
    let (seg_tx, mut seg_rx) = tokio::sync::oneshot::channel();
    let (flush_tx, mut flush_rx) = tokio::sync::oneshot::channel();
    files.write(vec![
        super::Entry::Append {
            log: super::Log::Requests,
            seq: Some(1),
            line: b"{\"event\":\"page.request_failed\",\"seq\":1,\"data\":{}}\n".to_vec(),
            written: Some(req_tx),
        },
        super::Entry::TimelineAppend {
            seq: 2,
            line: b"{\"seq\":2,\"kind\":\"action\",\"timestamp\":\"2026-01-01T00:00:00Z\"}\n"
                .to_vec(),
            has_frames: false,
            written: Some(seg_tx),
        },
        super::Entry::FlushSegments { done: flush_tx },
    ]);

    assert!(req_rx.try_recv().unwrap().is_ok());
    assert!(seg_rx.try_recv().unwrap().is_err());
    assert!(flush_rx.try_recv().unwrap().is_err());
    let stopped = stop_gate.info().unwrap();
    assert_eq!(stopped.reason, "write_failed");
    assert_eq!(
        stopped.files.get(RUN_TRACE_REQUESTS),
        Some(&1),
        "healthy flushed requests.jsonl must be accounted in stopped.json: {stopped:?}"
    );
    let gaps = gap_state.lock().snapshot();
    assert_eq!(gaps.len(), 1, "{gaps:?}");
    assert_eq!(gaps[0].reason, TraceGapReason::WriteFailed);
    assert_eq!(
        (gaps[0].from_seq, gaps[0].to_seq),
        (2, 2),
        "WriteFailed stop gap must start at seq 2 (not collide with flushed seq 1): {gaps:?}"
    );

    // Case 2 (Linux): TimelineAppend buffers into /dev/full and fails during `snapshot_metas()`.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::symlink;

        let env2 = TestEnv::new();
        let trace_dir2 = env2.folder().join("trace");
        std::fs::create_dir_all(&trace_dir2).unwrap();
        symlink("/dev/full", trace_dir2.join("segment-000001.jsonl")).unwrap();

        let stop_gate2 = super::StopGate::active();
        let gap_state2 = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
        let mut files2 = super::Files::new_shared(super::FilesParts {
            run_folder: env2.folder(),
            work: CountedWork::default(),
            stop_gate: stop_gate2.clone(),
            gap_state: Arc::clone(&gap_state2),
            max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            runtime: None,
            resume: None,
        });
        let (req_send, mut req_recv) = tokio::sync::oneshot::channel();
        let (flush_send, mut flush_recv) = tokio::sync::oneshot::channel();
        files2.write(vec![
            super::Entry::Append {
                log: super::Log::Requests,
                seq: Some(1),
                line: b"{\"event\":\"page.request_failed\",\"seq\":1,\"data\":{}}\n".to_vec(),
                written: Some(req_send),
            },
            super::Entry::TimelineAppend {
                seq: 2,
                line: b"{\"seq\":2,\"kind\":\"action\",\"timestamp\":\"2026-01-01T00:00:00Z\"}\n"
                    .to_vec(),
                has_frames: false,
                written: None,
            },
            super::Entry::FlushSegments { done: flush_send },
        ]);

        assert!(req_recv.try_recv().unwrap().is_ok());
        assert!(flush_recv.try_recv().unwrap().is_err());
        let stopped2 = stop_gate2.info().unwrap();
        assert_eq!(stopped2.reason, "write_failed");
        assert_eq!(stopped2.files.get(RUN_TRACE_REQUESTS), Some(&1));
        let gaps2 = gap_state2.lock().snapshot();
        assert_eq!(gaps2.len(), 1, "{gaps2:?}");
        assert_eq!(gaps2[0].reason, TraceGapReason::WriteFailed);
        assert_eq!((gaps2[0].from_seq, gaps2[0].to_seq), (2, 2));
    }
}

/// R3-B2: `merge_unreadable_indexed_segments` must reject tampered SQLite
/// `SegmentMeta.filename` rows (such as `"trace/plan.json"`, path traversal,
/// mismatched segment IDs, or `segment_id == 0`) so `enforce_cap_on_segments`
/// never deletes `trace/plan.json`, while canonicalizing valid IDs and
/// preserving indexed `EISDIR` fail-closed behavior.
#[test]
fn merge_unreadable_indexed_segments_rejects_tampered_filenames_and_canonicalizes() {
    use goodfetch_protocol::home::RUN_TRACE_PLAN;
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();

    let plan_bytes = b"{\"plan\":\"must-survive\"}\n";
    std::fs::write(env.folder().join(RUN_TRACE_PLAN), plan_bytes).unwrap();
    std::fs::write(env.folder().join("run.sqlite"), b"sqlite-placeholder").unwrap();

    let mut rec = super::TimelineRecord::new(TimelineKind::Action);
    rec.seq = 1;
    rec.timestamp = "2026-01-01T00:00:00Z".to_owned();
    rec.name = Some("valid-step".to_owned());
    let mut seg1_bytes = serde_json::to_vec(&rec).unwrap();
    seg1_bytes.push(b'\n');
    std::fs::write(trace_dir.join("segment-000001.jsonl"), &seg1_bytes).unwrap();

    // Inject an indexed EISDIR fault at segment 3 and a decoy file at segment 0.
    std::fs::create_dir_all(trace_dir.join("segment-000003.jsonl")).unwrap();
    std::fs::write(trace_dir.join("segment-000000.jsonl"), b"zero-id").unwrap();

    let make_meta = |segment_id: u64, filename: &str| super::SegmentMeta {
        segment_id,
        filename: filename.to_owned(),
        first_seq: 1,
        last_seq: 1,
        entry_count: 1,
        bytes: 4_096,
        closed: true,
        has_frames: false,
    };

    let mut disk = super::segments::scan_disk_segments(env.folder()).segments;
    super::segments::merge_unreadable_indexed_segments(
        env.folder(),
        &mut disk,
        vec![
            make_meta(99, RUN_TRACE_PLAN),
            make_meta(98, "run.sqlite"),
            make_meta(97, "../run.sqlite"),
            make_meta(2, "trace/segment-000003.jsonl"),
            make_meta(0, "trace/segment-000000.jsonl"),
            make_meta(3, "segment-3.jsonl"),
        ],
    );

    let ids: Vec<u64> = disk.iter().map(|s| s.segment_id).collect();
    assert_eq!(
        ids,
        vec![1, 3],
        "tampered/mismatched/zero-id rows must be rejected: {disk:?}"
    );
    assert_eq!(
        disk[1].filename, "trace/segment-000003.jsonl",
        "valid unpadded/bare segment filename must be canonicalized: {:?}",
        disk[1]
    );

    // Enforce a tiny cap over the merged list: `trace/plan.json` MUST NOT be
    // deleted, while indexed EISDIR segment 3 STILL fails closed.
    let mut writer = super::segments::SegmentWriter::new(
        super::SEGMENT_MAX_BYTES,
        super::segments::SegmentResumeMode::Preloaded {
            completed: disk,
            min_next_segment_id: 4,
            last_written_seq: 1,
        },
    );
    let cap_result = super::cap::enforce_cap_on_segments(
        env.folder(),
        &mut writer,
        0,
        1,
        "2026-01-01T00:00:01Z",
    );
    assert_eq!(
        std::fs::read(env.folder().join(RUN_TRACE_PLAN)).unwrap(),
        plan_bytes,
        "trace/plan.json must never be deleted or modified by cap enforcement"
    );
    assert!(
        cap_result.error.is_some(),
        "indexed EISDIR segment 3 must still fail closed"
    );
}

/// R3-B3: Crash-truncated non-zero-byte `segment-*.jsonl` (`entry_count == 0`)
/// must be counted and reclaimed by `enforce_cap_on_segments` under
/// `trace.max_size` before evicting valid non-video segments, while preserving
/// `max_segment_id` monotonicity and indexed `EISDIR` fail-closed faults.
#[test]
fn enforce_cap_reclaims_unindexed_truncated_segment_and_preserves_monotonicity() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceKeep};

    let truncated_payload = || {
        let mut bytes =
            b"{\"seq\":2,\"kind\":\"frame\",\"frame\":{\"content_type\":\"image/jpeg\",\"data_base64\":\""
                .to_vec();
        bytes.extend(std::iter::repeat_n(b'A', 10 * 1024));
        bytes
    };
    let make_valid_seg1 = |trace_dir: &std::path::Path| {
        let mut rec = super::TimelineRecord::new(TimelineKind::Action);
        rec.seq = 1;
        rec.timestamp = "2026-01-01T00:00:00Z".to_owned();
        rec.name = Some("valid-step".to_owned());
        rec.dom_snapshot = Some(super::StoredArtifact::from_bytes(
            "application/json",
            &vec![b'x'; 512],
        ));
        let mut bytes = serde_json::to_vec(&rec).unwrap();
        bytes.push(b'\n');
        std::fs::write(trace_dir.join("segment-000001.jsonl"), &bytes).unwrap();
    };

    // Part A: valid seg1 (~1 KiB) + 10 KiB crash-truncated seg2 under max_size = 4096.
    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();
    make_valid_seg1(&trace_dir);
    std::fs::write(trace_dir.join("segment-000002.jsonl"), truncated_payload()).unwrap();
    assert!(super::total_diagnostic_trace_bytes(env.folder()) > 10 * 1024);

    let disk = super::scan_disk_resume_state(env.folder());
    assert_eq!(disk.segments.len(), 1);
    assert_eq!(disk.max_segment_id, 2);

    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: 4_096,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: disk.max_seq + 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: Some(super::TraceResumeInit {
            segments: Some(disk.segments),
            min_next_segment_id: disk.max_segment_id + 1,
            last_written_seq: disk.max_seq,
            ancillary_bytes: Some(disk.ancillary_bytes),
            prior_gaps: Vec::new(),
            prior_stopped: None,
            had_takeover: false,
            had_effect: false,
        }),
    });
    let (snapshot, err) = goodfetch_test_support::runtime().block_on(async {
        let res = trace.finalize_for_end_with_partial().await;
        owner.stop().await;
        res
    });
    assert!(err.is_none(), "unexpected error: {err:?}");
    assert!(
        !trace_dir.join("segment-000002.jsonl").exists(),
        "truncated 10 KiB segment-000002.jsonl must be reclaimed under max_size=4096"
    );
    assert!(
        trace_dir.join("segment-000001.jsonl").exists(),
        "valid segment-000001.jsonl must survive once truncated tail is reclaimed"
    );
    assert_eq!(snapshot.segments.len(), 1);
    assert_eq!(snapshot.segments[0].segment_id, 1);
    assert!(
        super::total_diagnostic_trace_bytes(env.folder()) <= 4_096,
        "total diagnostic bytes must be <= 4096, got {}",
        super::total_diagnostic_trace_bytes(env.folder())
    );

    // Part B: sole 10 KiB truncated segment-000002.jsonl (`completed` empty) under max_size = 4096.
    let env_sole = TestEnv::new();
    let trace_dir_sole = env_sole.folder().join("trace");
    std::fs::create_dir_all(&trace_dir_sole).unwrap();
    std::fs::write(
        trace_dir_sole.join("segment-000002.jsonl"),
        truncated_payload(),
    )
    .unwrap();
    let disk_sole = super::scan_disk_resume_state(env_sole.folder());
    assert_eq!(disk_sole.segments, Vec::new());
    assert_eq!(disk_sole.max_segment_id, 2);
    let owner_sole = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace_sole = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner_sole),
        run_folder: env_sole.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: 4_096,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
        on_takeover: None,
        resume: Some(super::TraceResumeInit {
            segments: Some(disk_sole.segments),
            min_next_segment_id: disk_sole.max_segment_id + 1,
            last_written_seq: disk_sole.max_seq,
            ancillary_bytes: Some(disk_sole.ancillary_bytes),
            prior_gaps: Vec::new(),
            prior_stopped: None,
            had_takeover: false,
            had_effect: false,
        }),
    });
    let (_, err_sole) = goodfetch_test_support::runtime().block_on(async {
        let res = trace_sole.finalize_for_end_with_partial().await;
        owner_sole.stop().await;
        res
    });
    assert!(err_sole.is_none());
    assert!(!trace_dir_sole.join("segment-000002.jsonl").exists());
    assert_eq!(super::total_diagnostic_trace_bytes(env_sole.folder()), 0);

    // Part C: reclaiming truncated segment-000002.jsonl preserves next_segment_id >= 3,
    // AND indexed EISDIR segment in `completed` still fails closed.
    let env_mono = TestEnv::new();
    let trace_dir_mono = env_mono.folder().join("trace");
    std::fs::create_dir_all(&trace_dir_mono).unwrap();
    make_valid_seg1(&trace_dir_mono);
    std::fs::write(
        trace_dir_mono.join("segment-000002.jsonl"),
        truncated_payload(),
    )
    .unwrap();
    let disk_mono = super::segments::scan_disk_segments(env_mono.folder());
    let mut writer = super::segments::SegmentWriter::new(
        super::SEGMENT_MAX_BYTES,
        super::segments::SegmentResumeMode::Preloaded {
            completed: disk_mono.segments,
            min_next_segment_id: 2,
            last_written_seq: disk_mono.max_seq,
        },
    );
    let cap_mono = super::cap::enforce_cap_on_segments(
        env_mono.folder(),
        &mut writer,
        0,
        4_096,
        "2026-01-01T00:00:00Z",
    );
    assert!(cap_mono.error.is_none());
    assert!(!trace_dir_mono.join("segment-000002.jsonl").exists());
    let mut made = false;
    let mut tried = false;
    writer
        .append(
            env_mono.folder(),
            &CountedWork::default(),
            &mut made,
            &mut tried,
            2,
            b"{\"seq\":2,\"kind\":\"action\",\"timestamp\":\"2026-01-01T00:00:01Z\"}\n",
            false,
        )
        .unwrap();
    let metas = writer.snapshot_metas().unwrap();
    assert_eq!(
        metas.last().unwrap().segment_id,
        3,
        "reclaiming segment-000002.jsonl must preserve max_segment_id monotonicity: {metas:?}"
    );

    let env_dir = TestEnv::new();
    let trace_dir_err = env_dir.folder().join("trace");
    std::fs::create_dir_all(&trace_dir_err).unwrap();
    make_valid_seg1(&trace_dir_err);
    std::fs::create_dir_all(trace_dir_err.join("segment-000002.jsonl")).unwrap();
    let mut completed_dir = super::segments::scan_disk_segments(env_dir.folder()).segments;
    super::segments::merge_unreadable_indexed_segments(
        env_dir.folder(),
        &mut completed_dir,
        vec![super::SegmentMeta {
            segment_id: 2,
            filename: "trace/segment-000002.jsonl".to_owned(),
            first_seq: 2,
            last_seq: 2,
            entry_count: 1,
            bytes: 10 * 1024,
            closed: true,
            has_frames: false,
        }],
    );
    let mut writer_dir = super::segments::SegmentWriter::new(
        super::SEGMENT_MAX_BYTES,
        super::segments::SegmentResumeMode::Preloaded {
            completed: completed_dir,
            min_next_segment_id: 3,
            last_written_seq: 2,
        },
    );
    let cap_dir = super::cap::enforce_cap_on_segments(
        env_dir.folder(),
        &mut writer_dir,
        0,
        4_096,
        "2026-01-01T00:00:00Z",
    );
    assert!(
        cap_dir.error.is_some(),
        "indexed EISDIR segment must still fail closed"
    );
}

/// R3-N1: Lazy resume (`TraceResumeInit { segments: None, last_written_seq: 0 }`)
/// must scan/preserve prior disk segments and place stop gaps at `max_seq + 1`
/// (never `1..=1`) across `finalize_unstarted_for_end`, `StoppingForStorage`,
/// `finalize_active_for_end` (`batch.any_failed()`), and `stop_entry`.
#[test]
fn lazy_resume_initializes_prior_disk_segments_on_all_stop_and_end_paths() {
    use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason, TraceKeep};

    let seed_prior_segment = |folder: &std::path::Path| {
        let trace_dir = folder.join("trace");
        std::fs::create_dir_all(&trace_dir).unwrap();
        let mut content = String::new();
        for seq in 1..=5_u64 {
            let mut rec = super::TimelineRecord::new(TimelineKind::Action);
            rec.seq = seq;
            rec.timestamp = "2026-01-01T00:00:00Z".to_owned();
            rec.name = Some(format!("step-{seq}"));
            content.push_str(&serde_json::to_string(&rec).unwrap());
            content.push('\n');
        }
        std::fs::write(trace_dir.join("segment-000001.jsonl"), content).unwrap();
    };
    let lazy_trace_init = || super::TraceResumeInit {
        segments: None,
        min_next_segment_id: 1,
        last_written_seq: 0,
        ancillary_bytes: None,
        prior_gaps: Vec::new(),
        prior_stopped: None,
        had_takeover: false,
        had_effect: false,
    };

    // Path 1a: unstarted `finalize_unstarted_for_end` via `StoppingForStorage`.
    {
        let env = TestEnv::new();
        seed_prior_segment(env.folder());
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace = RunTrace::new_for_run(super::RunTraceParts {
            owner: Arc::clone(&owner),
            run_folder: env.folder(),
            mask: joined(Redaction::On),
            work: CountedWork::default(),
            logs_provenance: false,
            trace_keep: TraceKeep::Always,
            max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
            frame_interval: std::time::Duration::ZERO,
            initial_seq: 1,
            mirror: None,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            on_takeover: None,
            resume: Some(lazy_trace_init()),
        });
        assert!(
            trace
                .mark_stopped_for_storage(
                    &env.folder().join("trace"),
                    std::time::SystemTime::UNIX_EPOCH,
                )
                .is_some()
        );
        let (snap, err) = goodfetch_test_support::runtime().block_on(async {
            let res = trace.finalize_for_end_with_partial().await;
            owner.stop().await;
            res
        });
        assert!(err.is_none());
        assert_eq!(
            snap.segments.len(),
            1,
            "unstarted StoppingForStorage must preserve prior segments: {snap:?}"
        );
        assert_eq!(snap.segments[0].segment_id, 1);
        assert!(
            snap.gaps.iter().any(|g| {
                g.reason == TraceGapReason::CriticalStorage && g.from_seq == 6 && g.to_seq == 6
            }),
            "expected CriticalStorage(6..=6), got {:?}",
            snap.gaps
        );
    }

    // Path 1b: unstarted `finalize_unstarted_for_end` after `stop_for_storage` (`Stopped`).
    {
        let env = TestEnv::new();
        seed_prior_segment(env.folder());
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace = RunTrace::new_for_run(super::RunTraceParts {
            owner: Arc::clone(&owner),
            run_folder: env.folder(),
            mask: joined(Redaction::On),
            work: CountedWork::default(),
            logs_provenance: false,
            trace_keep: TraceKeep::Always,
            max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
            frame_interval: std::time::Duration::ZERO,
            initial_seq: 1,
            mirror: None,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            on_takeover: None,
            resume: Some(lazy_trace_init()),
        });
        let (snap, err) = goodfetch_test_support::runtime().block_on(async {
            trace
                .stop_for_storage(
                    env.folder().join("trace"),
                    std::time::SystemTime::UNIX_EPOCH,
                )
                .await;
            let res = trace.finalize_for_end_with_partial().await;
            owner.stop().await;
            res
        });
        assert!(err.is_none());
        assert_eq!(
            snap.segments.len(),
            1,
            "unstarted Stopped must preserve prior segments: {snap:?}"
        );
        assert!(
            snap.gaps.iter().any(|g| {
                g.reason == TraceGapReason::CriticalStorage && g.from_seq == 6 && g.to_seq == 6
            }),
            "expected CriticalStorage(6..=6), got {:?}",
            snap.gaps
        );
    }

    // Path 2: started lazy actor `finalize_for_end_entry` under `StoppingForStorage`.
    {
        let env = TestEnv::new();
        seed_prior_segment(env.folder());
        let stop_gate = super::StopGate::active();
        assert!(stop_gate.begin_storage_stop(
            env.folder().join("trace"),
            "2026-01-01T00:00:01Z".to_owned()
        ));
        let gap_state = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
        let mut files = super::Files::new_shared(super::FilesParts {
            run_folder: env.folder(),
            work: CountedWork::default(),
            stop_gate: stop_gate.clone(),
            gap_state: Arc::clone(&gap_state),
            max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            runtime: None,
            resume: Some(super::ActorResumeInit {
                segments: None,
                min_next_segment_id: 1,
                last_written_seq: 0,
                ancillary_bytes: None,
            }),
        });
        let (done, mut rx) = tokio::sync::oneshot::channel();
        files.write(vec![super::Entry::FinalizeForEnd { done }]);
        let (snap, err) = rx.try_recv().unwrap();
        assert!(err.is_none());
        assert_eq!(
            snap.segments.len(),
            1,
            "actor StoppingForStorage must preserve prior segments: {snap:?}"
        );
        assert!(
            snap.gaps.iter().any(|g| {
                g.reason == TraceGapReason::CriticalStorage && g.from_seq == 6 && g.to_seq == 6
            }),
            "expected CriticalStorage(6..=6), got {:?}",
            snap.gaps
        );
    }

    // Path 3: started lazy actor `finalize_active_for_end` with `batch.any_failed()`.
    {
        let env = TestEnv::new();
        seed_prior_segment(env.folder());
        std::fs::create_dir_all(env.folder().join(RUN_TRACE_REQUESTS)).unwrap();
        let stop_gate = super::StopGate::active();
        let gap_state = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
        let mut files = super::Files::new_shared(super::FilesParts {
            run_folder: env.folder(),
            work: CountedWork::default(),
            stop_gate: stop_gate.clone(),
            gap_state: Arc::clone(&gap_state),
            max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            runtime: None,
            resume: Some(super::ActorResumeInit {
                segments: None,
                min_next_segment_id: 1,
                last_written_seq: 0,
                ancillary_bytes: None,
            }),
        });
        let (done, mut rx) = tokio::sync::oneshot::channel();
        files.write(vec![
            super::Entry::Append {
                log: super::Log::Requests,
                seq: Some(6),
                line: b"{\"event\":\"page.request_failed\",\"seq\":6,\"data\":{}}\n".to_vec(),
                written: None,
            },
            super::Entry::FinalizeForEnd { done },
        ]);
        let (snap, err) = rx.try_recv().unwrap();
        assert!(err.is_some());
        assert_eq!(
            snap.segments.len(),
            1,
            "actor finalize_active_for_end(any_failed) must preserve prior segments: {snap:?}"
        );
        assert!(
            snap.gaps.iter().any(|g| {
                g.reason == TraceGapReason::WriteFailed && g.from_seq == 6 && g.to_seq == 6
            }),
            "expected WriteFailed(6..=6), got {:?}",
            snap.gaps
        );
    }

    // Path 4: started lazy actor `stop_entry`.
    {
        let env = TestEnv::new();
        seed_prior_segment(env.folder());
        let stop_gate = super::StopGate::active();
        let gap_state = Arc::new(crate::sync::Mutex::new(super::GapState::default()));
        let mut files = super::Files::new_shared(super::FilesParts {
            run_folder: env.folder(),
            work: CountedWork::default(),
            stop_gate: stop_gate.clone(),
            gap_state: Arc::clone(&gap_state),
            max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
            clock: crate::clock::Clock::system(),
            on_stopped: None,
            on_segment_closed: None,
            runtime: None,
            resume: Some(super::ActorResumeInit {
                segments: None,
                min_next_segment_id: 1,
                last_written_seq: 0,
                ancillary_bytes: None,
            }),
        });
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
        let (end_tx, mut end_rx) = tokio::sync::oneshot::channel();
        files.write(vec![
            super::Entry::Stop {
                folder: env.folder().join("trace"),
                stopped_at: "2026-01-01T00:00:01Z".to_owned(),
                done: stop_tx,
            },
            super::Entry::FinalizeForEnd { done: end_tx },
        ]);
        let (info, stop_gap) = stop_rx.try_recv().unwrap();
        assert_eq!(info.reason, "storage_critical");
        let gap = stop_gap.expect("stop_entry must emit CriticalStorage gap");
        assert_eq!(
            (gap.from_seq, gap.to_seq),
            (6, 6),
            "stop_entry on lazy resume must use max_seq + 1: {gap:?}"
        );
        let (snap, err) = end_rx.try_recv().unwrap();
        assert!(err.is_none());
        assert_eq!(snap.segments.len(), 1);
    }
}

/// R3-N2: `stop_unstarted_write_failure` must check/claim `StopGate` BEFORE
/// mutating `gap_state` or writing `trace/stopped.json` so losing a stop race
/// never overwrites `stopped.json` or duplicates a stop gap.
#[test]
fn stop_unstarted_write_failure_does_not_overwrite_existing_stop_or_duplicate_gap() {
    use crate::sync::{AtomicU64, Ordering};
    use goodfetch_protocol::run_trace::{TraceGapReason, TraceKeep};

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let on_stopped_calls = Arc::new(AtomicU64::new(0));
    let calls_cb = Arc::clone(&on_stopped_calls);
    let trace = RunTrace::new_for_run(super::RunTraceParts {
        owner: Arc::clone(&owner),
        run_folder: env.folder(),
        mask: joined(Redaction::On),
        work: CountedWork::default(),
        logs_provenance: false,
        trace_keep: TraceKeep::Always,
        max_size: goodfetch_protocol::run_trace::DEFAULT_TRACE_MAX_SIZE,
        frame_interval: std::time::Duration::ZERO,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: Some(super::OnTraceStopped::new(move |_, _| {
            calls_cb.fetch_add(1, Ordering::SeqCst);
        })),
        on_segment_closed: None,
        on_takeover: None,
        resume: None,
    });

    goodfetch_test_support::runtime().block_on(async {
        trace
            .stop_for_storage(
                env.folder().join("trace"),
                std::time::SystemTime::UNIX_EPOCH,
            )
            .await;
        // Simulate losing a race: `stop_unstarted_write_failure` runs after
        // `storage_critical` already finalized `StopGate::Stopped`.
        trace.stop_unstarted_write_failure(5).await;
        owner.stop().await;
    });

    let disk_stopped = super::timeline::read_stopped_file(env.folder())
        .expect("trace/stopped.json must still exist");
    assert_eq!(
        disk_stopped.reason, "storage_critical",
        "losing stop_unstarted_write_failure must NOT overwrite trace/stopped.json: {disk_stopped:?}"
    );
    assert_eq!(trace.stopped_info().unwrap().reason, "storage_critical");
    let gaps = trace.gaps_snapshot();
    assert_eq!(
        gaps.len(),
        1,
        "losing stop_unstarted_write_failure must NOT add a duplicate WriteFailed gap: {gaps:?}"
    );
    assert_eq!(gaps[0].reason, TraceGapReason::CriticalStorage);
    assert_eq!(on_stopped_calls.load(Ordering::SeqCst), 0);
}

/// Nit (`timeline.rs:334-336`): Contained-range gap folding in `normalize_gaps`
/// must preserve the outer gap's `recorded_at` when present and fall back to
/// the contained gap's `recorded_at` when absent.
#[test]
fn normalize_gaps_preserves_outer_recorded_at_on_contained_range_fold() {
    use goodfetch_protocol::run_trace::{TraceGap, TraceGapReason};

    let outer = TraceGap {
        from_seq: 1,
        to_seq: 10,
        reason: TraceGapReason::FramesEvicted,
        dropped_entries: Some(5),
        evicted_bytes: Some(500),
        recorded_at: Some("2026-01-01T00:00:10Z".to_owned()),
    };
    let inner = TraceGap {
        from_seq: 2,
        to_seq: 5,
        reason: TraceGapReason::FramesEvicted,
        dropped_entries: Some(2),
        evicted_bytes: Some(200),
        recorded_at: Some("2026-01-01T00:00:01Z".to_owned()),
    };
    let folded = super::normalize_gaps(vec![inner.clone(), outer]);
    assert_eq!(folded.len(), 1, "{folded:?}");
    assert_eq!(
        folded[0].recorded_at.as_deref(),
        Some("2026-01-01T00:00:10Z"),
        "contained-range fold must preserve outer prev.recorded_at: {folded:?}"
    );

    let outer_none = TraceGap {
        from_seq: 1,
        to_seq: 10,
        reason: TraceGapReason::FramesEvicted,
        dropped_entries: Some(5),
        evicted_bytes: Some(500),
        recorded_at: None,
    };
    let folded_fallback = super::normalize_gaps(vec![outer_none, inner]);
    assert_eq!(folded_fallback.len(), 1, "{folded_fallback:?}");
    assert_eq!(
        folded_fallback[0].recorded_at.as_deref(),
        Some("2026-01-01T00:00:01Z"),
        "contained-range fold must fill recorded_at when outer is None: {folded_fallback:?}"
    );
}

/// Registered `run-trace` archive roundtrip: building an archive from a real
/// masked `RunTrace` and reading it back via `read_archive_timeline` and
/// `read_archive_step_artifact` returns the exact same steps, handles,
/// decoded artifact bytes, gaps, pagination, kind filtering, and masking as
/// direct Run-folder reads.
///
/// Covers: `format:run-trace`
#[test]
fn archive_roundtrip_matches_direct_timeline_steps_handles_artifacts_and_gaps() {
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::run_trace::{
        NoTraceMark, TimelineKind, TraceGap, TraceGapReason, TraceMaskingStatus,
    };

    let env = TestEnv::new();
    let canary = "gf-secret-trace-canary-value-987654";
    let mask = Masks::new().for_run(Redaction::On);
    mask.join(
        "api_token",
        &SecretString::from(canary.to_owned()),
        Reach::Value,
    );

    let frame_bytes = b"\xff\xd8\xff\xe0synthetic-jpeg-frame-bytes".to_vec();
    let dom_bytes = format!(r#"{{"title":"Dashboard","token":"{canary}"}}"#).into_bytes();

    let snapshot_metas = goodfetch_test_support::runtime().block_on(async {
        let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
        let trace = RunTrace::new(
            Arc::clone(&owner),
            env.folder(),
            mask.clone(),
            CountedWork::default(),
            true,
        );
        trace
            .timeline_append(super::TimelineRecord {
                seq: 0,
                kind: TimelineKind::Action,
                timestamp: "2026-01-05T09:00:01Z".to_owned(),
                page_id: Some("page-1".to_owned()),
                name: Some("page.goto".to_owned()),
                url: Some(format!("https://example.test/app?k={canary}")),
                duration_ms: Some(42),
                outcome: Some("ok".to_owned()),
                status: None,
                method: None,
                level: None,
                message: None,
                frame: Some(super::StoredArtifact::from_bytes(
                    "image/jpeg",
                    &frame_bytes,
                )),
                dom_snapshot: Some(super::StoredArtifact::from_bytes(
                    "application/json",
                    &dom_bytes,
                )),
                network: None,
            })
            .await
            .unwrap();
        trace
            .timeline_append(super::TimelineRecord {
                seq: 0,
                kind: TimelineKind::Effect,
                timestamp: "2026-01-05T09:00:02Z".to_owned(),
                page_id: Some("page-1".to_owned()),
                name: Some("submit_order".to_owned()),
                url: Some("https://example.test/submit".to_owned()),
                duration_ms: Some(15),
                outcome: Some("committed".to_owned()),
                status: None,
                method: None,
                level: None,
                message: None,
                frame: None,
                dom_snapshot: None,
                network: None,
            })
            .await
            .unwrap();
        trace
            .timeline_append(super::TimelineRecord {
                seq: 0,
                kind: TimelineKind::Frame,
                timestamp: "2026-01-05T09:00:03Z".to_owned(),
                page_id: Some("page-1".to_owned()),
                name: Some("periodic_frame".to_owned()),
                url: None,
                duration_ms: None,
                outcome: None,
                status: None,
                method: None,
                level: None,
                message: None,
                frame: Some(super::StoredArtifact::from_bytes(
                    "image/jpeg",
                    &frame_bytes,
                )),
                dom_snapshot: None,
                network: None,
            })
            .await
            .unwrap();
        trace
            .timeline_append(super::TimelineRecord {
                seq: 0,
                kind: TimelineKind::Network,
                timestamp: "2026-01-05T09:00:04Z".to_owned(),
                page_id: Some("page-1".to_owned()),
                name: Some("response".to_owned()),
                url: Some("https://example.test/api".to_owned()),
                duration_ms: Some(8),
                outcome: Some("ok".to_owned()),
                status: Some(200),
                method: Some("GET".to_owned()),
                level: None,
                message: None,
                frame: None,
                dom_snapshot: None,
                network: Some(super::NetworkTraceDetail {
                    resource_type: Some("fetch".to_owned()),
                    mime_type: Some("application/json".to_owned()),
                    body_size: Some(64),
                    tier: Some("browser".to_owned()),
                    request_headers: vec![("authorization".to_owned(), format!("Bearer {canary}"))],
                    response_headers: vec![(
                        "content-type".to_owned(),
                        "application/json".to_owned(),
                    )],
                }),
            })
            .await
            .unwrap();
        trace
            .timeline_append(super::TimelineRecord {
                seq: 0,
                kind: TimelineKind::Console,
                timestamp: "2026-01-05T09:00:05Z".to_owned(),
                page_id: Some("page-1".to_owned()),
                name: None,
                url: None,
                duration_ms: None,
                outcome: None,
                status: None,
                method: None,
                level: Some("warn".to_owned()),
                message: Some(format!("header leaked {canary}")),
                frame: None,
                dom_snapshot: None,
                network: None,
            })
            .await
            .unwrap();
        RequestLog::new(&trace)
            .record(
                &PAGE_REQUEST_FAILED,
                &json!({
                    "page_id": "page-1",
                    "url": format!("https://blocked.test/exfil?t={canary}"),
                    "method": "POST",
                    "failure": { "error": { "code": "egress_refused" } }
                }),
            )
            .await
            .unwrap();
        let metas = trace.flush_segments_snapshot().await.unwrap();
        owner.stop().await;
        metas
    });

    let gaps = vec![TraceGap {
        from_seq: 10,
        to_seq: 12,
        reason: TraceGapReason::FramesEvicted,
        dropped_entries: Some(3),
        evicted_bytes: Some(4096),
        recorded_at: Some("2026-01-05T09:00:06Z".to_owned()),
    }];
    let no_trace: Option<NoTraceMark> = None;

    let mut disk_files = Vec::new();
    super::archive::collect_trace_files(
        &env.folder().join("trace"),
        &env.folder().join("trace"),
        &mut disk_files,
    )
    .unwrap();
    let mut members: Vec<(String, Vec<u8>)> = disk_files
        .into_iter()
        .map(|(rel, path)| (rel, std::fs::read(path).unwrap()))
        .collect();
    if let Some(har) = super::har::build_har(env.folder()).unwrap() {
        members.push(("trace.har".to_owned(), har));
    }

    let (zip_bytes, manifest) = super::build_trace_archive(super::ArchiveBuildInput {
        run_id: RunId::parse("run-roundtrip").unwrap(),
        ended: true,
        plan_only: false,
        masking_status: TraceMaskingStatus::CaptureMasked,
        redaction_enabled: true,
        gaps: gaps.clone(),
        no_trace: no_trace.clone(),
        members,
    })
    .unwrap();

    assert_eq!(
        manifest.format_version,
        goodfetch_protocol::run_trace::RUN_TRACE_FORMAT_VERSION
    );
    assert_eq!(manifest.segments.len(), 1);
    assert_eq!(manifest.har_file.as_deref(), Some("trace.har"));
    assert_eq!(manifest.requests_file.as_deref(), Some("requests.jsonl"));
    assert!(
        !zip_bytes
            .windows(canary.len())
            .any(|w| w == canary.as_bytes()),
        "raw canary must never appear in archive bytes"
    );

    // Direct vs archive full Timeline equivalence.
    let direct_full = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &snapshot_metas,
        indexed_gaps: &gaps,
        no_trace: no_trace.clone(),
        run_ended: true,
        after: None,
        limit: Some(50),
        kinds: None,
    })
    .unwrap();
    let archive_full = super::read_archive_timeline(
        &zip_bytes,
        super::ArchiveTimelineRead {
            after: None,
            limit: Some(50),
            kinds: None,
        },
    )
    .unwrap();
    assert_eq!(archive_full, direct_full);
    assert_eq!(archive_full.steps.len(), 6);

    // Paging and kind filtering equivalence.
    let direct_page = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &snapshot_metas,
        indexed_gaps: &gaps,
        no_trace,
        run_ended: true,
        after: Some(direct_full.steps[1].step_id),
        limit: Some(2),
        kinds: Some(&[TimelineKind::Network, TimelineKind::Console]),
    })
    .unwrap();
    let archive_page = super::read_archive_timeline(
        &zip_bytes,
        super::ArchiveTimelineRead {
            after: Some(direct_full.steps[1].step_id),
            limit: Some(2),
            kinds: Some(&[TimelineKind::Network, TimelineKind::Console]),
        },
    )
    .unwrap();
    assert_eq!(archive_page, direct_page);

    // Every frame and DOM snapshot handle resolves to identical bytes and carries no canary.
    for step in &direct_full.steps {
        for handle in [step.frame.as_ref(), step.dom_snapshot.as_ref()]
            .into_iter()
            .flatten()
        {
            let direct_art =
                super::read_step_artifact(env.folder(), &handle.handle_id, &handle.digest)
                    .unwrap()
                    .expect("direct artifact must resolve");
            let archive_art =
                super::read_archive_step_artifact(&zip_bytes, &handle.handle_id, &handle.digest)
                    .unwrap()
                    .expect("archive artifact must resolve");
            assert_eq!(archive_art, direct_art);
            assert!(
                !archive_art
                    .1
                    .windows(canary.len())
                    .any(|w| w == canary.as_bytes()),
                "decoded artifact must not leak canary"
            );
        }
    }
}

/// Every refusal fixture generated by `xtask compat refusals` for `run-trace`
/// (`newer-major`, `newer-preview`, `older-preview`) must be refused with
/// `format_version_unsupported` BEFORE reading any steps or artifacts, even
/// when a newer manifest carries unknown future fields.
///
/// Covers: `format:run-trace`
#[test]
fn archive_refuses_every_generated_refusal_version_before_reading_steps() {
    use goodfetch_protocol::run::RunId;
    use std::io::Write as _;

    let refusals_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../goodfetch-protocol/generated/refusals/run-trace");
    let mut entries: Vec<_> = std::fs::read_dir(&refusals_dir)
        .expect("run-trace refusal fixtures must exist")
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect();
    entries.sort();
    assert!(
        entries.len() >= 3,
        "expected >= 3 generated refusal fixtures for run-trace, found {entries:?}"
    );

    let run_id = RunId::parse("run-refusal").unwrap();
    for path in entries {
        let case: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(case["format"], json!("run-trace"), "{case}");
        let found = case["found"].as_str().expect("refusal case has found");
        // Inject an unknown future field to prove version settling runs BEFORE full decode.
        let manifest_bytes = serde_json::to_vec(&json!({
            "format_version": found,
            "future_incompatible_field": { "v": 999 }
        }))
        .unwrap();

        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file(super::TRACE_MANIFEST_FILE, opts).unwrap();
            zip.write_all(&manifest_bytes).unwrap();
            zip.finish().unwrap();
        }
        let zip_bytes = buf.into_inner();

        let err = super::read_archive_timeline(&zip_bytes, super::ArchiveTimelineRead::default())
            .expect_err("refusal version archive must fail");
        assert!(
            matches!(err, super::TraceArchiveError::UnsupportedVersion { .. }),
            "{}: expected UnsupportedVersion, got {err:?}",
            path.display()
        );
        let call_err = err.to_call_error(&run_id, None);
        assert_eq!(call_err.code(), "format_version_unsupported");
        assert_eq!(
            call_err.details().and_then(|d| d.get("format")),
            Some(&json!("run-trace"))
        );

        let art_err =
            super::read_archive_step_artifact(&zip_bytes, "seg-000001:1:frame", "deadbeef")
                .expect_err("step artifact read on refusal version must fail");
        assert!(matches!(
            art_err,
            super::TraceArchiveError::UnsupportedVersion { .. }
        ));
    }
}

/// Tampered archive members, unlisted ZIP entries, unmasked manifests, and
/// missing or altered `trace_mask_map` rows must all fail closed.
///
/// Covers: `format:run-trace`
#[test]
fn archive_and_mask_map_verification_fail_closed_on_tampering_or_missing_mapping() {
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::run_trace::{TraceKeep, TraceMaskingStatus};
    use std::io::Write as _;

    let run_id = RunId::parse("run-tamper").unwrap();
    let sample =
        br#"{"seq":1,"kind":"action","timestamp":"2026-01-05T09:00:00Z","name":"click"}"#.to_vec();

    // 1. UnmaskedRaw manifest fails closed on read.
    let (unmasked_zip, _) = super::build_trace_archive(super::ArchiveBuildInput {
        run_id: run_id.clone(),
        ended: true,
        plan_only: false,
        masking_status: TraceMaskingStatus::UnmaskedRaw,
        redaction_enabled: false,
        gaps: Vec::new(),
        no_trace: None,
        members: vec![("segment-000001.jsonl".to_owned(), sample.clone())],
    })
    .unwrap();
    let err = super::read_archive_timeline(&unmasked_zip, super::ArchiveTimelineRead::default())
        .expect_err("unmasked archive must fail closed");
    assert!(matches!(
        err,
        super::TraceArchiveError::MaskingUnverified { .. }
    ));

    // 2. Tampered member byte inside ZIP fails closed.
    let (_, valid_manifest) = super::build_trace_archive(super::ArchiveBuildInput {
        run_id: run_id.clone(),
        ended: true,
        plan_only: false,
        masking_status: TraceMaskingStatus::CaptureMasked,
        redaction_enabled: true,
        gaps: Vec::new(),
        no_trace: None,
        members: vec![("segment-000001.jsonl".to_owned(), sample.clone())],
    })
    .unwrap();
    let mut tampered_buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut tampered_buf);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file(super::TRACE_MANIFEST_FILE, opts).unwrap();
        zip.write_all(&serde_json::to_vec(&valid_manifest).unwrap())
            .unwrap();
        zip.start_file("segment-000001.jsonl", opts).unwrap();
        let mut altered = sample.clone();
        altered[0] = b' ';
        zip.write_all(&altered).unwrap();
        zip.finish().unwrap();
    }
    let err = super::read_archive_timeline(
        &tampered_buf.into_inner(),
        super::ArchiveTimelineRead::default(),
    )
    .expect_err("tampered member must fail closed");
    assert!(matches!(err, super::TraceArchiveError::Malformed { .. }));

    // 3. Durable trace_mask_map verification on disk.
    let env = TestEnv::new();
    std::fs::create_dir_all(env.folder().join("trace")).unwrap();
    std::fs::write(env.folder().join("trace/segment-000001.jsonl"), &sample).unwrap();
    let entries = super::collect_mask_map_entries(env.folder(), true).unwrap();
    assert_eq!(entries.len(), 1);
    let digest = super::archive::mapping_digest_for_entries(&entries);
    let valid_meta = super::TraceMetaRecord {
        keep: TraceKeep::Always,
        no_trace: None,
        had_takeover: false,
        had_effect: false,
        retained: true,
        redaction_enabled: true,
        mask_map_digest: Some(digest),
    };

    // Intact state passes.
    super::verify_run_trace_masking(
        env.folder(),
        &super::RunTraceMaskingState {
            live_redaction: None,
            lifecycle_ended: true,
            meta: Some(valid_meta.clone()),
            mask_map: entries.clone(),
        },
    )
    .expect("intact mask map must pass");

    // Missing trace_mask_map fails closed.
    let missing_map_err = super::verify_run_trace_masking(
        env.folder(),
        &super::RunTraceMaskingState {
            live_redaction: None,
            lifecycle_ended: true,
            meta: Some(valid_meta.clone()),
            mask_map: Vec::new(),
        },
    )
    .expect_err("empty trace_mask_map must fail closed");
    assert!(matches!(
        missing_map_err,
        super::TraceArchiveError::MaskingUnverified { .. }
    ));

    // Missing trace_meta fails closed.
    let missing_meta_err = super::verify_run_trace_masking(
        env.folder(),
        &super::RunTraceMaskingState {
            live_redaction: None,
            lifecycle_ended: true,
            meta: None,
            mask_map: entries.clone(),
        },
    )
    .expect_err("missing trace_meta must fail closed");
    assert!(matches!(
        missing_meta_err,
        super::TraceArchiveError::MaskingUnverified { .. }
    ));

    // Unlisted extra file in trace/ fails closed.
    std::fs::write(env.folder().join("trace/unmapped.jsonl"), b"{}\n").unwrap();
    let extra_file_err = super::verify_run_trace_masking(
        env.folder(),
        &super::RunTraceMaskingState {
            live_redaction: None,
            lifecycle_ended: true,
            meta: Some(valid_meta),
            mask_map: entries,
        },
    )
    .expect_err("unmapped trace file must fail closed");
    assert!(matches!(
        extra_file_err,
        super::TraceArchiveError::MaskingUnverified { .. }
    ));
}
