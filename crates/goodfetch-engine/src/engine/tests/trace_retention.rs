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
use super::{Client, attached_on, dependencies, engine_with, hello};
use crate::audit::AuditLog;
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler};
use crate::engine::Engine;
use crate::home::Home;
use crate::metrics::{METER, Metrics};
use crate::run_state::RUN_FILE;
use crate::run_trace::{StoredArtifact, TimelineRecord};
use crate::runs::{Ending, ReportPart};
use crate::tasks::{BlockingPolicy, TaskOwner};
use crate::transport::{self, Network};
use tokio::io::{AsyncBufReadExt as _, BufReader};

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
            let frame_len =
                usize::try_from(params["frame_bytes"].as_u64().unwrap_or(0)).unwrap_or(0);
            let dom_len = usize::try_from(params["dom_bytes"].as_u64().unwrap_or(0)).unwrap_or(0);
            let frame = with_frame.then(|| {
                if frame_len > 0 {
                    StoredArtifact::from_bytes("image/jpeg", &vec![0xaa_u8; frame_len])
                } else {
                    StoredArtifact::from_bytes("image/jpeg", b"\xff\xd8f")
                }
            });
            let dom_snapshot = with_dom.then(|| {
                if dom_len > 0 {
                    StoredArtifact::from_bytes("application/json", &vec![b'x'; dom_len])
                } else {
                    StoredArtifact::from_bytes("application/json", br#"{"dom":true}"#)
                }
            });
            let with_network = params["network"].as_bool().unwrap_or(true);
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
            if with_network {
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
            run.trace.mark_takeover().await;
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
        // Plan-only registered `run-trace` archive must contain ONLY
        // `manifest.json` and `plan.json` (no segments, no HAR).
        assert_eq!(
            members,
            vec!["manifest.json".to_owned(), "plan.json".to_owned()]
        );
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

/// Runs `calls` against a fresh `retention_engine()` on `env`, then kills the
/// engine immediately (dropping the runtime with live Runs still `running`).
fn killed_retention_after(env: &TestEnv, calls: &[(&str, Value)]) {
    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let engine = retention_engine();
        let serving = engine.run_attached(Network::InMemory(network), dependencies(env));
        let talk = async {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            open_client(&mut client).await;
            for (id, (method, params)) in (1_i64..).zip(calls) {
                let reply = call(&mut client, id, method, params.clone()).await;
                assert!(reply.get("result").is_some(), "{method} failed: {reply}");
            }
        };
        tokio::select! {
            served = serving => panic!("engine ended unexpectedly: {served:?}"),
            () = talk => {}
        }
    });
}

fn read_zip_member(path: &str, member: &str) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let bytes = std::fs::read(path).unwrap();
    let mut archive = ZipArchive::new(Cursor::new(bytes)).unwrap();
    let mut file = archive.by_name(member).ok()?;
    let mut out = Vec::new();
    file.read_to_end(&mut out).unwrap();
    Some(out)
}

/// B4 end-to-end regression (`runs.rs:9875`): a cap-rewrite I/O failure during
/// `run.finish` must propagate `write_failed` (`no_trace` warning on report,
/// `no_trace.reason == "write_failed"` on Timeline, `WriteFailed` gap, and
/// preserved partial cap eviction mutations) without failing the Run.
#[cfg(target_os = "linux")]
#[test]
fn finalize_for_end_io_failure_propagates_write_failed_and_preserves_partial_cap_state() {
    let env = TestEnv::new();
    let id = "b4-finalize-io";

    // Epoch 1: write 9 frame+DOM steps across >= 3 segments under a 48 KiB cap, then pause.
    attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        call(
            &mut client,
            1,
            "run.start",
            json!({
                "run_id": id,
                "settings": { "trace": { "keep": "always", "max_size": 49_152 } },
            }),
        )
        .await;
        for i in 1..=9_i64 {
            call(
                &mut client,
                i + 1,
                "test.trace_act",
                json!({
                    "run_id": id,
                    "op": "step",
                    "name": format!("f-{i}"),
                    "frame_bytes": 3_000,
                    "network": false,
                }),
            )
            .await;
        }
        call(&mut client, 20, "run.pause", json!({ "run_id": id })).await;
    });

    let folder = run_folder(&env, id);
    let mut segs = segment_files_in(&folder);
    segs.sort();
    assert!(segs.len() >= 3, "need >= 3 segments, got {segs:?}");

    // Replace segment 2 with a directory so stripping segment 1 succeeds while
    // reading segment 2 fails with `EISDIR` during `run.finish`.
    let second_segment_path = folder.join("trace").join(&segs[1]);
    std::fs::remove_file(&second_segment_path).unwrap();
    std::fs::create_dir_all(&second_segment_path).unwrap();

    let (finished, report) = attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        call(
            &mut client,
            1,
            "run.resume",
            json!({
                "run_id": id,
                "settings": { "trace": { "keep": "always", "max_size": 4_096 } },
            }),
        )
        .await;
        // Write one tiny step so the trace writer actor is started in epoch 2.
        call(
            &mut client,
            2,
            "test.trace_act",
            json!({
                "run_id": id,
                "op": "step",
                "name": "epoch2-trigger",
                "frame": false,
                "network": false,
            }),
        )
        .await;
        let finished = call(&mut client, 3, "run.finish", json!({ "run_id": id })).await;
        let report = call(&mut client, 4, "run.report", json!({ "run_id": id })).await;
        (finished, report)
    });

    // Clear the synthetic fault directory so post-finish `run.timeline` can
    // read surviving segments and verify SQLite + Timeline state agree.
    std::fs::remove_dir_all(&second_segment_path).unwrap();
    let timeline = attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        call(
            &mut client,
            1,
            "run.timeline",
            json!({ "run_id": id, "limit": 500 }),
        )
        .await
    });

    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "diagnostic trace write failure must never fail the Run: {finished}"
    );
    let warnings = report["result"]["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["code"] == json!("no_trace")
                && w["details"]["reason"] == json!("write_failed")),
        "run.report must carry no_trace(write_failed) warning: {report}"
    );
    assert_eq!(
        timeline["result"]["no_trace"]["reason"],
        json!("write_failed"),
        "run.timeline must report no_trace write_failed: {timeline}"
    );
    let gaps = timeline["result"]["gaps"].as_array().unwrap();
    assert!(
        gaps.iter()
            .any(|g| g["reason"] == json!(TraceGapReason::FramesEvicted.as_str())),
        "partial FramesEvicted gap from segment 1 must be preserved: {gaps:?}"
    );
    assert!(
        gaps.iter()
            .any(|g| g["reason"] == json!(TraceGapReason::WriteFailed.as_str())),
        "WriteFailed gap must be present: {gaps:?}"
    );
}

