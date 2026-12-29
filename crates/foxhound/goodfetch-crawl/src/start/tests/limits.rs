//! A crawl held to a Limit across runs through the engine's public
//! interface over the in-memory network (spec #213's Seam 3): each Crawl
//! request charges one `requests` against the Limits that hold the Run
//! before it is admitted, and once a Limit has nothing left the crawl
//! admits nothing new and stops at its next safe point, `stopped` and
//! `incomplete` for that Limit, its other requests still pending for a
//! resume (ADR 0041). The Limits a `crawl.start` gives hold the crawl on
//! its own `run` scope as `run.start`'s hold a Run (ADRs 0080 and 0102).

use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::{Reply, crawl, dependencies, page_of, run_file, seeds, work_items};

/// `crawl.start` of the crawl `run_id` over five seeds, holding it to
/// `amount` requests.
fn start_with(run_id: &str, amount: u64) -> Value {
    json!({
        "run_id": run_id,
        "seeds": seeds(5),
        "labels": { "page": {} },
        "limits": [{ "usage_kind": "requests", "amount": amount }],
    })
}

/// The handler of the tests' crawls: one record per page.
fn one_record(params: &Value) -> Reply {
    Reply::Records(vec![json!({ "page": page_of(params) })])
}

#[test]
fn a_limit_given_at_a_crawls_start_stops_it_on_its_run_scope() {
    let env = TestEnv::new();

    let report = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call("crawl.start", start_with("capped", 3), &mut |_| {
                    Reply::Silent
                })
                .await;
            client
                .call("run.finish", json!({ "run_id": "capped" }), &mut one_record)
                .await
        },
    );

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["stop_reason"],
        ),
        (
            &json!("stopped"),
            &json!({
                "kind": "limit",
                "scope": { "kind": "run", "id": "capped" },
                "usage_kind": "requests",
            }),
        ),
        "{report:#?}"
    );
}

/// The reply to a `crawl.start` naming the crawl `held` again with
/// `amount` requests, once its first start's Limit of two stopped it.
fn restarted(env: &TestEnv, amount: u64) -> Value {
    crawl(
        || dependencies(env, RunStateOptions::default()),
        async |client| {
            client
                .call("crawl.start", start_with("held", 2), &mut |_| Reply::Silent)
                .await;
            client
                .call("run.finish", json!({ "run_id": "held" }), &mut one_record)
                .await;
            client
                .call("crawl.start", start_with("held", amount), &mut |_| {
                    Reply::Silent
                })
                .await
        },
    )
}

/// A start naming the crawl again above its Limit is refused before it
/// resumes (ADR 0102).
#[test]
fn a_crawl_start_naming_the_crawl_again_above_its_limit_is_refused() {
    let env = TestEnv::new();

    let raised = restarted(&env, 8);

    assert_eq!(
        raised["error"]["data"]["code"],
        json!("limit_raise_refused"),
        "{raised:#?}"
    );
}

/// A start under the ID of a crawl its Limit stopped is refused with
/// `limit_reached`, naming the crawl's own Limit, while that Limit stays
/// used up (ADR 0102).
#[test]
fn a_crawl_start_naming_a_crawl_its_limit_stopped_is_refused_limit_reached() {
    let env = TestEnv::new();

    let used_up = restarted(&env, 2);

    assert_eq!(
        (
            &used_up["error"]["data"]["code"],
            &used_up["error"]["data"]["scope"],
        ),
        (
            &json!("limit_reached"),
            &json!({ "kind": "run", "id": "held" })
        ),
        "{used_up:#?}"
    );
}

#[test]
fn a_crawl_start_refuses_two_limits_on_one_usage_kind_as_invalid_params() {
    let env = TestEnv::new();

    let refused = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let params = json!({
                "run_id": "refused",
                "seeds": seeds(1),
                "limits": [
                    { "usage_kind": "requests", "amount": 1 },
                    { "usage_kind": "requests", "amount": 2 },
                ],
            });
            client
                .call("crawl.start", params, &mut |_| Reply::Silent)
                .await
        },
    );

    assert_eq!(refused["error"]["code"], json!(-32602), "{refused:#?}");
}

