//! The Limits a program gives at a Run's start (ADRs 0041, 0080 and
//! 0102), through the engine's public interface over the in-memory network:
//! each holds the Run on its own `run` scope, set by the Client; a start
//! that names the Run again, resuming it once stopped, lowers a Limit and
//! never raises one, a value equal to the one given when the Run began
//! changing nothing, so a person's raise stands; and a Usage kind or
//! currency `usage.set` refuses is refused the same way.

use goodfetch_protocol::catalog::Product;
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};

use super::usage::{replies, replies_from};

/// `run.start` of the Run `run_id` with a Limit of `amount` requests.
fn start_with(run_id: &str, amount: u64) -> (&'static str, Value) {
    (
        "run.start",
        json!({
            "run_id": run_id,
            "limits": [{ "usage_kind": "requests", "amount": amount }],
        }),
    )
}

/// Each `run`-scope Limit of a `usage.list` reply, as who set it and its
/// amount.
fn run_limits(listed: &Value) -> Vec<(Value, Value)> {
    listed["result"]["limits"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|usage| usage["limit"]["scope"]["kind"] == "run")
        .map(|usage| {
            (
                usage["limit"]["set_by"].clone(),
                usage["limit"]["amount"].clone(),
            )
        })
        .collect()
}

/// Covers: `error:limit_reached`
#[test]
fn a_limit_given_at_a_runs_start_refuses_the_call_that_finds_it_used_up_and_stops_the_run() {
    let env = TestEnv::new();

    let replies = replies(
        &env,
        Product::Collie,
        &[
            start_with("capped", 2),
            (
                "test.charge_live",
                json!({ "run_id": "capped", "amount": 3 }),
            ),
            ("run.finish", json!({ "run_id": "capped" })),
            ("usage.list", json!({})),
        ],
    );

    let refused = &replies[1]["error"]["data"];
    let report = &replies[2]["result"];
    let listed = &replies[3]["result"]["limits"][0];
    assert_eq!(
        (
            &refused["code"],
            &refused["scope"],
            &report["lifecycle"],
            &report["stop_reason"]["kind"],
            &report["stop_reason"]["scope"],
            &listed["limit"],
            &listed["charged"],
        ),
        (
            &json!("limit_reached"),
            &json!({ "kind": "run", "id": "capped" }),
            &json!("stopped"),
            &json!("limit"),
            &json!({ "kind": "run", "id": "capped" }),
            &json!({
                "scope": { "kind": "run", "id": "capped" },
                "usage_kind": "requests",
                "amount": 2,
                "must_understand": true,
                "set_by": "client",
            }),
            &json!(2),
        )
    );
}

#[test]
fn a_start_naming_the_run_again_with_the_value_it_began_with_keeps_a_persons_raise() {
    let env = TestEnv::new();

    let replies = replies_from(
        &env,
        Product::Collie,
        "cli",
        &[
            start_with("raised", 5),
            (
                "usage.raise",
                json!({ "scope": "run", "scope_id": "raised", "usage_kind": "requests", "amount": 10 }),
            ),
            ("run.stop", json!({ "run_id": "raised" })),
            start_with("raised", 5),
            ("usage.list", json!({})),
        ],
    );

    assert_eq!(
        (&replies[3]["result"]["started_as"], run_limits(&replies[4])),
        (&json!("resumed"), vec![(json!("person"), json!(10))])
    );
}

#[test]
fn a_start_naming_the_run_again_with_a_lower_value_lowers_its_limit() {
    let env = TestEnv::new();

    let replies = replies(
        &env,
        Product::Collie,
        &[
            start_with("lowered", 5),
            ("run.stop", json!({ "run_id": "lowered" })),
            start_with("lowered", 3),
            ("run.stop", json!({ "run_id": "lowered" })),
            start_with("lowered", 5),
            ("usage.list", json!({})),
        ],
    );

    assert_eq!(
        (
            &replies[2]["result"]["started_as"],
            &replies[4]["result"]["started_as"],
            run_limits(&replies[5]),
        ),
        (
            &json!("resumed"),
            &json!("resumed"),
            vec![(json!("client"), json!(5)), (json!("client"), json!(3))]
        )
    );
}

