//! A raw call in its Run's trace (ADR 0099, G8), over the in-memory
//! network: a call whose `_meta` marks it raw is a line of its Run's
//! `trace/calls.jsonl`, marked raw, with its operation, when it arrived and
//! how it ended, whether it names its Run by its Run ID or by a page; a
//! generated call, the same operation without the mark, writes nothing
//! there; and a raw call naming a live Run that the engine refuses before its
//! handler (`invalid_params`, `not_in_product`, `person_required`, or
//! `too_many_calls`) is recorded in that Run's trace with its Error code.

use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::home::RUN_TRACE_CALLS;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::{TestEnv, raw_call_lines};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::run::{call, run_folder};
use super::takeover::killed_after;
use super::trace::asking;
use super::{Client, IN_FLIGHT_CAP, attached_on, engine_with, hello, owed, request};
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Handler, RunOfCall};
use crate::runs::{RunEndHandler, RunEndObserver, RunEndedContext};

/// A call that names its page, and answers.
const ON_PAGE: Operation = Operation {
    name: "test.on_page",
    description: "Answers a call that names its page.",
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

/// The page every Run of [`Pages`] opened.
const PAGE: &str = "the-page";

/// The Run the tests start.
const RUN: &str = "marked";

/// Pages as their contribution finds their Run: [`PAGE`] is [`RUN`]'s.
struct Pages;

impl RunOfCall for Pages {
    fn page_run<'a>(
        &'a self,
        page_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
        Box::pin(ready(
            (page_id == PAGE).then(|| RunId::parse(RUN).expect("the test's Run ID parses")),
        ))
    }

    fn session_run(&self, _session_id: &str) -> Option<RunId> {
        None
    }
}

/// `test.on_page`, and [`Pages`].
fn pages() -> Contribution {
    Contribution::new("test-pages")
        .with_handler(Handler::new(&ON_PAGE, |_: Value, _: CallContext| {
            ready(Ok::<Value, CallError>(json!({ "on_page": true })))
        }))
        .with_run_of_call(Arc::new(Pages))
}

/// Starts [`RUN`], makes `calls` and finishes it, then answers each call's
/// reply and the lines of the Run's raw call log, without when each call
/// arrived, which the test asserts is there.
fn traced(calls: &[(&str, Value)]) -> (Vec<Value>, Vec<Value>) {
    let (mut replies, lines) = ended_by(calls, &("run.finish", json!({ "run_id": RUN })));
    replies.pop();
    (replies, lines)
}

/// [`traced`], [`RUN`] ended by `ending`, whose reply is the last.
fn ended_by(calls: &[(&str, Value)], ending: &(&str, Value)) -> (Vec<Value>, Vec<Value>) {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(pages()));
    let calls: Vec<(String, Value)> = calls
        .iter()
        .chain([ending])
        .map(|(method, params)| ((*method).to_owned(), params.clone()))
        .collect();
    let replies = attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.start", json!({ "run_id": RUN })).await;
        let mut replies = Vec::new();
        for (id, (method, params)) in (2..).zip(calls) {
            replies.push(call(&mut client, id, &method, params).await);
        }
        replies
    });
    (
        replies,
        raw_call_lines(&run_folder(&env, RUN).join(RUN_TRACE_CALLS)),
    )
}

/// `params`, marked raw.
fn raw(params: &Value) -> Value {
    let mut params = params.clone();
    params["_meta"] = json!({ "raw": true });
    params
}

/// Covers: `story:11-181`
#[test]
fn a_raw_call_is_a_line_of_its_runs_trace_marked_raw_with_how_it_ended() {
    let by_run = json!({ "run_id": RUN });
    let by_page = json!({ "page_id": PAGE });

    let (replies, lines) = traced(&[
        ("run.usage", raw(&by_run)),
        ("test.crawl_setting", raw(&by_run)),
        ("test.on_page", raw(&by_page)),
    ]);

    assert_eq!(
        replies[1]["error"]["data"]["code"],
        json!("not_in_product"),
        "{}",
        replies[1]
    );
    assert_eq!(
        lines,
        [
            json!({ "operation": "run.usage", "raw": true, "ended": "answered" }),
            json!({
                "operation": "test.crawl_setting",
                "raw": true,
                "ended": { "failed": "not_in_product" },
            }),
            json!({ "operation": "test.on_page", "raw": true, "ended": "answered" }),
        ]
    );
}

