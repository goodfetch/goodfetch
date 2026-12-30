//! Run trace retention, size-cap, `DiskView` storage transitions, `plan.json`
//! independence, `run.discard` erasure, and ADR 0140 `E5` counted-work tests
//! over the engine's in-memory RPC interface (issue #1038; ADRs 0023, 0031,
//! 0122, 0140).

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_counted_work::Row;
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::home::RUN_TRACE_PLAN;
use goodfetch_protocol::run::{AxisReason, EndingError, RunId, RunReport, Verdict};
use goodfetch_protocol::run_trace::{TimelineKind, TraceGapReason};
use goodfetch_test_support::TestEnv;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use rstest::rstest;
use rusqlite::Connection;
use serde_json::{Value, json};
use zip::ZipArchive;

use super::disk_view::DiskView;
use super::run::{call, run_folder};
use super::storage::configure;
use super::{Client, attached_on, engine_with, hello};
use crate::audit::AuditLog;
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::engine::Engine;
use crate::home::Home;
use crate::metrics::{METER, Metrics};
use crate::run_trace::{StoredArtifact, TimelineRecord};
use crate::runs::{Ending, ReportPart};
use crate::tasks::{BlockingPolicy, TaskOwner};

const MB: u64 = 1_000_000;
const LEVELS: &str = "storage.low_free = 2000000\nstorage.critical_free = 1000000\n";