/// B5 regression: crashing uncleanly BEFORE the first segment rollover leaves
/// `trace_segments` empty in SQLite while `trace/segment-000001.jsonl` holds
/// `seq 1..=N` on disk. Resuming must compute `initial_trace_seq` from
/// `max(sqlite_max_last_seq, disk_max_seq) + 1` so epoch 2 never reuses
/// overlapping `seq` numbers.
#[test]
fn unclean_crash_resume_before_first_rollover_never_reuses_seq_numbers() {
    let env = TestEnv::new();
    let id = "b5-crash-seq";

    killed_retention_after(
        &env,
        &[
            (
                "run.start",
                json!({ "run_id": id, "settings": { "trace": { "keep": "always" } } }),
            ),
            (
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "epoch1-a" }),
            ),
            (
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "epoch1-b" }),
            ),
        ],
    );

    // Precondition: SQLite `trace_segments` has 0 rows (no rollover / clean end),
    // while `trace/segment-000001.jsonl` already has seq 1..=4 on disk.
    let folder = run_folder(&env, id);
    let db = Connection::open(folder.join(RUN_FILE)).unwrap();
    let seg_rows: i64 = db
        .query_row("SELECT COUNT(*) FROM trace_segments", [], |r| r.get(0))
        .unwrap();
    assert_eq!(seg_rows, 0, "precondition: no segment indexed before crash");
    drop(db);

    let timeline = attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        call(
            &mut client,
            1,
            "run.resume",
            json!({ "run_id": id, "settings": { "trace": { "keep": "always" } } }),
        )
        .await;
        call(
            &mut client,
            2,
            "test.trace_act",
            json!({ "run_id": id, "op": "step", "name": "epoch2-a" }),
        )
        .await;
        call(&mut client, 3, "run.finish", json!({ "run_id": id })).await;
        call(
            &mut client,
            4,
            "run.timeline",
            json!({ "run_id": id, "limit": 50 }),
        )
        .await
    });

    // Verify raw segment files on disk have strictly disjoint, increasing `seq` values.
    let seg1_seqs: Vec<u64> = std::fs::read_to_string(folder.join("trace/segment-000001.jsonl"))
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["seq"]
                .as_u64()
                .unwrap()
        })
        .collect();
    let seg2_seqs: Vec<u64> = std::fs::read_to_string(folder.join("trace/segment-000002.jsonl"))
        .unwrap()
        .lines()
        .map(|l| {
            serde_json::from_str::<Value>(l).unwrap()["seq"]
                .as_u64()
                .unwrap()
        })
        .collect();
    assert_eq!(seg1_seqs, vec![1, 2, 3, 4]);
    assert!(
        seg2_seqs.first().copied().unwrap() > *seg1_seqs.last().unwrap(),
        "epoch 2 seqs ({seg2_seqs:?}) must not overlap epoch 1 seqs ({seg1_seqs:?})"
    );
    let steps = timeline["result"]["steps"].as_array().unwrap();
    let step_ids: Vec<u64> = steps
        .iter()
        .map(|s| s["step_id"].as_u64().unwrap())
        .collect();
    assert_eq!(step_ids, vec![1, 2, 3, 4, 5, 6]);
}