/// Covers: story:3-71
#[test]
fn a_crawl_stops_at_its_next_safe_point_once_a_limit_has_nothing_left() {
    let env = TestEnv::new();

    let (report, usage) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "usage.set",
                    json!({ "scope": "install", "usage_kind": "requests", "amount": 3 }),
                    &mut |_| Reply::Silent,
                )
                .await;
            client
                .call(
                    "crawl.start",
                    json!({ "run_id": "capped", "seeds": seeds(5), "labels": { "page": {} } }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler =
                |params: &Value| Reply::Records(vec![json!({ "page": page_of(params) })]);
            let report = client
                .call("run.finish", json!({ "run_id": "capped" }), &mut handler)
                .await;
            let usage = client
                .call("usage.list", json!({}), &mut |_| Reply::Silent)
                .await;
            (report, usage)
        },
    );

    let states: Vec<String> = work_items(&run_file(&env, "capped"))
        .into_iter()
        .map(|(_, state, _, _)| state)
        .collect();
    let install = &usage["result"]["limits"][0];
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["completeness"],
            &report["result"]["stop_reason"],
            states,
            (&install["charged"], &install["held"], &install["left"]),
        ),
        (
            &json!("stopped"),
            &json!("incomplete"),
            &json!({
                "kind": "limit",
                "scope": { "kind": "install", "id": "" },
                "usage_kind": "requests",
            }),
            vec![
                "succeeded".to_owned(),
                "succeeded".to_owned(),
                "succeeded".to_owned(),
                "pending".to_owned(),
                "pending".to_owned(),
            ],
            (&json!(3), &json!(0), &json!(0)),
        )
    );
}

/// Builds an in-memory Foxhound test engine with a test-only `test.charge_model`
/// operation that charges `model_calls` and `model_tokens` onto a live Run.
fn engine_with_model_charge() -> goodfetch_engine::Engine {
    use goodfetch_engine::{
        CallContext, Channel, Composition, Contribution, Engine, Handler, Identity,
    };
    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
        schema_of,
    };
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_protocol::run::RunId;
    use goodfetch_protocol::usage::{MODEL_CALLS, MODEL_TOKENS};

    const CHARGE_MODEL: Operation = Operation {
        name: "test.charge_model",
        description: "Test-only: charges model_calls and model_tokens on a live Run.",
        class: OperationClass::Effect,
        kind: OperationKind::RoundTrip,
        reach: Reach::AllSurfaces,
        params: schema_of::<Value>,
        result: schema_of::<Value>,
        events: &[],
        cancellable: false,
        input: None,
        bound: None,
        stability: Stability::Experimental,
        deprecated: None,
        arrived_in: PROTOCOL_VERSION,
    };

    Engine::new(
        Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
            channel: Channel::CratesIo,
        },
        &Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_frontier::contribution())
            .with(goodfetch_session_pool::contribution())
            .with(goodfetch_dataset::contribution(crate::url_of))
            .with(crate::start::contribution(
                super::tiers(),
                goodfetch_sink::Sinks::new(),
            ))
            .with(
                Contribution::new("test-charge-model").with_handler(Handler::new(
                    &CHARGE_MODEL,
                    async move |params: Value, context: CallContext| {
                        let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                        let calls = params["calls"].as_u64().unwrap();
                        let tokens = params["tokens"].as_u64().unwrap();
                        let run = context.runs().live(run_id).await.unwrap();
                        run.charging.charge(MODEL_CALLS, calls).await.unwrap();
                        run.charging.charge(MODEL_TOKENS, tokens).await.unwrap();
                        Ok(json!({ "charged": true }))
                    },
                )),
            ),
    )
    .unwrap()
}

/// A discarded attempt's model calls still count in the Run report's Usage
/// (ADR 0093; #1479): attempt 1 charges `model_calls` and `model_tokens` then
/// is discarded with `retry_requested`, a second seed charges and is skipped,
/// and the final Run report's `usage.model` includes every call made.
///
/// Covers: story:11-1039
#[test]
fn a_discarded_attempts_model_calls_count_in_the_reports_usage() {
    let env = TestEnv::new();
    let engine_with_charge = engine_with_model_charge();

    let (report, _) = super::crawl_on(
        &engine_with_charge,
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "discarded-model",
                        "seeds": seeds(2),
                        "labels": { "page": {} },
                        "settings": { "crawl": { "retry": { "max": 1 } } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let mut handler = |params: &Value| {
                let page = page_of(params);
                let attempt = params["attempt"].as_u64().unwrap_or(1);
                let extra = vec![(
                    "test.charge_model",
                    json!({
                        "run_id": "discarded-model",
                        "calls": if attempt == 1 { 2 } else { 1 },
                        "tokens": if attempt == 1 { 300 } else { 150 },
                    }),
                )];
                if page.ends_with("/1") && attempt == 1 {
                    Reply::Calls(
                        extra,
                        Box::new(Reply::FailsWith(
                            "retry_requested",
                            true,
                            json!({ "message": "discard attempt 1" }),
                        )),
                    )
                } else if page.ends_with("/2") {
                    Reply::Calls(extra, Box::new(Reply::Skips("discard via skip")))
                } else {
                    Reply::Calls(
                        extra,
                        Box::new(Reply::Records(vec![json!({ "page": page })])),
                    )
                }
            };
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "discarded-model" }),
                    &mut handler,
                )
                .await
        },
    );

    assert_eq!(
        report["result"]["lifecycle"],
        json!("finished"),
        "{report:#?}"
    );
    // Seed 1 attempt 1 (discarded: 2 calls, 300 tokens) +
    // Seed 1 attempt 2 (succeeded: 1 call, 150 tokens) +
    // Seed 2 attempt 1 (skipped: 2 calls, 300 tokens) = 5 calls, 750 tokens.
    assert_eq!(
        (
            &report["result"]["usage"]["model"]["calls"],
            &report["result"]["usage"]["model"]["tokens"],
        ),
        (&json!(5), &json!(750)),
        "discarded attempts' model calls must be in report.usage: {report:#?}"
    );
}