/// A raw call that ends its own Run, or waits for its end, is a line of
/// that Run's trace, written before the Run's end closes it.
/// Covers: `story:11-181`
#[rstest]
#[case::finish("run.finish", "finished")]
#[case::stop("run.stop", "stopped")]
#[case::abort("run.abort", "stopped")]
fn a_raw_call_that_ends_its_own_run_is_a_line_of_its_runs_trace(
    #[case] ending: &str,
    #[case] lifecycle: &str,
) {
    let (replies, lines) = ended_by(&[], &(ending, raw(&json!({ "run_id": RUN }))));

    assert_eq!(
        (replies[0]["result"]["lifecycle"].clone(), lines),
        (
            json!(lifecycle),
            vec![json!({ "operation": ending, "raw": true, "ended": "answered" })],
        )
    );
}

/// A generated call adds nothing to the Run trace, by Run ID or by page.
/// Covers: `story:11-181`
#[test]
fn a_generated_call_writes_nothing_to_the_runs_trace() {
    let (replies, lines) = traced(&[
        ("run.usage", json!({ "run_id": RUN })),
        ("test.on_page", json!({ "page_id": PAGE })),
    ]);

    assert_eq!(
        (
            replies[0]["result"].is_object(),
            replies[1]["result"].clone()
        ),
        (true, json!({ "on_page": true }))
    );
    assert_eq!(lines, Vec::<Value>::new());
}

/// A raw call refused before its handler — invalid `_meta`, `not_in_product`,
/// or a reach refusal (`person_required`) — is recorded in the trace of the
/// live Run it names, with its Error code (ADR 0099, issue 3183).
/// Covers: `story:11-181`
#[test]
fn a_raw_call_whose_meta_is_refused_is_recorded_in_its_runs_trace() {
    let mut bad_meta = raw(&json!({ "run_id": RUN }));
    bad_meta["_meta"]["baggage"] = json!("forged");
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(pages()));

    let replies = attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.start", json!({ "run_id": RUN })).await;
        let r1 = call(&mut client, 2, "run.usage", bad_meta).await;
        let r2 = call(
            &mut client,
            3,
            "crawl.start",
            raw(&json!({ "run_id": RUN })),
        )
        .await;
        let r3 = call(
            &mut client,
            4,
            "usage.raise",
            raw(&json!({ "run_id": RUN })),
        )
        .await;
        let r4 = call(&mut client, 5, "crawl.start", raw(&json!({}))).await;
        call(&mut client, 6, "run.finish", json!({ "run_id": RUN })).await;
        vec![r1, r2, r3, r4]
    });

    assert_eq!(replies[0]["error"]["data"]["code"], json!("invalid_params"));
    assert_eq!(replies[1]["error"]["data"]["code"], json!("not_in_product"));
    assert_eq!(
        replies[2]["error"]["data"]["code"],
        json!("person_required")
    );
    assert_eq!(replies[3]["error"]["data"]["code"], json!("not_in_product"));
    assert_eq!(
        raw_call_lines(&run_folder(&env, RUN).join(RUN_TRACE_CALLS)),
        [
            json!({ "operation": "run.usage", "raw": true, "ended": { "failed": "invalid_params" } }),
            json!({ "operation": "crawl.start", "raw": true, "ended": { "failed": "not_in_product" } }),
            json!({ "operation": "usage.raise", "raw": true, "ended": { "failed": "person_required" } }),
        ]
    );
}