/// B6a regression: `had_takeover` is persisted durably on takeover, so crashing
/// uncleanly after a takeover, resuming, and finishing cleanly as `verified`
/// under `trace.keep: when_needed` still retains the takeover trace instead of
/// pruning it as `not_needed`.
#[test]
fn takeover_persists_durably_across_unclean_crash_and_resume_under_when_needed() {
    let env = TestEnv::new();
    let id = "b6-crash-takeover";

    killed_retention_after(
        &env,
        &[
            ("run.start", json!({ "run_id": id })),
            (
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "before-crash" }),
            ),
            ("test.trace_act", json!({ "run_id": id, "op": "takeover" })),
        ],
    );

    let (timeline, trace_reply) = attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        call(&mut client, 1, "run.resume", json!({ "run_id": id })).await;
        call(
            &mut client,
            2,
            "test.trace_act",
            json!({ "run_id": id, "op": "step", "name": "after-resume" }),
        )
        .await;
        call(&mut client, 3, "run.finish", json!({ "run_id": id })).await;
        let timeline = call(
            &mut client,
            4,
            "run.timeline",
            json!({ "run_id": id, "limit": 50 }),
        )
        .await;
        let trace_reply = call(&mut client, 5, "run.trace", json!({ "run_id": id })).await;
        (timeline, trace_reply)
    });

    assert!(
        timeline["result"]["no_trace"].is_null(),
        "takeover trace must be retained across crash+resume: {timeline}"
    );
    let steps = timeline["result"]["steps"].as_array().unwrap();
    assert!(
        steps.iter().any(|s| s["name"] == json!("before-crash"))
            && steps.iter().any(|s| s["name"] == json!("after-resume")),
        "steps from both epochs must survive: {timeline}"
    );
    assert!(trace_reply["result"]["trace"].is_object());
    let db = Connection::open(run_folder(&env, id).join(RUN_FILE)).unwrap();
    let had_takeover: i64 = db
        .query_row(
            "SELECT had_takeover FROM trace_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(had_takeover, 1);
}

