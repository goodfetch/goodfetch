//! The `run-trace` archive contract's writer for the Compatibility corpus
//! (ADRs 0031, 0066 and 0102): writes two deterministic archives and their
//! extracted manifests (`trace.zip` + `manifest.json` for a full masked trace
//! with all five step kinds, frame/DOM handles, HAR 1.2, `requests.jsonl` and
//! eviction gaps; `stopped-trace.zip` + `stopped-manifest.json` for a trace
//! stopped at `storage_critical` with `no_trace`, `stopped.json` and
//! `plan.json`), exercising every field of `RunTraceManifest`. `xtask compat
//! write` runs it.
#![expect(
    clippy::disallowed_methods,
    reason = "synchronous corpus writer writing deterministic head/ fixtures (ADR 0066)"
)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use goodfetch_engine::run_trace::{
    ArchiveBuildInput, NetworkTraceDetail, StoredArtifact, TimelineRecord, TraceStopped,
    build_trace_archive, har,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::run_trace::{
    NoTraceMark, TimelineKind, TraceGap, TraceGapReason, TraceMaskingStatus,
};
use serde_json::json;

fn encode_jsonl(records: &[TimelineRecord]) -> Vec<u8> {
    let mut out = Vec::new();
    for record in records {
        let mut line = serde_json::to_vec(record).expect("invariant: TimelineRecord serializes");
        line.push(b'\n');
        out.extend_from_slice(&line);
    }
    out
}

pub(crate) fn run(output_dir: PathBuf) {
    let frame_bytes = b"\xff\xd8\xff\xe0compat-run-trace-frame-v1";
    let dom_bytes = br#"{"title":"Checkout","token":"%api_token%"}"#;

    let main_records = vec![
        TimelineRecord {
            seq: 1,
            kind: TimelineKind::Action,
            timestamp: "2026-01-05T09:00:01Z".to_owned(),
            page_id: Some("page-1".to_owned()),
            name: Some("page.goto".to_owned()),
            url: Some("https://shop.goodfetch.test/checkout?token=%api_token%".to_owned()),
            duration_ms: Some(42),
            outcome: Some("ok".to_owned()),
            status: None,
            method: None,
            level: None,
            message: None,
            frame: Some(StoredArtifact::from_bytes("image/jpeg", frame_bytes)),
            dom_snapshot: Some(StoredArtifact::from_bytes("application/json", dom_bytes)),
            network: None,
        },
        TimelineRecord {
            seq: 2,
            kind: TimelineKind::Effect,
            timestamp: "2026-01-05T09:00:02Z".to_owned(),
            page_id: Some("page-1".to_owned()),
            name: Some("submit_order".to_owned()),
            url: Some("https://shop.goodfetch.test/orders".to_owned()),
            duration_ms: Some(15),
            outcome: Some("committed".to_owned()),
            status: None,
            method: None,
            level: None,
            message: None,
            frame: None,
            dom_snapshot: None,
            network: None,
        },
        TimelineRecord {
            seq: 3,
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
            frame: Some(StoredArtifact::from_bytes("image/jpeg", frame_bytes)),
            dom_snapshot: None,
            network: None,
        },
        TimelineRecord {
            seq: 4,
            kind: TimelineKind::Network,
            timestamp: "2026-01-05T09:00:04Z".to_owned(),
            page_id: Some("page-1".to_owned()),
            name: Some("response".to_owned()),
            url: Some("https://shop.goodfetch.test/api/order?step=confirm".to_owned()),
            duration_ms: Some(11),
            outcome: Some("ok".to_owned()),
            status: Some(200),
            method: Some("POST".to_owned()),
            level: None,
            message: None,
            frame: None,
            dom_snapshot: None,
            network: Some(NetworkTraceDetail {
                resource_type: Some("fetch".to_owned()),
                mime_type: Some("application/json".to_owned()),
                body_size: Some(64),
                tier: Some("browser".to_owned()),
                request_headers: vec![(
                    "authorization".to_owned(),
                    "Bearer %api_token%".to_owned(),
                )],
                response_headers: vec![("content-type".to_owned(), "application/json".to_owned())],
            }),
        },
        TimelineRecord {
            seq: 5,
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
            message: Some("checkout warning with %api_token%".to_owned()),
            frame: None,
            dom_snapshot: None,
            network: None,
        },
    ];
    let segment_bytes = encode_jsonl(&main_records);

    let mut requests_bytes = serde_json::to_vec(&json!({
        "seq": 6,
        "timestamp": "2026-01-05T09:00:06Z",
        "event": "page.request_failed",
        "data": {
            "page_id": "page-1",
            "url": "https://blocked.goodfetch.test/telemetry?k=%api_token%",
            "method": "POST",
            "failure": { "error": { "code": "egress_refused" } }
        }
    }))
    .expect("invariant: request log line serializes");
    requests_bytes.push(b'\n');

    // Synthesize `trace.har` via the production HAR builder from a temporary folder.
    let staging = tempfile::tempdir().expect("invariant: temp dir is writable");
    let trace_dir = staging.path().join("trace");
    std::fs::create_dir_all(&trace_dir).expect("invariant: trace dir created");
    std::fs::write(trace_dir.join("segment-000001.jsonl"), &segment_bytes)
        .expect("invariant: segment written");
    std::fs::write(trace_dir.join("requests.jsonl"), &requests_bytes)
        .expect("invariant: requests written");
    let har_bytes = har::build_har(staging.path())
        .expect("invariant: build_har succeeds")
        .expect("invariant: network records produce HAR");

    let (zip_bytes, manifest) = build_trace_archive(ArchiveBuildInput {
        run_id: RunId::parse("run-trace-compat").expect("invariant: valid RunId"),
        ended: true,
        plan_only: false,
        masking_status: TraceMaskingStatus::CaptureMasked,
        redaction_enabled: true,
        gaps: vec![TraceGap {
            from_seq: 10,
            to_seq: 11,
            reason: TraceGapReason::FramesEvicted,
            dropped_entries: Some(2),
            evicted_bytes: Some(4096),
            recorded_at: Some("2026-01-05T09:00:07Z".to_owned()),
        }],
        no_trace: None,
        members: vec![
            ("segment-000001.jsonl".to_owned(), segment_bytes),
            ("requests.jsonl".to_owned(), requests_bytes),
            ("trace.har".to_owned(), har_bytes),
        ],
    })
    .expect("invariant: build_trace_archive succeeds");

    let mut manifest_json =
        serde_json::to_vec_pretty(&manifest).expect("invariant: manifest serializes");
    manifest_json.push(b'\n');
    std::fs::write(output_dir.join("trace.zip"), zip_bytes)
        .expect("invariant: output folder is writable");
    std::fs::write(output_dir.join("manifest.json"), manifest_json)
        .expect("invariant: output folder is writable");

    // Second fixture covering `no_trace` (`storage_critical`), `stopped.json`,
    // and `plan.json` while keeping pre-stop steps readable as a Timeline.
    let stopped_records = vec![TimelineRecord {
        seq: 1,
        kind: TimelineKind::Action,
        timestamp: "2026-01-05T09:00:01Z".to_owned(),
        page_id: Some("page-1".to_owned()),
        name: Some("page.goto".to_owned()),
        url: Some("https://shop.goodfetch.test/start".to_owned()),
        duration_ms: Some(18),
        outcome: Some("ok".to_owned()),
        status: None,
        method: None,
        level: None,
        message: None,
        frame: None,
        dom_snapshot: None,
        network: None,
    }];
    let stopped_segment = encode_jsonl(&stopped_records);
    let mut stopped_files = BTreeMap::new();
    stopped_files.insert("trace/segment-000001.jsonl".to_owned(), 1);
    let stopped_info = TraceStopped {
        mark: "no_trace".to_owned(),
        reason: "storage_critical".to_owned(),
        folder: "runs/run-trace-stopped-compat/trace".to_owned(),
        stopped_at: "2026-01-05T09:00:02Z".to_owned(),
        files: stopped_files,
    };
    let stopped_json =
        serde_json::to_vec_pretty(&stopped_info).expect("invariant: TraceStopped serializes");
    let plan_json = serde_json::to_vec_pretty(&json!({
        "plan": "compat-plan",
        "token": "%api_token%"
    }))
    .expect("invariant: plan json serializes");

    let (stopped_zip, stopped_manifest) = build_trace_archive(ArchiveBuildInput {
        run_id: RunId::parse("run-trace-stopped-compat").expect("invariant: valid RunId"),
        ended: true,
        plan_only: false,
        masking_status: TraceMaskingStatus::CaptureMasked,
        redaction_enabled: true,
        gaps: vec![TraceGap {
            from_seq: 2,
            to_seq: 2,
            reason: TraceGapReason::CriticalStorage,
            dropped_entries: Some(1),
            evicted_bytes: Some(0),
            recorded_at: Some("2026-01-05T09:00:02Z".to_owned()),
        }],
        no_trace: Some(NoTraceMark {
            mark: "no_trace".to_owned(),
            reason: "storage_critical".to_owned(),
            folder: Some("runs/run-trace-stopped-compat/trace".to_owned()),
            stopped_at: Some("2026-01-05T09:00:02Z".to_owned()),
        }),
        members: vec![
            ("segment-000001.jsonl".to_owned(), stopped_segment),
            ("stopped.json".to_owned(), stopped_json),
            ("plan.json".to_owned(), plan_json),
        ],
    })
    .expect("invariant: stopped build_trace_archive succeeds");

    let mut stopped_manifest_json =
        serde_json::to_vec_pretty(&stopped_manifest).expect("invariant: manifest serializes");
    stopped_manifest_json.push(b'\n');
    std::fs::write(output_dir.join("stopped-trace.zip"), stopped_zip)
        .expect("invariant: output folder is writable");
    std::fs::write(
        output_dir.join("stopped-manifest.json"),
        stopped_manifest_json,
    )
    .expect("invariant: output folder is writable");
}
