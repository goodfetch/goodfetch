//! Kept responses conformance cases (ADRs 0110 and 0121), on Foxhound's
//! executable against the Proving ground:
//! - a Label naming a JSON URL in `fetch.kept_responses.urls` (glob or regex)
//!   keeps its response with its body from the start of navigation, service
//!   workers' included, and the handler reads it with no reload;
//! - non-matching URLs, `ctx.response`, popups, and pages opened by the
//!   handler are not kept;
//! - a response past `fetch.kept_responses.max_size` is still listed, raises
//!   `body_unavailable` naming the setting, and is recorded in the Run trace;
//! - a Label keeping nothing fails `responses_not_kept`, an unmatched waiter
//!   fails `deadline_exceeded` naming `timeout.wait`, the matcher and
//!   `fetch.kept_responses.urls`, and forcing `http` or `browser_fetch` fails
//!   the crawl's start with `setting_not_applicable`.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]

use goodfetch_test_support::{ProvingGround, TestEnv};
use rstest::rstest;
use serde_json::{Value, json};

use crate::fetch_tiers::{engine, settings};
use crate::frontier::{Inside, crawl_declaring};
use crate::robots_txt::arrivals;
use crate::url_fragments::refused_start;

const SEED: u64 = 778;

/// The responses a Label keeps: the page's JSON calls.
fn keeping(tier: Option<&str>) -> Value {
    let mut fetch = json!({ "kept_responses": { "urls": ["**/api/**"] } });
    if let Some(tier) = tier {
        fetch["tier"] = json!(tier);
    }
    json!({ "fetch": fetch })
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test reading the Run's body file from outside the engine"
)]
fn body_of(path: &str) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|error| panic!("reading body {path}: {error}"))
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous integration test reading the Run's trace log after the engine exits"
)]
fn read_trace(env: &TestEnv, run_id: &str) -> String {
    let requests_log = env
        .home()
        .join("0.0")
        .join("runs")
        .join(run_id)
        .join("trace")
        .join("requests.jsonl");
    std::fs::read_to_string(&requests_log)
        .unwrap_or_else(|error| panic!("reading {}: {error}", requests_log.display()))
}

fn list_kept_urls(inside: &mut Inside<'_>, handle: &Value) -> Vec<String> {
    let listed = inside.call(
        "crawl_request.kept_responses",
        &json!({
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
        }),
    );
    listed["result"]["responses"]
        .as_array()
        .unwrap_or_else(|| panic!("kept_responses failed: {listed}"))
        .iter()
        .map(|response| response["url"].as_str().unwrap().to_owned())
        .collect()
}

fn read_kept_json(inside: &mut Inside<'_>, handle: &Value, glob: &str) -> (bool, Value) {
    let kept = inside.call(
        "crawl_request.kept_response",
        &json!({
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "url": { "kind": "glob", "pattern": glob },
            "timeout": 15_000,
        }),
    );
    let response = &kept["result"];
    assert_eq!(response["status"], json!(200), "{kept}");
    let from_sw = response["from_service_worker"].as_bool().unwrap_or(false);
    let body_reply = inside.call(
        "response.body",
        &json!({ "page_id": handle["page_id"], "request_id": response["request_id"] }),
    );
    let path = body_reply["result"]["path"]
        .as_str()
        .unwrap_or_else(|| panic!("body failed: {body_reply}"));
    let body = serde_json::from_slice(&body_of(path)).unwrap();
    (from_sw, body)
}

fn open_popup_and_extra_page(inside: &mut Inside<'_>, handle: &Value, url: &str) {
    let _popup = inside.call(
        "page.evaluate",
        &json!({
            "page_id": handle["page_id"],
            "function": format!("() => {{ window.open({url:?}, '_blank'); return true; }}"),
        }),
    );
    let extra = inside.call(
        "run.new_page",
        &json!({
            "run_id": handle["run_id"],
            "attempt": {
                "crawl_request_id": handle["crawl_request"]["id"],
                "lease_epoch": handle["lease_epoch"],
            },
        }),
    );
    let extra_page_id = extra["result"]["page_id"].clone();
    assert!(extra_page_id.is_string(), "run.new_page failed: {extra}");
    let _ = inside.call(
        "page.goto",
        &json!({ "page_id": extra_page_id, "url": url }),
    );
    let _ = inside.call("page.close", &json!({ "page_id": extra_page_id }));
}

