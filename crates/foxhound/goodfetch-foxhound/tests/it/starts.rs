//! Client start validation on Foxhound (`run.start` and `crawl.start`,
//! ADR 0036): Schedule reserved tags are refused from Clients with
//! `invalid_params` naming the tag before any Run begins, while
//! non-reserved tags start cleanly.

use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::json;

use super::code_free_resume::{answered, run_folder, session};

/// Every Schedule reserved tag (`goodfetch.schedule:*`, `occurrence`,
/// `trigger`, `creator`, `role`) is refused from a Client on both
/// `run.start` and `crawl.start` with `invalid_params` naming the tag
/// before any Run begins (ADR 0036).
///
/// Covers: `story:3-173`
#[rstest]
/// Covers: `operation:run.start`
#[case::run_schedule("run.start", "goodfetch.schedule:nightly")]
/// Covers: `operation:run.start`
#[case::run_occurrence("run.start", "goodfetch.occurrence:2026-11-30T00:00:00Z")]
/// Covers: `operation:run.start`
#[case::run_trigger("run.start", "goodfetch.trigger:time")]
/// Covers: `operation:run.start`
#[case::run_creator("run.start", "goodfetch.creator:ada")]
/// Covers: `operation:run.start`
#[case::run_role("run.start", "goodfetch.role:watch")]
/// Covers: `operation:crawl.start`
#[case::crawl_schedule("crawl.start", "goodfetch.schedule:nightly")]
/// Covers: `operation:crawl.start`
#[case::crawl_occurrence("crawl.start", "goodfetch.occurrence:2026-11-30T00:00:00Z")]
/// Covers: `operation:crawl.start`
#[case::crawl_trigger("crawl.start", "goodfetch.trigger:time")]
/// Covers: `operation:crawl.start`
#[case::crawl_creator("crawl.start", "goodfetch.creator:ada")]
/// Covers: `operation:crawl.start`
#[case::crawl_role("crawl.start", "goodfetch.role:watch")]
fn a_clients_start_refuses_every_schedules_reserved_tag(#[case] method: &str, #[case] tag: &str) {
    let env = TestEnv::new();
    let run_id = "refused-reserved-tag";
    let params = match method {
        "crawl.start" => json!({
            "run_id": run_id,
            "seeds": [{ "url": "http://site.test/a", "label": "page" }],
            "datasets": [],
            "extraction": { "formats": { "links": true } },
            "tags": [tag],
        }),
        _ => json!({ "run_id": run_id, "tags": ["nightly", tag] }),
    };

    let replies = session(
        env.home(),
        env.start_time(),
        env.seed(),
        &[(method, params)],
    );
    let reply = &replies[0];
    let message = reply["error"]["message"].as_str().unwrap_or_default();

    assert_eq!(
        (
            answered(reply),
            message.contains(tag),
            run_folder(env.home(), run_id).exists(),
        ),
        ("invalid_params", true, false),
        "reserved tag `{tag}` on `{method}` must fail before creating a Run: {reply}"
    );
}

/// Non-reserved tags, including a Recipe's tag, start cleanly from a Client
/// and finish as normal (ADR 0036).
///
/// Covers: `story:3-173`, `operation:run.start`
#[test]
fn a_clients_start_accepts_non_reserved_tags() {
    let env = TestEnv::new();
    let replies = session(
        env.home(),
        env.start_time(),
        env.seed(),
        &[
            (
                "run.start",
                json!({ "run_id": "allowed-tags", "tags": ["nightly", "goodfetch.recipe:prices"] }),
            ),
            ("run.finish", json!({ "run_id": "allowed-tags" })),
        ],
    );

    assert_eq!(
        (answered(&replies[0]), &replies[1]["result"]["lifecycle"]),
        ("new", &json!("finished"))
    );
}
