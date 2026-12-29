//! Declared Effects through the engine's public interface over the
//! in-memory network (spec #213's Seam 3; ADRs 0106 and 0138):
//! `effect.open` answers `perform` with an entry and an idempotency key,
//! then the journal's answer on a restart once `effect.close` kept the
//! output; a key out of shape, or declared again by its owner, is refused;
//! a body is judged by whether something was sent for it, so one that
//! failed after a send leaves its Effect uncertain, never run again and
//! raised as `effect_uncertain` until a person answers, and the Run report
//! lists it; and a power cut before the sent mark runs the body again,
//! between the mark and the close leaves it uncertain, and after the close
//! answers the journal. A Run stopping at its safe point, for its
//! `timeout.run` or a Daemon's drain, waits for a running body's
//! `effect.close`, at most its `timeout.close` and within the drain's
//! grace, and leaves one still running uncertain. The window that marks
//! what is sent, and a person's answer, are the test's operations on the
//! engine's shared [`Effects`].

use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::effect::EffectAttempt;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::run::{CrawlRequestRef, RunId};
use goodfetch_test_support::{CrashKind, CrashVfs, IoFault, TestEnv};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio_util::sync::CancellationToken;

use super::consent_walls::audit_entries;
use super::daemon::{daemon, daemon_within, draining, opened, sdk_hello};
use super::run::{call, index_row, run_folder, run_row};
use super::{Client, Dependencies, attached_with, dependencies, hello, version};
use crate::call_error::CallError;
use crate::composition::{CallContext, Composition, Contribution, Handler};
use crate::daemon::{DaemonOptions, Drain};
use crate::effect::{Effects, Reconciled, Reconciliation};
use crate::engine::Engine;
use crate::lease::{LeaseCheck, LeaseEnded};
use crate::product::{Channel, Identity};
use crate::run_state::RunStateOptions;
use crate::staging::{AttemptStaging, AttemptWrites, StagedKey, StagedWrite, StagingOf, Unstaged};
use crate::tasks::BlockingPolicy;
use crate::transport::{self, Network};

/// The window's mark: a command that may change a page or a site goes out
/// for the Run's bodies outside any attempt.
const SEND: Operation = Operation {
    name: "test.effect_send",
    description: "Marks the Run's running bodies sent, then answers.",
    class: OperationClass::Read,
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

/// A person's answer about an uncertain Effect.
const RECONCILE: Operation = Operation {
    name: "test.effect_reconcile",
    description: "Gives a person's answer about an uncertain Effect.",
    ..SEND
};

/// Starts a driven Run whose safe point arrives after `safe_point_ms`.
const DRIVE: Operation = Operation {
    name: "test.effect_drive",
    description: "Starts a driven Run that reaches its safe point after a delay.",
    ..SEND
};

fn failed(error: impl std::fmt::Display) -> CallError {
    CallError::protocol(ProtocolFailure::InternalError, error.to_string())
}

/// The test's operations on `effects`: the window's mark through the Run's
/// own, and a person's answer.
fn window(effects: &Effects) -> Contribution {
    let reconciling = effects.clone();
    Contribution::new("test-effect")
        .with_handler(Handler::new(
            &SEND,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let run = context.runs().live(run_id).await.map_err(failed)?;
                let lease = params.get("attempt").map(|attempt| AttemptLease {
                    attempt: serde_json::from_value(attempt.clone()).unwrap(),
                });
                run.send_window
                    .sending(
                        lease.as_ref().map(|lease| lease as &dyn LeaseCheck),
                        params["command"].as_str().unwrap(),
                    )
                    .await?;
                Ok::<Value, CallError>(json!({ "marked": true }))
            },
        ))
        .with_handler(Handler::new(
            &RECONCILE,
            move |params: Value, context: CallContext| {
                let effects = reconciling.clone();
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                    let run = context.runs().live(run_id).await.map_err(failed)?;
                    let answer = match params["answer"].as_str().unwrap() {
                        "happened" => Reconciliation::Happened,
                        "did_not_happen" => Reconciliation::DidNotHappen,
                        _ => Reconciliation::LeaveUncertain,
                    };
                    let reconciled = effects
                        .reconcile(
                            (&run.identity, &run.state),
                            params["entry"].as_str().unwrap(),
                            answer,
                            &context,
                        )
                        .await?;
                    Ok::<Value, CallError>(match reconciled {
                        Reconciled::Answered(effect) => json!({ "answered": effect }),
                        Reconciled::NotUncertain => json!({ "answered": null }),
                    })
                }
            },
        ))
        .with_handler(Handler::new(
            &DRIVE,
            |params: Value, context: CallContext| async move {
                use crate::runs::{EndedBy, Ending, Start, Started};
                use goodfetch_protocol::run::{RunKind, Tags};
                use std::collections::BTreeMap;
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let safe_point = Duration::from_millis(params["safe_point_ms"].as_u64().unwrap());
                let started = context
                    .runs()
                    .start(Start {
                        run_id: Some(run_id),
                        tags: Tags::default(),
                        kind: RunKind::Collie,
                        needs: Product::Collie,
                        inputs: BTreeMap::new(),
                        ended_by: EndedBy::Driver,
                        initialize: None,
                        initialize_sealed: None,
                        policy_version: None,
                        weakened: Vec::new(),
                        binding: None,
                        clean_up_digest: None,
                        checkpoint_interval: None,
                        timeout: None,
                        settings: None,
                        detached: false,
                    })
                    .await
                    .map_err(crate::run::start_error)?;
                let Started::New(run) = started else {
                    panic!("the Run began before");
                };
                let driver = run.clone();
                let identity = run.identity.clone();
                run.identity.spawn(async move {
                    let stopping = async {
                        let reason = identity.stopping().await;
                        if !safe_point.is_zero() {
                            identity.clock().sleep(safe_point).await;
                        }
                        driver.end.end(Ending::Stopped(reason)).await;
                    };
                    tokio::select! {
                        () = identity.owner().cancelled() => {}
                        () = stopping => {}
                    }
                });
                Ok::<Value, CallError>(json!({ "run_id": run.identity.id() }))
            },
        ))
}

/// A Collie engine with the engine's own operations, sharing its declared
/// Effects with the test's.
fn collie() -> Engine {
    let effects = Effects::default();
    let identity = Identity {
        product: Product::Collie,
        product_version: version(),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(crate::info::contribution_sharing(&effects))
        .with(window(&effects));
    Engine::new(identity, &composition).unwrap()
}

/// `env`'s dependencies, its run files on `vfs` when one is given.
fn on(env: &TestEnv, vfs: Option<&CrashVfs>) -> Dependencies {
    Dependencies {
        run_state: RunStateOptions {
            vfs: vfs.map(|vfs| vfs.name().to_owned()),
            ..RunStateOptions::default()
        },
        ..dependencies(env)
    }
}

/// The Client's calls, numbered from `first`.
struct Calls {
    client: Client,
    next: i64,
}

impl Calls {
    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        call(&mut self.client, self.next, method, params).await
    }

    async fn open(&mut self, run_id: &str, key: &str) -> Value {
        self.call("effect.open", json!({ "run_id": run_id, "key": key }))
            .await
    }

    async fn close(&mut self, run_id: &str, opened: &Value, outcome: Value) -> Value {
        let entry = opened["result"]["entry"].clone();
        self.call(
            "effect.close",
            json!({ "run_id": run_id, "entry": entry, "outcome": outcome }),
        )
        .await
    }

    async fn send(&mut self, run_id: &str, command: &str) -> Value {
        let marked = self
            .call(
                "test.effect_send",
                json!({ "run_id": run_id, "command": command }),
            )
            .await;
        assert_eq!(marked["result"], json!({ "marked": true }), "{marked}");
        marked
    }
}

/// Opens a Connection with `hello`, then `first` starts or resumes the Run
/// `run_id` with `params` added.
async fn begun(client: Client, first: &str, run_id: &str, params: Value) -> Calls {
    begun_with(client, hello("collie", "0.1"), first, run_id, params).await
}