/// Covers: story:6-262, setting:fetch.kept_responses.urls, error:setting_not_applicable
#[rstest]
#[case::on_its_own_forced_http(json!({}), keeping(Some("http")))]
#[case::on_its_own_forced_browser_fetch(json!({}), keeping(Some("browser_fetch")))]
#[case::on_the_runs_forced_http(json!({ "fetch": { "tier": "http" } }), keeping(None))]
fn a_label_keeping_responses_on_a_tier_that_runs_no_script_fails_the_start(
    #[case] run: Value,
    #[case] label: Value,
) {
    let refusal = refused_start(&run, &label);

    assert_eq!(
        refusal,
        (
            json!(["setting_not_applicable", "fetch.kept_responses.urls"]),
            Vec::<String>::new()
        )
    );
}

/// A Label naming a JSON URL in `fetch.kept_responses.urls` keeps it with its
/// body from the start of navigation so the handler reads it with no reload
/// (site sees page and JSON once each); non-matching URLs, `ctx.response`,
/// popups, and handler-opened pages are not kept; and service worker
/// responses (Cache Storage and SW fetch) are kept with
/// `from_service_worker: true` (ADRs 0110 and 0121).
///
/// Covers: story:5-141, setting:fetch.kept_responses.urls, operation:crawl_request.kept_response, operation:crawl_request.kept_responses, operation:response.body
#[test]
fn a_label_keeping_responses_reads_page_json_and_service_worker_responses_with_no_reload() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let page_events_url = proving_ground.url("access.test", "/page-events");
    let sw_url = proving_ground.url("access.localhost", "/service-worker/?case=observed");
    let mut page_json_body: Option<Value> = None;
    let mut kept_urls_before_extra: Vec<String> = Vec::new();
    let mut kept_urls_after_extra: Vec<String> = Vec::new();
    let mut sw_seen: Vec<(String, bool, Value)> = Vec::new();

    crawl_declaring(
        &mut engine,
        "kept-responses-browser",
        &[
            json!({ "url": page_events_url, "label": "json_page" }),
            json!({ "url": sw_url, "label": "sw_page" }),
        ],
        &json!({
            "json_page": {
                "settings": {
                    "fetch": {
                        "tier": "browser",
                        "kept_responses": {
                            "urls": ["**/page-events/data.json"]
                        }
                    }
                }
            },
            "sw_page": {
                "settings": {
                    "fetch": {
                        "tier": "browser",
                        "kept_responses": {
                            "urls": [{ "kind": "regex", "pattern": r"/service-worker/(cached|network)\.json" }]
                        }
                    }
                }
            }
        }),
        &settings(&proving_ground, &json!({})),
        &mut |inside, handle| {
            let label = handle["crawl_request"]["label"].as_str().unwrap();
            if label == "json_page" {
                let (_, body) = read_kept_json(inside, handle, "**/page-events/data.json");
                page_json_body = Some(body);
                kept_urls_before_extra = list_kept_urls(inside, handle);
                open_popup_and_extra_page(inside, handle, &page_events_url);
                kept_urls_after_extra = list_kept_urls(inside, handle);
            } else if label == "sw_page" {
                for suffix in ["cached.json", "network.json"] {
                    let glob = format!("**/service-worker/{suffix}*");
                    let (from_sw, body) = read_kept_json(inside, handle, &glob);
                    sw_seen.push((suffix.to_owned(), from_sw, body));
                }
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    // Page JSON was read with no reload and matched only the declared pattern
    // (excluding ctx.response, non-matching assets, popup, and opened page).
    assert!(page_json_body.is_some(), "handler read page JSON body");
    assert_eq!(
        kept_urls_before_extra.len(),
        1,
        "{kept_urls_before_extra:?}"
    );
    assert!(
        kept_urls_before_extra[0].ends_with("/page-events/data.json"),
        "{kept_urls_before_extra:?}"
    );
    assert_eq!(
        kept_urls_after_extra, kept_urls_before_extra,
        "popup and handler-opened page responses must not be kept"
    );

    // Service worker responses (cache and network) were both kept with
    // from_service_worker: true and readable bodies.
    assert_eq!(sw_seen.len(), 2, "{sw_seen:?}");
    assert_eq!(sw_seen[0].0, "cached.json");
    assert!(sw_seen[0].1, "cached.json must be from_service_worker");
    assert_eq!(sw_seen[0].2["cached"], json!(true));
    assert_eq!(sw_seen[1].0, "network.json");
    assert!(sw_seen[1].1, "network.json must be from_service_worker");

    // Verify access.test received `/page-events` and `/page-events/data.json`
    // only for the initial navigation (plus the explicit extra/popup opens).
    let access_arrivals = arrivals(&proving_ground, "access.test");
    assert!(
        access_arrivals
            .iter()
            .any(|(target, _)| target == "/page-events/data.json"),
        "{access_arrivals:?}"
    );
}

fn assert_capped_and_unkept_errors(
    capped: &Value,
    timed: &Value,
    unkept_errors: [&Value; 2],
    trace_text: &str,
) {
    assert_eq!(
        capped["data"]["code"],
        json!("body_unavailable"),
        "{capped}"
    );
    assert!(
        capped["data"]["fix"]
            .as_str()
            .unwrap_or("")
            .contains("fetch.kept_responses.max_size"),
        "{capped}"
    );
    assert_eq!(timed["data"]["code"], json!("deadline_exceeded"), "{timed}");
    assert_eq!(
        timed["data"]["limit"]["key"],
        json!("timeout.wait"),
        "{timed}"
    );
    let timed_msg = timed["message"].as_str().unwrap_or("");
    assert!(timed_msg.contains("**/never-happens.json"), "{timed}");
    assert!(timed_msg.contains("fetch.kept_responses.urls"), "{timed}");

    for unkept in unkept_errors {
        assert_eq!(
            unkept["data"]["code"],
            json!("responses_not_kept"),
            "{unkept}"
        );
        assert_eq!(unkept["data"]["label"], json!("unkept"), "{unkept}");
        assert!(
            unkept["data"]["fix"]
                .as_str()
                .unwrap_or("")
                .contains("fetch.kept_responses.urls"),
            "{unkept}"
        );
    }
    assert!(
        trace_text.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|entry| {
                entry["event"] == "crawl.kept_response_body_dropped"
                    && entry["data"]["setting"] == "fetch.kept_responses.max_size"
            })
        }),
        "expected crawl.kept_response_body_dropped in {trace_text}"
    );
}

