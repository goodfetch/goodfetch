//! Non-browser HTTP fetch-tier Run trace Timeline integration test on
//! Foxhound's executable (ADRs 0031, 0093, 0094; issue #1026): a crawl under a
//! forced `http` tier emits `kind == "network"`, `level == "http"`,
//! `name == "fetch"`, `status == 200` Timeline steps and commits its SQLite
//! `trace_segments` row with zero browser launch.
#![expect(
    clippy::disallowed_methods,
    reason = "integration test inspects the ended Run's SQLite trace_segments table"
)]

use goodfetch_test_support::{ProvingGround, TestEnv};
use serde_json::{Value, json};

use crate::fetch_tiers::settings;
use crate::frontier::crawl_declaring;
use crate::{attached, run_file};

/// The Proving ground's seed for Foxhound Run trace Timeline tests.
const SEED: u64 = 1026;

/// Covers: `story:12-65`, `operation:run.timeline`, `setting:trace.keep`
#[test]
fn forced_http_fetch_tier_records_network_timeline_without_launching_a_browser() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    // `attached` provides no browser cache, so any browser launch would fail.
    let mut engine = attached(&env);
    let listing = proving_ground.url("catalog.test", "/catalog/1");

    let mut handled_tiers = Vec::new();
    crawl_declaring(
        &mut engine,
        "http-timeline",
        &[json!({ "url": listing, "label": "page" })],
        &json!({ "page": {} }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "http" },
                "trace": { "keep": "always" },
                "consent": { "handling": "off" },
            }),
        ),
        &mut |_inside, handle| {
            handled_tiers.push(handle["tier"].clone());
            json!({ "result": {} })
        },
    );
    assert_eq!(handled_tiers, vec![json!("http")]);

    let timeline = engine.ask(99, "run.timeline", &json!({ "run_id": "http-timeline" }));
    assert!(engine.finished());

    let result = &timeline["result"];
    assert!(result["no_trace"].is_null(), "{timeline}");
    assert_eq!(result["ended"], json!(true), "{timeline}");
    let steps = result["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("expected steps array: {timeline}"));
    let fetch_step = steps
        .iter()
        .find(|step| {
            step["kind"] == "network"
                && step["level"] == "http"
                && step["name"] == "fetch"
                && step["status"] == 200
                && step["url"] == listing
        })
        .unwrap_or_else(|| panic!("expected HTTP fetch-tier network step in timeline: {timeline}"));
    assert_eq!(
        (
            fetch_step["frame"].clone(),
            fetch_step["dom_snapshot"].clone()
        ),
        (Value::Null, Value::Null),
        "non-browser HTTP fetch step must have no visual frame or DOM snapshot: {fetch_step}"
    );

    let db = run_file(&env, "http-timeline");
    let segment_count: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM trace_segments WHERE closed = 1 AND entry_count > 0 AND bytes > 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let trace_keep: String = db
        .query_row(
            "SELECT trace_keep FROM trace_meta WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        segment_count >= 1,
        "expected >= 1 closed trace_segments row, got {segment_count}"
    );
    assert_eq!(trace_keep, "always");
}