/// B6b regression: dead-owner `run.abort` (`TakeOver::stop`) on a Run started
/// with `trace.keep: never` passes the actual `no_trace` reason (`never`) and
/// commits `trace_meta` so `run.report` and `run.timeline` agree.
#[test]
fn dead_owner_abort_on_trace_keep_never_commits_no_trace_on_report_and_timeline() {
    let env = TestEnv::new();
    let id = "b6-dead-never";

    killed_retention_after(
        &env,
        &[(
            "run.start",
            json!({ "run_id": id, "settings": { "trace": { "keep": "never" } } }),
        )],
    );

    let (aborted, report, timeline) =
        attached_on(&retention_engine(), &env, |mut client| async move {
            open_client(&mut client).await;
            let aborted = call(&mut client, 1, "run.abort", json!({ "run_id": id })).await;
            let report = call(&mut client, 2, "run.report", json!({ "run_id": id })).await;
            let timeline = call(&mut client, 3, "run.timeline", json!({ "run_id": id })).await;
            (aborted, report, timeline)
        });

    assert_eq!(aborted["result"]["lifecycle"], json!("stopped"));
    let warnings = report["result"]["warnings"].as_array().unwrap();
    assert!(
        warnings
            .iter()
            .any(|w| w["code"] == json!("no_trace") && w["details"]["reason"] == json!("never")),
        "dead-owner abort report must include no_trace(never): {report}"
    );
    assert_eq!(
        timeline["result"]["no_trace"]["mark"],
        json!("no_trace"),
        "{timeline}"
    );
    assert_eq!(
        timeline["result"]["no_trace"]["reason"],
        json!("never"),
        "{timeline}"
    );
    assert_eq!(timeline["result"]["steps"], json!([]));

    let db = Connection::open(run_folder(&env, id).join(RUN_FILE)).unwrap();
    let (keep, reason, retained): (String, Option<String>, i64) = db
        .query_row(
            "SELECT trace_keep, no_trace_reason, retained FROM trace_meta WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(keep, "never");
    assert_eq!(reason.as_deref(), Some("never"));
    assert_eq!(retained, 0);
}

/// B7a + B7b + B7c regression:
/// 1. Starting on an already-`critical` trace mount synchronously marks the
///    trace stopped and records `CriticalStorage` even though the writer never
///    starts.
/// 2. Resuming after a prior `storage_critical` stop stays stopped (no
///    post-stop steps, no `trace/settings.jsonl`, and `trace_meta.no_trace_reason`
///    stays `"storage_critical"`, never cleared to `NULL`).
/// 3. Resuming onto a `critical` trace mount applies `apply_trace_storage_level`
///    synchronously BEFORE `trace_changes`, so `trace/settings.jsonl` is never
///    written to the critical disk.
#[test]
fn critical_storage_start_and_resume_stay_stopped_never_write_settings_and_record_gap() {
    let long_interval = "version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 60000\nstorage.low_free = 2000000\nstorage.critical_free = 1000000\n";

    // Part 1: Start on already-critical trace mount -> CriticalStorage gap without starting writer.
    let env1 = TestEnv::new();
    std::fs::create_dir_all(env1.home().join("1")).unwrap();
    std::fs::write(env1.home().join("1/configuration.toml"), long_interval).unwrap();
    let view1 = DiskView::default();
    view1.mount(env1.home(), 100 * MB, 50 * MB);
    view1.mount(
        &run_folder(&env1, "b7-start-crit").join("trace"),
        100 * MB,
        MB / 2,
    );

    let (status1, report1, timeline1) = attached_on(
        &retention_engine().with_governor(view1.system()),
        &env1,
        |mut client| async move {
            open_client(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "b7-start-crit",
                    "settings": { "trace": { "keep": "always" } },
                }),
            )
            .await;
            let status = call(
                &mut client,
                2,
                "test.trace_act",
                json!({ "run_id": "b7-start-crit", "op": "status" }),
            )
            .await;
            call(
                &mut client,
                3,
                "test.trace_act",
                json!({ "run_id": "b7-start-crit", "op": "step", "name": "blocked-step" }),
            )
            .await;
            call(
                &mut client,
                4,
                "run.finish",
                json!({ "run_id": "b7-start-crit" }),
            )
            .await;
            let report = call(
                &mut client,
                5,
                "run.report",
                json!({ "run_id": "b7-start-crit" }),
            )
            .await;
            let timeline = call(
                &mut client,
                6,
                "run.timeline",
                json!({ "run_id": "b7-start-crit" }),
            )
            .await;
            (status, report, timeline)
        },
    );
    assert_eq!(status1["result"]["stopped"], json!(true));
    assert_eq!(
        segment_files_in(&run_folder(&env1, "b7-start-crit")),
        Vec::<String>::new()
    );
    assert!(
        report1["result"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == json!("no_trace")
                && w["details"]["reason"] == json!("storage_critical")),
        "{report1}"
    );
    assert_eq!(
        timeline1["result"]["no_trace"]["reason"],
        json!("storage_critical")
    );
    assert!(
        timeline1["result"]["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["reason"] == json!(TraceGapReason::CriticalStorage.as_str())),
        "CriticalStorage gap must be recorded even when writer never started: {timeline1}"
    );

    // Part 2: Resume after prior `storage_critical` stop stays stopped even on healthy disk.
    let env2 = TestEnv::new();
    configure(&env2, LEVELS);
    let view2 = DiskView::default();
    view2.mount(env2.home(), 100 * MB, 50 * MB);
    let trace_disk2 = view2.mount(
        &run_folder(&env2, "b7-resume-prior").join("trace"),
        100 * MB,
        50 * MB,
    );
    let ctl2 = view2.clone();

    let (resumed_status, report2, timeline2) = attached_on(
        &retention_engine().with_governor(view2.system()),
        &env2,
        |mut client| async move {
            open_client(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "b7-resume-prior",
                    "settings": { "trace": { "keep": "always" } },
                }),
            )
            .await;
            call(
                &mut client,
                2,
                "test.trace_act",
                json!({ "run_id": "b7-resume-prior", "op": "step", "name": "before-stop" }),
            )
            .await;
            // Drop trace disk into `critical` so trace stops and writes `trace/stopped.json`.
            ctl2.set_free(trace_disk2, MB / 2);
            tokio::time::sleep(Duration::from_secs(1)).await;
            call(
                &mut client,
                3,
                "run.pause",
                json!({ "run_id": "b7-resume-prior" }),
            )
            .await;

            // Recover trace disk to `normal`, resume with a changed setting, try to log a step, finish.
            ctl2.set_free(trace_disk2, 50 * MB);
            call(
                &mut client,
                4,
                "run.resume",
                json!({
                    "run_id": "b7-resume-prior",
                    "settings": { "trace": { "keep": "always", "frame_interval": 2500 } },
                }),
            )
            .await;
            let status = call(
                &mut client,
                5,
                "test.trace_act",
                json!({ "run_id": "b7-resume-prior", "op": "status" }),
            )
            .await;
            call(
                &mut client,
                6,
                "test.trace_act",
                json!({ "run_id": "b7-resume-prior", "op": "step", "name": "post-stop-must-skip" }),
            )
            .await;
            call(
                &mut client,
                7,
                "run.finish",
                json!({ "run_id": "b7-resume-prior" }),
            )
            .await;
            let report = call(
                &mut client,
                8,
                "run.report",
                json!({ "run_id": "b7-resume-prior" }),
            )
            .await;
            let timeline = call(
                &mut client,
                9,
                "run.timeline",
                json!({ "run_id": "b7-resume-prior", "limit": 50 }),
            )
            .await;
            (status, report, timeline)
        },
    );
    let folder2 = run_folder(&env2, "b7-resume-prior");
    assert_eq!(resumed_status["result"]["stopped"], json!(true));
    assert!(!folder2.join("trace/settings.jsonl").exists());
    let steps2 = timeline2["result"]["steps"].as_array().unwrap();
    assert!(
        steps2
            .iter()
            .all(|s| s["name"] != json!("post-stop-must-skip")),
        "resumed stopped trace must never write post-stop steps: {timeline2}"
    );
    assert_eq!(
        timeline2["result"]["no_trace"]["reason"],
        json!("storage_critical")
    );
    assert!(
        report2["result"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["code"] == json!("no_trace")
                && w["details"]["reason"] == json!("storage_critical")),
        "{report2}"
    );
    let db2 = Connection::open(folder2.join(RUN_FILE)).unwrap();
    let reason2: Option<String> = db2
        .query_row(
            "SELECT no_trace_reason FROM trace_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(reason2.as_deref(), Some("storage_critical"));

    // Part 3: Resuming onto a newly critical trace mount must stop BEFORE `trace/settings.jsonl`.
    let env3 = TestEnv::new();
    std::fs::create_dir_all(env3.home().join("1")).unwrap();
    std::fs::write(env3.home().join("1/configuration.toml"), long_interval).unwrap();
    let view3 = DiskView::default();
    view3.mount(env3.home(), 100 * MB, 50 * MB);
    let trace_disk3 = view3.mount(
        &run_folder(&env3, "b7-crit-settings").join("trace"),
        100 * MB,
        50 * MB,
    );
    let ctl3 = view3.clone();

    attached_on(
        &retention_engine().with_governor(view3.system()),
        &env3,
        |mut client| async move {
            open_client(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": "b7-crit-settings",
                    "settings": { "trace": { "keep": "always" } },
                }),
            )
            .await;
            call(
                &mut client,
                2,
                "run.pause",
                json!({ "run_id": "b7-crit-settings" }),
            )
            .await;
            // Drop trace mount to `critical` BEFORE resume with changed setting.
            ctl3.set_free(trace_disk3, MB / 2);
            call(
                &mut client,
                3,
                "run.resume",
                json!({
                    "run_id": "b7-crit-settings",
                    "settings": { "trace": { "keep": "always", "frame_interval": 3000 } },
                }),
            )
            .await;
            call(
                &mut client,
                4,
                "run.finish",
                json!({ "run_id": "b7-crit-settings" }),
            )
            .await;
        },
    );
    assert!(
        !run_folder(&env3, "b7-crit-settings")
            .join("trace/settings.jsonl")
            .exists(),
        "trace/settings.jsonl must NOT be written on a critical trace mount during resume"
    );
}