/// Two raw ending calls on one Run sent at once are each recorded as a line of
/// its trace before the Run's end closes the writer (ADR 0099, issue 3183).
/// Covers: `story:11-181`
#[test]
fn two_concurrent_raw_ending_calls_are_both_recorded_in_their_runs_trace() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(pages()));

    let replies = attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.start", json!({ "run_id": RUN })).await;
        let abort = raw(&json!({ "run_id": RUN }));
        client
            .send(&[
                json!({ "jsonrpc": "2.0", "id": 2, "method": "run.abort", "params": abort }),
                json!({ "jsonrpc": "2.0", "id": 3, "method": "run.abort", "params": abort }),
            ])
            .await;
        vec![client.next().await.unwrap(), client.next().await.unwrap()]
    });

    assert_eq!(replies[0]["result"]["lifecycle"], json!("stopped"));
    assert_eq!(replies[1]["result"]["lifecycle"], json!("stopped"));
    assert_eq!(
        raw_call_lines(&run_folder(&env, RUN).join(RUN_TRACE_CALLS)),
        [
            json!({ "operation": "run.abort", "raw": true, "ended": "answered" }),
            json!({ "operation": "run.abort", "raw": true, "ended": "answered" }),
        ]
    );
}

/// A raw `run.abort` taken over from a dead owner is recorded in the Run's
/// trace (ADR 0099, issue 3183).
/// Covers: `story:11-181`
#[test]
fn a_raw_abort_taken_over_from_a_dead_owner_is_recorded_in_the_runs_trace() {
    let env = TestEnv::new();
    killed_after(&env, &[("run.start", json!({ "run_id": "orphan" }))]);

    let reply = attached_on(
        &engine_with(Product::Collie, None),
        &env,
        |mut client: Client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;
            call(
                &mut client,
                1,
                "run.abort",
                raw(&json!({ "run_id": "orphan" })),
            )
            .await
        },
    );

    assert_eq!(reply["result"]["lifecycle"], json!("stopped"));
    assert_eq!(
        raw_call_lines(&run_folder(&env, "orphan").join(RUN_TRACE_CALLS)),
        [json!({ "operation": "run.abort", "raw": true, "ended": "answered" })]
    );
}

/// A raw `run.start` — with an explicit `run_id` or one generated by the
/// handler — is recorded as a raw line in the trace of the Run it starts
/// (ADR 0099, issue 3183).
/// Covers: `story:11-181`
#[rstest]
#[case::explicit_id(Some(RUN))]
#[case::generated_id(None)]
fn a_raw_run_start_is_recorded_in_the_run_it_starts(#[case] explicit: Option<&str>) {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(pages()));

    let started_id = attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        let params = match explicit {
            Some(id) => raw(&json!({ "run_id": id })),
            None => raw(&json!({})),
        };
        let started = call(&mut client, 1, "run.start", params).await;
        let run_id = started["result"]["run_id"]
            .as_str()
            .expect("run.start returns run_id")
            .to_owned();
        call(&mut client, 2, "run.finish", json!({ "run_id": run_id })).await;
        run_id
    });

    assert_eq!(
        raw_call_lines(&run_folder(&env, &started_id).join(RUN_TRACE_CALLS)),
        [json!({ "operation": "run.start", "raw": true, "ended": "answered" })]
    );
}

/// Blocks `Closing::end` after `live.run.take()` and before `finish_trace` so a
/// test can send a raw ending call strictly while the Run is already closing.
struct ClosingGate {
    entered: Arc<Notify>,
    release: Arc<Notify>,
}

impl RunEndHandler for ClosingGate {
    fn on_run_end<'a>(
        &'a self,
        _context: &'a RunEndedContext<'a>,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            self.entered.notify_one();
            self.release.notified().await;
        })
    }
}

