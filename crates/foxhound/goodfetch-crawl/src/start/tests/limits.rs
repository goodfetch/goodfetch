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

/// A Foxhound crawl (`EndedBy::Driver`) with a waiting Human pause does not
/// deadlock when a `browser_time` Limit is reached: `page.pause` ends with
/// `limit_reached`, the paused attempt releases its work item back to
/// `pending`, the crawl stops with `StopReason::Limit(browser_time)` and
/// `left == 0`, and "Needs you" replaces `human_pause` with
/// `run_stopped_by_limit` (ADRs 0031, 0041, 0092; issue #1009).
///
/// Shared driver for Foxhound crawl waiting-pause `browser_time` Limit tests:
/// opens a browser page and enters a long `page.pause` inside either
/// `crawl_request.handle` or `crawl_hook.handle`, propagates the resulting
/// `limit_reached` error back to the crawl, and verifies clean `stopped`
/// completion with all seeds returned to `pending` (ADRs 0031, 0041; issue #1009).
fn run_foxhound_pause_limit_scenario(run_id: &str, hooks: Value, pause_method: &str) {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::entropy::Entropy;
    use goodfetch_engine::home::{Home, RunStateLocation};
    use goodfetch_engine::metrics::Metrics;
    use goodfetch_engine::politeness::PolitenessOptions;
    use goodfetch_engine::secrets::Keychain;
    use goodfetch_engine::tasks::BlockingPolicy;
    use goodfetch_engine::transport::{self, Network};
    use goodfetch_engine::{Channel, Composition, Dependencies, Engine, Identity};
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;
    use goodfetch_test_support::{CertifiedFakeCdp, CertifiedFakeCdpWs};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

    struct NoBlocks;
    impl goodfetch_page::blocks::BlockClassifier for NoBlocks {
        fn classify(
            &self,
            _response: &goodfetch_protocol::page::PageResponse,
            _party: goodfetch_page::blocks::Party,
            _markup: &str,
        ) -> Option<goodfetch_page::blocks::Block> {
            None
        }
    }

    let env = TestEnv::new();
    let fake = CertifiedFakeCdpWs::start(CertifiedFakeCdp::new())
        .expect("CertifiedFakeCdp WebSocket starts");
    let tiers = super::tiers();
    let page_contrib = goodfetch_page::contribution_with(
        (
            Vec::new(),
            goodfetch_page::Launcher::cdp_endpoint(fake.url(), None),
        ),
        goodfetch_page::page_value::ProgramPages,
        Arc::new(NoBlocks),
    );
    let engine = Engine::new(
        Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse("1.4.0").unwrap(),
            channel: Channel::CratesIo,
        },
        &Composition::default()
            .with(goodfetch_engine::contribution())
            .with(page_contrib)
            .with(goodfetch_frontier::contribution())
            .with(goodfetch_session_pool::contribution())
            .with(goodfetch_dataset::contribution(crate::url_of))
            .with(crate::start::contribution(
                tiers,
                goodfetch_sink::Sinks::new(),
            )),
    )
    .unwrap()
    .with_metrics(Metrics::none());

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("invariant: test runtime starts");

    rt.block_on(async {
        let clock = Clock::system();
        let (network, dialer) = transport::in_memory();
        let mut environment: BTreeMap<OsString, OsString> = BTreeMap::new();
        environment.insert(OsString::from("USER"), OsString::from("tester"));
        let deps = Dependencies {
            environment,
            keychain: Keychain::absent(),
            home: Home::new(env.home().to_path_buf()),
            clock,
            entropy: Entropy::seeded(1009),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };

        let driver = async {
            async fn send_json(
                writer: &mut goodfetch_engine::transport::ConnectionWriter,
                value: &Value,
            ) {
                let mut line = value.to_string();
                line.push('\n');
                writer.write_all(line.as_bytes()).await.unwrap();
                writer.flush().await.unwrap();
            }

            async fn next_json(
                lines: &mut tokio::io::Lines<BufReader<goodfetch_engine::transport::ConnectionReader>>,
            ) -> Value {
                let raw = lines.next_line().await.unwrap().unwrap();
                serde_json::from_str(&raw).unwrap()
            }

            let (reader, mut writer) = dialer.connect().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let mut next_id = 0_u64;

            let mut send_req = |method: &str, params: Value| -> (u64, Value) {
                next_id += 1;
                let id = next_id;
                (
                    id,
                    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                )
            };

            let (id, msg) = send_req(
                "hello",
                json!({
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "foxhound",
                    "product_version": "1.4.0",
                }),
            );
            send_json(&mut writer, &msg).await;
            let hello = next_json(&mut lines).await;
            assert_eq!(hello["id"], json!(id), "{hello}");

            let (id, msg) = send_req(
                "usage.set",
                json!({
                    "scope": "person",
                    "usage_kind": "browser_time",
                    "amount": 1_500,
                }),
            );
            send_json(&mut writer, &msg).await;
            let set = next_json(&mut lines).await;
            assert!(set["id"] == json!(id) && set.get("result").is_some(), "{set}");

            let mut start_params = json!({
                "run_id": run_id,
                "seeds": seeds(2),
                "labels": { "page": {} },
                "settings": {
                    "browser": { "headless": false },
                    "timeout": { "handler": 60_000 },
                    "crawl": { "handler": { "concurrency": 1 } },
                },
            });
            if !hooks.is_null() {
                start_params["hooks"] = hooks;
            }
            let (id, msg) = send_req("crawl.start", super::as_sent("crawl.start", start_params));
            send_json(&mut writer, &msg).await;
            let started = loop {
                let m = next_json(&mut lines).await;
                if m["id"] == json!(id) {
                    break m;
                }
            };
            assert!(started.get("result").is_some(), "{started}");

            let (finish_id, finish_msg) = send_req("run.finish", json!({ "run_id": run_id }));
            send_json(&mut writer, &finish_msg).await;

            let mut callback_req_id: Option<Value> = None;
            let mut new_page_id: Option<u64> = None;
            let mut pause_req_id: Option<u64> = None;
            let mut pause_reply: Option<Value> = None;
            let mut seen_human_pause = false;

            let report = tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    let msg = next_json(&mut lines).await;
                    if msg.get("method").and_then(Value::as_str) == Some(pause_method) {
                        callback_req_id = Some(msg["id"].clone());
                        let (req_id, req) = send_req("run.new_page", json!({ "run_id": run_id }));
                        new_page_id = Some(req_id);
                        send_json(&mut writer, &req).await;
                    } else if new_page_id.is_some_and(|id| msg["id"] == json!(id)) {
                        assert!(msg.get("result").is_some(), "run.new_page failed: {msg}");
                        let page_id = msg["result"]["page_id"].as_str().unwrap().to_owned();
                        let (req_id, req) = send_req(
                            "page.pause",
                            json!({
                                "page_id": page_id,
                                "reason": "foxhound waiting pause under browser_time limit",
                                "timeout": 60_000,
                            }),
                        );
                        pause_req_id = Some(req_id);
                        send_json(&mut writer, &req).await;
                        let (_, list_req) = send_req(
                            "needs_you.list",
                            json!({ "kinds": ["human_pause"] }),
                        );
                        send_json(&mut writer, &list_req).await;
                    } else if pause_req_id.is_some_and(|id| msg["id"] == json!(id)) {
                        pause_reply = Some(msg.clone());
                        let cid = callback_req_id.take().expect("callback request in flight");
                        let err = msg["error"].clone();
                        send_json(
                            &mut writer,
                            &json!({ "jsonrpc": "2.0", "id": cid, "error": err }),
                        )
                        .await;
                    } else if msg["id"] == json!(finish_id) {
                        break msg;
                    } else if let Some(items) = msg["result"]["items"].as_array() {
                        if items
                            .iter()
                            .any(|i| i["kind"] == json!("human_pause") && i["run"] == json!(run_id))
                        {
                            seen_human_pause = true;
                        } else if pause_reply.is_none() {
                            clock.sleep(Duration::from_millis(20)).await;
                            let (_, list_req) = send_req(
                                "needs_you.list",
                                json!({ "kinds": ["human_pause"] }),
                            );
                            send_json(&mut writer, &list_req).await;
                        }
                    }
                }
            })
            .await
            .expect("Foxhound crawl must not deadlock when browser_time Limit hits during waiting Human pause");

            let pause_reply = pause_reply
                .unwrap_or_else(|| panic!("page.pause should reply before run.finish: {report}"));
            assert_eq!(
                pause_reply["error"]["data"]["code"],
                json!("limit_reached"),
                "waiting pause should end with limit_reached: {pause_reply}"
            );
            assert_eq!(
                pause_reply["error"]["data"]["usage_kind"],
                json!("browser_time"),
                "{pause_reply}"
            );
            assert!(seen_human_pause, "expected active human_pause item");
            assert_eq!(report["result"]["lifecycle"], json!("stopped"), "{report}");
            assert_eq!(
                report["result"]["completeness"],
                json!("incomplete"),
                "{report}"
            );
            assert_eq!(
                report["result"]["stop_reason"]["kind"],
                json!("limit"),
                "{report}"
            );
            assert_eq!(
                report["result"]["stop_reason"]["usage_kind"],
                json!("browser_time"),
                "{report}"
            );

            // Both seeds remain pending (released, not failed) so resume can finish them.
            let states: Vec<String> = work_items(&run_file(&env, run_id))
                .into_iter()
                .map(|(_, state, _, _)| state)
                .collect();
            assert_eq!(
                states,
                vec!["pending".to_owned(), "pending".to_owned()],
                "paused work item must be released back to pending"
            );

            // Needs you replaces `human_pause` with `run_stopped_by_limit` and lists 100% `limit_reached`.
            let (id, msg) = send_req(
                "needs_you.list",
                json!({ "kinds": ["human_pause", "run_stopped_by_limit", "limit_reached"] }),
            );
            send_json(&mut writer, &msg).await;
            let listed = loop {
                let m = next_json(&mut lines).await;
                if m["id"] == json!(id) {
                    break m;
                }
            };
            let items = listed["result"]["items"].as_array().unwrap();
            assert!(
                !items.iter().any(|i| i["kind"] == json!("human_pause")),
                "human_pause must be gone after Limit stop: {listed}"
            );
            assert!(
                items.iter().any(|i| {
                    i["kind"] == json!("run_stopped_by_limit") && i["run"] == json!(run_id)
                }),
                "run_stopped_by_limit must be listed: {listed}"
            );
            assert!(
                items.iter().any(|i| {
                    i["kind"] == json!("limit_reached")
                        && i["details"]["limit"]["usage_kind"] == json!("browser_time")
                }),
                "100% limit_reached must be listed: {listed}"
            );

            let (id, msg) = send_req("usage.list", json!({}));
            send_json(&mut writer, &msg).await;
            let usage = loop {
                let m = next_json(&mut lines).await;
                if m["id"] == json!(id) {
                    break m;
                }
            };
            let bt = usage["result"]["limits"]
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["limit"]["usage_kind"] == json!("browser_time"))
                .expect("browser_time limit");
            assert_eq!(
                (&bt["charged"], &bt["left"]),
                (&json!(1_500), &json!(0)),
                "browser_time Limit must be fully drained to left=0: {usage}"
            );

            let _ = writer.shutdown().await;
        };

        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            driver,
        );
        ended.expect("Foxhound engine ended cleanly");
    });
    fake.shutdown();
}

/// Covers: `story:12-58`
#[test]
fn a_foxhound_crawl_waiting_in_human_pause_stops_cleanly_when_browser_time_limit_is_reached() {
    run_foxhound_pause_limit_scenario("crawl-pause-bt", Value::Null, "crawl_request.handle");
}

/// A Foxhound crawl Hook waiting in a Human pause whose `page.pause` ends with
/// `limit_reached` releases its work item back to `pending` (not `failed`) so
/// `crawl.resume` can finish it once the Limit is raised (ADRs 0031, 0041;
/// issue #1009).
///
/// Covers: `story:12-58`
#[test]
fn a_foxhound_crawl_hook_waiting_in_human_pause_releases_work_item_to_pending_when_limit_hits() {
    run_foxhound_pause_limit_scenario(
        "crawl-hook-pause-bt",
        json!([{ "name": "pause_hook", "stage": "before_request" }]),
        "crawl_hook.handle",
    );
}