/// Non-blocking #1 regression: `keep_trace_copy` (`run.trace`) on a live
/// resumed Run snapshots gaps AFTER `flush_segments_snapshot().await` and
/// merges prior-epoch SQLite `trace_gaps`.
#[test]
fn live_keep_trace_copy_after_resume_includes_prior_epoch_and_post_flush_gaps() {
    let env = TestEnv::new();
    let id = "nb1-live-gaps";

    let trace_reply = attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        // Epoch 1: produce an OversizedEntry gap under a 4 KiB cap, then pause.
        call(
            &mut client,
            1,
            "run.start",
            json!({
                "run_id": id,
                "settings": { "trace": { "keep": "always", "max_size": 4_096 } },
            }),
        )
        .await;
        call(
            &mut client,
            2,
            "test.trace_act",
            json!({
                "run_id": id,
                "op": "step",
                "name": "e1-oversized",
                "frame": false,
                "dom_bytes": 10_000,
                "network": false,
            }),
        )
        .await;
        call(&mut client, 3, "run.pause", json!({ "run_id": id })).await;

        // Epoch 2: resume, append a normal step and another oversized step, then call `run.trace` LIVE.
        call(
            &mut client,
            4,
            "run.resume",
            json!({
                "run_id": id,
                "settings": { "trace": { "keep": "always", "max_size": 4_096 } },
            }),
        )
        .await;
        call(
            &mut client,
            5,
            "test.trace_act",
            json!({
                "run_id": id,
                "op": "step",
                "name": "e2-normal",
                "frame": false,
                "network": false,
            }),
        )
        .await;
        call(
            &mut client,
            6,
            "test.trace_act",
            json!({
                "run_id": id,
                "op": "step",
                "name": "e2-oversized",
                "frame": false,
                "dom_bytes": 10_000,
                "network": false,
            }),
        )
        .await;
        let trace_reply = call(&mut client, 7, "run.trace", json!({ "run_id": id })).await;
        call(&mut client, 8, "run.finish", json!({ "run_id": id })).await;
        trace_reply
    });

    let location = trace_reply["result"]["trace"]["location"]
        .as_str()
        .expect("live run.trace must produce a ZIP");
    let gaps_raw =
        read_zip_member(location, "gaps.json").expect("live run.trace ZIP must contain gaps.json");
    let gaps: Vec<Value> = serde_json::from_slice(&gaps_raw).unwrap();
    assert!(
        gaps.iter()
            .any(|g| g["from_seq"] == json!(1) && g["reason"] == json!("oversized_entry")),
        "live gaps.json must include epoch-1 SQLite gap (seq 1): {gaps:?}"
    );
    assert!(
        gaps.iter()
            .any(|g| g["from_seq"] == json!(3) && g["reason"] == json!("oversized_entry")),
        "live gaps.json must include epoch-2 live gap (seq 3): {gaps:?}"
    );
}

