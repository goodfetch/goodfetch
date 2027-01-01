//! Verify per-job and session shutdown after RPC replies and interruptions.
use goodfetch_bench::adapter::{AdapterTrialOutput, WarmMessageOut};
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::connection::HelloParams;
use goodfetch_protocol::foxhound::crawl::CrawlStartParams;
use goodfetch_protocol::foxhound::outcomes::RunOutcomesParams;
use goodfetch_protocol::run::RunFinishParams;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use crate::common::engine_script::{
    ARTICLE, Exchange, RAW, cold, crawl, crawl_for, handled, hello, scripted_driver, warm,
};

fn assert_requests(script: &[Exchange], transcript: &str) {
    assert_eq!(transcript.lines().count(), script.len());
    let mut run = 0;
    for (index, ((method, _), line)) in script.iter().zip(transcript.lines()).enumerate() {
        let request: Value = serde_json::from_str(line).expect("request JSON");
        if *method == "read" {
            run += 1;
            assert_eq!(request["url"], ARTICLE);
            assert_eq!(request["mode"], "read");
            assert_eq!(request["datasetName"], "pages");
            assert_eq!(request["settings"]["timeout"]["navigation"], 41_500);
            assert_eq!(request["settings"]["timeout"]["first_byte"], 41_500);
            assert_eq!(request["runId"], format!("compare-layer3-warm-{run}"));
            continue;
        }
        assert_eq!(request["method"], *method);
        assert_eq!(request["id"], index + 1);
        assert_eq!(request["jsonrpc"], "2.0");
        let params = &request["params"];
        match *method {
            "hello" => {
                serde_json::from_value::<HelloParams>(params.clone()).unwrap();
                assert_eq!(params["needs"], "foxhound");
                assert_eq!(params["protocol_version"], PROTOCOL_VERSION.to_string());
                continue;
            }
            "crawl.start" => {
                run += 1;
                serde_json::from_value::<CrawlStartParams>(params.clone()).unwrap();
                assert_eq!(params["seeds"][0]["url"], RAW);
                assert_eq!(params["settings"]["timeout"]["navigation"], 41_500);
                assert_eq!(params["settings"]["timeout"]["first_byte"], 41_500);
            }
            "run.finish" => {
                serde_json::from_value::<RunFinishParams>(params.clone()).unwrap();
            }
            "run.outcomes" => {
                serde_json::from_value::<RunOutcomesParams>(params.clone()).unwrap();
            }
            other => panic!("unexpected operation {other}"),
        }
        assert_eq!(params["run_id"], format!("compare-layer3-warm-{run}"));
    }
}

fn warm_replies(scenario: &str, seed: &str, script: &[Exchange]) -> Vec<WarmMessageOut> {
    session(scenario, seed, script, 0).0
}

fn session(
    scenario: &str,
    seed: &str,
    script: &[Exchange],
    quit_code: u8,
) -> (Vec<WarmMessageOut>, std::process::ExitStatus) {
    let env = TestEnv::new();
    let dir = env.folder();
    let (driver, spec) = scripted_driver(&env, scenario, seed, script, quit_code);
    let (replies, status) = warm(
        driver,
        &spec,
        "__competitor-foxhound",
        &["warmup", "trial", "next"],
    );
    if scenario == "handled" {
        let WarmMessageOut::Done { result, .. } = &replies[1] else {
            panic!("missing completed handled warmup");
        };
        assert_eq!(result.handler_calls, Some(1));
        assert_eq!(result.items[0].format.as_deref(), Some("fields"));
        assert_eq!(result.items[0].fields.as_ref().unwrap().len(), 20);
        assert!(result.delivery_timing.is_some());
    }
    let transcript = std::fs::read_to_string(dir.join("requests.ndjson"))
        .expect("scripted process must attest the requests before injecting a fault");
    assert_requests(script, &transcript);
    if replies.len() == 4 {
        assert_eq!(
            std::fs::read_to_string(dir.join("closed")).expect("engine must observe shutdown"),
            quit_code.to_string()
        );
    }
    (replies, status)
}