/// [`begun`], the Connection opened with `opening` as its `hello`.
async fn begun_with(
    mut client: Client,
    opening: Value,
    first: &str,
    run_id: &str,
    params: Value,
) -> Calls {
    client.send(&[opening]).await;
    client.next().await.unwrap();
    let mut calls = Calls { client, next: 0 };
    let mut start = json!({ "run_id": run_id });
    if let (Some(start), Some(more)) = (start.as_object_mut(), params.as_object()) {
        start.extend(more.clone());
    }
    let reply = calls.call(first, start).await;
    assert!(reply.get("result").is_some(), "{reply}");
    calls
}

/// Has an engine on the `Dependencies` that `dependencies` makes on its
/// runtime start the Run `run_id` while `talk` talks to it, then crashes
/// `vfs` as `crash` says, if given, and kills the engine: its runtime is
/// dropped with the Run live.
fn killed<D, F, Fut, T>(
    dependencies: D,
    run_id: &str,
    crash: Option<(&CrashVfs, CrashKind)>,
    talk: F,
) -> T
where
    D: FnOnce() -> Dependencies,
    F: FnOnce(Calls) -> Fut,
    Fut: Future<Output = T>,
{
    let runtime = goodfetch_test_support::runtime();
    let talked = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let engine = collie();
        let serving = engine.run_attached(Network::InMemory(network), dependencies());
        let talking = async {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            talk(begun(client, "run.start", run_id, json!({})).await).await
        };
        tokio::select! {
            served = serving => panic!("the engine ended: {served:?}"),
            talked = talking => talked,
        }
    });
    if let Some((vfs, kind)) = crash {
        vfs.crash(kind);
    }
    drop(runtime);
    talked
}

/// Resumes the Run `run_id` on a new engine on the `Dependencies` that
/// `dependencies` makes, which then declares `key` again.
fn declared_again(dependencies: impl FnOnce() -> Dependencies, run_id: &str, key: &str) -> Value {
    let (run_id, key) = (run_id.to_owned(), key.to_owned());
    attached_with(&collie(), dependencies, |client| async move {
        let mut calls = begun(client, "run.resume", &run_id, json!({})).await;
        calls.open(&run_id, &key).await
    })
}

/// Runs a new engine in `env` while `talk` talks to it, after its `hello`
/// and `run.start` of `run_id` with `params` added.
fn started<F, Fut, T>(env: &TestEnv, run_id: &str, params: Value, talk: F) -> T
where
    F: FnOnce(Calls) -> Fut,
    Fut: Future<Output = T>,
{
    let run_id = run_id.to_owned();
    attached_with(
        &collie(),
        || dependencies(env),
        |client| async move { talk(begun(client, "run.start", &run_id, params).await).await },
    )
}

/// [`started`], the Connection's `hello` setting `timeout` (ADR 0083).
fn started_timed<F, Fut, T>(env: &TestEnv, run_id: &str, timeout: &Value, talk: F) -> T
where
    F: FnOnce(Calls) -> Fut,
    Fut: Future<Output = T>,
{
    let run_id = run_id.to_owned();
    let mut timed = hello("collie", "0.1");
    timed["params"]["settings"] = json!({ "timeout": timeout });
    attached_with(
        &collie(),
        || dependencies(env),
        |client| async move {
            talk(begun_with(client, timed, "run.start", &run_id, json!({})).await).await
        },
    )
}

fn code(reply: &Value) -> &Value {
    &reply["error"]["data"]["code"]
}

/// Covers: `operation:effect.open`, `operation:effect.close`
#[test]
fn a_performed_effect_answers_its_kept_output_on_a_restart() {
    let env = TestEnv::new();
    let (opened, closed) = killed(
        || on(&env, None),
        "kept",
        None,
        |mut calls| async move {
            let opened = calls.open("kept", "charge-order-7").await;
            let closed = calls
                .close(
                    "kept",
                    &opened,
                    json!({ "ended": "returned", "output": { "charge": "ch_1" } }),
                )
                .await;
            (opened, closed)
        },
    );

    let again = declared_again(|| on(&env, None), "kept", "charge-order-7");

    let key = opened["result"]["idempotency_key"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        (
            &opened["result"]["answer"],
            key.len(),
            &closed["result"]["judged"],
            &again["result"]["answer"],
            &again["result"]["output"],
            &again["result"]["performed_at"],
        ),
        (
            &json!("perform"),
            43,
            &json!("done"),
            &json!("journal"),
            &json!({ "charge": "ch_1" }),
            &closed["result"]["performed_at"],
        ),
        "{opened} {closed} {again}"
    );
}

/// The idempotency key is the same for a key on every declaration, and
/// differs between keys.
/// Covers: `operation:effect.open`
#[test]
fn the_idempotency_key_is_the_same_on_every_declaration_of_a_key() {
    let env = TestEnv::new();
    let (first, other) = killed(
        || on(&env, None),
        "keyed",
        None,
        |mut calls| async move {
            let first = calls.open("keyed", "refund-3").await;
            let other = calls.open("keyed", "refund-4").await;
            (first, other)
        },
    );

    let again = declared_again(|| on(&env, None), "keyed", "refund-3");

    let key = |reply: &Value| reply["result"]["idempotency_key"].clone();
    assert_eq!(
        (key(&again) == key(&first), key(&other) == key(&first)),
        (true, false),
        "{first} {other} {again}"
    );
}

/// Covers: `error:effect_key_invalid`
#[rstest]
#[case::empty("")]
#[case::longer_than_255_code_points(&"é".repeat(256))]
fn a_key_out_of_shape_is_refused_naming_it(#[case] key: &str) {
    let given = key.to_owned();
    let refused = started(
        &TestEnv::new(),
        "shaped",
        json!({}),
        |mut calls| async move { calls.open("shaped", &given).await },
    );

    assert_eq!(
        (code(&refused), &refused["error"]["data"]["key"]),
        (&json!("effect_key_invalid"), &json!(key)),
        "{refused}"
    );
}

/// A key of exactly 255 code points, each two bytes in UTF-8, is declared.
/// Covers: `operation:effect.open`
#[test]
fn a_key_of_255_code_points_is_declared() {
    let opened = started(
        &TestEnv::new(),
        "longest",
        json!({}),
        |mut calls| async move { calls.open("longest", &"é".repeat(255)).await },
    );

    assert_eq!(opened["result"]["answer"], json!("perform"), "{opened}");
}

/// Covers: `error:effect_key_reused`
#[rstest]
#[case::while_its_body_runs(false)]
#[case::after_its_body_was_done(true)]
fn a_key_its_owner_declares_again_is_refused(#[case] closed_first: bool) {
    let again = started(
        &TestEnv::new(),
        "reused",
        json!({}),
        |mut calls| async move {
            let opened = calls.open("reused", "send-mail").await;
            if closed_first {
                calls
                    .close("reused", &opened, json!({ "ended": "returned" }))
                    .await;
            }
            calls.open("reused", "send-mail").await
        },
    );

    assert_eq!(
        (code(&again), &again["error"]["data"]["key"]),
        (&json!("effect_key_reused"), &json!("send-mail")),
        "{again}"
    );
}

/// A body that ended without a value the journal keeps is dropped when
/// nothing was sent for it, or when it is repeatable, and runs again at its
/// key's next declaration.
/// Covers: `operation:effect.close`
#[rstest]
#[case::threw_with_nothing_sent(false, false, "threw", false)]
#[case::cut_short_with_nothing_sent(false, false, "cut_short", false)]
#[case::repeatable_threw_after_a_send(true, true, "threw", true)]
fn a_dropped_body_runs_again(
    #[case] repeatable: bool,
    #[case] sent: bool,
    #[case] ended: &str,
    #[case] dropped_sent: bool,
) {
    let ended = ended.to_owned();
    let (closed, again) = started(
        &TestEnv::new(),
        "dropped",
        json!({}),
        |mut calls| async move {
            let declared = json!({ "run_id": "dropped", "key": "post", "repeatable": repeatable });
            let opened = calls.call("effect.open", declared.clone()).await;
            if sent {
                calls.send("dropped", "Input.dispatchMouseEvent").await;
            }
            let closed = calls
                .close("dropped", &opened, json!({ "ended": ended }))
                .await;
            let again = calls.call("effect.open", declared).await;
            (closed, again)
        },
    );

    assert_eq!(
        (&closed["result"], &again["result"]["answer"]),
        (
            &json!({ "judged": "dropped", "sent": dropped_sent }),
            &json!("perform")
        ),
        "{closed} {again}"
    );
}