/// R2-B2 (`T2b`): Resuming after an unclean crash that left a 0-byte trailing
/// `trace/segment-000002.jsonl` must preserve monotonic `step_id == [1..=6]`
/// and index zero `entry_count == 0` rows in SQLite `trace_segments`.
#[test]
fn resume_after_crash_leaving_zero_byte_trailing_segment_preserves_monotonic_seq() {
    let env = TestEnv::new();
    let id = "t2b-zero-byte-tail";

    killed_retention_after(
        &env,
        &[
            (
                "run.start",
                json!({ "run_id": id, "settings": { "trace": { "keep": "always" } } }),
            ),
            (
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "e1-a" }),
            ),
            (
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "e1-b" }),
            ),
        ],
    );

    let folder = run_folder(&env, id);
    std::fs::write(folder.join("trace/segment-000002.jsonl"), b"").unwrap();

    let timeline = attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        call(
            &mut client,
            1,
            "run.resume",
            json!({ "run_id": id, "settings": { "trace": { "keep": "always" } } }),
        )
        .await;
        call(
            &mut client,
            2,
            "test.trace_act",
            json!({ "run_id": id, "op": "step", "name": "e2-a" }),
        )
        .await;
        call(&mut client, 3, "run.finish", json!({ "run_id": id })).await;
        call(
            &mut client,
            4,
            "run.timeline",
            json!({ "run_id": id, "limit": 50 }),
        )
        .await
    });

    let step_ids: Vec<u64> = timeline["result"]["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["step_id"].as_u64().unwrap())
        .collect();
    assert_eq!(step_ids, vec![1, 2, 3, 4, 5, 6], "{timeline}");

    let db = Connection::open(folder.join(RUN_FILE)).unwrap();
    let empty_rows: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM trace_segments WHERE entry_count = 0",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(empty_rows, 0, "trace_segments must never index empty rows");
}