/// A Continuous crawl under a tight `trace.max_size` evicts oldest diagnostic
/// segments live at segment rollover boundaries before `run.finish`, keeps the
/// most recent segments under the cap, and marks `segments_evicted` gaps both
/// live and in SQLite `trace_gaps` (ADRs 0031 and 0140; #1038).
///
/// Covers: `story:12-71`, `setting:trace.max_size`, `setting:trace.keep`
#[test]
fn continuous_crawl_evicts_oldest_trace_segments_live_under_small_max_size() {
    use goodfetch_test_client::HomeLayout;

    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let mut engine = attached(&env);

    let run_id = "continuous-cap";
    let cap_bytes: u64 = 20 * 1024;
    let total_seeds: usize = 50;
    let seeds: Vec<Value> = (1..=total_seeds)
        .map(|i| {
            json!({
                "url": proving_ground.url("catalog.test", &format!("/products/P-{i:04}")),
                "label": "page",
            })
        })
        .collect();
    let start_params = json!({
        "run_id": run_id,
        "seeds": seeds,
        "labels": { "page": {} },
        "settings": settings(
            &proving_ground,
            &json!({
                "crawl": {
                    "continuous": { "enabled": true },
                    "handler": { "concurrency": 1 },
                },
                "fetch": { "tier": "http" },
                "trace": { "keep": "always", "max_size": cap_bytes },
                "consent": { "handling": "off" },
                "politeness": { "domain": { "delay": 0, "concurrency": 1 } },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
    });

    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": start_params,
    }));

    let mut handled = 0_usize;
    let mut live_timeline: Option<Value> = None;
    let mut finish_sent = false;
    let finish_reply = loop {
        let message = engine
            .next()
            .expect("Foxhound engine closed before continuous crawl ended");
        if message["method"] == "crawl_request.handle" {
            handled += 1;
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            }));
            if handled == total_seeds && live_timeline.is_none() {
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "live-tl",
                    "method": "run.timeline",
                    "params": { "run_id": run_id, "limit": 500 },
                }));
            }
        } else if message["id"] == "start" {
            assert_eq!(message["result"]["run_id"], json!(run_id), "{message}");
        } else if message["id"] == "live-tl" {
            live_timeline = Some(message);
            if !finish_sent {
                finish_sent = true;
                engine.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish",
                    "method": "run.finish",
                    "params": { "run_id": run_id },
                }));
            }
        } else if message["id"] == "finish" {
            break message;
        }
    };
    assert_eq!(
        finish_reply["result"]["lifecycle"],
        json!("finished"),
        "{finish_reply}"
    );

    let live_tl = live_timeline.expect("expected live run.timeline before run.finish");
    assert_eq!(
        live_tl["result"]["ended"],
        json!(false),
        "live continuous crawl Timeline must report ended=false: {live_tl}"
    );
    assert!(
        live_tl["result"]["gaps"].as_array().is_some_and(|gaps| gaps
            .iter()
            .any(|g| g["reason"] == json!("segments_evicted"))),
        "Continuous crawl must evict oldest segments live at rollover boundaries: {live_tl}"
    );

    let final_tl = engine.ask(
        99,
        "run.timeline",
        &json!({ "run_id": run_id, "limit": 500 }),
    );
    assert!(engine.finished());
    assert_eq!(final_tl["result"]["ended"], json!(true), "{final_tl}");
    assert!(
        final_tl["result"]["gaps"]
            .as_array()
            .is_some_and(|gaps| gaps
                .iter()
                .any(|g| g["reason"] == json!("segments_evicted"))),
        "final Timeline must carry segments_evicted gap: {final_tl}"
    );
    let final_steps = final_tl["result"]["steps"].as_array().unwrap();
    assert!(!final_steps.is_empty(), "most recent steps must survive");
    assert!(
        final_steps.len() < total_seeds,
        "oldest steps must have been evicted under {cap_bytes} B cap (got {} steps)",
        final_steps.len()
    );

    let trace_dir = HomeLayout::of(env.home()).run_folder(run_id).join("trace");
    let on_disk_bytes: u64 = std::fs::read_dir(&trace_dir)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name().to_str().is_some_and(|n| {
                n.starts_with("segment-")
                    && std::path::Path::new(n)
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
            })
        })
        .map(|e| e.metadata().unwrap().len())
        .sum();
    assert!(
        on_disk_bytes <= cap_bytes,
        "on-disk segments ({on_disk_bytes} B) must stay <= {cap_bytes} B"
    );

    let db = run_file(&env, run_id);
    let gap_rows: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM trace_gaps WHERE reason = 'segments_evicted'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(gap_rows >= 1, "expected indexed trace_gaps rows in SQLite");
}