/// A body that failed after a send leaves its Effect uncertain: every
/// later declaration raises `effect_uncertain` with its key and reason,
/// and the Run report lists it and needs review.
/// Covers: `error:effect_uncertain`, `operation:effect.close`
#[rstest]
#[case::threw("threw", "failed_after_send")]
#[case::cut_short("cut_short", "interrupted")]
fn a_body_that_failed_after_a_send_leaves_its_effect_uncertain(
    #[case] ended: &str,
    #[case] reason: &str,
) {
    let ended = ended.to_owned();
    let (closed, again, report) = started(
        &TestEnv::new(),
        "unsure",
        json!({}),
        |mut calls| async move {
            let opened = calls.open("unsure", "pay").await;
            calls.send("unsure", "Input.dispatchKeyEvent").await;
            let closed = calls
                .close("unsure", &opened, json!({ "ended": ended }))
                .await;
            let again = calls.open("unsure", "pay").await;
            let report = calls
                .call("run.finish", json!({ "run_id": "unsure" }))
                .await;
            (closed, again, report)
        },
    );

    let effect = &closed["result"]["effect"];
    let report = &report["result"];
    assert_eq!(
        (
            &closed["result"]["judged"],
            &effect["key"],
            &effect["request"],
            &effect["reason"],
            &effect["first_command"],
            code(&again),
            &again["error"]["data"]["key"],
            &again["error"]["data"]["request"],
            &again["error"]["data"]["reason"],
            &report["uncertain_effects"],
            &report["verdict"],
        ),
        (
            &json!("uncertain"),
            &json!("pay"),
            &json!(null),
            &json!(reason),
            &json!("Input.dispatchKeyEvent"),
            &json!("effect_uncertain"),
            &json!("pay"),
            &json!(null),
            &json!(reason),
            &json!([effect]),
            &json!("needs_review"),
        ),
        "{closed} {again} {report}"
    );
}

/// A value larger than `effect.output.max_size` is `effect_output_invalid`
/// when nothing was sent, and leaves the Effect uncertain after a send.
/// Covers: `setting:effect.output.max_size`
#[rstest]
/// Covers: `error:effect_output_invalid`
#[case::nothing_sent(
    false,
    json!([null, null, "effect_output_invalid", ["export", 25, 16], "perform", null])
)]
/// Covers: `error:effect_uncertain`
#[case::after_a_send(
    true,
    json!(["uncertain", "effect_output_invalid", null, [null, null, null], null, "effect_uncertain"])
)]
fn a_value_too_large_for_the_journal_is_not_kept(#[case] sent: bool, #[case] expected: Value) {
    let settings = json!({ "settings": { "effect": { "output": { "max_size": 16 } } } });
    let (closed, again) = started(&TestEnv::new(), "large", settings, |mut calls| async move {
        let opened = calls.open("large", "export").await;
        if sent {
            calls.send("large", "Page.navigate").await;
        }
        let closed = calls
            .close(
                "large",
                &opened,
                json!({ "ended": "returned", "output": "more than sixteen bytes" }),
            )
            .await;
        let again = calls.open("large", "export").await;
        (closed, again)
    });

    let data = &closed["error"]["data"];
    let shown = json!([
        closed["result"]["judged"],
        closed["result"]["cause"],
        data["code"],
        [&data["key"], &data["size"], &data["limit"]],
        again["result"]["answer"],
        code(&again)
    ]);
    assert_eq!(shown, expected, "{closed} {again}");
}

/// A person's three answers about an uncertain Effect: each is in the
/// Audit log, "it happened" answers `reconciled` and "it did not happen"
/// runs the body again, both off the Run report, while "leave uncertain"
/// changes nothing.
#[rstest]
#[case::happened("happened", json!("reconciled"), json!(null), json!("verified"))]
#[case::did_not_happen("did_not_happen", json!("perform"), json!(null), json!("verified"))]
/// Covers: `error:effect_uncertain`
#[case::leave_uncertain("leave_uncertain", json!(null), json!(1), json!("needs_review"))]
fn a_persons_answer_reconciles_an_uncertain_effect(
    #[case] answer: &str,
    #[case] declared: Value,
    #[case] listed: Value,
    #[case] verdict: Value,
) {
    let env = TestEnv::new();
    let given = answer.to_owned();
    let (closed, answered, again, report) = started(
        &env,
        "asked",
        json!({}),
        |mut calls| async move {
            let opened = calls.open("asked", "ship").await;
            calls.send("asked", "Runtime.callFunctionOn").await;
            let closed = calls
                .close("asked", &opened, json!({ "ended": "threw" }))
                .await;
            let answered = calls
                .call(
                    "test.effect_reconcile",
                    json!({ "run_id": "asked", "entry": opened["result"]["entry"], "answer": given }),
                )
                .await;
            let again = calls.open("asked", "ship").await;
            let report = calls.call("run.finish", json!({ "run_id": "asked" })).await;
            (closed, answered, again, report)
        },
    );

    let recorded: Vec<Value> = audit_entries(&env)
        .into_iter()
        .filter(|entry| entry["kind"] == "effect_reconciled")
        .map(|entry| {
            json!([
                entry["details"]["answer"],
                entry["details"]["key"],
                entry["run_id"]
            ])
        })
        .collect();
    let report = &report["result"];
    assert_eq!(
        (
            &answered["result"]["answered"],
            recorded,
            again["result"]["answer"].clone(),
            report["uncertain_effects"].as_array().map(Vec::len),
            &report["verdict"],
        ),
        (
            &closed["result"]["effect"],
            vec![json!([answer, "ship", "asked"])],
            declared,
            listed.as_u64().map(|count| usize::try_from(count).unwrap()),
            &verdict,
        ),
        "{answered} {again} {report}"
    );
}

/// An answer about an Effect that is not uncertain changes nothing and is
/// not recorded.
#[test]
fn an_answer_about_an_effect_that_is_not_uncertain_does_nothing() {
    let env = TestEnv::new();
    let answered = started(&env, "sure", json!({}), |mut calls| async move {
        let opened = calls.open("sure", "kept").await;
        calls
            .close("sure", &opened, json!({ "ended": "returned" }))
            .await;
        calls
            .call(
                "test.effect_reconcile",
                json!({ "run_id": "sure", "entry": opened["result"]["entry"], "answer": "happened" }),
            )
            .await
    });

    assert_eq!(
        (
            &answered["result"],
            audit_entries(&env)
                .iter()
                .filter(|entry| entry["kind"] == "effect_reconciled")
                .count()
        ),
        (&json!({ "answered": null }), 0),
        "{answered}"
    );
}

/// What a power cut at each point of an Effect leaves: before the sent
/// mark the body runs again, between the mark and the close the Effect is
/// uncertain, and after the close the journal answers. The mark is synced
/// before the command goes out, and the close is synced before it answers.
/// Covers: `operation:effect.open`
#[rstest]
#[case::before_the_mark(0, json!("perform"), json!(null))]
/// Covers: `error:effect_uncertain`
#[case::between_the_mark_and_the_close(1, json!(null), json!("effect_uncertain"))]
#[case::after_the_close(2, json!("journal"), json!(null))]
fn a_power_cut_leaves_each_effect_as_its_last_synced_step(
    #[case] steps: u8,
    #[case] answer: Value,
    #[case] refused: Value,
) {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("effect-power-cut"), env.seed()).unwrap();
    killed(
        || on(&env, Some(&vfs)),
        "cut",
        Some((&vfs, CrashKind::PowerCut)),
        |mut calls| async move {
            let opened = calls.open("cut", "transfer").await;
            if steps >= 1 {
                calls.send("cut", "Input.dispatchMouseEvent").await;
            }
            if steps >= 2 {
                calls
                    .close("cut", &opened, json!({ "ended": "returned", "output": 1 }))
                    .await;
            }
        },
    );

    let again = declared_again(|| on(&env, Some(&vfs)), "cut", "transfer");

    assert_eq!(
        (&again["result"]["answer"], code(&again)),
        (&answer, &refused),
        "{again}"
    );
}