/// Starts a Run on `env` with `view`'s governor, writes 4 steps (seqs 1..=4),
/// drops `trace_disk` into `critical`, waits until `trace_meta.no_trace_reason`
/// commits to SQLite, and immediately kills the engine before `run.finish`.
fn crash_after_critical_storage(env: &TestEnv, id: &str) {
    let fast_cfg = "version = \"0.1\"\n\n[settings]\ngovernor.sample_interval = 100\nstorage.low_free = 2000000\nstorage.critical_free = 1000000\n";
    std::fs::create_dir_all(env.home().join("1")).unwrap();
    std::fs::write(env.home().join("1/configuration.toml"), fast_cfg).unwrap();

    let view = DiskView::default();
    view.mount(env.home(), 100 * MB, 50 * MB);
    let trace_disk = view.mount(&run_folder(env, id).join("trace"), 100 * MB, 50 * MB);
    let ctl = view.clone();
    let run_file = run_folder(env, id).join(RUN_FILE);
    let id_owned = id.to_owned();

    let runtime = goodfetch_test_support::runtime();
    runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let engine = retention_engine().with_governor(view.system());
        let serving = engine.run_attached(Network::InMemory(network), dependencies(env));
        let talk = async {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            open_client(&mut client).await;
            let started = call(
                &mut client,
                1,
                "run.start",
                json!({
                    "run_id": id_owned,
                    "settings": { "trace": { "keep": "always" } },
                }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");
            call(
                &mut client,
                2,
                "test.trace_act",
                json!({ "run_id": id_owned, "op": "step", "name": "s1" }),
            )
            .await;
            call(
                &mut client,
                3,
                "test.trace_act",
                json!({ "run_id": id_owned, "op": "step", "name": "s2" }),
            )
            .await;
            ctl.set_free(trace_disk, MB / 2);

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(conn) = Connection::open(&run_file)
                    && let Ok(Some(reason)) = conn.query_row(
                        "SELECT no_trace_reason FROM trace_meta WHERE id = 1",
                        [],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    && reason == "storage_critical"
                {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "timed out waiting for storage_critical to persist in trace_meta"
                );
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        };
        tokio::select! {
            served = serving => panic!("engine ended unexpectedly: {served:?}"),
            () = talk => {}
        }
    });
}

/// R2-B3 (`T3a`): Unclean crash right after `storage_critical` must persist
/// the `CriticalStorage(5..=5)` stop gap atomically in SQLite `trace_gaps`,
/// preserve it across resume + finish, include it in `run.trace` ZIP
/// `gaps.json`, and report `5..=5` (NOT `3..=3`) on paged `run.timeline(limit: 1)`.
#[test]
fn unclean_crash_after_critical_storage_preserves_stop_gap_across_resume_zip_and_paged_timeline() {
    let env = TestEnv::new();
    let id = "t3a-crit-crash";
    crash_after_critical_storage(&env, id);

    // Pre-resume check: SQLite `trace_gaps` must ALREADY hold CriticalStorage(5..=5).
    let folder = run_folder(&env, id);
    let db = Connection::open(folder.join(RUN_FILE)).unwrap();
    let pre_gaps = crate::run_trace::index::read_gaps(&db).unwrap();
    drop(db);
    let pre_crit: Vec<_> = pre_gaps
        .iter()
        .filter(|g| g.reason == TraceGapReason::CriticalStorage)
        .collect();
    assert_eq!(
        pre_crit.len(),
        1,
        "record_no_trace must persist CriticalStorage atomically before crash: {pre_gaps:?}"
    );
    assert_eq!((pre_crit[0].from_seq, pre_crit[0].to_seq), (5, 5));

    // Resume on healthy disk and finish.
    let (paged_tl, trace_reply) = attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        call(
            &mut client,
            1,
            "run.resume",
            json!({ "run_id": id, "settings": { "trace": { "keep": "always" } } }),
        )
        .await;
        call(&mut client, 2, "run.finish", json!({ "run_id": id })).await;
        let paged_tl = call(
            &mut client,
            3,
            "run.timeline",
            json!({ "run_id": id, "limit": 1 }),
        )
        .await;
        let trace_reply = call(&mut client, 4, "run.trace", json!({ "run_id": id })).await;
        (paged_tl, trace_reply)
    });

    let db = Connection::open(folder.join(RUN_FILE)).unwrap();
    let post_gaps = crate::run_trace::index::read_gaps(&db).unwrap();
    drop(db);
    assert_eq!(post_gaps.len(), 1, "{post_gaps:?}");
    assert_eq!(post_gaps[0].reason, TraceGapReason::CriticalStorage);
    assert_eq!((post_gaps[0].from_seq, post_gaps[0].to_seq), (5, 5));

    let tl_gaps = paged_tl["result"]["gaps"].as_array().unwrap();
    assert_eq!(tl_gaps.len(), 1, "{paged_tl}");
    assert_eq!(tl_gaps[0]["reason"], json!("critical_storage"));
    assert_eq!(
        (&tl_gaps[0]["from_seq"], &tl_gaps[0]["to_seq"]),
        (&json!(5), &json!(5)),
        "paged run.timeline(limit: 1) must report 5..=5, not page_end+1: {paged_tl}"
    );

    let loc = trace_reply["result"]["trace"]["location"].as_str().unwrap();
    let gaps_raw = read_zip_member(loc, "gaps.json").expect("gaps.json must exist in ZIP");
    let zip_gaps: Vec<Value> = serde_json::from_slice(&gaps_raw).unwrap();
    assert_eq!(zip_gaps.len(), 1, "{zip_gaps:?}");
    assert_eq!(zip_gaps[0]["reason"], json!("critical_storage"));
    assert_eq!(
        (&zip_gaps[0]["from_seq"], &zip_gaps[0]["to_seq"]),
        (&json!(5), &json!(5))
    );
}

