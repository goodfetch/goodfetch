//! A refused revisit ends without sending and can run again after the hold.
use std::time::Duration;

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_protocol::point_in_time::from_rfc3339;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::{Reply, advance, crawl, dependencies, progress_matching, seed};

const FIRST: &str = "https://shop.test/first";
const SECOND: &str = "https://shop.test/second";
const HOLD: &str = "2026-01-05T09:00:40Z";
const RUN: &str = "refused-visit";

fn handler(params: &Value) -> Reply {
    if params["crawl_request"]["url"] == FIRST && params["attempt"] == 2 {
        return Reply::FailsWith(
            "response_unavailable",
            true,
            json!({ "status": 503, "retry_after": HOLD }),
        );
    }
    Reply::Records(Vec::new())
}

fn label(interval: u64) -> Value {
    json!({ "settings": { "revisit": {
        "policy": { "kind": "every", "interval": interval },
        "change_check": "none",
        "on_error": 15_000
    }}})
}

/// Covers: `setting:politeness.retry_after.max`, `setting:revisit.on_error`, `operation:run.failed_requests`
#[test]
fn a_refused_revisit_recovers_once_after_its_sites_deadline() {
    let env = TestEnv::new();
    crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": RUN,
                        "seeds": [seed(FIRST), { "url": SECOND, "label": "later" }],
                        "labels": { "page": label(5_000), "later": label(10_000) },
                        "settings": {
                            "crawl": { "continuous": { "enabled": true }, "retry": { "max": 0 } },
                            "politeness": {
                                "retry_after": { "max": 5_000 },
                                "backoff": { "initial": 500, "max": 1_000 }
                            }
                        }
                    }),
                    &mut handler,
                )
                .await;
            assert!(started["error"].is_null(), "{started}");
            let idle = |p: &Value| p["idle"] == true;
            progress_matching(client, RUN, idle, &mut handler).await;
            let second_id = client
                .handled
                .iter()
                .find(|p| p["crawl_request"]["url"] == SECOND)
                .unwrap()["crawl_request"]["id"]
                .clone();
            advance(Duration::from_secs(5)).await;
            let first = progress_matching(client, RUN, idle, &mut handler).await;
            assert_eq!(first["requests"]["failed"], 1, "{first}");
            advance(Duration::from_secs(5)).await;
            let held = progress_matching(client, RUN, idle, &mut handler).await;
            assert_eq!(held["requests"]["failed"], 2, "{held}");
            assert_eq!(client.handled.len(), 3);
            let failed = client
                .call(
                    "run.failed_requests",
                    json!({ "run_id": RUN }),
                    &mut handler,
                )
                .await;
            let requests = failed["result"]["requests"].as_array().unwrap();
            assert_eq!(requests.len(), 2);
            let second = requests
                .iter()
                .find(|r| r["request"]["url"] == SECOND)
                .unwrap();
            assert_eq!(second["request"]["id"], second_id);
            assert_eq!(second["error"]["code"], "response_unavailable");
            let details = &second["error"]["details"];
            assert_eq!(details.get("status"), Some(&Value::Null));
            assert_eq!(details["retry_after"], HOLD);
            assert_eq!(
                from_rfc3339(held["next_due_at"].as_str().unwrap()).unwrap(),
                from_rfc3339(HOLD).unwrap()
            );

            advance(Duration::from_secs(30)).await;
            let recovered = progress_matching(client, RUN, idle, &mut handler).await;
            assert_eq!(recovered["requests"]["succeeded"], 2, "{recovered}");
            assert_eq!(client.handled.len(), 5);
            let sent = &client.handled[3..];
            assert!(
                sent.iter()
                    .any(|params| params["crawl_request"]["id"] == second_id
                        && params["attempt"] == 3)
            );
            let report = client
                .call("run.finish", json!({ "run_id": RUN }), &mut handler)
                .await;
            assert_eq!(report["result"]["completeness"], "complete", "{report}");
        },
    );
}