/// A sent mark the Run's state cannot write answers `run_state_unavailable`
/// in place of what the caller does after the mark, which stands for the
/// command the mark guards.
/// Covers: `error:run_state_unavailable`
#[test]
fn a_mark_the_run_state_cannot_write_answers_run_state_unavailable_in_its_commands_place() {
    let env = TestEnv::new();
    let vfs = CrashVfs::register(&env.unique_name("effect-mark-full"), env.seed()).unwrap();
    let faulted = vfs.clone();
    let refused = killed(
        || on(&env, Some(&vfs)),
        "full",
        None,
        |mut calls| async move {
            calls.open("full", "order").await;
            faulted.fail_at(faulted.operations(), IoFault::Full);
            calls
                .call(
                    "test.effect_send",
                    json!({ "run_id": "full", "command": "locator.click" }),
                )
                .await
        },
    );

    assert_eq!(
        (code(&refused), refused.get("result")),
        (&json!("run_state_unavailable"), None),
        "{refused}"
    );
}

/// A Run its program drives, stopped by its `timeout.run` while an
/// Effect's body runs, waits at its safe point for the body's
/// `effect.close`, which is judged, then stops `incomplete` for the
/// timeout with nothing uncertain.
/// Covers: `story:3-52`, `setting:timeout.run`
#[test]
fn a_run_past_its_run_timeout_waits_for_its_running_effect_to_close() {
    let (closed, report) = started_timed(
        &TestEnv::new(),
        "timed",
        &json!({ "run": 60_000 }),
        |mut calls| async move {
            let opened = calls.open("timed", "ship").await;
            calls.send("timed", "page.goto").await;
            tokio::time::sleep(Duration::from_secs(61)).await;
            let closed = calls
                .close(
                    "timed",
                    &opened,
                    json!({ "ended": "returned", "output": 1 }),
                )
                .await;
            let report = calls.call("run.finish", json!({ "run_id": "timed" })).await;
            (closed, report)
        },
    );

    let report = &report["result"];
    assert_eq!(
        (
            &closed["result"]["judged"],
            &report["lifecycle"],
            &report["completeness"],
            &report["stop_reason"],
            &report["uncertain_effects"],
        ),
        (
            &json!("done"),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "timeout" }),
            &Value::Null,
        ),
        "{closed} {report}"
    );
}

/// A body still running once its Run's `timeout.close` passed at the safe
/// point is cut short: the Run stops then, its Effect uncertain, listed in
/// its report and never run again.
/// Covers: `story:3-52`, `setting:timeout.close`, `error:effect_uncertain`
#[test]
fn a_body_still_running_after_timeout_close_at_the_safe_point_is_left_uncertain() {
    let env = TestEnv::new();
    let listed = &env;
    let (waiting, report) = started_timed(
        &env,
        "cut",
        &json!({ "run": 60_000, "close": 5_000 }),
        |mut calls| async move {
            calls.open("cut", "ship").await;
            calls.send("cut", "page.goto").await;
            tokio::time::sleep(Duration::from_secs(64)).await;
            let waiting = index_row(listed, "cut")["lifecycle"].clone();
            tokio::time::sleep(Duration::from_secs(2)).await;
            let report = calls.call("run.finish", json!({ "run_id": "cut" })).await;
            (waiting, report)
        },
    );

    let again = declared_again(|| on(&env, None), "cut", "ship");

    let report = &report["result"];
    let effect = &report["uncertain_effects"][0];
    assert_eq!(
        (
            waiting,
            &report["lifecycle"],
            &report["stop_reason"],
            &effect["key"],
            &effect["reason"],
            &effect["first_command"],
            code(&again),
        ),
        (
            json!("running"),
            &json!("stopped"),
            &json!({ "kind": "timeout" }),
            &json!("ship"),
            &json!("interrupted"),
            &json!("page.goto"),
            &json!("effect_uncertain"),
        ),
        "{report} {again}"
    );
}

/// A drained Daemon's Run waits for its running body's `effect.close`
/// before it stops for the drain (ADR 0049).
/// Covers: `story:3-52`, `story:3-99`
#[test]
fn a_drain_waits_for_a_running_effect_to_close() {
    let env = TestEnv::new();
    let asked = CancellationToken::new();

    let (end, closed) = daemon(&collie(), &env, draining(&asked), |dialer| async move {
        let mut calls = Calls {
            client: opened(&dialer, sdk_hello()).await,
            next: 0,
        };
        calls
            .call("run.start", json!({ "run_id": "drained" }))
            .await;
        let opened = calls.open("drained", "ship").await;
        calls.send("drained", "page.goto").await;
        asked.cancel();
        tokio::time::sleep(Duration::from_secs(2)).await;
        let closed = calls
            .close(
                "drained",
                &opened,
                json!({ "ended": "returned", "output": 1 }),
            )
            .await;
        while calls.client.next().await.is_some() {}
        closed
    });

    let stopped = run_row(&run_folder(&env, "drained"));
    assert_eq!(
        (
            format!("{end:?}"),
            &closed["result"]["judged"],
            &stopped["lifecycle"],
            &stopped["stop_reason"],
        ),
        (
            "Drained".to_owned(),
            &json!("done"),
            &json!("stopped"),
            &json!({ "kind": "drain" }),
        ),
        "{closed}"
    );
}

/// A drain whose grace leaves less than the Run's `timeout.close` waits
/// for a running body only within the grace, leaving room for the Run's
/// end: the body is cut short, the Run stops for the drain with its
/// Effect uncertain, and the Daemon ends by its drain grace.
/// Covers: `story:3-52`, `story:3-99`, `error:effect_uncertain`
#[test]
fn a_drain_waits_for_a_running_effect_only_within_its_grace() {
    let env = TestEnv::new();
    let listed = &env;
    let asked = CancellationToken::new();
    let grace = Duration::from_secs(10);
    let options = DaemonOptions {
        drain: Drain {
            asked: Some(asked.clone()),
            grace,
        },
        ..draining(&asked)
    };

    let (end, waiting) = daemon_within(
        &collie(),
        &env,
        BlockingPolicy::Inline,
        options,
        grace,
        |dialer| async move {
            let mut calls = Calls {
                client: opened(&dialer, sdk_hello()).await,
                next: 0,
            };
            calls.call("run.start", json!({ "run_id": "graced" })).await;
            calls.open("graced", "ship").await;
            calls.send("graced", "page.goto").await;
            asked.cancel();
            tokio::time::sleep(Duration::from_secs(4)).await;
            let waiting = index_row(listed, "graced")["lifecycle"].clone();
            while calls.client.next().await.is_some() {}
            waiting
        },
    );

    let stopped = run_row(&run_folder(&env, "graced"));
    let report = attached_with(
        &collie(),
        || dependencies(&env),
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await.unwrap();
            call(&mut client, 1, "run.report", json!({ "run_id": "graced" })).await
        },
    );
    let again = declared_again(|| on(&env, None), "graced", "ship");
    let effect = &report["result"]["uncertain_effects"][0];
    assert_eq!(
        (
            end.map(|end| format!("{end:?}")),
            waiting,
            &stopped["lifecycle"],
            &stopped["stop_reason"],
            (&effect["key"], &effect["reason"]),
            code(&again),
        ),
        (
            Some("Drained".to_owned()),
            json!("running"),
            &json!("stopped"),
            &json!({ "kind": "drain" }),
            (&json!("ship"), &json!("interrupted")),
            &json!("effect_uncertain"),
        ),
        "{report} {again}"
    );
}

#[derive(Debug)]
struct AttemptLease {
    attempt: EffectAttempt,
}

impl LeaseCheck for AttemptLease {
    fn check(&self) -> Result<(), LeaseEnded> {
        Ok(())
    }

    fn withheld(&self, _ended: LeaseEnded, method: &str) -> CallError {
        failed(format!("unexpectedly withheld {method}"))
    }