/// R2-B3 (`T3b`): Simulating a crash window where `trace/stopped.json`
/// (`write_failed`) exists on disk while SQLite `trace_gaps` has 0 stop rows:
/// paged `run.timeline(limit: 1)` before resume must still report `5..=5`, and
/// resume + finish must recover `WriteFailed(5..=5)` into SQLite and `gaps.json`.
#[test]
fn unclean_crash_before_sqlite_stop_gap_still_recovers_stop_gap_on_resume() {
    let env = TestEnv::new();
    let id = "t3b-crash-window";

    killed_retention_after(
        &env,
        &[
            (
                "run.start",
                json!({ "run_id": id, "settings": { "trace": { "keep": "always" } } }),
            ),
            (
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "s1" }),
            ),
            (
                "test.trace_act",
                json!({ "run_id": id, "op": "step", "name": "s2" }),
            ),
        ],
    );

    // Plant `trace/stopped.json` (`write_failed`) while leaving SQLite `trace_gaps` empty.
    let folder = run_folder(&env, id);
    let stopped = crate::run_trace::TraceStopped {
        mark: "no_trace".to_owned(),
        reason: "write_failed".to_owned(),
        folder: folder.join("trace").display().to_string(),
        stopped_at: "2026-01-01T00:00:00Z".to_owned(),
        files: std::collections::BTreeMap::new(),
    };
    std::fs::write(
        folder.join("trace/stopped.json"),
        serde_json::to_vec_pretty(&stopped).unwrap(),
    )
    .unwrap();

    let (pre_paged_tl, post_paged_tl, trace_reply) =
        attached_on(&retention_engine(), &env, |mut client| async move {
            open_client(&mut client).await;
            let pre_paged_tl = call(
                &mut client,
                1,
                "run.timeline",
                json!({ "run_id": id, "limit": 1 }),
            )
            .await;
            call(
                &mut client,
                2,
                "run.resume",
                json!({ "run_id": id, "settings": { "trace": { "keep": "always" } } }),
            )
            .await;
            call(&mut client, 3, "run.finish", json!({ "run_id": id })).await;
            let post_paged_tl = call(
                &mut client,
                4,
                "run.timeline",
                json!({ "run_id": id, "limit": 1 }),
            )
            .await;
            let trace_reply = call(&mut client, 5, "run.trace", json!({ "run_id": id })).await;
            (pre_paged_tl, post_paged_tl, trace_reply)
        });

    let pre_gaps = pre_paged_tl["result"]["gaps"].as_array().unwrap();
    assert_eq!(pre_gaps.len(), 1, "{pre_paged_tl}");
    assert_eq!(pre_gaps[0]["reason"], json!("write_failed"));
    assert_eq!(
        (&pre_gaps[0]["from_seq"], &pre_gaps[0]["to_seq"]),
        (&json!(5), &json!(5)),
        "pre-resume paged run.timeline(limit: 1) must scan full max_seq (5..=5): {pre_paged_tl}"
    );

    let db = Connection::open(folder.join(RUN_FILE)).unwrap();
    let db_gaps = crate::run_trace::index::read_gaps(&db).unwrap();
    drop(db);
    assert_eq!(db_gaps.len(), 1, "{db_gaps:?}");
    assert_eq!(db_gaps[0].reason, TraceGapReason::WriteFailed);
    assert_eq!((db_gaps[0].from_seq, db_gaps[0].to_seq), (5, 5));

    let post_gaps = post_paged_tl["result"]["gaps"].as_array().unwrap();
    assert_eq!(post_gaps.len(), 1, "{post_paged_tl}");
    assert_eq!(
        (&post_gaps[0]["from_seq"], &post_gaps[0]["to_seq"]),
        (&json!(5), &json!(5))
    );

    let loc = trace_reply["result"]["trace"]["location"].as_str().unwrap();
    let gaps_raw = read_zip_member(loc, "gaps.json").expect("gaps.json must exist in ZIP");
    let zip_gaps: Vec<Value> = serde_json::from_slice(&gaps_raw).unwrap();
    assert_eq!(zip_gaps.len(), 1, "{zip_gaps:?}");
    assert_eq!(zip_gaps[0]["reason"], json!("write_failed"));
    assert_eq!(
        (&zip_gaps[0]["from_seq"], &zip_gaps[0]["to_seq"]),
        (&json!(5), &json!(5))
    );
}

/// R2-B4 (`T4`): Dead-owner `run.abort` after `storage_critical` already
/// persisted `CriticalStorage(5..=5)` in SQLite `trace_gaps` must keep
/// **exactly 1** `CriticalStorage(5..=5)` row (never duplicating `6..=6`).
#[test]
fn dead_owner_abort_after_persisted_stop_gap_does_not_duplicate_gap() {
    let env = TestEnv::new();
    let id = "t4-dead-abort-dedup";
    crash_after_critical_storage(&env, id);

    // Precondition: `record_no_trace` persisted `CriticalStorage(5..=5)` in SQLite before crash.
    let folder = run_folder(&env, id);
    let db = Connection::open(folder.join(RUN_FILE)).unwrap();
    let existing = crate::run_trace::index::read_gaps(&db).unwrap();
    drop(db);
    assert_eq!(
        existing.len(),
        1,
        "precondition: record_no_trace must have persisted 1 CriticalStorage row: {existing:?}"
    );
    assert_eq!(existing[0].reason, TraceGapReason::CriticalStorage);
    assert_eq!((existing[0].from_seq, existing[0].to_seq), (5, 5));

    let (aborted, timeline) = attached_on(&retention_engine(), &env, |mut client| async move {
        open_client(&mut client).await;
        let aborted = call(&mut client, 1, "run.abort", json!({ "run_id": id })).await;
        let timeline = call(
            &mut client,
            2,
            "run.timeline",
            json!({ "run_id": id, "limit": 50 }),
        )
        .await;
        (aborted, timeline)
    });

    assert_eq!(aborted["result"]["lifecycle"], json!("stopped"));
    let db = Connection::open(folder.join(RUN_FILE)).unwrap();
    let db_gaps = crate::run_trace::index::read_gaps(&db).unwrap();
    drop(db);
    assert_eq!(
        db_gaps.len(),
        1,
        "dead-owner abort must not duplicate CriticalStorage gap: {db_gaps:?}"
    );
    assert_eq!(db_gaps[0].reason, TraceGapReason::CriticalStorage);
    assert_eq!((db_gaps[0].from_seq, db_gaps[0].to_seq), (5, 5));

    let tl_gaps = timeline["result"]["gaps"].as_array().unwrap();
    assert_eq!(tl_gaps.len(), 1, "{timeline}");
    assert_eq!(tl_gaps[0]["reason"], json!("critical_storage"));
    assert_eq!(
        (&tl_gaps[0]["from_seq"], &tl_gaps[0]["to_seq"]),
        (&json!(5), &json!(5))
    );
}