#[rstest::rstest]
#[case::complete(0)]
#[case::failed_exit(17)]
fn cold_attached_preserves_delivered_pages_across_engine_exit(#[case] quit_code: u8) {
    let env = TestEnv::new();
    let mut script = vec![hello()];
    script.extend(crawl_for("compare-layer3"));
    let (driver, spec) = scripted_driver(&env, "raw", RAW, &script, quit_code);
    let result = cold(&env, driver, &spec, "__competitor-foxhound");
    assert_eq!(
        std::fs::read_to_string(env.folder().join("closed")).unwrap(),
        quit_code.to_string()
    );
    assert_eq!(result.pages_fetched, 1);
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.items[0].url, RAW);
    assert_eq!(
        result.http_client.unwrap().settings.request_timeout_ms,
        Some(41_500)
    );
    assert_eq!(result.ok, quit_code == 0);
    if quit_code == 0 {
        assert!(result.error.is_none() && result.teardown_error.is_none());
    } else {
        let detail = result.teardown_error.unwrap();
        assert!(detail.contains("17"), "{detail}");
        assert!(detail.contains("late-failure"), "{detail}");
        assert!(result.error.unwrap().contains("17"));
    }
}

#[test]
fn a_handled_teardown_retains_the_reply_and_refuses_a_queued_job() {
    let mut broken = handled();
    broken.1["ok"] = json!(false);
    broken.1["error"] = json!("consumer failed");
    broken.1["teardown_error"] = json!("engine did not close");
    let script = [handled(), broken];
    let replies = warm_replies("handled", ARTICLE, &script);
    let [
        WarmMessageOut::Ready { .. },
        WarmMessageOut::Done { result: warmup, .. },
        WarmMessageOut::Done { result, id },
        WarmMessageOut::Error {
            id: Some(refused), ..
        },
    ] = replies.as_slice()
    else {
        panic!("expected rejection after measured job: {replies:?}");
    };
    assert!(warmup.ok);
    assert_eq!(id, "trial");
    assert!(!result.ok);
    assert_eq!(result.pages_fetched, 1);
    assert_eq!(result.items.len(), 1);
    assert_eq!(result.handler_calls, Some(1));
    assert_eq!(result.error.as_deref(), Some("consumer failed"));
    assert_eq!(
        result.teardown_error.as_deref(),
        Some("engine did not close")
    );
    assert_eq!(refused, "next");
}

fn complete_crawls() -> Vec<Exchange> {
    let mut script = vec![hello()];
    for run in 1..=3 {
        script.extend(crawl(run));
    }
    script
}

#[rstest::rstest]
#[case::attached("raw", RAW, complete_crawls(), 0)]
#[case::attached_error("raw", RAW, complete_crawls(), 23)]
#[case::handled("handled", ARTICLE, vec![handled(); 3], 0)]
#[case::handled_error("handled", ARTICLE, vec![handled(); 3], 23)]
fn the_warm_driver_reports_its_engine_exit_after_successful_jobs(
    #[case] scenario: &str,
    #[case] seed: &str,
    #[case] script: Vec<Exchange>,
    #[case] quit_code: u8,
) {
    let (replies, status) = session(scenario, seed, &script, quit_code);
    assert_eq!(replies.len(), 4);
    assert!(matches!(replies[0], WarmMessageOut::Ready { .. }));
    assert!(
        replies[1..]
            .iter()
            .all(|reply| matches!(reply, WarmMessageOut::Done { result, .. } if result.ok))
    );
    assert_eq!(status.success(), quit_code == 0, "{status}");
}

#[rstest::rstest]
#[case::start(vec![("crawl.start", Value::Null)])]
#[case::delivery(interrupt_during_delivery())]
fn attached_eof_after_warmup_ends_the_session(#[case] interrupted: Vec<Exchange>) {
    let mut script = vec![hello()];
    script.extend(crawl(1));
    script.extend(interrupted);
    assert_interrupted(&warm_replies("raw", RAW, &script));
}