const TRACE_ACT: Operation = Operation {
    name: "test.trace_act",
    description: "Drives Timeline steps, plan.json, takeover marks, failures, and frame state on a live Run.",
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

struct VerdictShaper;

impl ReportPart for VerdictShaper {
    fn fill(&self, _: &Connection, report: &mut RunReport) -> rusqlite::Result<()> {
        if report.run_id.as_str().contains("rejected") {
            report.verdict = Verdict::Rejected;
            report.verdict_reasons.push(AxisReason {
                code: "success_check_failed".to_owned(),
                message: "Declared success check rejected the Run.".to_owned(),
                count: None,
                call_id: None,
            });
        } else if report.run_id.as_str().contains("needs-review") {
            report.needs_review(AxisReason {
                code: "manual_review".to_owned(),
                message: "Run requires person review.".to_owned(),
                count: None,
                call_id: None,
            });
        }
        Ok(())
    }
}

async fn trace_act(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = context.runs().live(run_id.clone()).await.unwrap();
    match params["op"].as_str().unwrap() {
        "step" => {
            let name = params["name"].as_str().unwrap_or("click").to_owned();
            let with_frame = params["frame"].as_bool().unwrap_or(true);
            let with_dom = params["dom"].as_bool().unwrap_or(true);
            let frame = with_frame.then(|| StoredArtifact::from_bytes("image/jpeg", b"\xff\xd8f"));
            let dom_snapshot = with_dom
                .then(|| StoredArtifact::from_bytes("application/json", br#"{"dom":true}"#));
            run.trace
                .timeline_append(TimelineRecord {
                    page_id: Some("p1".to_owned()),
                    name: Some(name),
                    frame,
                    dom_snapshot,
                    ..TimelineRecord::new(TimelineKind::Action)
                })
                .await
                .unwrap();
            run.trace
                .timeline_append(TimelineRecord {
                    page_id: Some("p1".to_owned()),
                    name: Some("network".to_owned()),
                    url: Some("https://example.test/api".to_owned()),
                    status: Some(200),
                    method: Some("GET".to_owned()),
                    ..TimelineRecord::new(TimelineKind::Network)
                })
                .await
                .unwrap();
        }
        "frame_only" => {
            run.trace
                .timeline_append(TimelineRecord {
                    page_id: Some("p1".to_owned()),
                    name: Some(params["name"].as_str().unwrap_or("tick").to_owned()),
                    frame: Some(StoredArtifact::from_bytes("image/jpeg", b"\xff\xd8tick")),
                    ..TimelineRecord::new(TimelineKind::Frame)
                })
                .await
                .unwrap();
        }
        "plan" => {
            run.trace
                .record_plan(&json!({ "plan": "trace-only", "steps": ["open", "submit"] }))
                .await
                .unwrap();
        }
        "takeover" => {
            run.trace.mark_takeover();
        }
        "fail" => {
            run.end
                .end(Ending::Failed(EndingError {
                    code: "handler_failed".to_owned(),
                    message: "simulated failure".to_owned(),
                    details: serde_json::Map::new(),
                }))
                .await;
            drop(run);
            let _ = context.runs().ended(run_id).await;
            return Ok(json!({ "failed": true }));
        }
        "status" => {
            return Ok(json!({
                "timeline_active": run.trace.is_timeline_active(),
                "frames_active": run.trace.is_frames_active(),
                "stopped": run.trace.is_stopped(),
            }));
        }
        other => panic!("unknown test.trace_act op: {other}"),
    }
    Ok(json!({
        "timeline_active": run.trace.is_timeline_active(),
        "frames_active": run.trace.is_frames_active(),
        "stopped": run.trace.is_stopped(),
    }))
}

fn retention_ops() -> Contribution {
    Contribution::new("test-trace-retention")
        .with_handler(Handler::new(&TRACE_ACT, trace_act))
        .with_report_part(Arc::new(VerdictShaper))
}

fn retention_engine() -> Engine {
    engine_with(Product::Collie, Some(retention_ops()))
}

async fn open_client(client: &mut Client) {
    client.send(&[hello("collie", "0.1")]).await;
    client.next().await;
}

fn segment_files_in(folder: &std::path::Path) -> Vec<String> {
    let trace_dir = folder.join("trace");
    let Ok(entries) = std::fs::read_dir(&trace_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| crate::run_trace::parse_segment_id(name).is_some())
        .collect()
}

fn zip_member_names(path: &str) -> Vec<String> {
    let bytes = std::fs::read(path).unwrap();
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut names = Vec::new();
    for i in 0..archive.len() {
        names.push(archive.by_index(i).unwrap().name().unwrap().into_owned());
    }
    names.sort();
    names
}

fn audit_entries_of(env: &TestEnv) -> Vec<(String, Option<String>, Value)> {
    AuditLog::of(
        &Home::new(env.home().to_owned()),
        None,
        Arc::new(TaskOwner::root(BlockingPolicy::Inline)),
    )
    .export()
    .unwrap()
    .into_iter()
    .map(|exported| {
        (
            exported.entry.kind,
            exported.entry.run_id.map(|id| id.as_str().to_owned()),
            exported.entry.details,
        )
    })
    .collect()
}

/// Retention matrix across Verdict, Lifecycle, takeover, Effect, `always`,
/// and `never` (ADR 0031, ADR 0023):
/// - `when_needed` prunes clean `finished` + `verified` runs while keeping
///   `trace/plan.json` intact and returning only `plan.json` from `run.trace`.
/// - `when_needed` retains `failed`, `rejected`, `needs_review`, takeover,
///   and Effect runs.
/// - `always` retains clean `verified` runs.
/// - `never` keeps no diagnostic trace even on `failed` + takeover + Effect,
///   marks `no_trace` (`reason: "never"`) on report and Timeline, records
///   `feature_switched_off` once in the Audit log and lists `trace.keep` in
///   `weakened`, while still preserving `trace/plan.json`.
#[rstest]
#[case::when_needed_verified(
    "when-verified",
    "when_needed",
    "verified",
    false,
    false,
    false,
    Some("not_needed")
)]
#[case::when_needed_failed("when-failed", "when_needed", "failed", false, false, true, None)]
#[case::when_needed_rejected("when-rejected", "when_needed", "rejected", false, false, true, None)]
#[case::when_needed_needs_review(
    "when-needs-review",
    "when_needed",
    "needs_review",
    false,
    false,
    true,
    None
)]
#[case::when_needed_takeover("when-takeover", "when_needed", "verified", true, false, true, None)]
#[case::when_needed_effect("when-effect", "when_needed", "verified", false, true, true, None)]
#[case::always_verified("always-verified", "always", "verified", false, false, true, None)]
#[case::never_failed_takeover_effect(
    "never-failed",
    "never",
    "failed",
    true,
    true,
    false,
    Some("never")
)]
fn retention_matrix_honours_verdict_takeover_effect_always_and_never(
    #[case] run_id: &str,
    #[case] keep: &str,
    #[case] outcome: &str,
    #[case] had_takeover: bool,
    #[case] had_effect: bool,
    #[case] expected_retained: bool,
    #[case] expected_no_trace_reason: Option<&str>,
) {
    let env = TestEnv::new();
    let id = run_id.to_owned();
    let keep_str = keep.to_owned();
    let fail_run = outcome == "failed";

    let (report, timeline, trace_reply) =
        attached_on(&retention_engine(), &env, |mut client| async move {
            open_client(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": id, "settings": { "trace": { "keep": keep_str } } }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.trace_act",
                json!({ "run_id": id, "op": "plan" }),
            )
            .await;
            call(
                &mut client,
                3,
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "click-1" }),
            )
            .await;
            if had_takeover {
                call(
                    &mut client,
                    4,
                    "test.trace_act",
                    json!({ "run_id": id, "op": "takeover" }),
                )
                .await;
            }
            if had_effect {
                let opened = call(
                    &mut client,
                    5,
                    "effect.open",
                    json!({ "run_id": id, "key": "eff-1" }),
                )
                .await;
                let entry = opened["result"]["entry"].as_str().unwrap().to_owned();
                call(
                    &mut client,
                    6,
                    "effect.close",
                    json!({
                        "run_id": id,
                        "entry": entry,
                        "outcome": { "ended": "returned", "output": 1 },
                    }),
                )
                .await;
            }
            if fail_run {
                call(
                    &mut client,
                    7,
                    "test.trace_act",
                    json!({ "run_id": id, "op": "fail" }),
                )
                .await;
            } else {
                call(&mut client, 7, "run.finish", json!({ "run_id": id })).await;
            }
            let report = call(&mut client, 8, "run.report", json!({ "run_id": id })).await;
            let timeline = call(&mut client, 9, "run.timeline", json!({ "run_id": id })).await;
            let trace_reply = call(&mut client, 10, "run.trace", json!({ "run_id": id })).await;
            (report, timeline, trace_reply)
        });

    let folder = run_folder(&env, run_id);
    // Required Plan-only evidence survives every policy (including `never` and pruned `when_needed`).
    assert!(
        folder.join(RUN_TRACE_PLAN).is_file(),
        "trace/plan.json must survive {keep}/{outcome}"
    );

    let segments = segment_files_in(&folder);
    let trace_loc = trace_reply["result"]["trace"]["location"]
        .as_str()
        .expect("plan.json ensures run.trace returns an archive");
    let members = zip_member_names(trace_loc);
    assert!(
        members.contains(&"plan.json".to_owned()),
        "plan.json must be in run.trace ZIP: {members:?}"
    );

    if expected_retained {
        assert!(!segments.is_empty(), "expected retained segments on disk");
        assert!(
            timeline["result"]["no_trace"].is_null(),
            "retained trace must have no_trace=null: {timeline}"
        );
        assert!(
            !timeline["result"]["steps"].as_array().unwrap().is_empty(),
            "retained trace must return steps: {timeline}"
        );
        assert!(
            members.iter().any(|m| m.starts_with("segment-")),
            "retained run.trace ZIP must include segment files: {members:?}"
        );
    } else {
        assert!(
            segments.is_empty(),
            "unretained/never Run must leave zero diagnostic segments on disk: {segments:?}"
        );
        assert_eq!(
            timeline["result"]["no_trace"]["mark"],
            json!("no_trace"),
            "{timeline}"
        );
        assert_eq!(
            timeline["result"]["no_trace"]["reason"],
            json!(expected_no_trace_reason.unwrap()),
            "{timeline}"
        );
        assert_eq!(timeline["result"]["steps"], json!([]), "{timeline}");
        // Plan-only archive must contain ONLY `plan.json` (no segments, no HAR).
        assert_eq!(members, vec!["plan.json".to_owned()]);
    }

    if keep == "never" {
        let warnings = report["result"]["warnings"].as_array().unwrap();
        assert!(
            warnings.iter().any(|w| {
                w["code"] == json!("no_trace") && w["details"]["reason"] == json!("never")
            }),
            "trace.keep=never must emit no_trace warning on report: {report}"
        );
        let weakened = report["result"]["weakened"].as_array().unwrap();
        assert!(
            weakened.iter().any(|w| w["key"] == json!("trace.keep")),
            "trace.keep=never must appear in report.weakened: {report}"
        );
        let audit = audit_entries_of(&env);
        let switched_off: Vec<_> = audit
            .iter()
            .filter(|(kind, rid, details)| {
                kind == "feature_switched_off"
                    && rid.as_deref() == Some(run_id)
                    && details["setting"] == json!("trace.keep")
                    && details["value"] == json!("never")
                    && details["default"] == json!("when_needed")
            })
            .collect();
        assert_eq!(
            switched_off.len(),
            1,
            "trace.keep=never must record one ADR 0023 feature_switched_off audit entry: {audit:?}"
        );
    }
}

