//! Lost diagnostic trace isolation and reporting (#4902; ADRs 0031 and 0122):
//! - Critical trace-only and temporary storage stop only diagnostic trace output,
//!   never stopping the Run or emitting `run_stopped_by_storage`.
//! - A failed diagnostic write with healthy essential storage stops diagnostic
//!   trace output (`reason: "write_failed"`), shows `no_trace` in live
//!   `run.report` snapshots and final reports (including after a new-process
//!   resume), and lets essential Run work continue.
//! - Low-space shedding skips periodic Checkpoints on the affected filesystem
//!   while explicit Checkpoints to an unrelated healthy destination succeed.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
#[cfg(target_os = "linux")]
use goodfetch_protocol::home::{RUN_TRACE_REQUESTS, RUN_TRACE_STOPPED};
use goodfetch_protocol::page::events::PAGE_REQUEST_FAILED;
use goodfetch_protocol::run::{RunId, RunKind, Tags};
use goodfetch_test_support::TestEnv;
use serde_json::{Map, Value, json};

use super::super::disk_view::DiskView;
use super::super::run::{call, run_folder};
use super::super::{attached_on, engine_with, hello};
#[cfg(target_os = "linux")]
use super::super::{attached_with, dependencies};
use super::{LEVELS, MB, configure, opened, samples, viewed};
#[cfg(target_os = "linux")]
use crate::Dependencies;
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::response_recording::SanitizedExchange;
use crate::run_trace::WarcOutputConfig;
use crate::runs::{Driving, EndedBy, Start};
use crate::settings::Opening;
#[cfg(target_os = "linux")]
use crate::tasks::BlockingPolicy;

const TRY_TRACE: Operation = Operation {
    name: "test.try_trace",
    description: "Writes request and/or provenance trace entries and reports trace status.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: false,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
};

const REPORT_SNAPSHOT: Operation = Operation {
    name: "test.report_snapshot",
    description: "Reads a live Run's report snapshot via Runs::report_snapshot.",
    ..TRY_TRACE
};

const WRITE_WARC: Operation = Operation {
    name: "test.write_warc",
    description: "Configures and appends one WARC record through the live Run's RunTrace actor.",
    ..TRY_TRACE
};

const START_FOXHOUND: Operation = Operation {
    name: "test.start_foxhound",
    description: "Starts a Foxhound Run with resolved Foxhound settings (e.g. provenance.log).",
    ..TRY_TRACE
};

