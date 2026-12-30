//! The Run trace's writers through their interface: each line passes
//! through the Run's `Mask` as a kept output (spec #564), which a Run whose
//! `security.redaction` is off lifts.
//! Covers: story:4-56, story:4-76
#![expect(
    clippy::disallowed_methods,
    reason = "the test reads the Run trace's files back"
)]

use std::sync::Arc;

#[cfg(target_os = "linux")]
use goodfetch_protocol::home::RUN_TRACE_STOPPED;
use goodfetch_protocol::home::{
    RUN_TRACE_CDP_COMMANDS, RUN_TRACE_NOTIFICATIONS, RUN_TRACE_PROVENANCE, RUN_TRACE_REQUESTS,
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
    "{\"action\":\"filled\",\"masking_scope\":\"masked\",\"value\":\"%proxy.password%\"}\n"
)]
#[case::redaction_off(
    Redaction::Off,
    "{\"action\":\"filled\",\"masking_scope\":\"redaction_off\",\"value\":\"pa ss\\\"w/rd>?9~\"}\n"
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
                "{\"action\":\"step\",\"masking_scope\":\"masked\",\"step\":1}\n".to_owned(),
                "{\"action\":\"step\",\"masking_scope\":\"masked\",\"step\":1}\n{\"action\":\"step\",\"masking_scope\":\"masked\",\"step\":2}\n".to_owned(),
                "{\"action\":\"step\",\"masking_scope\":\"masked\",\"step\":1}\n{\"action\":\"step\",\"masking_scope\":\"masked\",\"step\":2}\n{\"action\":\"step\",\"masking_scope\":\"masked\",\"step\":3}\n"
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
    let on_stopped = super::OnTraceStopped::new(move |info| {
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
        frame_interval: std::time::Duration::from_secs(1),
        mask_typed_input: true,
        proven_scope: Some(super::TraceMaskingScope::Masked),
        persisted_mask_typed_input: true,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: Some(on_stopped),
        on_segment_closed: None,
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
        TraceKeep::WhenNeeded,
        None,
        Some(super::TraceMaskingScope::Masked),
        true,
    )
    .unwrap();
    let indexed = super::index::read_segments(&conn).unwrap();
    assert_eq!(indexed.len(), 1);
    assert!(indexed[0].closed);

    // Paged timeline read merges segments + requests.jsonl and masks secrets.
    let page1 = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &indexed,
        no_trace: None,
        required_scope: Some(super::TraceMaskingScope::Masked),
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
        no_trace: None,
        required_scope: Some(super::TraceMaskingScope::Masked),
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
    let (ct, decoded, digest) = super::read_step_artifact(
        env.folder(),
        &frame_handle.handle_id,
        &frame_handle.digest,
        Some(super::TraceMaskingScope::Masked),
    )
    .unwrap()
    .unwrap();
    assert_eq!(ct, "image/jpeg");
    assert_eq!(decoded, frame_bytes);
    assert_eq!(digest, frame.digest);
    assert!(
        super::read_step_artifact(
            env.folder(),
            &frame_handle.handle_id,
            "0000bad",
            Some(super::TraceMaskingScope::Masked),
        )
        .unwrap()
        .is_none()
    );

    let dom_handle = page1.steps[0].dom_snapshot.as_ref().unwrap();
    let (dom_ct, dom_decoded, _) = super::read_step_artifact(
        env.folder(),
        &dom_handle.handle_id,
        &dom_handle.digest,
        Some(super::TraceMaskingScope::Masked),
    )
    .unwrap()
    .unwrap();
    assert_eq!(dom_ct, "application/json");
    assert_eq!(dom_decoded, dom_bytes);

    // HAR 1.2 synthesis includes both completed network and failed requests.jsonl entries,
    // parses queryString, populates RFC 3339 timestamps, and skips transport_resend notes.
    let har_bytes = super::har::build_har(env.folder(), Some(super::TraceMaskingScope::Masked))
        .unwrap()
        .unwrap();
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
        frame_interval: std::time::Duration::from_secs(1),
        mask_typed_input: true,
        proven_scope: Some(super::TraceMaskingScope::Masked),
        persisted_mask_typed_input: true,
        initial_seq: 1,
        mirror: None,
        clock: crate::clock::Clock::system(),
        on_stopped: None,
        on_segment_closed: None,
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
        no_trace: trace.no_trace_mark(),
        required_scope: Some(super::TraceMaskingScope::Masked),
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
        no_trace: None,
        required_scope: Some(super::TraceMaskingScope::Masked),
        run_ended: true,
        after: None,
        limit: None,
        kinds: None,
    })
    .unwrap();
    let handle = timeline.steps[0].dom_snapshot.as_ref().unwrap();
    let (ct, bytes, _) = super::read_step_artifact(
        env.folder(),
        &handle.handle_id,
        &handle.digest,
        Some(super::TraceMaskingScope::Masked),
    )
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
            no_trace: None,
            required_scope: Some(super::TraceMaskingScope::Masked),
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
            no_trace: None,
            required_scope: Some(super::TraceMaskingScope::Masked),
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
        masking_scope: Some(super::TraceMaskingScope::Masked),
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
        no_trace: None,
        required_scope: Some(super::TraceMaskingScope::Masked),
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

    let (_, got1, _) = super::read_step_artifact(
        env.folder(),
        &h1.handle_id,
        &h1.digest,
        Some(super::TraceMaskingScope::Masked),
    )
    .unwrap()
    .expect("local artifact must resolve");
    let (_, got2, _) = super::read_step_artifact(
        env.folder(),
        &h2.handle_id,
        &h2.digest,
        Some(super::TraceMaskingScope::Masked),
    )
    .unwrap()
    .expect("mirrored artifact must resolve");
    assert_eq!(got1, local_bytes);
    assert_eq!(got2, mirrored_bytes);
}