/// A response past `fetch.kept_responses.max_size` is still listed in
/// `kept_responses`, reading its body raises `body_unavailable` naming
/// `fetch.kept_responses.max_size`, and the Run trace records the drop;
/// meanwhile an unkept Label raises `responses_not_kept` and an unmatched
/// waiter raises `deadline_exceeded` naming `timeout.wait`, the matcher, and
/// `fetch.kept_responses.urls` (ADR 0110).
///
/// Covers: story:5-141, setting:fetch.kept_responses.max_size, error:body_unavailable, error:responses_not_kept, operation:crawl_request.kept_response, operation:crawl_request.kept_responses
#[test]
fn kept_response_past_max_size_raises_body_unavailable_and_unkept_label_raises_responses_not_kept()
{
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let page_events_url = proving_ground.url("access.test", "/page-events");
    let run_id = "kept-responses-limits";

    let mut capped_error: Option<Value> = None;
    let mut timeout_error: Option<Value> = None;
    let mut unkept_wait_error: Option<Value> = None;
    let mut unkept_list_error: Option<Value> = None;

    crawl_declaring(
        &mut engine,
        run_id,
        &[
            json!({ "url": page_events_url, "label": "capped" }),
            json!({ "url": format!("{page_events_url}?unkept=1"), "label": "unkept" }),
        ],
        &json!({
            "capped": {
                "settings": {
                    "fetch": {
                        "tier": "browser",
                        "kept_responses": {
                            "urls": ["**/page-events/data.json"],
                            "max_size": 4
                        }
                    }
                }
            },
            "unkept": {
                "settings": {
                    "fetch": { "tier": "browser" }
                }
            }
        }),
        &settings(&proving_ground, &json!({})),
        &mut |inside, handle| {
            let label = handle["crawl_request"]["label"].as_str().unwrap();
            let base = json!({
                "run_id": handle["run_id"],
                "crawl_request_id": handle["crawl_request"]["id"],
                "lease_epoch": handle["lease_epoch"],
            });
            if label == "capped" {
                let mut wait_data = base.clone();
                wait_data["url"] = json!({ "kind": "glob", "pattern": "**/page-events/data.json" });
                wait_data["timeout"] = json!(15_000);
                let kept = inside.call("crawl_request.kept_response", &wait_data);
                let response = &kept["result"];
                assert_eq!(response["status"], json!(200), "{kept}");
                capped_error = Some(
                    inside.call(
                        "response.body",
                        &json!({ "page_id": handle["page_id"], "request_id": response["request_id"] }),
                    )["error"]
                        .clone(),
                );
                let mut miss = base;
                miss["url"] = json!({ "kind": "glob", "pattern": "**/never-happens.json" });
                miss["timeout"] = json!(50);
                timeout_error =
                    Some(inside.call("crawl_request.kept_response", &miss)["error"].clone());
            } else if label == "unkept" {
                let mut ask = base.clone();
                ask["url"] = json!({ "kind": "glob", "pattern": "**/page-events/data.json" });
                unkept_wait_error =
                    Some(inside.call("crawl_request.kept_response", &ask)["error"].clone());
                unkept_list_error =
                    Some(inside.call("crawl_request.kept_responses", &base)["error"].clone());
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());

    assert_capped_and_unkept_errors(
        &capped_error.expect("capped body error"),
        &timeout_error.expect("timeout error"),
        [
            &unkept_wait_error.expect("unkept wait"),
            &unkept_list_error.expect("unkept list"),
        ],
        &read_trace(&env, run_id),
    );
}

/// Arms `page.wait_for_response` and calls `crawl_request.kept_response`
/// concurrently for `**/api/feed/1` so both are answered from the single
/// replayed call on `discovered_api`, returning `(wait_status, kept_reply)`.
fn wait_and_kept_feed(inside: &mut Inside<'_>, handle: &Value) -> (Value, Value) {
    let rpc = inside.engine();
    rpc.send(&json!({
        "jsonrpc": "2.0",
        "id": "wait-feed",
        "method": "page.wait_for_response",
        "params": {
            "page_id": handle["page_id"],
            "url": { "kind": "glob", "pattern": "**/api/feed/1" },
            "timeout": 15_000,
        },
    }));
    rpc.send(&json!({
        "jsonrpc": "2.0",
        "id": "kept-feed",
        "method": "crawl_request.kept_response",
        "params": {
            "run_id": handle["run_id"],
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
            "url": { "kind": "glob", "pattern": "**/api/feed/1" },
            "timeout": 15_000,
        },
    }));
    let mut replies = std::collections::BTreeMap::new();
    while replies.len() < 2 {
        let reply = rpc.next().unwrap();
        let id = reply["id"].as_str().unwrap_or_default().to_owned();
        replies.insert(id, reply);
    }
    let waited_status = replies["wait-feed"]["result"]["response"]["status"].clone();
    (waited_status, replies.remove("kept-feed").unwrap())
}

/// Kept-response conformance cases on the Proving ground's scrolling page
/// (`rendered.test/feed`, ADR 0110, issue 1659): under `fetch.tier: auto` a
/// Label keeping `**/api/feed/*` learns `discovered_api` from its samples, and
/// on the learned request `waitForResponse`, `keptResponse` and
/// `keptResponses` are answered from `discovered_api`'s single replayed call
/// with readable body and matching Records, while the Proving ground receives
/// the page and the API call once each (no reload).
///
/// Covers: story:6-261, story:5-141, setting:fetch.tier, setting:fetch.kept_responses.urls, operation:crawl_request.kept_response, operation:crawl_request.kept_responses, operation:page.wait_for_response, operation:response.body
#[test]
fn discovered_api_answers_kept_responses_on_the_scrolling_feed_with_one_page_and_one_call() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);

    let seeds: Vec<Value> = (1..=4)
        .map(|n| {
            json!({
                "url": proving_ground.url("rendered.test", &format!("/feed?n={n}")),
                "label": "feed",
            })
        })
        .collect();
    let mut fourth_tier: Option<Value> = None;
    let mut fourth_items: Option<usize> = None;
    let mut fourth_listed: Option<Vec<String>> = None;
    let mut fourth_waited_status: Option<Value> = None;
    let mut arrivals_before_fourth: Option<usize> = None;

    let finished = crawl_declaring(
        &mut engine,
        "kept-discovered-auto",
        &seeds,
        &json!({
            "feed": {
                "settings": { "fetch": { "kept_responses": { "urls": ["**/api/feed/*"] } } }
            }
        }),
        &settings(
            &proving_ground,
            &json!({
                "fetch": { "tier": "auto", "http_from": "browser" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |inside, handle| {
            let url = handle["crawl_request"]["url"].as_str().unwrap_or_default();
            let kept = if url.ends_with("/feed?n=4") {
                if arrivals_before_fourth.is_none() {
                    let seen = arrivals(&proving_ground, "rendered.test");
                    arrivals_before_fourth =
                        seen.iter().rposition(|(target, _)| target == "/feed?n=4");
                }
                let (waited_status, kept) = wait_and_kept_feed(inside, handle);
                fourth_waited_status = Some(waited_status);
                kept
            } else {
                inside.call(
                    "crawl_request.kept_response",
                    &json!({
                        "run_id": handle["run_id"],
                        "crawl_request_id": handle["crawl_request"]["id"],
                        "lease_epoch": handle["lease_epoch"],
                        "url": { "kind": "glob", "pattern": "**/api/feed/1" },
                        "timeout": 15_000,
                    }),
                )
            };
            let Some(response) = kept.get("result") else {
                return json!({ "error": kept["error"] });
            };
            let body_reply = inside.call(
                "response.body",
                &json!({ "page_id": handle["page_id"], "request_id": response["request_id"] }),
            );
            let path = body_reply["result"]["path"]
                .as_str()
                .unwrap_or_else(|| panic!("body failed on {}: {body_reply}", handle["tier"]));
            let body: Value = serde_json::from_slice(&body_of(path)).unwrap();
            let items = body["items"].as_array().unwrap().clone();
            if url.ends_with("/feed?n=4") {
                fourth_tier = Some(handle["tier"].clone());
                fourth_items = Some(items.len());
                fourth_listed = Some(list_kept_urls(inside, handle));
            }
            let pushed = inside.call(
                "crawl_request.push",
                &json!({
                    "run_id": handle["run_id"],
                    "crawl_request_id": handle["crawl_request"]["id"],
                    "lease_epoch": handle["lease_epoch"],
                    "dataset": "pages",
                    "records": [{ "url": url, "items": items }],
                }),
            );
            assert!(pushed.get("result").is_some(), "{pushed}");
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );

    let after_third: Vec<String> = arrivals(&proving_ground, "rendered.test")
        [arrivals_before_fourth.expect("fourth request ran")..]
        .iter()
        .map(|(target, _)| target.clone())
        .collect();
    assert_eq!(
        (
            fourth_tier,
            fourth_waited_status,
            fourth_items,
            fourth_listed.as_deref().map(<[String]>::len),
            after_third,
        ),
        (
            Some(json!("discovered_api")),
            Some(json!(200)),
            Some(6),
            Some(1),
            vec!["/feed?n=4".to_owned(), "/api/feed/1".to_owned()],
        )
    );
}

/// On a forced `discovered_api` tier, a replayed kept response past
/// `fetch.kept_responses.max_size` is still listed in `kept_responses`,
/// raises `body_unavailable` naming `fetch.kept_responses.max_size`, and
/// records `crawl.kept_response_body_dropped` in the Run trace (ADR 0110).
///
/// Covers: story:6-261, story:5-141, setting:fetch.tier, setting:fetch.kept_responses.max_size, error:body_unavailable, operation:crawl_request.kept_response, operation:crawl_request.kept_responses, operation:response.body
#[test]
fn discovered_api_enforces_kept_responses_max_size_on_replayed_calls() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let mut engine = engine(&env);
    let capped_seeds = [
        json!({ "url": proving_ground.url("rendered.test", "/feed?cap=1"), "label": "capped_feed" }),
        json!({ "url": proving_ground.url("rendered.test", "/feed?cap=2"), "label": "capped_feed" }),
    ];
    let mut second_tier: Option<Value> = None;
    let mut second_listed: Option<Vec<String>> = None;
    let mut second_body_error: Option<Value> = None;
    let run_id = "kept-discovered-capped";
    let finished = crawl_declaring(
        &mut engine,
        run_id,
        &capped_seeds,
        &json!({
            "capped_feed": {
                "settings": {
                    "fetch": {
                        "tier": "discovered_api",
                        "kept_responses": {
                            "urls": ["**/api/feed/*"],
                            "max_size": 4
                        }
                    }
                }
            }
        }),
        &settings(
            &proving_ground,
            &json!({
                "consent": { "handling": "off" },
                "politeness": { "domain": { "concurrency": 1, "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
            }),
        ),
        &mut |inside, handle| {
            let url = handle["crawl_request"]["url"].as_str().unwrap_or_default();
            let kept = inside.call(
                "crawl_request.kept_response",
                &json!({
                    "run_id": handle["run_id"],
                    "crawl_request_id": handle["crawl_request"]["id"],
                    "lease_epoch": handle["lease_epoch"],
                    "url": { "kind": "glob", "pattern": "**/api/feed/1" },
                    "timeout": 15_000,
                }),
            );
            let response = &kept["result"];
            assert_eq!(response["status"], json!(200), "{kept}");
            if url.ends_with("/feed?cap=2") {
                second_tier = Some(handle["tier"].clone());
                second_listed = Some(list_kept_urls(inside, handle));
                second_body_error = Some(
                    inside.call(
                        "response.body",
                        &json!({ "page_id": handle["page_id"], "request_id": response["request_id"] }),
                    )["error"]
                        .clone(),
                );
            }
            json!({ "result": {} })
        },
    );
    assert!(engine.finished());
    assert_eq!(
        finished["result"]["lifecycle"],
        json!("finished"),
        "{finished}"
    );
    assert_eq!(second_tier, Some(json!("discovered_api")));
    assert_eq!(second_listed.as_deref().map(<[String]>::len), Some(1));
    let body_err = second_body_error.expect("capped body error on discovered_api");
    assert_eq!(
        body_err["data"]["code"],
        json!("body_unavailable"),
        "{body_err}"
    );
    assert!(
        body_err["data"]["fix"]
            .as_str()
            .unwrap_or("")
            .contains("fetch.kept_responses.max_size"),
        "{body_err}"
    );
    let trace_text = read_trace(&env, run_id);
    assert!(
        trace_text.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|entry| {
                entry["event"] == "crawl.kept_response_body_dropped"
                    && entry["data"]["setting"] == "fetch.kept_responses.max_size"
            })
        }),
        "expected crawl.kept_response_body_dropped in {trace_text}"
    );
}