    fn effect_attempt(&self) -> Option<EffectAttempt> {
        Some(self.attempt.clone())
    }
}

struct FixedAttempt(CrawlRequestRef);

impl AttemptWrites for FixedAttempt {
    fn stage(&self, _: &str, _: u64, _: StagedWrite) -> Result<StagedKey, Unstaged> {
        Ok(StagedKey::Untouched)
    }

    fn staged(&self, _: &str, _: u64, _: &str) -> Result<StagedKey, Unstaged> {
        Ok(StagedKey::Untouched)
    }

    fn begin_effect(&self, _: &str, _: u64) -> Result<CrawlRequestRef, Unstaged> {
        Ok(self.0.clone())
    }

    fn end_effect(&self, _: &str, _: u64) {}

    fn holds(&self, _: &str, _: u64) -> bool {
        true
    }
}

struct FixedStaging(Arc<FixedAttempt>);

impl AttemptStaging for FixedStaging {
    fn staging_of<'a>(&'a self, _run_id: &'a RunId) -> StagingOf<'a> {
        let writes: Arc<dyn AttemptWrites> = Arc::clone(&self.0) as Arc<dyn AttemptWrites>;
        Box::pin(async move { Some(writes) })
    }
}

/// An uncertain Effect declared through a crawl attempt carries the
/// request's `id`, `url` and `label` in `effect.close`, in
/// `effect_uncertain`'s details, in `run.finish`'s report and in
/// `run.report` after the engine restarts (issue 3168).
/// Covers: `error:effect_uncertain`, `operation:effect.open`, `operation:effect.close`
#[test]
fn a_crawl_attempts_uncertain_effect_keeps_its_request_reference_across_restarts() {
    let env = TestEnv::new();
    let request = CrawlRequestRef {
        id: "42".to_owned(),
        url: "https://shop.test/items/42".to_owned(),
        label: "item".to_owned(),
    };
    let effects = Effects::default();
    let identity = Identity {
        product: Product::Collie,
        product_version: version(),
        channel: Channel::CratesIo,
    };
    let staging = FixedStaging(Arc::new(FixedAttempt(request)));
    let composition = Composition::default()
        .with(crate::info::contribution_sharing(&effects))
        .with(window(&effects).with_attempt_staging(Arc::new(staging)));
    let engine = Engine::new(identity, &composition).unwrap();
    let attempt = json!({ "crawl_request_id": "42", "lease_epoch": 1 });

    let (closed, again, finished) = attached_with(
        &engine,
        || dependencies(&env),
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await.unwrap();
            let mut calls = Calls { client, next: 0 };
            calls
                .call("run.start", json!({ "run_id": "crawl-fx" }))
                .await;
            let opened = calls
                .call(
                    "effect.open",
                    json!({ "run_id": "crawl-fx", "key": "buy", "attempt": attempt }),
                )
                .await;
            calls
                .call(
                    "test.effect_send",
                    json!({ "run_id": "crawl-fx", "command": "Input.dispatchMouseEvent", "attempt": attempt }),
                )
                .await;
            let closed = calls
                .close("crawl-fx", &opened, json!({ "ended": "threw" }))
                .await;
            let again = calls
                .call(
                    "effect.open",
                    json!({ "run_id": "crawl-fx", "key": "buy", "attempt": attempt }),
                )
                .await;
            let finished = calls
                .call("run.finish", json!({ "run_id": "crawl-fx" }))
                .await;
            (closed, again, finished)
        },
    );

    let report = attached_with(
        &collie(),
        || dependencies(&env),
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await.unwrap();
            call(
                &mut client,
                1,
                "run.report",
                json!({ "run_id": "crawl-fx" }),
            )
            .await
        },
    );

    let expected = json!({
        "id": "42",
        "url": "https://shop.test/items/42",
        "label": "item",
    });
    assert_eq!(
        (
            &closed["result"]["effect"]["request"],
            &again["error"]["data"]["request"],
            &finished["result"]["uncertain_effects"][0]["request"],
            &report["result"]["uncertain_effects"][0]["request"],
        ),
        (&expected, &expected, &expected, &expected),
        "{closed} {again} {finished} {report}"
    );
}

/// A Run with an Effect body that outlives its safe point stops cleanly under
/// `run.stop` without returning `deadline_exceeded` when both phases stay
/// within `timeout.close` (#3537).
/// Covers: `story:3-52`, `operation:run.stop`, `setting:timeout.close`
#[test]
fn run_stop_waits_for_an_effect_body_that_outlives_the_safe_point() {
    let env = TestEnv::new();

    let (stopped, closed) = attached_with(
        &collie(),
        || dependencies(&env),
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await.unwrap();
            let mut calls = Calls { client, next: 0 };
            let driven = calls
                .call(
                    "test.effect_drive",
                    json!({ "run_id": "outlived", "safe_point_ms": 20_000 }),
                )
                .await;
            assert!(driven.get("result").is_some(), "{driven}");
            let opened = calls.open("outlived", "ship").await;
            calls.send("outlived", "page.goto").await;

            // Ask `run.stop` without waiting yet; the safe point arrives at 20 s
            // (< 30 s) and the Effect body closes at 40 s (20 s after the safe
            // point, < 30 s, though 40 s > 30 s total).
            calls
                .client
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 100,
                    "method": "run.stop",
                    "params": { "run_id": "outlived" },
                })])
                .await;
            tokio::time::sleep(Duration::from_secs(40)).await;
            calls
                .client
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 101,
                    "method": "effect.close",
                    "params": {
                        "run_id": "outlived",
                        "entry": opened["result"]["entry"],
                        "outcome": { "ended": "returned", "output": 1 },
                    },
                })])
                .await;
            let first = calls.client.next().await.unwrap();
            let second = calls.client.next().await.unwrap();
            if first["id"] == json!(100) {
                (first, second)
            } else {
                (second, first)
            }
        },
    );

    assert_eq!(
        (
            &closed["result"]["judged"],
            &stopped["result"]["lifecycle"],
            &stopped["result"]["completeness"],
            &stopped["result"]["stop_reason"],
            &stopped["result"]["uncertain_effects"],
        ),
        (
            &json!("done"),
            &json!("stopped"),
            &json!("incomplete"),
            &json!({ "kind": "abort", "by": "program" }),
            &Value::Null,
        ),
        "stopped={stopped} closed={closed}"
    );
}

/// When an Effect body never closes after the safe point, `settle_run` cuts it
/// short after `timeout.close` and `run.stop` answers the Run report (with the
/// Effect marked uncertain) rather than falsely answering `deadline_exceeded`
/// (#3537).
/// Covers: `story:3-52`, `operation:run.stop`, `setting:timeout.close`
#[test]
fn run_stop_cuts_short_an_unclosed_effect_without_deadline_exceeded() {
    let env = TestEnv::new();

    let stopped = attached_with(
        &collie(),
        || dependencies(&env),
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await.unwrap();
            let mut calls = Calls { client, next: 0 };
            let driven = calls
                .call(
                    "test.effect_drive",
                    json!({ "run_id": "unclosed", "safe_point_ms": 10_000 }),
                )
                .await;
            assert!(driven.get("result").is_some(), "{driven}");
            calls.open("unclosed", "ship").await;
            calls.send("unclosed", "page.goto").await;
            calls
                .call("run.stop", json!({ "run_id": "unclosed" }))
                .await
        },
    );

    let report = &stopped["result"];
    assert_eq!(
        (
            &report["lifecycle"],
            &report["stop_reason"],
            &report["uncertain_effects"][0]["key"],
            &report["uncertain_effects"][0]["reason"],
        ),
        (
            &json!("stopped"),
            &json!({ "kind": "abort", "by": "program" }),
            &json!("ship"),
            &json!("interrupted"),
        ),
        "{stopped}"
    );
}