/// A `timeout` given on `crawl.start` overrides `timeout.run` for that crawl,
/// stopping a slow crawl early as `stopped` and `incomplete` with stop reason
/// `timeout`, while `timeout: 0` fails before the Run opens with
/// `setting_invalid` naming `timeout.run` (ADRs 0080 and 0102).
#[test]
fn a_timeout_given_at_a_crawls_start_bounds_it_and_zero_is_refused() {
    let env = TestEnv::new();

    let (zero, report) = crawl(
        || dependencies(&env, RunStateOptions::default()),
        async |client| {
            let zero = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "zero",
                        "seeds": seeds(2),
                        "labels": { "page": {} },
                        "timeout": 0,
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "bounded",
                        "seeds": seeds(5),
                        "labels": { "page": {} },
                        "timeout": 500,
                        "settings": { "politeness": { "domain": { "delay": 2_000 } } },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started:#?}");
            let report = client
                .call(
                    "run.finish",
                    json!({ "run_id": "bounded" }),
                    &mut one_record,
                )
                .await;
            (zero, report)
        },
    );

    assert_eq!(
        (
            &zero["error"]["data"]["code"],
            &zero["error"]["data"]["limit"]["key"],
            &report["result"]["lifecycle"],
            &report["result"]["completeness"],
            &report["result"]["stop_reason"],
        ),
        (
            &json!("setting_invalid"),
            &json!("timeout.run"),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "timeout" }),
        ),
        "zero={zero:#?}\nreport={report:#?}"
    );
}

/// Explicit `"timeout": null` overrides a short finite `timeout.run` setting,
/// letting a slow crawl finish `complete` (ADR 0080).
#[test]
fn null_timeout_at_a_crawls_start_overrides_a_short_run_timeout_setting() {
    let env = TestEnv::new();

    let report = crawl(
        || {
            let deps = dependencies(&env, RunStateOptions::default());
            env.append_user_configuration("timeout.run = 200");
            deps
        },
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": "unbounded",
                        "seeds": seeds(3),
                        "labels": { "page": {} },
                        "timeout": null,
                        "settings": {
                            "politeness": { "domain": { "delay": 500, "concurrency": 1 } },
                        },
                    }),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started:#?}");
            client
                .call(
                    "run.finish",
                    json!({ "run_id": "unbounded" }),
                    &mut one_record,
                )
                .await
        },
    );

    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["completeness"],
        ),
        (&json!("finished"), &json!("complete")),
        "report={report:#?}"
    );
}

/// `crawl.start` of a slow crawl with an explicit per-call `timeout` (`Some(ms)`
/// for finite, `None` for `"timeout": null`).
fn start_slow_with_timeout(run_id: &str, timeout: Option<u64>) -> Value {
    json!({
        "run_id": run_id,
        "seeds": seeds(5),
        "labels": { "page": {} },
        "timeout": timeout,
        "settings": { "politeness": { "domain": { "delay": 2_000 } } },
    })
}