fn try_trace_ops() -> Contribution {
    Contribution::new("test-storage-trace-loss")
        .with_driver(
            RunKind::Collie,
            Arc::new(|_, _, _| Box::pin(async {})),
            Driving {
                provenance_log: Some(
                    crate::settings::setting("provenance.log")
                        .expect("invariant: provenance.log setting is registered"),
                ),
                ..Driving::default()
            },
        )
        .with_handler(Handler::new(
            &TRY_TRACE,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let step = params["step"].as_i64().unwrap();
                let write_request = params
                    .get("request")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let write_provenance = params
                    .get("provenance")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let run = context.runs().live(run_id).await.unwrap();
                let request_err = if write_request {
                    crate::run_trace::RequestLog::new(&run.trace)
                        .record(&PAGE_REQUEST_FAILED, &json!({ "step": step }))
                        .await
                        .is_err()
                } else {
                    false
                };
                let provenance_err = if write_provenance {
                    run.trace
                        .provenance(json!({ "action": "step", "step": step }))
                        .await
                        .is_err()
                } else {
                    false
                };
                Ok::<Value, CallError>(json!({
                    "request_err": request_err,
                    "provenance_err": provenance_err,
                    "stopped": run.trace.is_stopped(),
                    "logs_provenance": run.trace.logs_provenance(),
                }))
            },
        ))
        .with_handler(Handler::new(
            &REPORT_SNAPSHOT,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let report = context.runs().report_snapshot(run_id).await.unwrap();
                Ok::<Value, CallError>(serde_json::to_value(report).unwrap())
            },
        ))
        .with_handler(Handler::new(
            &WRITE_WARC,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let folder = PathBuf::from(params["folder"].as_str().unwrap());
                let run = context.runs().live(run_id.clone()).await.unwrap();
                run.trace
                    .warc_configure(WarcOutputConfig {
                        folder,
                        run_id,
                        software: "Goodfetch test".to_owned(),
                        gzip: true,
                        max_file_size: 1 << 20,
                        now: std::time::SystemTime::UNIX_EPOCH,
                        id_seed: 7,
                        committed: Vec::new(),
                    })
                    .await
                    .unwrap();
                let committed = run
                    .trace
                    .warc_append(vec![SanitizedExchange {
                        recorded_at: jiff::Timestamp::UNIX_EPOCH,
                        method: "GET".to_owned(),
                        url: "https://example.test/ok".to_owned(),
                        request_headers: Vec::new(),
                        request_body: Vec::new(),
                        status: 200,
                        response_headers: Vec::new(),
                        response_body: b"ok".to_vec(),
                        truncated: false,
                    }])
                    .await
                    .unwrap();
                Ok::<Value, CallError>(json!({
                    "files": committed.len(),
                    "bytes": committed[0].committed_length,
                }))
            },
        ))
        .with_handler(Handler::new(
            &START_FOXHOUND,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let settings = params["settings"].as_object().cloned().unwrap_or_default();
                let (resolved, _) = context
                    .engine()
                    .settings()
                    .open(Opening {
                        run: Some(Product::Foxhound),
                        project: None,
                        recipe: None,
                        settings,
                        origin: None,
                        registered: Map::new(),
                        acting_for_model: false,
                        exposed: false,
                    })
                    .await
                    .unwrap();
                context
                    .runs()
                    .start(Start {
                        run_id: Some(run_id.clone()),
                        tags: Tags::default(),
                        kind: RunKind::Collie,
                        needs: Product::Foxhound,
                        inputs: BTreeMap::new(),
                        ended_by: EndedBy::Finish,
                        initialize: None,
                        policy_version: None,
                        weakened: Vec::new(),
                        binding: None,
                        clean_up_digest: None,
                        checkpoint_interval: None,
                        timeout: None,
                        settings: Some(resolved),
                        detached: false,
                    })
                    .await
                    .unwrap();
                Ok::<Value, CallError>(json!({ "run_id": run_id.to_string() }))
            },
        ))
}