/// An explicit shorter `timeout` on `run.stop` still bounds the whole stop
/// (safe point plus Effect settlement) and returns `deadline_exceeded` while
/// the Run continues stopping (#3537).
/// Covers: `story:3-52`, `operation:run.stop`, `setting:timeout.close`, `error:deadline_exceeded`
#[test]
fn run_stop_with_explicit_short_timeout_fails_with_deadline_exceeded_while_effect_settles() {
    let env = TestEnv::new();

    let (stopped, closed, finished) =
        started(&env, "short-stop", json!({}), |mut calls| async move {
            let opened = calls.open("short-stop", "ship").await;
            calls.send("short-stop", "page.goto").await;
            let stopped = calls
                .call(
                    "run.stop",
                    json!({ "run_id": "short-stop", "timeout": 1_000 }),
                )
                .await;
            let closed = calls
                .close(
                    "short-stop",
                    &opened,
                    json!({ "ended": "returned", "output": 1 }),
                )
                .await;
            let finished = calls
                .call("run.finish", json!({ "run_id": "short-stop" }))
                .await;
            (stopped, closed, finished)
        });

    assert_eq!(
        (
            code(&stopped),
            &stopped["error"]["data"]["limit"],
            &closed["result"]["judged"],
            &finished["result"]["lifecycle"],
            &finished["result"]["stop_reason"],
        ),
        (
            &json!("deadline_exceeded"),
            &json!({ "key": "timeout.close", "value": 1_000, "layer": "run", "origin": "argument" }),
            &json!("done"),
            &json!("stopped"),
            &json!({ "kind": "abort", "by": "program" }),
        ),
        "stopped={stopped} closed={closed} finished={finished}"
    );
}

/// Observed external destination for `#4885`: records every covered command
/// that actually crossed the send window, together with whether an independent
/// read-only SQLite reader already saw the committed `sent` mark before
/// dispatch.
#[derive(Clone)]
struct Destination {
    dispatched: Arc<crate::sync::Mutex<Vec<DispatchedCommand>>>,
}

impl Default for Destination {
    fn default() -> Self {
        Self {
            dispatched: Arc::new(crate::sync::Mutex::new(Vec::new())),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DispatchedCommand {
    command: String,
    idempotency_key: String,
    mark_committed_before_dispatch: bool,
}

impl Destination {
    fn snapshot(&self) -> Vec<DispatchedCommand> {
        self.dispatched.lock().clone()
    }
}

/// Calls `send_window.sending(...)` and dispatches to `Destination` only if the
/// sent-mark barrier succeeded, checking an independent read-only reader on the
/// run file right before recording the dispatched command.
const DISPATCH: Operation = Operation {
    name: "test.effect_dispatch",
    description: "Marks sent, verifies independent reader, and dispatches to observed destination.",
    ..SEND
};

/// Installs a SQLite authorizer on the live Run's writer connections that
/// denies `PRAGMA synchronous = FULL`, failing the transition into required
/// sync mode.
const DENY_SYNC_FULL: Operation = Operation {
    name: "test.deny_sync_full",
    description: "Denies PRAGMA synchronous = FULL on the live Run's writer.",
    ..SEND
};

/// Runs an ordinary Run-state write on the live Run and reports its active
/// `synchronous` pragma value.
const ORDINARY_WRITE: Operation = Operation {
    name: "test.ordinary_write",
    description: "Performs an ordinary Run-state write and returns its synchronous pragma.",
    ..SEND
};

fn deny_synchronous_full_authorizer(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    connection.authorizer(Some(|ctx: rusqlite::hooks::AuthContext<'_>| {
        if matches!(
            ctx.action,
            rusqlite::hooks::AuthAction::Pragma {
                pragma_name: "synchronous",
                pragma_value: Some("FULL"),
            }
        ) {
            rusqlite::hooks::Authorization::Deny
        } else {
            rusqlite::hooks::Authorization::Allow
        }
    }))?;
    Ok(())
}

/// Reads `(state, first_command)` for `key` from `run_file` through an
/// independent read-only SQLite connection (never through the Run's writer).
fn independent_journal_row(
    run_file: &std::path::Path,
    vfs: Option<&str>,
    key: &str,
) -> Option<(String, Option<String>)> {
    let reader = crate::run_state::open_reader(run_file, vfs).ok()?;
    let mut statement = reader
        .prepare_cached("SELECT state, first_command FROM effect_journal WHERE key = ?1")
        .ok()?;
    statement
        .query_row([key], |row| Ok((row.get(0)?, row.get(1)?)))
        .ok()
}

/// Writes `run_state.*` settings into `env`'s user configuration.
fn configure_durability(env: &TestEnv, settings: &str) {
    let folder = env.home().join("1");
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture creates its isolated Goodfetch home configuration"
    )]
    std::fs::create_dir_all(&folder).unwrap();
    #[expect(
        clippy::disallowed_methods,
        reason = "test fixture writes its isolated Goodfetch home configuration"
    )]
    std::fs::write(
        folder.join("configuration.toml"),
        format!("version = \"0.1\"\n\n[settings]\n{settings}"),
    )
    .unwrap();
}

/// A Collie engine sharing `effects` with observed destination `destination`
/// and optional `vfs_name` for independent journal reads before dispatch.
fn collie_observed(destination: Destination, vfs_name: Option<String>) -> Engine {
    let effects = Effects::default();
    let identity = Identity {
        product: Product::Collie,
        product_version: version(),
        channel: Channel::CratesIo,
    };
    let dispatch_dest = destination;
    let dispatch_vfs = vfs_name;
    let observed = Contribution::new("test-effect-observed")
        .with_handler(Handler::new(
            &DISPATCH,
            move |params: Value, context: CallContext| {
                let destination = dispatch_dest.clone();
                let vfs_name = dispatch_vfs.clone();
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                    let run = context.runs().live(run_id).await.map_err(failed)?;
                    let command = params["command"].as_str().unwrap().to_owned();
                    let key = params["key"].as_str().unwrap().to_owned();
                    let idempotency_key = params["idempotency_key"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    run.send_window.sending(None, &command).await?;
                    // Observe the independent journal reader BEFORE dispatching
                    // the covered command to the destination.
                    let row = independent_journal_row(run.state.path(), vfs_name.as_deref(), &key);
                    let committed = matches!(
                        row,
                        Some((ref state, Some(ref cmd))) if state == "sent" && cmd == &command
                    );
                    destination.dispatched.lock().push(DispatchedCommand {
                        command,
                        idempotency_key,
                        mark_committed_before_dispatch: committed,
                    });
                    Ok::<Value, CallError>(json!({ "dispatched": true }))
                }
            },
        ))
        .with_handler(Handler::new(
            &DENY_SYNC_FULL,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let run = context.runs().live(run_id).await.map_err(failed)?;
                run.state
                    .warm_writers(deny_synchronous_full_authorizer)
                    .await
                    .map_err(failed)?;
                Ok::<Value, CallError>(json!({ "armed": true }))
            },
        ))
        .with_handler(Handler::new(
            &ORDINARY_WRITE,
            |params: Value, context: CallContext| async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let run = context.runs().live(run_id).await.map_err(failed)?;
                let synchronous: i64 = run
                    .state
                    .write(|connection| {
                        connection.pragma_query_value(None, "synchronous", |row| row.get(0))
                    })
                    .await
                    .map_err(failed)?;
                Ok::<Value, CallError>(json!({ "synchronous": synchronous }))
            },
        ));
    let composition = Composition::default()
        .with(crate::info::contribution_sharing(&effects))
        .with(window(&effects))
        .with(observed);
    Engine::new(identity, &composition).unwrap()
}

/// Runs `talk` on a Collie engine with `destination` and `vfs`, optionally
/// crashing `vfs` and killing the engine afterwards.
fn killed_observed<F, Fut, T>(
    env: &TestEnv,
    vfs: &CrashVfs,
    destination: &Destination,
    run_id: &str,
    crash: Option<CrashKind>,
    talk: F,
) -> T
where
    F: FnOnce(Calls) -> Fut,
    Fut: Future<Output = T>,
{
    let runtime = goodfetch_test_support::runtime();
    let talked = runtime.block_on(async {
        let (network, dialer) = transport::in_memory();
        let engine = collie_observed(destination.clone(), Some(vfs.name().to_owned()));
        let serving = engine.run_attached(Network::InMemory(network), on(env, Some(vfs)));
        let talking = async {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            talk(begun(client, "run.start", run_id, json!({})).await).await
        };
        tokio::select! {
            served = serving => panic!("the engine ended: {served:?}"),
            talked = talking => talked,
        }
    });
    if let Some(kind) = crash {
        vfs.crash(kind);
    }
    drop(runtime);
    talked
}