/// Fail-closed capture-time masking proof (AC1, ADR 0031, ADR 0092): refuses
/// `read_timeline`, `read_step_artifact`, `build_har`, and
/// `verify_trace_files_masking` when persisted scope proof is missing, when a
/// segment record lacks `masking_scope`, or when a `redaction_off` record
/// appears in a Run requiring masked output.
#[test]
fn refuses_trace_outputs_when_capture_time_masking_scope_cannot_be_proven() {
    use goodfetch_protocol::run_trace::TimelineKind;

    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let trace_unmasked = trace(&owner, &env, Redaction::Off, &CountedWork::default());

    let frame = super::StoredArtifact::from_bytes("image/jpeg", b"\xff\xd8\xff\xd9");
    goodfetch_test_support::runtime().block_on(async {
        trace_unmasked
            .timeline_append(super::TimelineRecord {
                page_id: Some("p1".to_owned()),
                name: Some("network".to_owned()),
                url: Some("https://example.test/?p=pa%20ss%22w%2Frd%3E%3F9~".to_owned()),
                status: Some(200),
                method: Some("GET".to_owned()),
                frame: Some(frame.clone()),
                ..super::TimelineRecord::new(TimelineKind::Network)
            })
            .await
            .unwrap();
        let _ = trace_unmasked.flush_segments_snapshot().await.unwrap();
        owner.stop().await;
    });

    // 1. Missing required scope (`None`) refuses timeline, artifact, HAR, and copy verification.
    assert!(matches!(
        super::read_timeline(super::TimelineRead {
            run_folder: env.folder(),
            indexed_segments: &[],
            no_trace: None,
            required_scope: None,
            run_ended: true,
            after: None,
            limit: None,
            kinds: None,
        }),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));
    assert!(matches!(
        super::read_step_artifact(env.folder(), "seg-000001:1:frame", &frame.digest, None),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));
    assert!(matches!(
        super::har::build_har(env.folder(), None),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));
    assert!(matches!(
        super::verify_trace_files_masking(env.folder(), None, true),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));

    // 2. A `redaction_off` capture cannot be served under `Masked` requirement!
    assert!(matches!(
        super::read_timeline(super::TimelineRead {
            run_folder: env.folder(),
            indexed_segments: &[],
            no_trace: None,
            required_scope: Some(super::TraceMaskingScope::Masked),
            run_ended: true,
            after: None,
            limit: None,
            kinds: None,
        }),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));
    assert!(matches!(
        super::har::build_har(env.folder(), Some(super::TraceMaskingScope::Masked)),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));

    // 3. Under explicit `RedactionOff` requirement, the unmasked trace/HAR IS readable (AC5).
    let ok_timeline = super::read_timeline(super::TimelineRead {
        run_folder: env.folder(),
        indexed_segments: &[],
        no_trace: None,
        required_scope: Some(super::TraceMaskingScope::RedactionOff),
        run_ended: true,
        after: None,
        limit: None,
        kinds: None,
    })
    .unwrap();
    assert_eq!(ok_timeline.steps.len(), 1);
    let har = super::har::build_har(env.folder(), Some(super::TraceMaskingScope::RedactionOff))
        .unwrap()
        .unwrap();
    assert!(
        String::from_utf8(har)
            .unwrap()
            .contains("pa%20ss%22w%2Frd%3E%3F9~")
    );

    // 4. Tampering a segment line to strip `masking_scope` refuses even under `RedactionOff`.
    let seg_path = env.folder().join("trace/segment-000001.jsonl");
    let raw = std::fs::read_to_string(&seg_path).unwrap();
    let mut val: serde_json::Value = serde_json::from_str(raw.trim()).unwrap();
    val.as_object_mut().unwrap().remove("masking_scope");
    std::fs::write(
        &seg_path,
        format!("{}\n", serde_json::to_string(&val).unwrap()),
    )
    .unwrap();
    assert!(matches!(
        super::read_timeline(super::TimelineRead {
            run_folder: env.folder(),
            indexed_segments: &[],
            no_trace: None,
            required_scope: Some(super::TraceMaskingScope::RedactionOff),
            run_ended: true,
            after: None,
            limit: None,
            kinds: None,
        }),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));
}