/// A raw ending call arriving after `live.run.take()` — while `Closing::end` is
/// still in flight — is still recorded in the Run's trace before the trace
/// writer stops (ADR 0099, issue 3183).
/// Covers: `story:11-181`
#[test]
fn a_raw_ending_call_arriving_while_a_run_is_closing_is_recorded_in_its_trace() {
    let env = TestEnv::new();
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let contribution = pages().with_run_end_observer(RunEndObserver::new(ClosingGate {
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
    }));
    let engine = engine_with(Product::Collie, Some(contribution));

    let replies = attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.start", json!({ "run_id": RUN })).await;
        client
            .send(&[json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "run.finish",
                "params": { "run_id": RUN },
            })])
            .await;
        // Wait until Closing::end is inside `run_end_observers`, strictly after
        // `live.run.take()` (so `Runs::live` now returns `NotFound`).
        entered.notified().await;
        client
            .send(&[json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "run.abort",
                "params": raw(&json!({ "run_id": RUN })),
            })])
            .await;
        // Let the paused runtime drive the raw abort through `RawCall::recorded`
        // and `Registry::ending_line` / `Registry::abort` before releasing close.
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_one();
        vec![client.next().await.unwrap(), client.next().await.unwrap()]
    });

    assert_eq!(replies.len(), 2, "{replies:?}");
    assert!(
        replies
            .iter()
            .all(|reply| reply["result"]["lifecycle"] == json!("finished")),
        "{replies:?}"
    );
    assert_eq!(
        raw_call_lines(&run_folder(&env, RUN).join(RUN_TRACE_CALLS)),
        [json!({ "operation": "run.abort", "raw": true, "ended": "answered" })]
    );
}

/// A raw call refused at the connection's in-flight cap (`too_many_calls`) is
/// recorded in the trace of the live Run it names (ADR 0099, issue 3183).
/// Covers: `story:11-181`, `error:too_many_calls`
#[test]
fn a_raw_call_refused_with_too_many_calls_is_recorded_in_its_runs_trace() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(asking()));

    let refused = attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.start", json!({ "run_id": RUN })).await;
        let waits: Vec<Value> = (2..=IN_FLIGHT_CAP)
            .map(|id| request(id, "test.wait"))
            .collect();
        client.send(&waits).await;
        client.send(&[request(IN_FLIGHT_CAP + 1, "test.ask")]).await;
        let asked = client.next().await.expect("test.ask sends handler request");
        client
            .send(&[json!({
                "jsonrpc": "2.0",
                "id": IN_FLIGHT_CAP + 2,
                "method": "run.usage",
                "params": raw(&json!({ "run_id": RUN })),
            })])
            .await;
        let refused = owed(&mut client).await.expect("too_many_calls reply");
        // Free one slot by answering `test.ask`, then finish the Run so its
        // trace flushes before closing.
        client
            .send(&[json!({ "jsonrpc": "2.0", "id": asked["id"], "result": { "ok": true } })])
            .await;
        let _ = owed(&mut client).await;
        client
            .send(&[json!({
                "jsonrpc": "2.0",
                "id": IN_FLIGHT_CAP + 3,
                "method": "run.finish",
                "params": { "run_id": RUN },
            })])
            .await;
        let finished = owed(&mut client).await.expect("run.finish reply");
        assert_eq!(finished["result"]["lifecycle"], json!("finished"));
        client.close().await;
        refused
    });

    assert_eq!(
        refused["error"]["data"]["code"],
        json!("too_many_calls"),
        "{refused}"
    );
    assert_eq!(
        raw_call_lines(&run_folder(&env, RUN).join(RUN_TRACE_CALLS)),
        [json!({
            "operation": "run.usage",
            "raw": true,
            "ended": { "failed": "too_many_calls" },
        })]
    );
}