/// Resumes `run_id` in a fresh engine on `vfs` and runs `talk`.
fn resumed_observed<F, Fut, T>(
    env: &TestEnv,
    vfs: &CrashVfs,
    destination: &Destination,
    run_id: &str,
    talk: F,
) -> T
where
    F: FnOnce(Calls) -> Fut,
    Fut: Future<Output = T>,
{
    let run_id = run_id.to_owned();
    let engine = collie_observed(destination.clone(), Some(vfs.name().to_owned()));
    attached_with(
        &engine,
        || on(env, Some(vfs)),
        |client| async move { talk(begun(client, "run.resume", &run_id, json!({})).await).await },
    )
}

/// Runs one probe of `test.effect_dispatch` under `settings` with an
/// `IoFault::Error` injected at `offset` operations after `effect.open`.
fn probe_effect_dispatch_fault(settings: &str, label: &str, offset: u64) -> (Value, u64) {
    let probe_env = TestEnv::new();
    configure_durability(&probe_env, settings);
    let probe_vfs = CrashVfs::register(
        &probe_env.unique_name(&format!("fx-sync-{label}-{offset}")),
        probe_env.seed(),
    )
    .unwrap();
    let probe_dest = Destination::default();
    let faulted = probe_vfs.clone();
    killed_observed(
        &probe_env,
        &probe_vfs,
        &probe_dest,
        "probe",
        None,
        |mut calls| async move {
            let opened = calls.open("probe", "pay").await;
            let idem = opened["result"]["idempotency_key"]
                .as_str()
                .unwrap()
                .to_owned();
            let before_syncs = faulted.syncs();
            faulted.fail_at(faulted.operations() + offset, IoFault::Error);
            let reply = calls
                .call(
                    "test.effect_dispatch",
                    json!({
                        "run_id": "probe",
                        "key": "pay",
                        "command": "locator.click",
                        "idempotency_key": idem,
                    }),
                )
                .await;
            (reply, faulted.syncs() - before_syncs)
        },
    )
}

/// Finds the exact `CrashVfs` operation offset of the `xSync` performed by
/// `test.effect_dispatch` at `settings` so required-sync failure can be
/// injected separately from commit-write failure.
fn find_effect_dispatch_sync_offset(settings: &str) -> u64 {
    let env = TestEnv::new();
    configure_durability(&env, settings);
    let vfs = CrashVfs::register(&env.unique_name("fx-sync-probe"), env.seed()).unwrap();
    let dest = Destination::default();
    let probed = vfs.clone();
    let (before_ops, after_ops, syncs_added) =
        killed_observed(&env, &vfs, &dest, "probe", None, |mut calls| async move {
            let opened = calls.open("probe", "pay").await;
            let idem = opened["result"]["idempotency_key"]
                .as_str()
                .unwrap()
                .to_owned();
            let before_ops = probed.operations();
            let before_syncs = probed.syncs();
            let reply = calls
                .call(
                    "test.effect_dispatch",
                    json!({
                        "run_id": "probe",
                        "key": "pay",
                        "command": "locator.click",
                        "idempotency_key": idem,
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "{reply}");
            (
                before_ops,
                probed.operations(),
                probed.syncs() - before_syncs,
            )
        });
    assert!(
        syncs_added >= 1,
        "expected sync for Syncing::Sent under {settings}, got {syncs_added}"
    );

    for offset in 0..(after_ops - before_ops) {
        let (reply, syncs_delta) = probe_effect_dispatch_fault(settings, "op", offset);
        if code(&reply) == &json!("run_state_unavailable") && syncs_delta == 0 {
            let next_offset = offset + 1;
            if next_offset == after_ops - before_ops {
                return offset;
            }
            let (_, next_syncs) = probe_effect_dispatch_fault(settings, "next", next_offset);
            if next_syncs >= 1 {
                return offset;
            }
        }
    }
    panic!("could not find xSync offset for {settings}");
}

/// Before dispatching the first covered command, an Effect's sent mark must
/// commit (observable through an independent journal reader at `fast`,
/// `periodic`, and `off`) and synchronize at `fast` (effective sync `never`)
/// and `periodic` (effective sync `interval`), while only `off` omits
/// synchronization and ordinary writes keep their chosen sync policy (#4885).
///
/// Covers: `story:3-34`, `setting:run_state.durability`, `setting:run_state.batch.sync`
#[rstest]
#[case::fast("run_state.durability = \"fast\"\n", true, true)]
#[case::periodic(
    "run_state.durability = \"periodic\"\nrun_state.commit_interval = 3600000\n",
    true,
    true
)]
#[case::off("run_state.durability = \"off\"\n", false, false)]
fn an_effects_sent_mark_commits_before_dispatch_and_syncs_except_at_off(
    #[case] settings: &str,
    #[case] expects_sync: bool,
    #[case] survives_power_cut: bool,
) {
    let env = TestEnv::new();
    configure_durability(&env, settings);
    let vfs = CrashVfs::register(&env.unique_name("fx-commit-sync"), env.seed()).unwrap();
    let destination = Destination::default();
    let reader_path = run_folder(&env, "mark-ok").join("run.sqlite");
    let vfs_name = vfs.name().to_owned();
    let observed_vfs = vfs.clone();

    let (before_dispatch, sent_syncs, ordinary_syncs, dispatched) = killed_observed(
        &env,
        &vfs,
        &destination,
        "mark-ok",
        survives_power_cut.then_some(CrashKind::PowerCut),
        |mut calls| async move {
            let opened = calls.open("mark-ok", "ship").await;
            let idem = opened["result"]["idempotency_key"]
                .as_str()
                .unwrap()
                .to_owned();
            let before_dispatch = independent_journal_row(&reader_path, Some(&vfs_name), "ship");
            let syncs_before_sent = observed_vfs.syncs();
            let reply = calls
                .call(
                    "test.effect_dispatch",
                    json!({
                        "run_id": "mark-ok",
                        "key": "ship",
                        "command": "locator.click",
                        "idempotency_key": idem,
                    }),
                )
                .await;
            assert!(reply.get("result").is_some(), "{reply}");
            let sent_syncs = observed_vfs.syncs() - syncs_before_sent;

            // Ordinary writes after the sent mark keep their chosen unsynced policy.
            let syncs_before_ordinary = observed_vfs.syncs();
            let ordinary = calls
                .call("test.ordinary_write", json!({ "run_id": "mark-ok" }))
                .await;
            assert!(ordinary.get("result").is_some(), "{ordinary}");
            let ordinary_syncs = observed_vfs.syncs() - syncs_before_ordinary;
            (before_dispatch, sent_syncs, ordinary_syncs, reply)
        },
    );

    let sent = destination.snapshot();
    assert!(
        !matches!(before_dispatch, Some((ref state, _)) if state == "sent"),
        "mark must not be sent before dispatch: {before_dispatch:?}"
    );
    assert_eq!(dispatched["result"], json!({ "dispatched": true }));
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(
        sent[0].mark_committed_before_dispatch,
        "independent journal reader must see committed sent mark before dispatch"
    );
    assert_eq!(sent_syncs > 0, expects_sync, "sent_syncs={sent_syncs}");
    assert_eq!(
        ordinary_syncs, 0,
        "ordinary writes must retain their chosen unsynced policy"
    );

    if survives_power_cut {
        let again = resumed_observed(
            &env,
            &vfs,
            &destination,
            "mark-ok",
            |mut calls| async move { calls.open("mark-ok", "ship").await },
        );
        assert_eq!(
            code(&again),
            &json!("effect_uncertain"),
            "synchronized sent mark must survive power cut: {again}"
        );
    }
}

