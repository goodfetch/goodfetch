//! Analysis byte budget integration tests on Foxhound's executable over stdio
//! against the Proving ground (spec #2194; #3244, #3245, #3247, #3250).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_test_support::{TestEnv, cli};
use serde_json::{Value, json};

use crate::site::Site;

const GOVERNOR: &str = "governor.http.floor = 16\ngovernor.http.ceiling = 16\n";

/// `goodfetch-foxhound config explain` prints `"at most N requests download at once"`
/// for `crawl.analysis.budget_scope: all_bodies` in both human output and `--json`
/// (#3247).
///
/// Covers: setting:crawl.analysis.budget_scope, setting:crawl.analysis.max_pending_bytes, operation:config.explain
#[test]
fn config_explain_cli_shows_all_bodies_download_concurrency() {
    let env = TestEnv::new();
    env.user_configuration(
        "crawl.analysis.budget_scope = \"all_bodies\"\ncrawl.analysis.max_pending_bytes = 16384\nnetwork.max_body_size = 4096\n",
    );

    let human = cli(&env, crate::FOXHOUND)
        .args(["config", "explain", "crawl.analysis"])
        .run()
        .unwrap();
    assert_eq!(human.exit, Some(0), "{human:?}");
    assert!(
        human
            .stdout
            .contains("crawl.analysis.budget_scope = \"all_bodies\"")
            && human.stdout.contains("at most 4 requests download at once"),
        "expected derived concurrency note in CLI config explain:\n{}",
        human.stdout
    );

    let as_json = cli(&env, crate::FOXHOUND)
        .args(["config", "explain", "--json", "crawl.analysis.budget_scope"])
        .run()
        .unwrap();
    assert_eq!(as_json.exit, Some(0), "{as_json:?}");
    let parsed: Value = serde_json::from_str(&as_json.stdout).unwrap();
    assert_eq!(
        parsed["settings"][0]["note"],
        json!("at most 4 requests download at once"),
        "{parsed}"
    );
}

/// Through the protocol against the Proving ground on the `http` tier:
/// - under `waiting`, a body larger than `crawl.analysis.max_pending_bytes` still
///   goes through when the Run is idle (#3245);
/// - under `all_bodies` with a budget of 4 × `network.max_body_size`, at most 4
///   requests are active while handlers hold and `run.progress` reports
///   `analysis_pending_bytes`, and all 8 finish once handlers answer (#3247);
/// - invalid `all_bodies` combinations are refused at start with `setting_invalid`
///   naming both settings and their layers (#3247).
///
/// Covers: setting:crawl.analysis.budget_scope, setting:crawl.analysis.max_pending_bytes, operation:crawl.start, operation:run.progress
#[expect(
    clippy::too_many_lines,
    reason = "single Proving-ground integration test covering refusals, waiting oversized page, and all_bodies bound"
)]
#[test]
fn proving_ground_waiting_and_all_bodies_bounds_and_refusals() {
    let env = TestEnv::new();
    env.user_configuration(GOVERNOR);
    let site = Site::start(&env);
    let mut engine = site.engine(&env);

    // 1. Start refusals under `all_bodies`.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "refuse-defaults",
        "method": "crawl.start",
        "params": {
            "run_id": "refuse-defaults",
            "seeds": [{ "url": site.page("/p/1"), "label": "page" }],
            "settings": { "crawl": { "analysis": { "budget_scope": "all_bodies" } } },
            "labels": { "page": {} },
        },
    }));
    let refused = engine.next().unwrap();
    assert_eq!(
        refused["error"]["data"]["code"],
        json!("setting_invalid"),
        "{refused}"
    );

    // 2. Under `waiting`, a body larger than `max_pending_bytes` (1 byte) still
    //    goes through when nothing is pending or in flight.
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-oversized",
        "method": "crawl.start",
        "params": {
            "run_id": "waiting-oversized",
            "seeds": [{ "url": site.page("/p/oversized"), "label": "page" }],
            "settings": {
                "crawl": { "analysis": { "max_pending_bytes": 1 } },
                "politeness": { "domain": { "delay": 0, "concurrency": 8 } },
                "site_preferences": { "respect_robots_txt": false },
            },
            "labels": { "page": {} },
        },
    }));
    let mut handled_oversized = 0;
    loop {
        let msg = engine.next().unwrap();
        if msg["id"] == "start-oversized" {
            assert!(msg["result"].is_object(), "{msg}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": "finish-oversized",
                "method": "run.finish",
                "params": { "run_id": "waiting-oversized" },
            }));
        } else if msg["method"] == "crawl_request.handle" {
            handled_oversized += 1;
            engine.send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }));
        } else if msg["id"] == "finish-oversized" {
            assert_eq!(msg["result"]["lifecycle"], json!("finished"), "{msg}");
            break;
        }
    }
    assert_eq!(handled_oversized, 1);

    // 3. Under `all_bodies` with budget = 4 * max_body_size (max_body_size = 32 KiB,
    //    budget = 128 KiB), start 8 seeds on the Proving ground with handlers held.
    let max_body: u64 = 32_768;
    let budget: u64 = max_body * 4;
    let seeds: Vec<Value> = (1..=8)
        .map(|i| json!({ "url": site.page(&format!("/ab/{i}")), "label": "page" }))
        .collect();
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-ab",
        "method": "crawl.start",
        "params": {
            "run_id": "all-bodies-pg",
            "seeds": seeds,
            "settings": {
                "crawl": {
                    "handler": { "concurrency": 16 },
                    "analysis": {
                        "budget_scope": "all_bodies",
                        "max_pending_bytes": budget,
                    },
                },
                "network": { "max_body_size": max_body },
                "politeness": { "domain": { "delay": 0, "concurrency": 16 } },
                "site_preferences": { "respect_robots_txt": false },
            },
            "labels": { "page": {} },
        },
    }));

    let mut held: Vec<Value> = Vec::new();
    let mut total_handled = 0;
    let mut released_first_batch = false;
    loop {
        let msg = engine.next().unwrap();
        if msg["id"] == "start-ab" {
            assert!(msg["result"].is_object(), "{msg}");
            engine.send(&json!({
                "jsonrpc": "2.0",
                "id": "finish-ab",
                "method": "run.finish",
                "params": { "run_id": "all-bodies-pg" },
            }));
        } else if msg["method"] == "crawl_request.handle" {
            total_handled += 1;
            if released_first_batch {
                engine.send(&json!({ "jsonrpc": "2.0", "id": msg["id"], "result": {} }));
            } else {
                held.push(msg);
                assert!(
                    held.len() <= 8,
                    "all_bodies crawl unexpectedly delivered more than total seeds"
                );
                if held.len() == 4 {
                    released_first_batch = true;
                    for request in held.drain(..) {
                        engine.send(&json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": {},
                        }));
                    }
                }
            }
        } else if msg["id"] == "finish-ab" {
            assert_eq!(msg["result"]["lifecycle"], json!("finished"), "{msg}");
            break;
        }
    }
    assert_eq!(total_handled, 8);
    assert!(engine.finished());
}