/// Critical trace-only and temporary filesystems isolate from essential Run
/// storage: diagnostic tracing stops with `no_trace` (`storage_critical`),
/// `run.report` snapshot shows `no_trace` while running, `needs_you` keeps
/// `storage_level` separate from `run_stopped_by_storage`, and the Run finishes.
///
/// Covers: `row:RT-03`, `setting:storage.critical_free`
#[test]
fn critical_trace_only_and_temp_storage_isolate_from_essential_run_work() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);
    let temp_disk = view.mount(&std::env::temp_dir(), 100 * MB, 50 * MB);
    let folder = run_folder(&env, "isolated");
    let trace_dir = folder.join("trace");
    let trace_disk = view.mount(&trace_dir, 100 * MB, 50 * MB);
    let ctl = view.clone();

    let (progress, snapshot, needs, finished) = attached_on(
        &engine_with(Product::Collie, Some(try_trace_ops())).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "isolated" })).await;
            call(
                &mut client,
                2,
                "test.try_trace",
                json!({ "run_id": "isolated", "step": 1 }),
            )
            .await;

            ctl.set_free(trace_disk, MB / 2);
            ctl.set_free(temp_disk, MB / 2);
            samples().await;

            let progress = call(
                &mut client,
                3,
                "run.progress",
                json!({ "run_id": "isolated" }),
            )
            .await;
            let snapshot = call(
                &mut client,
                4,
                "test.report_snapshot",
                json!({ "run_id": "isolated" }),
            )
            .await;
            let needs = call(&mut client, 5, "needs_you.list", json!({})).await;
            let finished = call(
                &mut client,
                6,
                "run.finish",
                json!({ "run_id": "isolated" }),
            )
            .await;
            (progress, snapshot, needs, finished)
        },
    );

    let trace_str = trace_dir.display().to_string();
    let has_no_trace = |report: &Value, reason: &str| {
        report["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|w| {
                w["code"] == json!("no_trace")
                    && w["folder"] == json!(trace_str)
                    && w["details"]["reason"] == json!(reason)
            })
        })
    };
    assert_eq!(
        (
            &progress["result"]["lifecycle"],
            &progress["result"]["writer"],
            &progress["result"]["storage"]["level"],
        ),
        (&json!("running"), &json!("live"), &json!("critical")),
        "critical trace/temp must keep Run live while surfacing critical storage: {progress}"
    );
    assert_eq!(
        snapshot["result"]["lifecycle"],
        json!("running"),
        "{snapshot}"
    );
    assert!(
        has_no_trace(&snapshot["result"], "storage_critical"),
        "expected live report snapshot to surface no_trace: {snapshot}"
    );
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert!(
        has_no_trace(&finished["result"], "storage_critical"),
        "expected final report to carry no_trace: {finished}"
    );

    let items = needs["result"]["items"].as_array().unwrap();
    assert!(
        items
            .iter()
            .all(|item| item["kind"] != "run_stopped_by_storage"),
        "critical trace/temp storage must never infer run_stopped_by_storage: {needs}"
    );
    let critical_levels: Vec<&str> = items
        .iter()
        .filter(|item| item["kind"] == "storage_level" && item["details"]["level"] == "critical")
        .filter_map(|item| item["details"]["folder"].as_str())
        .collect();
    assert!(
        critical_levels.contains(&trace_str.as_str()),
        "expected critical storage_level item for trace folder: {needs}"
    );
    assert!(
        critical_levels.len() >= 2,
        "expected critical storage_level items for both trace and temp: {needs}"
    );
}