/// Resuming a timed-out crawl gives the resumed Run its own fresh `timeout`
/// clock (ADR 0102): a short timeout stops it again after making progress, and
/// `timeout: null` lets the resumed crawl finish `complete`.
#[test]
fn resuming_a_timed_out_crawl_uses_a_fresh_timeout_clock() {
    let env = TestEnv::new();

    let (first_report, resumed_short, second_report, resumed_null, final_report) = crawl(
        || {
            let deps = dependencies(&env, RunStateOptions::default());
            env.append_user_configuration("timeout.run = 200");
            deps
        },
        async |client| {
            let started = client
                .call(
                    "crawl.start",
                    start_slow_with_timeout("bounded-resume", Some(500)),
                    &mut |_| Reply::Silent,
                )
                .await;
            assert!(started.get("result").is_some(), "{started:#?}");
            let finish = json!({ "run_id": "bounded-resume" });
            let first_report = client
                .call("run.finish", finish.clone(), &mut one_record)
                .await;

            // Resume with another 500 ms timeout on a fresh clock: stops again with timeout.
            let resumed_short = client
                .call(
                    "crawl.start",
                    start_slow_with_timeout("bounded-resume", Some(500)),
                    &mut |_| Reply::Silent,
                )
                .await;
            let second_report = client
                .call("run.finish", finish.clone(), &mut one_record)
                .await;

            // Resume with `timeout: null` overriding the 200 ms `timeout.run`: completes.
            let resumed_null = client
                .call(
                    "crawl.start",
                    start_slow_with_timeout("bounded-resume", None),
                    &mut |_| Reply::Silent,
                )
                .await;
            let final_report = client.call("run.finish", finish, &mut one_record).await;

            (
                first_report,
                resumed_short,
                second_report,
                resumed_null,
                final_report,
            )
        },
    );

    assert_eq!(
        (
            &first_report["result"]["lifecycle"],
            &first_report["result"]["stop_reason"],
            &resumed_short["result"]["started_as"],
            &second_report["result"]["lifecycle"],
            &second_report["result"]["completeness"],
            &second_report["result"]["stop_reason"],
            &resumed_null["result"]["started_as"],
            &final_report["result"]["lifecycle"],
            &final_report["result"]["completeness"],
        ),
        (
            &json!("stopped"),
            &json!({ "kind": "timeout" }),
            &json!("resumed"),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "timeout" }),
            &json!("resumed"),
            &json!("finished"),
            &json!("complete"),
        ),
        "first={first_report:#?}\nshort={resumed_short:#?}\nsecond={second_report:#?}\nnull={resumed_null:#?}\nfinal={final_report:#?}"
    );
}

/// Resuming an interrupted crawl with a lowered Run Limit installs that Limit
/// inside exclusive activation before the resumed driver spawns, so even under
/// multi-slot handler concurrency the lowered Limit holds before the first
/// recovered work item is leased (#5192).
#[test]
fn lowered_limit_on_crawl_resume_holds_before_first_recovered_work_item_is_leased() {
    let env = TestEnv::new();
    let run_id = "lower-on-resume";

    // Start with Limit 5 and pause after page 1 (1 request charged, 4 pending).
    crawl(
        || {
            super::configure(
                &env,
                crate::policy::CrawlPolicy {
                    handler_concurrency: 1,
                    ..super::POLICY
                },
            );
            dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let mut handler = |params: &Value| {
                if page_of(params).ends_with("/1") {
                    one_record(params)
                } else {
                    Reply::Silent
                }
            };
            let started = client
                .call(
                    "crawl.start",
                    json!({
                        "run_id": run_id,
                        "seeds": seeds(5),
                        "labels": { "page": {} },
                        "limits": [{ "usage_kind": "requests", "amount": 5 }],
                        "settings": { "run_state": { "durability": "full" } },
                    }),
                    &mut handler,
                )
                .await;
            assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
            loop {
                let file = run_file(&env, run_id);
                let states: Vec<String> = work_items(&file)
                    .into_iter()
                    .map(|(_, status, _, _)| status)
                    .collect();
                if states.first().map(String::as_str) == Some("succeeded")
                    && states.get(1).map(String::as_str) == Some("leased")
                {
                    break;
                }
                let _ = client
                    .call("run.progress", json!({ "run_id": run_id }), &mut handler)
                    .await;
            }
            let paused = client
                .call("run.pause", json!({ "run_id": run_id }), &mut handler)
                .await;
            assert_eq!(paused["result"]["lifecycle"], json!("stopped"), "{paused}");
        },
    );

    // Resume with concurrency 4 and lowered Limit 2 (1 already charged -> at
    // most 1 recovered work item may run).
    let (resumed, report, handled_on_resume) = crawl(
        || {
            super::configure(
                &env,
                crate::policy::CrawlPolicy {
                    handler_concurrency: 4,
                    ..super::POLICY
                },
            );
            dependencies(&env, RunStateOptions::default())
        },
        async |client| {
            let resumed = client
                .call("crawl.start", start_with(run_id, 2), &mut one_record)
                .await;
            let report = client
                .call("run.finish", json!({ "run_id": run_id }), &mut one_record)
                .await;
            (resumed, report, client.handled.len())
        },
    );

    assert_eq!(
        (
            &resumed["result"]["started_as"],
            &report["result"]["lifecycle"],
            &report["result"]["stop_reason"],
        ),
        (
            &json!("resumed"),
            &json!("stopped"),
            &json!({
                "kind": "limit",
                "scope": { "kind": "run", "id": run_id },
                "usage_kind": "requests",
            }),
        ),
        "resumed={resumed:#?}\nreport={report:#?}"
    );
    assert!(
        handled_on_resume <= 1,
        "lowered Limit 2 with 1 already charged must admit at most 1 resumed request, handled {handled_on_resume}"
    );
}