/// Failing the transition into `synchronous=FULL`, the commit write, or the
/// required sync separately withholds the first covered command (zero commands
/// at the destination, no committed sent mark in an independent reader) and
/// reopens as a failed local write (`perform`), not an uncertain external
/// result (`effect_uncertain`), while keeping ordinary writes on their chosen
/// policy (#4885).
///
/// Covers: `story:3-34`, `error:run_state_unavailable`, `operation:effect.open`
#[rstest]
#[case::transition_at_fast("run_state.durability = \"fast\"\n", "transition", false)]
#[case::commit_at_fast("run_state.durability = \"fast\"\n", "commit", false)]
#[case::commit_at_off("run_state.durability = \"off\"\n", "commit", true)]
#[case::sync_at_fast("run_state.durability = \"fast\"\n", "sync", false)]
#[case::sync_at_periodic(
    "run_state.durability = \"periodic\"\nrun_state.commit_interval = 3600000\n",
    "sync",
    false
)]
fn failing_transition_commit_or_sync_withholds_command_and_reopens_as_local_failure(
    #[case] settings: &str,
    #[case] failure: &str,
    #[case] clean_stop_for_off: bool,
) {
    let sync_offset = (failure == "sync").then(|| find_effect_dispatch_sync_offset(settings));
    let env = TestEnv::new();
    configure_durability(&env, settings);
    let vfs =
        CrashVfs::register(&env.unique_name(&format!("fx-fail-{failure}")), env.seed()).unwrap();
    let destination = Destination::default();
    let reader_path = run_folder(&env, "withheld").join("run.sqlite");
    let vfs_name = vfs.name().to_owned();
    let faulted = vfs.clone();
    let mode = failure.to_owned();

    let (dispatch_reply, sent_syncs, live_journal, ordinary_after) = killed_observed(
        &env,
        &vfs,
        &destination,
        "withheld",
        None,
        |mut calls| async move {
            let opened = calls.open("withheld", "charge").await;
            let idem = opened["result"]["idempotency_key"]
                .as_str()
                .unwrap()
                .to_owned();
            let before_syncs = faulted.syncs();
            match mode.as_str() {
                "transition" => {
                    let armed = calls
                        .call("test.deny_sync_full", json!({ "run_id": "withheld" }))
                        .await;
                    assert_eq!(armed["result"], json!({ "armed": true }), "{armed}");
                }
                "commit" => {
                    faulted.fail_at(faulted.operations(), IoFault::Full);
                }
                "sync" => {
                    faulted.fail_at(faulted.operations() + sync_offset.unwrap(), IoFault::Error);
                }
                other => unreachable!("unexpected mode {other}"),
            }
            let dispatch_reply = calls
                .call(
                    "test.effect_dispatch",
                    json!({
                        "run_id": "withheld",
                        "key": "charge",
                        "command": "locator.click",
                        "idempotency_key": idem,
                    }),
                )
                .await;
            let sent_syncs = faulted.syncs() - before_syncs;
            let live_journal = independent_journal_row(&reader_path, Some(&vfs_name), "charge");

            let ordinary_after = if mode == "transition" {
                let before_ord = faulted.syncs();
                let ord = calls
                    .call("test.ordinary_write", json!({ "run_id": "withheld" }))
                    .await;
                Some((
                    ord["result"]["synchronous"].clone(),
                    faulted.syncs() - before_ord,
                ))
            } else {
                None
            };

            if clean_stop_for_off {
                faulted.free_space();
                let _ = calls
                    .call("run.finish", json!({ "run_id": "withheld" }))
                    .await;
            }
            (dispatch_reply, sent_syncs, live_journal, ordinary_after)
        },
    );
    vfs.free_space();

    let sent = destination.snapshot();
    assert_eq!(
        code(&dispatch_reply),
        &json!("run_state_unavailable"),
        "{dispatch_reply}"
    );
    assert!(
        sent.is_empty(),
        "zero covered commands may be dispatched on {failure} failure: {sent:?}"
    );
    assert_eq!(sent_syncs, 0, "no sync completes on {failure} failure");
    assert!(
        !matches!(live_journal, Some((ref state, _)) if state == "sent"),
        "independent reader must not observe a sent mark after {failure} failure: {live_journal:?}"
    );
    if let Some((sync_mode, ord_syncs)) = ordinary_after {
        assert_eq!(sync_mode, json!(1));
        assert_eq!(ord_syncs, 0);
    }

    // Reopen in a fresh engine: failed local write must reopen as `perform`,
    // never `effect_uncertain`.
    let reopened = resumed_observed(
        &env,
        &vfs,
        &destination,
        "withheld",
        |mut calls| async move { calls.open("withheld", "charge").await },
    );
    assert_eq!(
        (&reopened["result"]["answer"], code(&reopened)),
        (&json!("perform"), &Value::Null),
        "failed local write ({failure}) must reopen as perform, not uncertain: {reopened}"
    );
}

/// On a lost reply after dispatch, reopening under `fast` or `periodic`
/// observes the surviving sent mark and destination acknowledgement, refuses
/// automatic repeat with `effect_uncertain`, and reconciles cleanly without
/// dispatching a second command (#4885).
///
/// Covers: `story:3-34`, `error:effect_uncertain`, `operation:effect.open`
#[rstest]
#[case::fast("run_state.durability = \"fast\"\n")]
#[case::periodic("run_state.durability = \"periodic\"\nrun_state.commit_interval = 3600000\n")]
fn a_lost_reply_after_dispatch_reconciles_without_automatic_repeat(#[case] settings: &str) {
    let env = TestEnv::new();
    configure_durability(&env, settings);
    let vfs = CrashVfs::register(&env.unique_name("fx-lost-reply"), env.seed()).unwrap();
    let destination = Destination::default();

    let (entry, idempotency_key) = killed_observed(
        &env,
        &vfs,
        &destination,
        "lost-reply",
        Some(CrashKind::PowerCut),
        |mut calls| async move {
            let opened = calls.open("lost-reply", "capture-payment").await;
            let entry = opened["result"]["entry"].as_str().unwrap().to_owned();
            let idem = opened["result"]["idempotency_key"]
                .as_str()
                .unwrap()
                .to_owned();
            let reply = calls
                .call(
                    "test.effect_dispatch",
                    json!({
                        "run_id": "lost-reply",
                        "key": "capture-payment",
                        "command": "locator.click",
                        "idempotency_key": idem,
                    }),
                )
                .await;
            assert_eq!(reply["result"], json!({ "dispatched": true }), "{reply}");
            // Reply lost: power cut before `effect.close`.
            (entry, idem)
        },
    );

    let after_dispatch = destination.snapshot();
    assert_eq!(after_dispatch.len(), 1);
    assert_eq!(after_dispatch[0].idempotency_key, idempotency_key);
    assert!(after_dispatch[0].mark_committed_before_dispatch);

    // Reopen in a fresh engine: existing sent mark is distinguished as
    // `effect_uncertain` (uncertain external result, no automatic repeat) and
    // reconciled against the destination acknowledgement.
    let (uncertain, reconciled, after_reconcile, report) = resumed_observed(
        &env,
        &vfs,
        &destination,
        "lost-reply",
        |mut calls| async move {
            let uncertain = calls.open("lost-reply", "capture-payment").await;
            let reconciled = calls
                .call(
                    "test.effect_reconcile",
                    json!({
                        "run_id": "lost-reply",
                        "entry": entry,
                        "answer": "happened",
                    }),
                )
                .await;
            let after_reconcile = calls.open("lost-reply", "capture-payment").await;
            let report = calls
                .call("run.finish", json!({ "run_id": "lost-reply" }))
                .await;
            (uncertain, reconciled, after_reconcile, report)
        },
    );

    let final_dispatched = destination.snapshot();
    assert_eq!(
        (
            code(&uncertain),
            &uncertain["error"]["data"]["key"],
            &reconciled["result"]["answered"]["key"],
            &after_reconcile["result"]["answer"],
            &report["result"]["verdict"],
            &report["result"]["uncertain_effects"],
            final_dispatched.len(),
        ),
        (
            &json!("effect_uncertain"),
            &json!("capture-payment"),
            &json!("capture-payment"),
            &json!("reconciled"),
            &json!("verified"),
            &Value::Null,
            1,
        ),
        "uncertain={uncertain} reconciled={reconciled} after={after_reconcile} report={report}"
    );
}