/// Covers: `error:limit_raise_refused`
#[test]
fn a_start_naming_the_run_again_above_its_limit_is_refused_with_limit_raise_refused() {
    let env = TestEnv::new();

    let replies = replies(
        &env,
        Product::Collie,
        &[
            start_with("held", 5),
            start_with("held", 8),
            ("usage.list", json!({})),
        ],
    );

    let data = &replies[1]["error"]["data"];
    assert_eq!(
        (
            &data["code"],
            &data["usage_kind"],
            &data["given"],
            &data["standing"],
            run_limits(&replies[2]),
        ),
        (
            &json!("limit_raise_refused"),
            &json!("requests"),
            &json!(8),
            &json!(5),
            vec![(json!("client"), json!(5))]
        )
    );
}

/// A start under the ID of a Run its Limit stopped is refused with
/// `limit_reached` naming that Limit while it stays used up, and resumes
/// the Run once a person raised it (ADR 0102's start table).
///
/// Covers: `error:limit_reached`, `story:3-166`, `story:3-167`
#[test]
fn a_start_naming_a_run_its_limit_stopped_is_refused_until_a_person_raises_the_limit() {
    let env = TestEnv::new();

    let replies = replies_from(
        &env,
        Product::Collie,
        "cli",
        &[
            start_with("used", 2),
            ("test.charge_live", json!({ "run_id": "used", "amount": 3 })),
            ("run.finish", json!({ "run_id": "used" })),
            start_with("used", 2),
            (
                "usage.raise",
                json!({ "scope": "run", "scope_id": "used", "usage_kind": "requests", "amount": 10 }),
            ),
            start_with("used", 2),
        ],
    );

    let refused = &replies[3]["error"]["data"];
    assert_eq!(
        (
            &replies[2]["result"]["stop_reason"]["kind"],
            &refused["code"],
            &refused["scope"],
            &refused["usage_kind"],
            &replies[5]["result"]["started_as"],
        ),
        (
            &json!("limit"),
            &json!("limit_reached"),
            &json!({ "kind": "run", "id": "used" }),
            &json!("requests"),
            &json!("resumed"),
        ),
        "{replies:#?}"
    );
}

/// The Error code and JSON-RPC code of the reply to a start of a new Run
/// given `limits`.
fn start_refusal(limits: &Value) -> (Value, Value) {
    let env = TestEnv::new();

    let replies = replies(
        &env,
        Product::Collie,
        &[(
            "run.start",
            json!({ "run_id": "refused", "limits": limits }),
        )],
    );

    let error = &replies[0]["error"];
    (error["data"]["code"].clone(), error["code"].clone())
}

/// Covers: `error:not_in_product`
#[test]
fn a_collie_start_refuses_a_limit_on_a_usage_kind_only_foxhound_carries() {
    assert_eq!(
        start_refusal(
            &json!([{ "usage_kind": "paid_fetch", "currency": "USD", "amount": 5_000_000 }])
        )
        .0,
        json!("not_in_product")
    );
}

#[test]
fn a_start_refuses_a_malformed_currency_as_invalid_params() {
    assert_eq!(
        start_refusal(&json!([{ "usage_kind": "paid_solves", "currency": "usd", "amount": 1 }])).1,
        json!(-32602)
    );
}

#[test]
fn a_start_refuses_two_limits_on_one_usage_kind_and_currency_as_invalid_params() {
    assert_eq!(
        start_refusal(&json!([
            { "usage_kind": "requests", "amount": 1 },
            { "usage_kind": "requests", "amount": 2 },
        ]))
        .1,
        json!(-32602)
    );
}