/// Under `trace.keep: when_needed`, pausing a Run keeps its diagnostic trace
/// across epochs; finishing cleanly without takeover or Effect prunes all
/// diagnostic segments, whereas an earlier-epoch takeover or Effect persists
/// in `trace_meta`/`effect_journal` so the Run stays retained after resume.
#[rstest]
#[case::clean_pause_then_finish("pause-clean", false, false, false)]
#[case::takeover_before_pause("pause-takeover", true, false, true)]
#[case::effect_before_pause("pause-effect", false, true, true)]
fn when_needed_across_pause_and_resume_preserves_triggers_and_prunes_clean_finish(
    #[case] run_id: &str,
    #[case] had_takeover: bool,
    #[case] had_effect: bool,
    #[case] expected_retained: bool,
) {
    let env = TestEnv::new();
    let id = run_id.to_owned();

    let (paused_timeline, final_timeline, final_trace) =
        attached_on(&retention_engine(), &env, |mut client| async move {
            open_client(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": id })).await;
            call(
                &mut client,
                2,
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "epoch-1" }),
            )
            .await;
            if had_takeover {
                call(
                    &mut client,
                    3,
                    "test.trace_act",
                    json!({ "run_id": id, "op": "takeover" }),
                )
                .await;
            }
            if had_effect {
                let opened = call(
                    &mut client,
                    4,
                    "effect.open",
                    json!({ "run_id": id, "key": "eff-pause" }),
                )
                .await;
                let entry = opened["result"]["entry"].as_str().unwrap().to_owned();
                call(
                    &mut client,
                    5,
                    "effect.close",
                    json!({
                        "run_id": id,
                        "entry": entry,
                        "outcome": { "ended": "returned", "output": 1 },
                    }),
                )
                .await;
            }
            call(&mut client, 6, "run.pause", json!({ "run_id": id })).await;
            let paused_timeline =
                call(&mut client, 7, "run.timeline", json!({ "run_id": id })).await;

            // Resume in epoch 2 and finish cleanly as `verified`.
            call(&mut client, 8, "run.resume", json!({ "run_id": id })).await;
            call(
                &mut client,
                9,
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "epoch-2" }),
            )
            .await;
            call(&mut client, 10, "run.finish", json!({ "run_id": id })).await;
            let final_timeline =
                call(&mut client, 11, "run.timeline", json!({ "run_id": id })).await;
            let final_trace = call(&mut client, 12, "run.trace", json!({ "run_id": id })).await;
            (paused_timeline, final_timeline, final_trace)
        });

    // While paused, diagnostic segments must stay intact for resume.
    assert!(
        paused_timeline["result"]["no_trace"].is_null(),
        "paused Run must keep trace: {paused_timeline}"
    );
    assert_ne!(
        paused_timeline["result"]["steps"]
            .as_array()
            .unwrap()
            .as_slice(),
        &[] as &[Value]
    );

    if expected_retained {
        assert!(final_timeline["result"]["no_trace"].is_null());
        let steps = final_timeline["result"]["steps"].as_array().unwrap();
        assert!(
            steps.iter().any(|s| s["name"] == json!("epoch-1"))
                && steps.iter().any(|s| s["name"] == json!("epoch-2")),
            "resumed retained trace must preserve steps across both epochs: {final_timeline}"
        );
        assert!(final_trace["result"]["trace"].is_object());
    } else {
        assert_eq!(
            final_timeline["result"]["no_trace"]["reason"],
            json!("not_needed"),
            "{final_timeline}"
        );
        assert!(final_trace["result"]["trace"].is_null(), "{final_trace}");
        assert_eq!(
            segment_files_in(&run_folder(&env, run_id)),
            Vec::<String>::new()
        );
    }
}

