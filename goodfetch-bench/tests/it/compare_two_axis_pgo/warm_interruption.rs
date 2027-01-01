//! Verify per-job and session shutdown after RPC replies and interruptions.
use std::io::Write as _;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::process::Stdio;

use goodfetch_bench::adapter::{
    AdapterTrialOutput, AdapterTrialSpec, WarmMessageIn, WarmMessageOut,
};
use goodfetch_bench::competitor::{CompileAxis, GuaranteeAxis, resolve_executable_on_path};
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::connection::{HelloParams, HelloResult};
use goodfetch_protocol::foxhound::crawl::{CrawlStartParams, CrawlStarted};
use goodfetch_protocol::foxhound::outcomes::{CrawlRequestOutcomes, RunOutcomesParams};
use goodfetch_protocol::run::{RunFinishParams, RunReport};
use goodfetch_test_support::TestEnv;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

const RAW: &str = "http://realistic.localhost:8080/sites/1/1";
const ARTICLE: &str = "http://article.localhost:8080/sites/1/1";

// An object is a complete reply, null closes stdout and a string omits the LF.
type Exchange = (&'static str, Value);

fn rpc<T: DeserializeOwned>(method: &'static str, result: Value) -> Exchange {
    let reply = json!({ "result": result });
    serde_json::from_value::<T>(result).expect("reply must match the engine contract");
    (method, reply)
}

fn hello() -> Exchange {
    rpc::<HelloResult>(
        "hello",
        json!({
            "protocol_version": PROTOCOL_VERSION.to_string(),
            "product": "foxhound",
            "product_version": "0.0.0",
            "engine_instance": "warm-fixture",
        }),
    )
}

fn crawl(run: u8) -> [Exchange; 3] {
    crawl_for(&format!("compare-layer3-warm-{run}"))
}

fn crawl_for(run_id: &str) -> [Exchange; 3] {
    [
        rpc::<CrawlStarted>(
            "crawl.start",
            json!({
                "run_id": run_id, "started_as": "new", "lifecycle": "running", "needs": "foxhound",
            }),
        ),
        rpc::<RunReport>(
            "run.finish",
            json!({
                "run_id": run_id, "lifecycle": "finished", "verdict": "verified",
                "completeness": "complete", "started_at": "2026-12-13T00:00:00Z",
                "ended_at": "2026-12-13T00:00:01Z", "warnings": [],
                "usage": {
                    "model": {
                        "calls": 0, "tokens": 0, "input_tokens": 0, "cache_read_tokens": 0,
                        "cache_write_tokens": 0, "output_tokens": 0, "reasoning_tokens": 0, "price": null,
                    },
                    "browser_time": 0, "proxy_bytes": 0, "requests": 1,
                    "paid_fetches": [], "other": [], "limits": [],
                },
                "requests": {"succeeded": 1, "failed": 0, "skipped": 0, "blocked": 0, "pending": 0},
                "records": [],
            }),
        ),
        rpc::<CrawlRequestOutcomes>(
            "run.outcomes",
            json!({
                "outcomes": [{
                    "position": 1, "request": {"id": "a", "url": RAW, "label": "page", "depth": 0},
                    "attempts": 1, "errors": [], "ended_at": "2026-12-13T00:00:01Z",
                    "kind": "succeeded", "records": [],
                }],
                "next": 1, "ended": true,
            }),
        ),
    ]
}

fn handled() -> Exchange {
    (
        "read",
        json!({
            "ok": true, "error": null, "browser_launched": false, "handled_mode": "read",
            "crawl_dispatched": true,
            "handler_calls": 1, "pages_fetched": 1, "elapsed_ms": 8.0,
            "items": [{
                "url": ARTICLE, "status": 200, "title": "Article", "format": "fields", "bytes": 0,
                "fields": {
                    "title": "Article", "name": "Book", "id": "1", "home": "/sites/1/1",
                    "home_label": "Home", "header": "Header", "nav": "Index", "footer": "Footer",
                    "first_child": null, "first_child_name": null,
                    "second_child": null, "second_child_name": null,
                    "paragraph_1": "A", "paragraph_2": "B", "paragraph_3": "C", "paragraph_4": null,
                    "paragraph_5": null, "paragraph_6": null, "paragraph_7": null, "paragraph_8": null,
                },
            }],
            "delivery_timing": {
                "first_result_ms": 7.0, "last_consumed_ms": 7.0,
                "close_completed_ms": 8.0, "steady_rate_per_sec": null,
            },
        }),
    )
}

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

fn scripted_driver(
    env: &TestEnv,
    scenario: &str,
    seed: &str,
    script: &[Exchange],
    quit_code: u8,
) -> (std::process::Command, AdapterTrialSpec) {
    let dir = env.folder();
    let engine = dir.join("engine");
    let python = resolve_executable_on_path("python3").expect("python3");
    symlink(&python, dir.join("python3")).unwrap();
    std::fs::write(&engine, include_bytes!("../../fixtures/warm_session.py")).unwrap();
    std::fs::set_permissions(&engine, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(
        dir.join("session.json"),
        serde_json::to_vec(&(script, quit_code)).unwrap(),
    )
    .unwrap();
    let spec = AdapterTrialSpec {
        scenario: scenario.to_owned(),
        seed_url: seed.to_owned(),
        proving_ground_addr: "127.0.0.1:8080".to_owned(),
        expected_pages: 1,
        concurrency: 1,
        compile_axis: CompileAxis::Base,
        guarantee_axis: GuaranteeAxis::Matched,
        profile_name: "base-matched".to_owned(),
        respect_robots: false,
        render_js: false,
        extract_main_content: false,
        // Longer than the engine's default first-byte deadline.
        timeout_ms: 41_500,
        extra: [("shipped_bin".to_owned(), json!(engine))].into(),
    };
    let mut driver = env.process_command(crate::bench_bin());
    driver.env("PATH", dir);
    if scenario == "handled" {
        // Supply a local, scripted consumer on Node's stdin/stdout boundary.
        symlink(&python, dir.join("node")).expect("script runner");
        driver.env("GOODFETCH_BENCH_HANDLED_SCRIPT", &engine);
    }
    (driver, spec)
}

fn session(
    scenario: &str,
    seed: &str,
    script: &[Exchange],
    quit_code: u8,
) -> (Vec<WarmMessageOut>, std::process::ExitStatus) {
    let env = TestEnv::new();
    let dir = env.folder();
    let (mut driver, spec) = scripted_driver(&env, scenario, seed, script, quit_code);
    let mut driver = driver
        .args(["__competitor-foxhound", "--warm"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start warm driver");
    let mut input = Vec::new();
    for id in ["warmup", "trial", "next"] {
        let run = WarmMessageIn::Run {
            id: id.to_owned(),
            spec: spec.clone(),
        };
        serde_json::to_writer(&mut input, &run).expect("encode run");
        input.push(b'\n');
    }
    serde_json::to_writer(&mut input, &WarmMessageIn::Quit).unwrap();
    input.push(b'\n');
    driver
        .stdin
        .take()
        .expect("piped driver stdin")
        .write_all(&input)
        .expect("send runs");
    let output = driver.wait_with_output().expect("warm driver stopped");
    let replies: Vec<WarmMessageOut> = String::from_utf8(output.stdout)
        .expect("UTF-8")
        .lines()
        .map(|line| serde_json::from_str(line).expect("warm reply"))
        .collect();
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
    (replies, output.status)
}

#[rstest::rstest]
#[case::complete(0)]
#[case::failed_exit(17)]
fn cold_attached_preserves_delivered_pages_across_engine_exit(#[case] quit_code: u8) {
    let env = TestEnv::new();
    let mut script = vec![hello()];
    script.extend(crawl_for("compare-layer3"));
    let (mut driver, spec) = scripted_driver(&env, "raw", RAW, &script, quit_code);
    let input = env.folder().join("spec.json");
    let output = env.folder().join("output.json");
    std::fs::write(&input, serde_json::to_vec(&spec).unwrap()).unwrap();
    let status = driver
        .args(["__competitor-foxhound", "--spec"])
        .arg(&input)
        .arg("--out")
        .arg(&output)
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(
        std::fs::read_to_string(env.folder().join("closed")).unwrap(),
        quit_code.to_string()
    );
    let result: AdapterTrialOutput =
        serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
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
        assert!(result.teardown_error.unwrap().contains("17"));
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