/// A `run.start` on `Started::New` whose `StartLimits::give` fails ends the
/// newly created Run `failed` cleanly without leaving it running unheld or
/// attaching its Response recording (#5192).
#[test]
fn run_start_new_ends_run_failed_without_recording_when_limits_give_fails() {
    let env = TestEnv::new();
    let home = crate::home::Home::new(env.home().to_owned());
    let ledger_path = home.usage_ledger();
    let rec_path = env.folder().join("should-not-record.warc");
    let rec_path_str = rec_path.display().to_string();
    let engine = super::engine(Product::Collie);

    let (started, report) = super::attached_on(&engine, &env, |mut client| async move {
        client.send(&[super::hello("collie", "0.1")]).await;
        assert!(client.next().await.unwrap().get("result").is_some());
        // Initialize the Usage ledger so `Runs::start` and `StartLimits::checked`
        // succeed, then arm a trigger that fails only `INSERT INTO run_limits`
        // inside `StartLimits::give` after `Started::New`.
        let init = super::run::call(
            &mut client,
            1,
            "run.start",
            json!({
                "run_id": "seed-ledger",
                "limits": [{ "usage_kind": "requests", "amount": 5 }],
            }),
        )
        .await;
        assert_eq!(init["result"]["started_as"], json!("new"), "{init}");
        let _ = super::run::call(
            &mut client,
            2,
            "run.finish",
            json!({ "run_id": "seed-ledger" }),
        )
        .await;
        let conn = rusqlite::Connection::open(&ledger_path).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_run_limits_insert
             BEFORE INSERT ON run_limits
             BEGIN
                 SELECT RAISE(ABORT, 'injected limits.give failure');
             END;",
        )
        .unwrap();
        drop(conn);

        let started = super::run::call(
            &mut client,
            3,
            "run.start",
            json!({
                "run_id": "new-refused",
                "limits": [{ "usage_kind": "requests", "amount": 5 }],
                "recording": {
                    "mode": "record",
                    "path": rec_path_str,
                }
            }),
        )
        .await;
        let report = super::run::call(
            &mut client,
            4,
            "run.report",
            json!({ "run_id": "new-refused" }),
        )
        .await;
        client.close().await;
        (started, report)
    });

    assert!(
        started.get("error").is_some(),
        "run.start must fail when limits.give fails: {started:#?}"
    );
    assert_eq!(
        report["result"]["lifecycle"],
        json!("failed"),
        "failed limits.give on Started::New must end the Run failed: {report:#?}"
    );
    assert!(
        !rec_path.exists(),
        "Response recording must not be attached or written when limits.give fails"
    );
}