/// On a `DiskView` with a separate trace mount:
/// - `normal -> low`: visual frames stop immediately while DOM snapshots and
///   network logs continue recording and `LowStorage` gap is recorded.
/// - `low -> normal`: visual frames resume and the `LowStorage` gap closes.
/// - `normal -> critical` on the trace-only mount: trace stops with `no_trace`
///   (`storage_critical`) and `CriticalStorage` gap while the Run continues
///   and finishes cleanly.
#[test]
fn disk_view_transitions_normal_low_normal_critical_on_trace_mount() {
    let env = TestEnv::new();
    configure(&env, LEVELS);
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);
    let trace_dir = run_folder(&env, "storage-trans").join("trace");
    let trace_disk = view.mount(&trace_dir, 100 * MB, 50 * MB);
    let ctl = view.clone();

    let (status_low, status_recovered, finished, timeline) = attached_on(
        &retention_engine().with_governor(view.system()),
        &env,
        |mut client| async move {
            open_client(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "storage-trans",
                    "settings": { "trace": { "keep": "always" } },
                }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.trace_act",
                json!({ "run_id": "storage-trans", "op": "step", "name": "at-normal" }),
            )
            .await;

            // Drop trace disk into `low`: frames pause, DOM & network continue.
            ctl.set_free(trace_disk, 1_500_000);
            tokio::time::sleep(Duration::from_secs(1)).await;
            let status_low = call(
                &mut client,
                3,
                "test.trace_act",
                json!({ "run_id": "storage-trans", "op": "step", "name": "at-low" }),
            )
            .await;
            call(
                &mut client,
                4,
                "test.trace_act",
                json!({ "run_id": "storage-trans", "op": "frame_only", "name": "dropped-frame" }),
            )
            .await;

            // Recover trace disk back to `normal`: frames resume.
            ctl.set_free(trace_disk, 50 * MB);
            tokio::time::sleep(Duration::from_secs(1)).await;
            let status_recovered = call(
                &mut client,
                5,
                "test.trace_act",
                json!({ "run_id": "storage-trans", "op": "step", "name": "after-recovery" }),
            )
            .await;

            // Drop trace disk into `critical`: trace stops, Run stays alive and finishes.
            ctl.set_free(trace_disk, MB / 2);
            tokio::time::sleep(Duration::from_secs(1)).await;
            let finished = call(
                &mut client,
                6,
                "run.finish",
                json!({ "run_id": "storage-trans" }),
            )
            .await;
            let timeline = call(
                &mut client,
                7,
                "run.timeline",
                json!({ "run_id": "storage-trans", "limit": 500 }),
            )
            .await;
            (status_low, status_recovered, finished, timeline)
        },
    );

    assert_eq!(status_low["result"]["frames_active"], json!(false));
    assert_eq!(status_low["result"]["timeline_active"], json!(true));
    assert_eq!(status_recovered["result"]["frames_active"], json!(true));
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(
        timeline["result"]["no_trace"]["reason"],
        json!("storage_critical"),
        "{timeline}"
    );

    let steps = timeline["result"]["steps"].as_array().unwrap();
    let at_normal = steps
        .iter()
        .find(|s| s["name"] == json!("at-normal"))
        .unwrap();
    let at_low = steps.iter().find(|s| s["name"] == json!("at-low")).unwrap();
    let after_recovery = steps
        .iter()
        .find(|s| s["name"] == json!("after-recovery"))
        .unwrap();
    assert!(at_normal["frame"].is_object());
    assert!(
        at_low["frame"].is_null(),
        "frame must be skipped at low: {at_low}"
    );
    assert!(
        at_low["dom_snapshot"].is_object(),
        "DOM snapshot must stay at low: {at_low}"
    );
    assert!(
        after_recovery["frame"].is_object(),
        "frame must resume after recovery: {after_recovery}"
    );
    assert!(
        steps.iter().all(|s| s["name"] != json!("dropped-frame")),
        "frame_only step at low must be dropped: {steps:?}"
    );

    let gaps = timeline["result"]["gaps"].as_array().unwrap();
    assert!(
        gaps.iter()
            .any(|g| g["reason"] == json!(TraceGapReason::LowStorage.as_str())),
        "expected low_storage gap: {gaps:?}"
    );
    assert!(
        gaps.iter()
            .any(|g| g["reason"] == json!(TraceGapReason::CriticalStorage.as_str())),
        "expected critical_storage gap: {gaps:?}"
    );
}