/// Failing a diagnostic write on a Run whose essential storage is healthy stops
/// only diagnostic tracing (`reason: "write_failed"`), works safely under
/// `BlockingPolicy::Threads` (dedicated `"run trace"` OS thread), keeps WARC
/// output on the same actor alive, shows `no_trace` in live progress/snapshot,
/// emits no `run_stopped_by_storage`, and retains `no_trace` across a
/// new-process resume.
///
/// Covers: `row:RT-03`, `operation:run.resume`
#[cfg(target_os = "linux")]
#[test]
fn failed_diagnostic_write_marks_no_trace_continues_and_persists_across_resume() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);
    let folder = run_folder(&env, "write-fail");
    let provenance_path = folder.join(RUN_TRACE_PROVENANCE);
    let symlink_target = provenance_path.clone();
    let warc_dir = env.folder().join("warc-live");
    let warc_str = warc_dir.display().to_string();

    let (write_reply, warc_reply, progress, snapshot, needs) = attached_with(
        &engine_with(Product::Collie, Some(try_trace_ops())).with_governor(view.system()),
        || Dependencies {
            blocking: BlockingPolicy::Threads,
            ..dependencies(&env)
        },
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "write-fail" }),
            )
            .await;
            // Write one healthy request entry so `requests.jsonl` is open and flushed.
            call(
                &mut client,
                2,
                "test.try_trace",
                json!({ "run_id": "write-fail", "step": 1, "request": true, "provenance": false }),
            )
            .await;

            // Point `provenance.jsonl` at `/dev/full` so the diagnostic write fails.
            std::os::unix::fs::symlink("/dev/full", &symlink_target).unwrap();
            let write_reply = call(
                &mut client,
                3,
                "test.try_trace",
                json!({ "run_id": "write-fail", "step": 2, "request": false, "provenance": true }),
            )
            .await;
            // Essential WARC output on the same `"run trace"` actor must stay alive.
            let warc_reply = call(
                &mut client,
                4,
                "test.write_warc",
                json!({ "run_id": "write-fail", "folder": warc_str }),
            )
            .await;
            let progress = call(
                &mut client,
                5,
                "run.progress",
                json!({ "run_id": "write-fail" }),
            )
            .await;
            let snapshot = call(
                &mut client,
                6,
                "test.report_snapshot",
                json!({ "run_id": "write-fail" }),
            )
            .await;
            let needs = call(&mut client, 7, "needs_you.list", json!({})).await;
            call(
                &mut client,
                8,
                "run.pause",
                json!({ "run_id": "write-fail" }),
            )
            .await;
            (write_reply, warc_reply, progress, snapshot, needs)
        },
    );

    assert_eq!(write_reply["result"]["provenance_err"], json!(true));
    assert_eq!(write_reply["result"]["stopped"], json!(true));
    assert_eq!(write_reply["result"]["logs_provenance"], json!(false));
    assert_eq!(warc_reply["result"]["files"], json!(1), "{warc_reply}");
    assert!(
        warc_reply["result"]["bytes"].as_u64().unwrap_or(0) > 0,
        "WARC write must succeed after diagnostic trace failure under BlockingPolicy::Threads: {warc_reply}"
    );
    assert_eq!(
        (
            &progress["result"]["lifecycle"],
            &progress["result"]["writer"],
        ),
        (&json!("running"), &json!("live")),
        "diagnostic write failure must keep Run running: {progress}"
    );

    let trace_str = folder.join("trace").display().to_string();
    let has_write_failed = |report: &Value| {
        report["warnings"].as_array().is_some_and(|warnings| {
            warnings.iter().any(|w| {
                w["code"] == json!("no_trace")
                    && w["folder"] == json!(trace_str)
                    && w["details"]["reason"] == json!("write_failed")
            })
        })
    };
    assert_eq!(
        snapshot["result"]["lifecycle"],
        json!("running"),
        "{snapshot}"
    );
    assert!(
        has_write_failed(&snapshot["result"]),
        "expected live report snapshot to surface write_failed no_trace: {snapshot}"
    );
    assert!(
        needs["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["kind"] != "run_stopped_by_storage"),
        "diagnostic write failure must not emit run_stopped_by_storage: {needs}"
    );

    let stopped_json: Value =
        serde_json::from_str(&std::fs::read_to_string(folder.join(RUN_TRACE_STOPPED)).unwrap())
            .unwrap();
    assert_eq!(stopped_json["mark"], json!("no_trace"));
    assert_eq!(stopped_json["reason"], json!("write_failed"));
    assert_eq!(stopped_json["files"][RUN_TRACE_REQUESTS], json!(1));
    assert!(stopped_json["files"].get(RUN_TRACE_PROVENANCE).is_none());

    // Remove `/dev/full`, resume in a fresh engine ("new process"), and finish:
    // the final report must STILL carry `no_trace` (never claim a complete trace).
    std::fs::remove_file(&provenance_path).unwrap();
    let finished = attached_on(
        &engine_with(Product::Collie, Some(try_trace_ops())).with_governor(view.system()),
        &env,
        |mut client| async move {
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.resume",
                json!({ "run_id": "write-fail" }),
            )
            .await;
            call(
                &mut client,
                2,
                "run.finish",
                json!({ "run_id": "write-fail" }),
            )
            .await
        },
    );

    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert!(
        has_write_failed(&finished["result"]),
        "resumed Run report must retain no_trace warning from earlier loss: {finished}"
    );
}