#[test]
fn b5_verify_trace_files_refuses_rogue_files_trace_har_spoofed_stopped_and_unstamped_logs() {
    let env = TestEnv::new();
    let trace_dir = env.folder().join("trace");
    std::fs::create_dir_all(&trace_dir).unwrap();

    // 1. Rogue arbitrary file under trace/ fails closed.
    let rogue = trace_dir.join("leaked.txt");
    std::fs::write(&rogue, b"raw secret").unwrap();
    assert!(matches!(
        super::verify_trace_files_masking(
            env.folder(),
            Some(super::TraceMaskingScope::Masked),
            true
        ),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));
    std::fs::remove_file(&rogue).unwrap();

    // 2. Pre-existing unverified trace/trace.har on disk fails closed.
    let pre_har = trace_dir.join("trace.har");
    std::fs::write(&pre_har, br#"{"log":{"version":"1.2","entries":[]}}"#).unwrap();
    assert!(matches!(
        super::verify_trace_files_masking(
            env.folder(),
            Some(super::TraceMaskingScope::Masked),
            true
        ),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));
    std::fs::remove_file(&pre_har).unwrap();

    // 3. Spoofed `event: "run_trace.stopped"` line carrying raw data or missing `masking_scope` fails closed.
    let req_path = trace_dir.join("requests.jsonl");
    std::fs::write(
        &req_path,
        "{\"event\":\"run_trace.stopped\",\"mark\":\"no_trace\",\"reason\":\"write_failed\",\"folder\":\"x\",\"stopped_at\":\"2026-01-01T00:00:00Z\",\"secret\":\"LEAK\"}\n",
    )
    .unwrap();
    assert!(matches!(
        super::verify_trace_files_masking(
            env.folder(),
            Some(super::TraceMaskingScope::Masked),
            true
        ),
        Err(super::TraceReadError::MaskingUnproven(_))
    ));
    // Valid stamped stop marker with canonical keys passes.
    std::fs::write(
        &req_path,
        "{\"event\":\"run_trace.stopped\",\"mark\":\"no_trace\",\"reason\":\"write_failed\",\"folder\":\"x\",\"stopped_at\":\"2026-01-01T00:00:00Z\",\"masking_scope\":\"masked\"}\n",
    )
    .unwrap();
    super::verify_trace_files_masking(env.folder(), Some(super::TraceMaskingScope::Masked), true)
        .unwrap();
    std::fs::remove_file(&req_path).unwrap();

    // 4. Unstamped line in any masked trace log fails closed.
    let assert_unstamped_rejected = |file: &str| {
        let p = trace_dir.join(file);
        std::fs::write(&p, "{\"raw\":\"unverified\"}\n").unwrap();
        assert!(
            matches!(
                super::verify_trace_files_masking(
                    env.folder(),
                    Some(super::TraceMaskingScope::Masked),
                    true
                ),
                Err(super::TraceReadError::MaskingUnproven(_))
            ),
            "unstamped {file} must fail closed"
        );
        std::fs::remove_file(&p).unwrap();
    };
    assert_unstamped_rejected("provenance.jsonl");
    assert_unstamped_rejected("pauses.jsonl");
    assert_unstamped_rejected("settings.jsonl");
    assert_unstamped_rejected("plugin-calls.jsonl");
    assert_unstamped_rejected("plugin-streams.jsonl");
    assert_unstamped_rejected("notifications.jsonl");
}

#[test]
fn b5_append_mirrored_rejects_unstamped_or_scope_mismatched_lines() {
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let masked_trace = trace(&owner, &env, Redaction::On, &CountedWork::default());

    goodfetch_test_support::runtime().block_on(async {
        // Unstamped segment record rejected.
        let unstamped = br#"{"seq":1,"kind":"action","timestamp":"2026-01-01T00:00:00Z"}"#.to_vec();
        assert!(
            masked_trace
                .append_mirrored(goodfetch_protocol::home::RUN_TRACE_SEGMENT_PREFIX, unstamped)
                .await
                .is_err()
        );
        // `redaction_off` segment record rejected when host Run requires `masked`.
        let downgraded = br#"{"seq":1,"kind":"action","timestamp":"2026-01-01T00:00:00Z","masking_scope":"redaction_off"}"#.to_vec();
        assert!(
            masked_trace
                .append_mirrored(goodfetch_protocol::home::RUN_TRACE_SEGMENT_PREFIX, downgraded)
                .await
                .is_err()
        );
        // Matching `masked` record accepted.
        let valid = br#"{"seq":1,"kind":"action","timestamp":"2026-01-01T00:00:00Z","masking_scope":"masked"}"#.to_vec();
        masked_trace
            .append_mirrored(goodfetch_protocol::home::RUN_TRACE_SEGMENT_PREFIX, valid)
            .await
            .unwrap();
        // Unstamped mirrored request log line rejected.
        let bad_req = br#"{"event":"page.request_failed","data":{}}"#.to_vec();
        assert!(
            masked_trace
                .append_mirrored(RUN_TRACE_REQUESTS, bad_req)
                .await
                .is_err()
        );
        owner.stop().await;
    });
}

#[test]
fn b5_persisted_scope_cross_checks_mask_typed_input_and_never_upgrades_redaction_off_on_resume() {
    use goodfetch_protocol::run_trace::TraceKeep;

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute("CREATE TABLE run (weakened TEXT NOT NULL) STRICT", [])
        .unwrap();
    for stmt in super::TABLES.statements {
        conn.execute(stmt, []).unwrap();
    }
    conn.execute("INSERT INTO run (weakened) VALUES ('[]')", [])
        .unwrap();

    // Tampered `mask_typed_input = 0` without `trace.mask_typed_input` in `run.weakened` fails closed!
    super::index::write_run_start_meta(
        &conn,
        TraceKeep::Always,
        super::TraceMaskingScope::Masked,
        false,
    )
    .unwrap();
    assert_eq!(
        super::index::read_verified_scope(&conn).unwrap(),
        None,
        "mask_typed_input=0 without run.weakened entry must fail closed"
    );

    // Once `run.weakened` records `trace.mask_typed_input = false`, verified scope succeeds.
    conn.execute(
        r#"UPDATE run SET weakened = '[{"key":"trace.mask_typed_input","value":false,"layer":"run"}]'"#,
        [],
    )
    .unwrap();
    assert_eq!(
        super::index::read_verified_scope(&conn).unwrap(),
        Some(super::TraceMaskingScope::Masked)
    );

    // Resume reconciliation: starting `redaction_off` and resuming with `masked` MUST NOT upgrade!
    conn.execute(
        r#"UPDATE run SET weakened = '[{"key":"security.redaction","value":false,"layer":"run"}]'"#,
        [],
    )
    .unwrap();
    super::index::write_run_start_meta(
        &conn,
        TraceKeep::Always,
        super::TraceMaskingScope::RedactionOff,
        true,
    )
    .unwrap();
    let reconciled = super::index::reconcile_resume_meta(
        &conn,
        TraceKeep::Always,
        super::TraceMaskingScope::Masked,
        true,
    )
    .unwrap();
    assert_eq!(
        reconciled,
        Some((super::TraceMaskingScope::RedactionOff, true)),
        "resume must never silently upgrade redaction_off -> masked"
    );
    let meta = super::index::read_meta(&conn).unwrap().unwrap();
    assert_eq!(
        meta.masking_scope,
        Some(super::TraceMaskingScope::RedactionOff)
    );

    // Starting `masked` and resuming with `redaction_off` immediately downgrades `trace_meta`.
    super::index::write_run_start_meta(
        &conn,
        TraceKeep::Always,
        super::TraceMaskingScope::Masked,
        true,
    )
    .unwrap();
    let downgraded = super::index::reconcile_resume_meta(
        &conn,
        TraceKeep::Always,
        super::TraceMaskingScope::RedactionOff,
        false,
    )
    .unwrap();
    assert_eq!(
        downgraded,
        Some((super::TraceMaskingScope::RedactionOff, false))
    );
    let meta2 = super::index::read_meta(&conn).unwrap().unwrap();
    assert_eq!(
        meta2.masking_scope,
        Some(super::TraceMaskingScope::RedactionOff)
    );
    assert_eq!(meta2.mask_typed_input, Some(false));
}

#[test]
fn short_literal_password_never_mutates_structural_metadata_or_skips_dom_masking() {
    use data_encoding::BASE64;
    use goodfetch_protocol::run_trace::TimelineKind;

    const SHORT_PASSWORDS: &[&str] = &["json", "app", "jpeg", "2026"];
    let env = TestEnv::new();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let masks = Masks::new();
    let run_mask = masks.for_run(Redaction::On);
    for &short_pw in SHORT_PASSWORDS {
        run_mask.join(
            "password",
            &SecretString::from(short_pw),
            Reach::PasswordInput,
        );
    }
    run_mask.join(
        "api_secret",
        &SecretString::from("top-secret-999"),
        Reach::Value,
    );
    let trace = RunTrace::new(
        Arc::clone(&owner),
        env.folder(),
        run_mask,
        CountedWork::default(),
        true,
    );

    let dom_json = serde_json::to_vec(&json!({
        "documents": [{
            "documentURL": 0,
            "title": 1,
            "baseURL": 0,
            "contentLanguage": 2,
            "encodingName": 2,
            "publicId": 2,
            "systemId": 2,
            "frameId": 2,
            "nodes": {
                "parentIndex": [-1, 0, 0],
                "nodeName": [3, 4, 4],
                "nodeValue": [2, 2, 2],
                "attributes": [
                    [],
                    [5, 6, 7, 8],
                    [5, 9, 7, 10]
                ],
                "inputValue": { "index": [1, 2], "value": [8, 10] }
            },
            "layout": {
                "nodeIndex": [1, 2],
                "styles": [[], []],
                "bounds": [[0, 0, 100, 20], [0, 30, 100, 20]],
                "text": [8, 10],
                "stackingContexts": { "index": [] }
            },
            "textBoxes": { "layoutIndex": [], "bounds": [], "start": [], "length": [] }
        }],
        "strings": [
            "https://example.test/login",
            "Sign in",
            "",
            "BODY",
            "INPUT",
            "type",
            "password",
            "value",
            "other-pw-888",
            "text",
            "top-secret-999"
        ]
    }))
    .unwrap();

    let mut record = super::TimelineRecord::new(TimelineKind::Action);
    record.timestamp = "2026-12-30T12:00:00Z".to_owned();
    record.page_id = Some("p1".to_owned());
    record.name = Some("locator.fill".to_owned());
    record.frame = Some(super::StoredArtifact::from_bytes(
        "image/jpeg",
        b"\xff\xd8\xff\xd9",
    ));
    record.dom_snapshot = Some(super::StoredArtifact::from_bytes(
        "application/json",
        &dom_json,
    ));

    goodfetch_test_support::runtime().block_on(async {
        trace.timeline_append(record).await.unwrap();
        let _ = trace.flush_segments_snapshot().await.unwrap();
        owner.stop().await;
    });

    let seg_raw = std::fs::read_to_string(env.folder().join("trace/segment-000001.jsonl")).unwrap();
    let line: serde_json::Value = serde_json::from_str(seg_raw.trim()).unwrap();
    assert_eq!(
        line["timestamp"],
        json!("2026-12-30T12:00:00Z"),
        "short literal password must never corrupt record.timestamp: {line}"
    );
    assert_eq!(
        line["frame"]["content_type"],
        json!("image/jpeg"),
        "short literal password must never corrupt frame.content_type: {line}"
    );
    assert_eq!(
        line["dom_snapshot"]["content_type"],
        json!("application/json"),
        "short literal password must never corrupt dom_snapshot.content_type: {line}"
    );
    let dom_b64 = line["dom_snapshot"]["data_base64"].as_str().unwrap();
    let decoded_dom = String::from_utf8(BASE64.decode(dom_b64.as_bytes()).unwrap()).unwrap();
    assert!(
        !decoded_dom.contains("top-secret-999"),
        "Secret value leaked in DOM snapshot: {decoded_dom}"
    );
    assert!(
        !decoded_dom.contains("other-pw-888"),
        "password input value leaked in DOM snapshot: {decoded_dom}"
    );
    assert!(decoded_dom.contains("%api_secret%"), "{decoded_dom}");
    assert!(decoded_dom.contains("%password%"), "{decoded_dom}");
}

#[test]
fn reconcile_resume_meta_rejects_and_clears_tampered_scope_against_pre_resume_weakened() {
    use goodfetch_protocol::run_trace::TraceKeep;

    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute("CREATE TABLE run (weakened TEXT NOT NULL) STRICT", [])
        .unwrap();
    for stmt in super::TABLES.statements {
        conn.execute(stmt, []).unwrap();
    }
    conn.execute("INSERT INTO run (weakened) VALUES ('[]')", [])
        .unwrap();

    // 1. Tampered `masking_scope = 'redaction_off'` without pre-resume
    //    `security.redaction = false` in `run.weakened` must return `None`
    //    AND clear `masking_scope` / `mask_typed_input` to NULL on disk.
    super::index::write_run_start_meta(
        &conn,
        TraceKeep::Always,
        super::TraceMaskingScope::RedactionOff,
        true,
    )
    .unwrap();
    assert_eq!(
        super::index::reconcile_resume_meta(
            &conn,
            TraceKeep::Always,
            super::TraceMaskingScope::RedactionOff,
            true,
        )
        .unwrap(),
        None,
        "tampered redaction_off without pre-resume run.weakened must fail closed"
    );
    let cleared = super::index::read_meta(&conn).unwrap().unwrap();
    assert_eq!(cleared.masking_scope, None);
    assert_eq!(cleared.mask_typed_input, None);

    // 2. Tampered `mask_typed_input = 0` without pre-resume
    //    `trace.mask_typed_input = false` in `run.weakened` must ALSO
    //    return `None` and clear both columns to NULL.
    super::index::write_run_start_meta(
        &conn,
        TraceKeep::Always,
        super::TraceMaskingScope::Masked,
        false,
    )
    .unwrap();
    assert_eq!(
        super::index::reconcile_resume_meta(
            &conn,
            TraceKeep::Always,
            super::TraceMaskingScope::Masked,
            false,
        )
        .unwrap(),
        None,
        "tampered mask_typed_input=0 without pre-resume run.weakened must fail closed"
    );
    let cleared2 = super::index::read_meta(&conn).unwrap().unwrap();
    assert_eq!(cleared2.masking_scope, None);
    assert_eq!(cleared2.mask_typed_input, None);

    // 3. Legacy `trace_meta` schema without scope columns returns `Ok(None)` cleanly.
    let legacy = rusqlite::Connection::open_in_memory().unwrap();
    legacy
        .execute("CREATE TABLE run (weakened TEXT NOT NULL) STRICT", [])
        .unwrap();
    legacy
        .execute(
            "CREATE TABLE trace_meta (
                 id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
                 trace_keep TEXT NOT NULL,
                 no_trace_mark TEXT,
                 no_trace_reason TEXT,
                 no_trace_folder TEXT,
                 no_trace_stopped_at TEXT
             ) STRICT",
            [],
        )
        .unwrap();
    legacy
        .execute("INSERT INTO run (weakened) VALUES ('[]')", [])
        .unwrap();
    legacy
        .execute(
            "INSERT INTO trace_meta (id, trace_keep) VALUES (1, 'always')",
            [],
        )
        .unwrap();
    assert_eq!(
        super::index::reconcile_resume_meta(
            &legacy,
            TraceKeep::Always,
            super::TraceMaskingScope::Masked,
            true,
        )
        .unwrap(),
        None
    );
}