/// Starting or resuming a Run while its trace filesystem is ALREADY `low`
/// stops visual frames immediately at activation before any governor sample
/// tick fires (ADRs 0031 and 0122).
#[test]
fn run_started_or_resumed_on_already_low_storage_disables_frames_immediately() {
    let env = TestEnv::new();
    // Long sample interval guarantees the initial check (not the periodic sampler) acts.
    let folder = env.home().join("1");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 60000\nstorage.low_free = 2000000\nstorage.critical_free = 1000000\n",
    )
    .unwrap();
    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 1_500_000);

    let (start_status, resume_status) = attached_on(
        &retention_engine().with_governor(view.system()),
        &env,
        |mut client| async move {
            open_client(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "already-low",
                    "settings": { "trace": { "keep": "always" } },
                }),
            )
            .await;
            let start_status = call(
                &mut client,
                2,
                "test.trace_act",
                json!({ "run_id": "already-low", "op": "status" }),
            )
            .await;
            call(
                &mut client,
                3,
                "run.pause",
                json!({ "run_id": "already-low" }),
            )
            .await;
            call(
                &mut client,
                4,
                "run.resume",
                json!({ "run_id": "already-low" }),
            )
            .await;
            let resume_status = call(
                &mut client,
                5,
                "test.trace_act",
                json!({ "run_id": "already-low", "op": "status" }),
            )
            .await;
            call(
                &mut client,
                6,
                "run.finish",
                json!({ "run_id": "already-low" }),
            )
            .await;
            (start_status, resume_status)
        },
    );

    assert_eq!(
        (
            &start_status["result"]["frames_active"],
            &start_status["result"]["timeline_active"],
            &resume_status["result"]["frames_active"],
            &resume_status["result"]["timeline_active"],
        ),
        (&json!(false), &json!(true), &json!(false), &json!(true)),
        "start={start_status} resume={resume_status}"
    );
}