fn interrupt_during_delivery() -> Vec<Exchange> {
    let [start, finish, _] = crawl(2);
    vec![start, finish, ("run.outcomes", Value::Null)]
}

fn assert_interrupted(replies: &[WarmMessageOut]) {
    assert!(
        matches!(
            replies,
            [
                WarmMessageOut::Ready { .. },
                WarmMessageOut::Done { result, id: warmup },
                WarmMessageOut::Error { id: Some(id), .. },
            ] if result.ok && warmup == "warmup" && id == "trial"
        ),
        "{replies:?}"
    );
}

#[rstest::rstest]
#[case::closed(Value::Null)]
#[case::unterminated(Value::String(handled().1.to_string()))]
fn handled_eof_after_warmup_ends_the_session(#[case] fragment: Value) {
    let script = [handled(), ("read", fragment)];
    assert_interrupted(&warm_replies("handled", ARTICLE, &script));
}

#[test]
fn an_oversized_valid_handler_reply_ends_the_session() {
    let mut oversized = handled();
    oversized.1["oversized"] = json!(true);
    let script = [handled(), oversized];
    assert_interrupted(&warm_replies("handled", ARTICLE, &script));
}

fn product_deadline() -> Vec<Exchange> {
    let mut script = vec![hello()];
    script.extend(crawl(1));
    script.push((
        "crawl.start",
        json!({
            "error": {"code": -32000, "message": "deadline", "data": {"code": "deadline_exceeded"}},
        }),
    ));
    script.extend(crawl(3));
    script
}

fn handler_failure(dispatched: bool, calls: u64) -> Vec<Exchange> {
    let failure = json!({
        "ok": false, "error": "handler failed", "browser_launched": false, "handled_mode": "read",
        "crawl_dispatched": dispatched,
        "handler_calls": calls, "pages_fetched": 0, "items": [], "elapsed_ms": 8.0,
        "delivery_timing": {
            "first_result_ms": null, "last_consumed_ms": null,
            "close_completed_ms": 8.0, "steady_rate_per_sec": null,
        }
    });
    vec![handled(), ("read", failure), handled()]
}

#[rstest::rstest]
#[case::product_deadline("raw", RAW, product_deadline(), Some(41_500))]
#[case::handler_failure("handled", ARTICLE, handler_failure(true, 1), Some(41_500))]
#[case::rejected_start("handled", ARTICLE, handler_failure(true, 0), Some(41_500))]
#[case::before_dispatch("handled", ARTICLE, handler_failure(false, 0), None)]
fn an_ordinary_failure_counts_as_a_trial_and_keeps_the_engine_warm(
    #[case] scenario: &str,
    #[case] seed: &str,
    #[case] script: Vec<Exchange>,
    #[case] failed_timeout: Option<u64>,
) {
    let replies = warm_replies(scenario, seed, &script);
    let [
        WarmMessageOut::Ready { .. },
        WarmMessageOut::Done {
            result: warmup,
            id: first,
        },
        WarmMessageOut::Done { result: failed, id },
        WarmMessageOut::Done {
            result: next,
            id: last,
        },
    ] = replies.as_slice()
    else {
        panic!("expected three completed jobs: {replies:?}");
    };
    assert_eq!(first, "warmup");
    assert!(warmup.ok);
    assert_eq!(id, "trial");
    assert!(!failed.ok && failed.error.is_some());
    assert_eq!(last, "next");
    assert!(next.ok);
    let timeout = |result: &AdapterTrialOutput| {
        result
            .http_client
            .as_ref()
            .expect("HTTP evidence")
            .settings
            .request_timeout_ms
    };
    assert_eq!(timeout(warmup), Some(41_500));
    assert_eq!(timeout(failed), failed_timeout);
    assert_eq!(timeout(next), Some(41_500));
}