/// A late `StartLimits::give` refusal (`limit_raise_refused` after a concurrent
/// lowering between `StartLimits::checked` and `resume_run`) inside exclusive
/// `Resumed::New` activation ends the Run `failed` cleanly without spawning
/// its driver or attaching its Response recording (#5192).
#[test]
fn resume_run_late_limits_give_refusal_ends_run_failed_without_driver_or_recording() {
    use std::sync::Arc;

    use crate::sync::{AtomicBool, Ordering};

    use goodfetch_protocol::catalog::{
        Operation, OperationClass, OperationKind, Reach, Stability, schema_of,
    };
    use goodfetch_protocol::run::{Recording, RecordingMode, RunId, RunKind, RunLimit};
    use goodfetch_protocol::settings::{RunOrigin, TIMEOUT_RUN};

    const LATE_REFUSAL: Operation = Operation {
        name: "test.late_limit_refusal_resume",
        description: "Checks StartLimits, lowers the standing limit, then invokes resume_run.",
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
        arrived_in: goodfetch_protocol::catalog::PROTOCOL_VERSION,
    };

    let env = TestEnv::new();
    let driver_invoked = Arc::new(AtomicBool::new(false));
    let recording_attached = Arc::new(AtomicBool::new(false));
    let driver_flag = Arc::clone(&driver_invoked);
    let rec_flag = Arc::clone(&recording_attached);
    let rec_path = env.folder().join("late-refusal.warc");
    let rec_path_str = rec_path.display().to_string();

    let contribution = crate::composition::Contribution::new("test-late-refusal")
        .with_driver(
            RunKind::Collie,
            Arc::new(move |_run, _context, _settings| {
                driver_flag.store(true, Ordering::SeqCst);
                Box::pin(async {})
            }),
            crate::runs::Driving::default(),
        )
        .with_handler(crate::composition::Handler::new(
            &LATE_REFUSAL,
            move |params: Value, context: crate::composition::CallContext| {
                let rec_flag = Arc::clone(&rec_flag);
                let rec_path_str = rec_path_str.clone();
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                    let given = vec![RunLimit {
                        usage_kind: "requests".to_owned(),
                        currency: None,
                        amount: 4,
                    }];
                    // Passes checked because standing Limit is 5.
                    let limits =
                        crate::run::StartLimits::checked(given, Some(&run_id), &context).await?;
                    // Simulate a concurrent lowering to 2 before resume_run installs limits.
                    let now = context.engine().now();
                    let lowered = vec![RunLimit {
                        usage_kind: "requests".to_owned(),
                        currency: None,
                        amount: 2,
                    }];
                    context
                        .engine()
                        .ledger()
                        .give_run_limits(run_id.as_str(), &lowered, false, now)
                        .unwrap()
                        .unwrap();

                    let (settings, _) = context
                        .engine()
                        .settings()
                        .open(crate::settings::Opening {
                            run: Some(Product::Collie),
                            project: None,
                            recipe: None,
                            connection_settings: serde_json::Map::new(),
                            connection_acting_for_model: context.connection_acts_for_model(),
                            settings: serde_json::Map::new(),
                            origin: Some(RunOrigin::Settings),
                            registered: context.registered_settings().clone(),
                            acting_for_model: context.acts_for_model(),
                            exposed: context.exposed(),
                        })
                        .await
                        .unwrap();
                    let recording = Recording {
                        mode: RecordingMode::Record,
                        path: rec_path_str,
                        allow_remote_transfer: false,
                    };
                    let prepared = crate::run::prepare_recording(
                        Some(&recording),
                        None,
                        settings.resolved(),
                        None,
                        &context,
                    )
                    .await?;
                    let timeout = settings.resolved().get(&TIMEOUT_RUN);
                    let outcome = crate::run::resume_run(
                        &context,
                        None,
                        crate::run::ResumeSource::Start(Box::new(crate::run::StartResume {
                            run_id: run_id.clone(),
                            settings,
                            timeout,
                            redeclared: crate::runs::ReopenRedeclared::ALL,
                            detached: false,
                            recorded: None,
                            recording: prepared,
                            limits,
                        })),
                        Vec::new(),
                    )
                    .await;
                    if context.engine().recordings().get(&run_id).is_some()
                        || context.engine().recordings().recorder(&run_id).is_some()
                    {
                        rec_flag.store(true, Ordering::SeqCst);
                    }
                    outcome
                }
            },
        ));

    let engine = super::engine_with(Product::Collie, Some(contribution));
    let (resumed, report) = super::attached_on(&engine, &env, |mut client| async move {
        client.send(&[super::hello("collie", "0.1")]).await;
        assert!(client.next().await.unwrap().get("result").is_some());
        let started = super::run::call(
            &mut client,
            1,
            "run.start",
            json!({
                "run_id": "late-limit",
                "limits": [{ "usage_kind": "requests", "amount": 5 }],
            }),
        )
        .await;
        assert_eq!(started["result"]["started_as"], json!("new"), "{started}");
        let stopped = super::run::call(
            &mut client,
            2,
            "run.stop",
            json!({ "run_id": "late-limit" }),
        )
        .await;
        assert_eq!(
            stopped["result"]["lifecycle"],
            json!("stopped"),
            "{stopped}"
        );

        let resumed = super::run::call(
            &mut client,
            3,
            "test.late_limit_refusal_resume",
            json!({ "run_id": "late-limit" }),
        )
        .await;
        let report = super::run::call(
            &mut client,
            4,
            "run.report",
            json!({ "run_id": "late-limit" }),
        )
        .await;
        client.close().await;
        (resumed, report)
    });

    assert_eq!(
        resumed["error"]["data"]["code"],
        json!("limit_raise_refused"),
        "{resumed:#?}"
    );
    assert_eq!(
        (
            &report["result"]["lifecycle"],
            &report["result"]["error"]["code"],
        ),
        (&json!("failed"), &json!("limit_raise_refused")),
        "{report:#?}"
    );
    assert!(
        !driver_invoked.load(Ordering::SeqCst),
        "resumed driver must not be spawned when limits.give refuses"
    );
    assert!(
        !recording_attached.load(Ordering::SeqCst),
        "Response recording must not remain attached when limits.give refuses"
    );
    assert!(!rec_path.exists());
}