/// Erasing a Run via `run.discard` erases its trace segments, `plan.json`,
/// and `trace-copies/` completely (ADR 0031).
#[test]
fn run_discard_erases_trace_segments_plan_and_cached_copies() {
    let env = TestEnv::new();
    let folder = run_folder(&env, "erase-me");

    let (trace_before, discarded, timeline_after) =
        attached_on(&retention_engine(), &env, |mut client| async move {
            open_client(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "erase-me",
                    "settings": { "trace": { "keep": "always" } },
                }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.trace_act",
                json!({ "run_id": "erase-me", "op": "plan" }),
            )
            .await;
            call(
                &mut client,
                3,
                "test.trace_act",
                json!({ "run_id": "erase-me", "op": "step", "name": "click" }),
            )
            .await;
            call(
                &mut client,
                4,
                "run.finish",
                json!({ "run_id": "erase-me" }),
            )
            .await;
            let trace_before =
                call(&mut client, 5, "run.trace", json!({ "run_id": "erase-me" })).await;
            let discarded = call(
                &mut client,
                6,
                "run.discard",
                json!({ "run_id": "erase-me" }),
            )
            .await;
            let timeline_after = call(
                &mut client,
                7,
                "run.timeline",
                json!({ "run_id": "erase-me" }),
            )
            .await;
            (trace_before, discarded, timeline_after)
        });

    assert!(
        trace_before["result"]["trace"].is_object(),
        "{trace_before}"
    );
    assert_eq!(discarded["result"]["run_id"], json!("erase-me"));
    assert!(!folder.exists(), "run folder and trace must be erased");
    assert_eq!(
        timeline_after["error"]["data"]["code"],
        json!("run_not_found"),
        "{timeline_after}"
    );
}

/// Under `trace.keep: never` and under default `trace.max_size` (1 GiB),
/// Timeline recording obeys ADR 0140's `E5` limits (`E5.file_opens == 0`,
/// `E5.spawns == 0`, `E5.formatting_off == 0`).
#[test]
fn trace_never_and_default_cap_hold_e5_counted_work_limits() {
    let env = TestEnv::new();
    let provider = SdkMeterProvider::default();
    let metrics = Metrics::new(&provider.meter(METER));
    let work = metrics.counted_work().clone();
    let engine = retention_engine().with_metrics(metrics);

    attached_on(&engine, &env, |mut client| async move {
        open_client(&mut client).await;
        call(
            &mut client,
            1,
            "run.start",
            json!({
                "run_id": "e5-never",
                "settings": { "trace": { "keep": "never" } },
            }),
        )
        .await;
        for step in 1..=5_u32 {
            call(
                &mut client,
                i64::from(step) + 1,
                "test.trace_act",
                json!({ "run_id": "e5-never", "op": "step", "name": format!("s-{step}") }),
            )
            .await;
        }
        call(
            &mut client,
            20,
            "run.finish",
            json!({ "run_id": "e5-never" }),
        )
        .await;
    });

    assert_eq!(
        [
            work.read(Row::RunTraceRunFileOpens),
            work.read(Row::RunTraceFileOpens),
            work.read(Row::RunTraceRunSpawns),
            work.read(Row::RunTraceSpawns),
            work.read(Row::RunTraceFormattingOff),
        ],
        [0, 0, 0, 0, 0],
        "trace.keep=never must open zero files, spawn zero tasks, and format nothing"
    );
}
