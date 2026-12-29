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