/// Every raw call — `run.start`, a live-Run handler call, and a pre-handler
/// refused raw call — flushes its line to `trace/calls.jsonl` before its RPC
/// reply returns, so a reader inspecting the Run folder immediately after the
/// reply never races an in-flight background trace write (ADR 0099).
/// Covers: `story:11-181`
#[test]
fn raw_calls_are_flushed_to_trace_before_replying() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(pages()));
    let calls_path = run_folder(&env, RUN).join(RUN_TRACE_CALLS);

    attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;

        let started = call(&mut client, 1, "run.start", raw(&json!({ "run_id": RUN }))).await;
        assert!(started.get("result").is_some(), "{started}");
        assert_eq!(
            raw_call_lines(&calls_path),
            [json!({ "operation": "run.start", "raw": true, "ended": "answered" })],
            "raw run.start must flush trace/calls.jsonl before replying"
        );

        let usage = call(&mut client, 2, "run.usage", raw(&json!({ "run_id": RUN }))).await;
        assert!(usage.get("result").is_some(), "{usage}");
        assert_eq!(
            raw_call_lines(&calls_path),
            [
                json!({ "operation": "run.start", "raw": true, "ended": "answered" }),
                json!({ "operation": "run.usage", "raw": true, "ended": "answered" }),
            ],
            "raw run.usage must flush trace/calls.jsonl before replying"
        );

        let refused = call(
            &mut client,
            3,
            "crawl.start",
            raw(&json!({ "run_id": RUN })),
        )
        .await;
        assert_eq!(refused["error"]["data"]["code"], json!("not_in_product"));
        assert_eq!(
            raw_call_lines(&calls_path),
            [
                json!({ "operation": "run.start", "raw": true, "ended": "answered" }),
                json!({ "operation": "run.usage", "raw": true, "ended": "answered" }),
                json!({
                    "operation": "crawl.start",
                    "raw": true,
                    "ended": { "failed": "not_in_product" },
                }),
            ],
            "refused raw call must flush trace/calls.jsonl before replying"
        );

        call(&mut client, 4, "run.finish", json!({ "run_id": RUN })).await;
    });
}

/// A cancellable call that stays in flight until cancelled.
const CANCELLABLE_WAIT: Operation = Operation {
    name: "test.cancellable_wait",
    description: "Waits until cancelled.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: PROTOCOL_VERSION,
};

/// A cancelled cancellable raw call flushes its line to `trace/calls.jsonl`
/// before its `call_cancelled` RPC error reply returns (ADR 0099).
/// Covers: `story:11-181`
#[test]
fn cancelled_cancellable_raw_call_flushes_trace_before_replying() {
    let env = TestEnv::new();
    let entered = Arc::new(Notify::new());
    let entered_in_handler = Arc::clone(&entered);
    let contribution = pages().with_handler(Handler::new(
        &CANCELLABLE_WAIT,
        move |_: Value, _: CallContext| {
            let entered = Arc::clone(&entered_in_handler);
            async move {
                entered.notify_one();
                std::future::pending::<Result<Value, CallError>>().await
            }
        },
    ));
    let engine = engine_with(Product::Collie, Some(contribution));
    let calls_path = run_folder(&env, RUN).join(RUN_TRACE_CALLS);

    attached_on(&engine, &env, |mut client: Client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.start", json!({ "run_id": RUN })).await;

        client
            .send(&[json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "test.cancellable_wait",
                "params": raw(&json!({ "run_id": RUN })),
            })])
            .await;
        entered.notified().await;

        client
            .send(&[json!({
                "jsonrpc": "2.0",
                "method": "$/cancel",
                "params": { "id": 2 },
            })])
            .await;
        let reply = client.next().await.expect("cancelled raw call replies");
        assert_eq!(
            reply["error"]["data"]["code"],
            json!("call_cancelled"),
            "{reply}"
        );
        assert_eq!(
            raw_call_lines(&calls_path),
            [json!({
                "operation": "test.cancellable_wait",
                "raw": true,
                "ended": { "failed": "call_cancelled" },
            })],
            "cancelled cancellable raw call must flush trace/calls.jsonl before replying"
        );

        call(&mut client, 3, "run.finish", json!({ "run_id": RUN })).await;
    });
}