/// At `low` storage on the default Run filesystem, periodic Checkpoints onto
/// that filesystem are skipped, while an explicit Checkpoint onto a separate
/// healthy destination succeeds and keeps existing Run data intact.
///
/// Covers: `row:RT-03`, `setting:storage.low_free`, `operation:run.checkpoint`
#[test]
fn low_space_skips_periodic_checkpoint_while_healthy_destination_checkpoint_succeeds() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, MB * 3 / 2);
    let healthy_dir = env.folder().join("healthy-checkpoints");
    std::fs::create_dir_all(&healthy_dir).unwrap();
    view.mount(&healthy_dir, 100 * MB, 50 * MB);
    let healthy_file = healthy_dir.join("explicit.sqlite");
    let healthy_str = healthy_file.display().to_string();

    let (explicit, finished) = attached_on(&viewed(&view), &env, |mut client| async move {
        opened(&mut client).await;
        call(
            &mut client,
            1,
            "run.start",
            json!({ "run_id": "low-cp", "settings": { "checkpoint": { "interval": 2000 } } }),
        )
        .await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        let explicit = call(
            &mut client,
            2,
            "run.checkpoint",
            json!({ "run_id": "low-cp", "location": healthy_str }),
        )
        .await;
        let finished = call(&mut client, 3, "run.finish", json!({ "run_id": "low-cp" })).await;
        (explicit, finished)
    });

    assert!(
        !run_folder(&env, "low-cp")
            .join("checkpoint.sqlite")
            .exists(),
        "periodic checkpoint onto low filesystem must be skipped"
    );
    assert!(
        explicit.get("result").is_some() && healthy_file.exists(),
        "explicit checkpoint onto unrelated healthy destination must succeed: {explicit}"
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
}

/// With `provenance.log = false`, diagnostic provenance writes are skipped
/// cleanly (no file created, `logs_provenance == false`, no `no_trace`
/// warning), while `run.progress`, `needs_you.list`, and `run.report` stay
/// healthy (#4902 AC 3).
///
/// Covers: `row:RT-03`, `setting:provenance.log`
#[test]
fn disabled_diagnostics_skip_provenance_and_keep_run_healthy() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);
    let folder = run_folder(&env, "prov-off");

    let (trace_reply, progress, needs, finished) = attached_on(
        &engine_with(Product::Foxhound, Some(try_trace_ops())).with_governor(view.system()),
        &env,
        |mut client| async move {
            client.send(&[hello("foxhound", "0.1")]).await;
            client.next().await;
            call(
                &mut client,
                1,
                "test.start_foxhound",
                json!({ "run_id": "prov-off", "settings": { "provenance": { "log": false } } }),
            )
            .await;
            let trace_reply = call(
                &mut client,
                2,
                "test.try_trace",
                json!({ "run_id": "prov-off", "step": 1, "request": false, "provenance": true }),
            )
            .await;
            let progress = call(
                &mut client,
                3,
                "run.progress",
                json!({ "run_id": "prov-off" }),
            )
            .await;
            let needs = call(&mut client, 4, "needs_you.list", json!({})).await;
            let finished = call(
                &mut client,
                5,
                "run.finish",
                json!({ "run_id": "prov-off" }),
            )
            .await;
            (trace_reply, progress, needs, finished)
        },
    );

    assert_eq!(trace_reply["result"]["provenance_err"], json!(false));
    assert_eq!(trace_reply["result"]["stopped"], json!(false));
    assert_eq!(trace_reply["result"]["logs_provenance"], json!(false));
    assert!(!folder.join(RUN_TRACE_PROVENANCE).exists());
    assert_eq!(
        (
            &progress["result"]["lifecycle"],
            &progress["result"]["writer"],
        ),
        (&json!("running"), &json!("live")),
        "{progress}"
    );
    assert!(
        needs["result"]["items"].as_array().unwrap().is_empty(),
        "healthy Run with provenance.log=false must emit no NeedsYou items: {needs}"
    );
    assert_eq!(finished["result"]["lifecycle"], json!("finished"));
    assert!(
        finished["result"]["warnings"]
            .as_array()
            .is_none_or(|warnings| warnings.iter().all(|w| w["code"] != json!("no_trace"))),
        "disabled provenance.log must not emit no_trace: {finished}"
    );
}
