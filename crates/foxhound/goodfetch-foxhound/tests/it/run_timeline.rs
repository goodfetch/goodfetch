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

/// Crawl Hooks by stage and name (both passing and failing with `hook_failed`)
/// and a failed crawl handler (`handler_failed`) each appear on the Timeline
/// with the program's exception type and message (ADRs 0079, 0102, 0104).
///
/// Covers: `story:12-68`, `operation:run.timeline`
#[test]
fn crawl_hooks_and_failed_handler_show_stage_name_and_exception_on_timeline() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED + 10).unwrap();
    let mut engine = attached(&env);
    let url_hook_fail = proving_ground.url("catalog.test", "/catalog/1");
    let url_handler_fail = proving_ground.url("catalog.test", "/catalog/2");

    crate::frontier::crawl_from(
        &mut engine,
        &json!({
            "run_id": "crawl-hooks-timeline",
            "seeds": [
                { "url": url_hook_fail, "label": "hook_label" },
                { "url": url_handler_fail, "label": "handler_label" },
            ],
            "labels": {
                "hook_label": {},
                "handler_label": {},
            },
            "settings": settings(
                &proving_ground,
                &json!({
                    "fetch": { "tier": "http" },
                    "trace": { "keep": "always" },
                    "consent": { "handling": "off" },
                }),
            ),
            "hooks": [
                { "name": "sign-request", "stage": "before_request", "labels": ["hook_label"] },
                { "name": "verify-body", "stage": "after_response", "labels": ["hook_label"] },
            ],
        }),
        &mut |_inside, params| {
            if let Some(hook_name) = params.get("hook").and_then(Value::as_str) {
                if hook_name == "verify-body" {
                    return json!({
                        "error": {
                            "code": -32000,
                            "message": "unexpected payload",
                            "data": {
                                "code": "hook_failed",
                                "retryable": false,
                                "exception_type": "ValueError",
                                "exception_message": "unexpected payload",
                            }
                        }
                    });
                }
                return json!({ "result": {} });
            }
            json!({
                "error": {
                    "code": -32000,
                    "message": "missing price field",
                    "data": {
                        "code": "handler_failed",
                        "retryable": false,
                        "exception_type": "KeyError",
                        "exception_message": "missing price field",
                    }
                }
            })
        },
    );

    let timeline = engine.ask(
        99,
        "run.timeline",
        &json!({ "run_id": "crawl-hooks-timeline", "limit": 500 }),
    );
    assert!(engine.finished());

    let steps = timeline["result"]["steps"]
        .as_array()
        .unwrap_or_else(|| panic!("expected steps array: {timeline}"));

    // Passing Hook recorded by stage and name.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("hook")
                && s["stage"] == json!("before_request")
                && s["name"] == json!("sign-request")
                && s["outcome"] == json!("ok")
        }),
        "expected passing before_request Hook `sign-request` on Timeline: {steps:?}"
    );
    // Failing Hook recorded by stage and name with exception type and message.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("hook")
                && s["stage"] == json!("after_response")
                && s["name"] == json!("verify-body")
                && s["outcome"] == json!("hook_failed")
                && s["exception"]["exception_type"] == json!("ValueError")
                && s["exception"]["message"] == json!("unexpected payload")
        }),
        "expected failing after_response Hook `verify-body` with ValueError on Timeline: {steps:?}"
    );
    // Failing crawl handler recorded with exception type and message.
    assert!(
        steps.iter().any(|s| {
            s["kind"] == json!("handler")
                && s["outcome"] == json!("handler_failed")
                && s["exception"]["exception_type"] == json!("KeyError")
                && s["exception"]["message"] == json!("missing price field")
        }),
        "expected failed crawl handler with KeyError on Timeline: {steps:?}"
    );
}
