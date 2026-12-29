//! A panic, through the engine's public interface over the in-memory
//! network (ADR 0148). A call whose handler panics is answered
//! `engine_panicked`, naming what ended and the crash report, never the
//! panic's own text; its place in flight is given back, its Connection
//! goes on, and the ops endpoint counts the panic. A Connection whose own
//! task panics ends alone, as when its Client goes away, and an Attached
//! engine ends with it. A panic in a part every Run shares stops the
//! engine and nothing is restarted: a Daemon drains its Runs and ends; an
//! Attached engine stops its Runs for the panic, waiting for them at most
//! its drain grace, and fails. Each such Run resumes by its Run ID. The
//! panic comes from an extra operation the test hands the engine, or a task
//! it starts on a Connection's or the engine's owner, never from a switch
//! in a Product.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::run::{Lifecycle, RunId, RunKind, Tags};
use goodfetch_test_support::TestEnv;
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};
use tokio::sync::{Notify, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::daemon::{
    TOKEN, cli_hello, daemon, daemon_within, draining, driven, opened as daemon_opened, sdk_hello,
    stuck_handler, the_pick,
};
use super::ops::{metering, series};
use super::run::{call, index_row, run_folder, run_row};
use super::{
    Client, IN_FLIGHT_CAP, OWED, attached_on, attached_with, dependencies, engine_with, opened,
    owed, records_of, request,
};
use crate::call_error::CallError;
use crate::composition::{CallContext, Contribution, Driver, Handler};
use crate::crash_report::record_panics;
use crate::engine::{Engine, serve_private_endpoint};
use crate::mask::Masks;
use crate::run_state::{MAILBOX, RunStateTables};
use crate::runs::{
    Driving, EndedBy, Ending, Resume, Resumed, RunEndHandler, RunEndObserver, RunEndedContext,
    RunParts, Start, Started,
};
use crate::settings::RunSettings;
use crate::tasks::{BlockingPolicy, OwnerKind, TaskOwner};
use crate::transport::{self, Connection, Network};

/// What the panicking handler says, which only the crash report may hold.
const PANIC_TEXT: &str = "the widget count went negative";

/// A call whose handler panics.
const PANIC: Operation = Operation {
    name: "test.panic",
    description: "Panics.",
    class: OperationClass::Read,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: true,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: PROTOCOL_VERSION,
    input: None,
    bound: None,
};

/// A call whose handler's blocking work panics.
const PANIC_IN_BLOCKING_WORK: Operation = Operation {
    name: "test.panic_in_blocking_work",
    description: "Panics in its blocking work.",
    ..PANIC
};

/// The work of a call that panics.
fn panics() -> Result<Value, CallError> {
    panic!("{PANIC_TEXT}")
}

fn panicking() -> Contribution {
    Contribution::new("test_panic")
        .with_handler(Handler::new(
            &PANIC,
            |_: Value, _: CallContext| async move { panics() },
        ))
        .with_handler(Handler::new(
            &PANIC_IN_BLOCKING_WORK,
            |_: Value, context: CallContext| async move {
                let owner = Arc::clone(context.engine().owner());
                owner.blocking(panics).await
            },
        ))
}

/// The reply to the call `id`, read past every other message.
async fn reply(client: &mut Client, id: i64) -> Value {
    loop {
        let message = owed(client).await.expect("the Connection is open");
        if message["id"] == json!(id) {
            return message;
        }
    }
}

/// What `talk` answers on an Attached engine that carries `test.panic` and
/// runs blocking work on threads, as a Product does, the crash reports it
/// left, each file's text by its name, and every series of the engine's
/// meter once `talk` ended.
fn panicked<F, Fut, T>(talk: F) -> (T, BTreeMap<String, String>, BTreeSet<String>)
where
    F: FnOnce(Client) -> Fut,
    Fut: Future<Output = T>,
{
    let env = TestEnv::new();
    let folder = env.home().join("crashes");
    let (metrics, registry, _provider) = metering();
    let engine = engine_with(Product::Collie, Some(panicking())).with_metrics(metrics);
    let writing = folder.clone();
    let answered = attached_with(
        &engine,
        || {
            let mut dependencies = dependencies(&env);
            dependencies.blocking = BlockingPolicy::Threads;
            record_panics(
                writing,
                "goodfetch-collie 0.1.0".to_owned(),
                dependencies.clock,
                Masks::new(),
            );
            dependencies
        },
        talk,
    );
    let _ = std::panic::take_hook();
    let reports = std::fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                std::fs::read_to_string(entry.path()).unwrap(),
            )
        })
        .collect();
    (answered, reports, series(&registry))
}

/// A call whose handler panics is answered `engine_panicked`, not
/// retryable, with `ended: call` and the name of a crash report that
/// exists; the panic's own text is in that report and nowhere in the
/// answer. The next call on the Connection is answered as ever, and the
/// ops endpoint counts one panic that ended a call.
///
/// Covers: `error:engine_panicked`
#[test]
fn a_call_whose_handler_panics_is_answered_engine_panicked_and_its_connection_goes_on() {
    let ((answered, next), reports, series) = panicked(|mut client: Client| async move {
        opened(&mut client).await;
        client.send(&[request(1, "test.panic")]).await;
        let answered = reply(&mut client, 1).await;
        client.send(&[request(2, "test.surface")]).await;
        let next = reply(&mut client, 2).await;
        client.close().await;
        (answered, next)
    });

    let data = &answered["error"]["data"];
    let report_text = data["crash_report"]
        .as_str()
        .and_then(|name| reports.get(name))
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (
            &data["code"],
            &data["retryable"],
            &data["ended"],
            report_text.contains(PANIC_TEXT),
            answered.to_string().contains(PANIC_TEXT),
            next["result"]["surface"].as_str(),
            series.contains(r#"goodfetch_engine_panics_total{ended="call"} 1"#),
        ),
        (
            &json!("engine_panicked"),
            &json!(false),
            &json!("call"),
            true,
            false,
            Some("sdk_typescript"),
            true,
        ),
        "{answered} {next} {series:?}"
    );
}

/// Each panicked call gave its place in flight back: after as many of
/// them as a Connection keeps in flight, one more call is served.
#[test]
fn a_panicked_call_gives_its_place_in_flight_back() {
    let ((panicked, served), _, _) = panicked(|mut client: Client| async move {
        opened(&mut client).await;
        let calls: Vec<Value> = (1..=IN_FLIGHT_CAP)
            .map(|id| request(id, "test.panic"))
            .collect();
        client.send(&calls).await;
        let mut panicked = 0;
        for _ in 1..=IN_FLIGHT_CAP {
            let answered = owed(&mut client).await.expect("the call answers");
            if answered["error"]["data"]["code"] == json!("engine_panicked") {
                panicked += 1;
            }
        }
        client
            .send(&[request(IN_FLIGHT_CAP + 1, "test.surface")])
            .await;
        let served = reply(&mut client, IN_FLIGHT_CAP + 1).await;
        client.close().await;
        (panicked, served)
    });

    assert_eq!(
        (panicked, served["result"]["surface"].as_str()),
        (IN_FLIGHT_CAP, Some("sdk_typescript")),
        "{served}"
    );
}

/// A panic in a call's blocking work, which runs on a thread of its own
/// and resumes in the call, is answered `engine_panicked` with `ended:
/// call` and the name of the crash report that panic wrote.
#[test]
fn a_panic_in_a_calls_blocking_work_is_answered_with_its_own_crash_report() {
    let (answered, reports, _) = panicked(|mut client: Client| async move {
        opened(&mut client).await;
        client
            .send(&[request(1, "test.panic_in_blocking_work")])
            .await;
        let answered = reply(&mut client, 1).await;
        client.close().await;
        answered
    });

    let data = &answered["error"]["data"];
    let report_text = data["crash_report"]
        .as_str()
        .and_then(|name| reports.get(name))
        .cloned()
        .unwrap_or_default();
    assert_eq!(
        (
            &data["code"],
            &data["ended"],
            report_text.contains(PANIC_TEXT),
        ),
        (&json!("engine_panicked"), &json!("call"), true),
        "{answered} {reports:?}"
    );
}

/// What a Connection sends until it closes, and whether it closed within
/// [`OWED`] of the paused clock.
async fn until_closed(client: &mut Client) -> (Vec<Value>, bool) {
    let mut sent = Vec::new();
    let closed = tokio::time::timeout(OWED, async {
        while let Some(message) = client.next().await {
            sent.push(message);
        }
    })
    .await
    .is_ok();
    (sent, closed)
}

/// Whether `sent` holds the answer `call_cancelled` to the call `id`.
fn cancelled(sent: &[Value], id: i64) -> bool {
    sent.iter().any(|message| {
        message["id"] == json!(id) && message["error"]["data"]["code"] == json!("call_cancelled")
    })
}

/// A Connection one of whose own tasks panics ends as when its Client goes
/// away, alone: its call in flight is answered `call_cancelled`, it closes,
/// and serving it returns, after which its caller stops its Runs as for
/// any Connection that ended (the Daemon's test, below), while another
/// Connection of the same engine is answered as ever; the ops endpoint counts one panic that ended a
/// Connection. Its writer and its log forwarder are both tasks of its
/// owner, which a panicking task the test starts on that owner stands for.
#[test]
fn a_connection_whose_own_task_panics_ends_alone() {
    let env = TestEnv::new();
    let (metrics, registry, _provider) = metering();
    let engine = engine_with(Product::Collie, None).with_metrics(metrics);
    let (sent, closed, served, answered) = goodfetch_test_support::runtime().block_on(async {
        let dependencies = dependencies(&env);
        let owner = TaskOwner::root(dependencies.blocking);
        let started = engine.start_runs(dependencies, &owner, None, None).await;
        let (runs, events, context) = (started.runs, started.events, started.context);
        let (failing_owner, staying_owner) = (
            owner.child_for(OwnerKind::Connection),
            owner.child_for(OwnerKind::Connection),
        );
        let (mut failing, failing_connection) = connected().await;
        let (mut staying, staying_connection) = connected().await;
        let (ended, serving_ended) = oneshot::channel();
        let failing_served = async {
            engine
                .serve(
                    failing_connection,
                    &failing_owner,
                    runs.clone(),
                    events.clone(),
                    context.clone(),
                )
                .await;
            let _ = ended.send(());
        };
        let staying_served = engine.serve(
            staying_connection,
            &staying_owner,
            runs.clone(),
            events.clone(),
            context.clone(),
        );
        let talk = async {
            opened(&mut failing).await;
            opened(&mut staying).await;
            failing
                .send(&[request(1, "test.wait"), request(2, "test.surface")])
                .await;
            // Its answer comes once the call before it started.
            reply(&mut failing, 2).await;
            failing_owner.spawn(async { panic!("{PANIC_TEXT}") });
            let (sent, closed) = until_closed(&mut failing).await;
            let served = tokio::time::timeout(OWED, serving_ended).await.is_ok();
            staying.send(&[request(1, "test.surface")]).await;
            let answered = reply(&mut staying, 1).await;
            staying.close().await;
            (sent, closed, served, answered)
        };
        let observed = tokio::select! {
            biased;
            observed = talk => observed,
            ((), ()) = async { tokio::join!(failing_served, staying_served) } => {
                unreachable!("the staying Connection is served until its Client closes")
            }
        };
        runs.stop_all().await;
        drop(runs);
        failing_owner.stop().await;
        staying_owner.stop().await;
        owner.stop().await;
        observed
    });

    assert_eq!(
        (
            cancelled(&sent, 1),
            closed,
            served,
            answered["result"]["surface"].as_str(),
            series(&registry).contains(r#"goodfetch_engine_panics_total{ended="connection"} 1"#),
        ),
        (true, true, true, Some("sdk_typescript"), true),
        "{sent:?} {answered}"
    );
}

/// A Client's end of an in-memory Connection, and the engine's.
async fn connected() -> (Client, Connection) {
    let (network, dialer) = transport::in_memory();
    let mut network = Network::InMemory(network);
    let (client, connection) = tokio::join!(dialer.connect(), network.attached_connection());
    let (reader, writer) = client.unwrap().split();
    (
        Client {
            lines: BufReader::new(reader).lines(),
            writer,
        },
        connection.unwrap(),
    )
}

/// A call whose handler panics as the request arrives, before its future:
/// in the task that serves its Connection, which runs that part in the
/// Connection's arrival order (ADR 0080).
const PANIC_ON_ARRIVAL: Operation = Operation {
    name: "test.panic_on_arrival",
    description: "Panics as it arrives.",
    ..PANIC
};

/// The part of `test.panic_on_arrival` that runs as it arrives.
fn arrives(_: Value, _: CallContext) -> std::future::Ready<Result<Value, CallError>> {
    panic!("{PANIC_TEXT}")
}

fn panicking_on_arrival() -> Contribution {
    Contribution::new("test_panic_on_arrival")
        .with_handler(Handler::new(&PANIC_ON_ARRIVAL, arrives))
}

/// On a Daemon, a Connection whose serving task panics while it handles a
/// message ends alone: its call in flight is answered `call_cancelled`, it
/// closes, and the Run its SDK Client started is stopped, while another
/// Client's call on its own Connection is answered and the Daemon goes on;
/// the ops endpoint counts one panic that ended a Connection.
#[test]
fn a_daemon_connection_whose_serving_task_panics_ends_alone() {
    let env = TestEnv::new();
    let (metrics, registry, _provider) = metering();
    let engine = engine_with(Product::Collie, Some(panicking_on_arrival())).with_metrics(metrics);

    let (_, (sent, closed, live)) = daemon(&engine, &env, the_pick(), |dialer| async move {
        let mut failing = daemon_opened(&dialer, sdk_hello()).await;
        let mut staying = daemon_opened(&dialer, sdk_hello()).await;
        call(&mut failing, 1, "run.start", json!({ "run_id": "left" })).await;
        call(&mut staying, 1, "run.start", json!({ "run_id": "stays" })).await;
        failing
            .send(&[request(2, "test.wait"), request(3, "test.panic_on_arrival")])
            .await;
        let (sent, closed) = until_closed(&mut failing).await;
        tokio::time::sleep(Duration::from_mins(1)).await;
        let status = call(&mut staying, 2, "daemon.status", json!({})).await;
        staying.close().await;
        (sent, closed, status["result"]["live_runs"].clone())
    });

    assert_eq!(
        (
            cancelled(&sent, 2),
            closed,
            live,
            index_row(&env, "left")["lifecycle"].clone(),
            series(&registry).contains(r#"goodfetch_engine_panics_total{ended="connection"} 1"#),
        ),
        (true, true, json!(1), json!("stopped"), true),
        "{sent:?}"
    );
}

/// On an Attached engine, whose one Connection is its program, a serving
/// task that panics while it handles a message ends the engine with its
/// Connection: its call in flight is answered `call_cancelled`, the
/// Connection closes and the engine returns, as when that Connection
/// closes.
#[test]
fn an_attached_engine_whose_serving_task_panics_ends() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(panicking_on_arrival()));

    let (sent, closed) = attached_on(&engine, &env, |mut client: Client| async move {
        opened(&mut client).await;
        client
            .send(&[request(1, "test.wait"), request(2, "test.panic_on_arrival")])
            .await;
        until_closed(&mut client).await
    });

    assert_eq!((cancelled(&sent, 1), closed), (true, true), "{sent:?}");
}

/// A call that starts a panicking task on the engine's own owner, as a
/// part every Run shares would panic: the event stream, the governor's
/// sampler, Politeness's store, the Needs-you list or a listener.
const PANIC_IN_A_SHARED_PART: Operation = Operation {
    name: "test.panic_in_a_shared_part",
    description: "Panics in a part every Run shares.",
    ..PANIC
};

fn panicking_parts() -> Contribution {
    Contribution::new("test_panicking_parts").with_handler(Handler::new(
        &PANIC_IN_A_SHARED_PART,
        |_: Value, context: CallContext| async move {
            context
                .engine()
                .owner()
                .spawn(async { panic!("{PANIC_TEXT}") });
            Ok::<Value, CallError>(json!({}))
        },
    ))
}

/// How the Daemon `engine` ended in `env` once a Client that started the
/// Run `run_id` made a part every Run shares panic, and whether that
/// Client's Connection closed; a Daemon still serving is asked to drain
/// after the wait, so a Daemon that goes on ends too.
fn daemon_panicked(engine: &Engine, env: &TestEnv, run_id: &str) -> (String, bool) {
    let asked = CancellationToken::new();
    let (end, closed) = daemon(engine, env, draining(&asked), |dialer| async move {
        let mut client = daemon_opened(&dialer, cli_hello()).await;
        call(&mut client, 1, "run.start", json!({ "run_id": run_id })).await;
        client
            .send(&[request(2, "test.panic_in_a_shared_part")])
            .await;
        let (_, closed) = until_closed(&mut client).await;
        asked.cancel();
        closed
    });
    (format!("{end:?}"), closed)
}

/// The report of the Run `run_id` in `env`, read by a new Attached engine,
/// then the answer to `run.resume` with its Run ID.
fn reported_then_resumed(env: &TestEnv, run_id: &str) -> (Value, Value) {
    attached_on(
        &engine_with(Product::Collie, None),
        env,
        |mut client: Client| async move {
            opened(&mut client).await;
            let report = call(&mut client, 1, "run.report", json!({ "run_id": run_id })).await;
            let resumed = call(&mut client, 2, "run.resume", json!({ "run_id": run_id })).await;
            client.close().await;
            (report, resumed)
        },
    )
}

/// The codes of the warnings a Run's `report` answer carries.
fn warnings(report: &Value) -> Vec<Value> {
    report["result"]["warnings"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|warning| warning["code"].clone())
        .collect()
}

/// A part every Run shares that panics stops a Daemon (ADR 0148): while
/// its Runs' registry runs, it drains as on a requested drain, each live
/// Run `stopped` for the drain and carrying the warning `engine_panicked`
/// in its report, resumable by its Run ID, and ends as panicked, which its
/// executable exits 1 on; the ops endpoint counts one panic that ended the
/// engine.
#[test]
fn a_daemon_whose_shared_part_panics_drains_its_runs_and_ends() {
    let env = TestEnv::new();
    let (metrics, registry, _provider) = metering();
    let engine = engine_with(Product::Collie, Some(panicking_parts())).with_metrics(metrics);

    let (end, closed) = daemon_panicked(&engine, &env, "drained");

    let stopped = run_row(&run_folder(&env, "drained"));
    let (report, resumed) = reported_then_resumed(&env, "drained");
    assert_eq!(
        (
            end,
            closed,
            stopped["lifecycle"].clone(),
            stopped["stop_reason"].clone(),
            warnings(&report),
            resumed["result"]["started_as"].clone(),
            series(&registry).contains(r#"goodfetch_engine_panics_total{ended="engine"} 1"#),
        ),
        (
            "Panicked".to_owned(),
            true,
            json!("stopped"),
            json!({ "kind": "drain" }),
            vec![json!("engine_panicked")],
            json!("resumed"),
            true,
        ),
        "{report}"
    );
}

/// A part every Run shares that panics stops an Attached engine, which
/// has no drain (ADR 0148): it stops its Runs through the registry, as
/// when its program goes away, each `stopped` for the engine's panic,
/// never as aborted by its Client, with the warning `engine_panicked` in
/// its report and resumable by its Run ID; its Connection closes and the
/// engine returns its failure, which its executable exits 1 on, so its
/// program reads `engine_exited` with that code.
#[test]
fn an_attached_engine_whose_shared_part_panics_stops_its_runs_and_fails() {
    let env = TestEnv::new();
    let (metrics, registry, _provider) = metering();
    let engine = engine_with(Product::Collie, Some(panicking_parts())).with_metrics(metrics);

    let (served, closed) = goodfetch_test_support::runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let talk = async {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "stopped" })).await;
            client
                .send(&[request(2, "test.panic_in_a_shared_part")])
                .await;
            let (_, closed) = until_closed(&mut client).await;
            if !closed {
                client.close().await;
            }
            closed
        };
        let (served, closed) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies(&env)),
            talk
        );
        (format!("{served:?}"), closed)
    });

    let stopped = run_row(&run_folder(&env, "stopped"));
    let (report, resumed) = reported_then_resumed(&env, "stopped");
    assert_eq!(
        (
            served,
            closed,
            stopped["lifecycle"].clone(),
            stopped["stop_reason"].clone(),
            warnings(&report),
            resumed["result"]["started_as"].clone(),
            series(&registry).contains(r#"goodfetch_engine_panics_total{ended="engine"} 1"#),
        ),
        (
            "Err(Panicked)".to_owned(),
            true,
            json!("stopped"),
            json!({ "kind": "engine_panicked" }),
            vec![json!("engine_panicked")],
            json!("resumed"),
            true,
        ),
        "{report}"
    );
}

/// Where the engine's own records are logged.
const ENGINE_TARGET: &str = "goodfetch_engine::engine";

/// An Attached engine stopping on a panic in a part every Run shares waits
/// for its Runs at most its drain grace (`daemon.drain_grace`, ADR 0148):
/// a Run that has not stopped by then stays `running`, resumable from its
/// run file; the engine logs how many it left so, and fails at the grace.
#[test]
fn an_attached_engine_that_panicked_fails_at_its_drain_grace_leaving_a_stuck_run_resumable() {
    let env = TestEnv::new();
    let grace = Duration::from_secs(30);
    // Past the grace, a test whose engine still waits fails, never hangs.
    let bound = grace + Duration::from_secs(60);
    let engine = engine_with(
        Product::Collie,
        Some(panicking_parts().with_handler(stuck_handler())),
    )
    .with_drain_grace(grace);

    let mut ended = None;
    let records = records_of(ENGINE_TARGET, || {
        ended = Some(goodfetch_test_support::runtime().block_on(async {
            let (network, dialer) = transport::in_memory();
            let dependencies = dependencies(&env);
            let clock = dependencies.clock;
            // When the Client asked for the panic, which the engine's wait
            // is measured from.
            let panic_asked = Cell::new(None);
            let served = async {
                tokio::select! {
                    served = engine.run_attached(Network::InMemory(network), dependencies) => {
                        let waited = panic_asked.get().map(|asked: Instant| asked.elapsed());
                        Some((format!("{served:?}"), waited))
                    }
                    () = clock.sleep(bound) => None,
                }
            };
            let talk = async {
                let (reader, writer) = dialer.connect().await.unwrap().split();
                let mut client = Client {
                    lines: BufReader::new(reader).lines(),
                    writer,
                };
                opened(&mut client).await;
                call(&mut client, 1, "test.stuck", json!({ "run_id": "stuck" })).await;
                panic_asked.set(Some(Instant::now()));
                client
                    .send(&[request(2, "test.panic_in_a_shared_part")])
                    .await;
                let _ =
                    tokio::time::timeout(bound, async { while client.next().await.is_some() {} })
                        .await;
            };
            tokio::join!(served, talk).0
        }));
    });

    let served = ended.unwrap();
    // Read before the Run resumes, which rewrites its row.
    let lifecycle = run_row(&run_folder(&env, "stuck"))["lifecycle"].clone();
    let (_, resumed) = reported_then_resumed(&env, "stuck");
    assert_eq!(
        (
            served,
            lifecycle,
            resumed["result"]["started_as"].clone(),
            records.iter().any(|record| record.contains("live_runs=1")),
        ),
        (
            Some(("Err(Panicked)".to_owned(), Some(grace))),
            json!("running"),
            json!("resumed"),
            true,
        ),
        "{records:#?}"
    );
}

/// A call that cannot be cancelled and never answers.
const NEVER_ANSWERS: Operation = Operation {
    name: "test.never_answers",
    description: "Never answers, whatever its cancellation.",
    cancellable: false,
    ..PANIC
};

/// An Attached engine's private endpoint stops at once, even while a call
/// on one of its Connections cannot be cancelled and never answers: its
/// stop waits for its accept loop alone, never for its Connections' calls,
/// so the stop on a panic in a part every Run shares goes on to its Runs'
/// stop, which the drain grace bounds (ADR 0148). The in-memory network
/// serves an Attached engine no private endpoint, so the test serves one on
/// an in-memory listener, as `run_attached` does on the OS.
#[test]
fn a_private_endpoints_stop_waits_for_no_call_of_its_connections() {
    let env = TestEnv::new();
    // Told once the call reached its handler.
    let reached = Arc::new(tokio::sync::Notify::new());
    let reaching = Arc::clone(&reached);
    let engine = engine_with(
        Product::Collie,
        Some(
            Contribution::new("test_never_answers").with_handler(Handler::new(
                &NEVER_ANSWERS,
                move |_: Value, _: CallContext| {
                    let reaching = Arc::clone(&reaching);
                    async move {
                        reaching.notify_one();
                        std::future::pending::<Result<Value, CallError>>().await
                    }
                },
            )),
        ),
    );

    let waited = goodfetch_test_support::runtime().block_on(async {
        let dependencies = dependencies(&env);
        let clock = dependencies.clock;
        let owner = TaskOwner::root(dependencies.blocking);
        let started = engine.start_runs(dependencies, &owner, None, None).await;
        let (runs, events, context) = (started.runs, started.events, started.context);
        let (network, dialer) = transport::in_memory();
        let (listener, _) = Network::InMemory(network)
            .listen(Path::new("private"))
            .unwrap();
        let accepting = owner.part("private endpoint");
        serve_private_endpoint(
            &accepting,
            Arc::clone(&engine.dispatch),
            listener,
            Arc::from(TOKEN),
            runs,
            events,
            context,
        );
        let mut client = daemon_opened(&dialer, cli_hello()).await;
        client.send(&[request(1, "test.never_answers")]).await;
        reached.notified().await;
        let stopping = clock.now();
        let waited = tokio::select! {
            () = accepting.stop() => Some(clock.now() - stopping),
            () = clock.sleep(Duration::from_secs(60)) => None,
        };
        owner.cancel();
        waited
    });

    assert_eq!(waited, Some(Duration::ZERO));
}

/// Starts a Run whose run state takes no more writes, as one whose writer
/// is wedged: the Run's task holds every place in its writer's queue, so
/// the Runs' registry never finishes a command that writes to that Run.
const WEDGED: Operation = Operation {
    name: "test.wedged",
    description: "Starts a Run whose run state takes no more writes.",
    class: OperationClass::Effect,
    ..PANIC
};

fn wedged_handler() -> Handler {
    Handler::new(&WEDGED, |params: Value, context: CallContext| async move {
        let run = driven(&context, &params).await;
        let mut held = Vec::with_capacity(MAILBOX);
        for _ in 0..MAILBOX {
            held.push(run.state.reserve().await.unwrap());
        }
        let identity = &run.identity;
        identity.spawn(async move {
            let _held = held;
            std::future::pending::<()>().await;
        });
        Ok::<Value, CallError>(json!({ "run_id": identity.id().to_string() }))
    })
}

/// Where the Daemon's own records are logged.
const DAEMON_TARGET: &str = "goodfetch_engine::daemon";

/// A Daemon stopping on a panic in a part every Run shares ends within its
/// drain grace even when its Runs' registry never finishes the drain (ADR
/// 0148): it asks the registry nothing more once the grace passed, logs
/// that the registry did not answer, and its Run stays `running`,
/// resumable from its run file.
#[test]
fn a_daemon_whose_registry_never_finishes_the_drain_ends_at_its_drain_grace() {
    let env = TestEnv::new();
    let engine = engine_with(
        Product::Collie,
        Some(panicking_parts().with_handler(wedged_handler())),
    );
    let asked = CancellationToken::new();
    let options = draining(&asked);
    let grace = options.drain.grace;
    // The Client's calls before the panic take no time on the paused
    // Clock, so a Daemon still serving a second past the grace overran it.
    let bound = grace + Duration::from_secs(1);

    let mut ended = None;
    let records = records_of(DAEMON_TARGET, || {
        ended = Some(daemon_within(
            &engine,
            &env,
            BlockingPolicy::Inline,
            options,
            bound,
            |dialer| async move {
                let mut client = daemon_opened(&dialer, cli_hello()).await;
                call(&mut client, 1, "test.wedged", json!({ "run_id": "wedged" })).await;
                client
                    .send(&[request(2, "test.panic_in_a_shared_part")])
                    .await;
                let _ =
                    tokio::time::timeout(bound, async { while client.next().await.is_some() {} })
                        .await;
            },
        ));
    });

    let (end, ()) = ended.unwrap();
    // Read before the Run resumes, which rewrites its row.
    let lifecycle = run_row(&run_folder(&env, "wedged"))["lifecycle"].clone();
    let (_, resumed) = reported_then_resumed(&env, "wedged");
    assert_eq!(
        (
            end.map(|end| format!("{end:?}")),
            lifecycle,
            resumed["result"]["started_as"].clone(),
            records
                .iter()
                .any(|record| record.contains("registry did not answer")),
        ),
        (
            Some("Panicked".to_owned()),
            json!("running"),
            json!("resumed"),
            true,
        ),
        "{records:#?}"
    );
}

/// Starts or resumes a crawl whose registered driver panics on its first
/// epoch after committing state, and finishes cleanly once resumed.
const PANICKING_CRAWL: Operation = Operation {
    name: "test.panicking_crawl",
    description: "Starts or resumes a crawl whose driver panics on its first epoch.",
    class: OperationClass::Effect,
    ..PANIC
};

/// Signals the panicking crawl driver to panic.
const TRIGGER_DRIVER_PANIC: Operation = Operation {
    name: "test.trigger_driver_panic",
    description: "Triggers the registered crawl driver to panic.",
    class: OperationClass::Effect,
    ..PANIC
};

/// Starts a Run, commits state, and panics inside its run file's writer actor.
const PANIC_RUN_WRITER: Operation = Operation {
    name: "test.panic_run_writer",
    description: "Panics inside a Run's run-state writer actor.",
    class: OperationClass::Effect,
    ..PANIC
};

const DRIVER_NOTES_TABLES: RunStateTables = RunStateTables {
    name: "test_driver_notes",
    statements: &["CREATE TABLE IF NOT EXISTS driver_notes (note TEXT NOT NULL)"],
};

/// Records each Run end observed by the notification seam (`RunEndObserver`).
struct ObservedEnds(Arc<crate::sync::AsyncMutex<Vec<(String, Lifecycle)>>>);

impl RunEndHandler for ObservedEnds {
    fn on_run_end<'a>(
        &'a self,
        context: &'a RunEndedContext<'a>,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        let recorded = Arc::clone(&self.0);
        let run_id = context.report.run_id.to_string();
        let lifecycle = context.report.lifecycle;
        Box::pin(async move {
            recorded.lock().await.push((run_id, lifecycle));
        })
    }
}

async fn start_or_resume_panicking_crawl(
    params: Value,
    context: CallContext,
    wrote: Arc<Notify>,
    resumed_done: Arc<Notify>,
    resumed_notes: Arc<crate::sync::Mutex<Vec<String>>>,
) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let driver = context
        .driver(RunKind::Crawl)
        .expect("invariant: test crawl driver is registered");
    let (settings, _) = context
        .engine()
        .settings()
        .open(crate::settings::Opening {
            run: None,
            project: None,
            recipe: None,
            settings: serde_json::Map::new(),
            origin: None,
            registered: serde_json::Map::new(),
            acting_for_model: false,
            exposed: false,
        })
        .await
        .unwrap();
    let started = context
        .runs()
        .start(Start {
            run_id: Some(run_id),
            tags: Tags::default(),
            kind: RunKind::Crawl,
            needs: Product::Collie,
            inputs: BTreeMap::new(),
            ended_by: EndedBy::Driver,
            initialize: None,
            policy_version: None,
            weakened: Vec::new(),
            binding: None,
            clean_up_digest: None,
            checkpoint_interval: None,
            timeout: None,
            settings: Some(settings.clone()),
            detached: false,
        })
        .await
        .unwrap();
    match started {
        Started::New(run) => {
            let run_id = run.identity.id().to_string();
            run.identity
                .spawn(driver(run.clone(), context.clone(), settings));
            wrote.notified().await;
            Ok(json!({
                "run_id": run_id,
                "started_as": "new",
            }))
        }
        Started::Interrupted(id) => {
            let resumed = context
                .runs()
                .resume(Resume {
                    run_id: id,
                    checkpoint: None,
                    checkpoint_interval: None,
                    timeout: None,
                    settings: Some(settings.clone()),
                    retry_failed: false,
                    redeclared: crate::runs::ReopenRedeclared::ALL,
                    detached: false,
                    accept_plugin_change: Vec::new(),
                    accepted_by: None,
                })
                .await
                .unwrap();
            let Resumed::New { run, .. } = resumed else {
                panic!("expected resumed Run");
            };
            let run_id = run.identity.id().to_string();
            run.identity
                .spawn(driver(*run.clone(), context.clone(), settings));
            resumed_done.notified().await;
            let notes = resumed_notes.lock().clone();
            Ok(json!({
                "run_id": run_id,
                "started_as": "resumed",
                "notes": notes,
            }))
        }
        Started::Ended(_) => panic!("Run should not be finished yet"),
    }
}

fn panicking_crawl_contribution(
    trigger: Arc<Notify>,
    observed: Arc<crate::sync::AsyncMutex<Vec<(String, Lifecycle)>>>,
) -> Contribution {
    let wrote = Arc::new(Notify::new());
    let resumed_done = Arc::new(Notify::new());
    let resumed_notes = Arc::new(crate::sync::Mutex::new(Vec::<String>::new()));
    let attempt = Arc::new(crate::sync::Mutex::new(0_usize));
    let trigger_for_driver = Arc::clone(&trigger);
    let wrote_for_driver = Arc::clone(&wrote);
    let done_for_driver = Arc::clone(&resumed_done);
    let notes_for_driver = Arc::clone(&resumed_notes);
    let crawl_driver: Driver = Arc::new(move |run: RunParts, _: CallContext, _: RunSettings| {
        let attempt = Arc::clone(&attempt);
        let trigger = Arc::clone(&trigger_for_driver);
        let wrote = Arc::clone(&wrote_for_driver);
        let resumed_done = Arc::clone(&done_for_driver);
        let resumed_notes = Arc::clone(&notes_for_driver);
        Box::pin(async move {
            let current = {
                let mut count = attempt.lock();
                let current = *count;
                *count += 1;
                current
            };
            if current == 0 {
                run.state
                    .write(|connection| {
                        connection
                            .prepare_cached("INSERT INTO driver_notes (note) VALUES (?1)")?
                            .execute(["committed-before-panic"])
                            .map(drop)
                    })
                    .await
                    .unwrap();
                wrote.notify_one();
                trigger.notified().await;
                panic!("{PANIC_TEXT}");
            }
            let notes: Vec<String> = run
                .state
                .read(|connection| {
                    let mut stmt = connection.prepare_cached("SELECT note FROM driver_notes")?;
                    let rows = stmt
                        .query_map([], |row| row.get(0))?
                        .collect::<Result<Vec<String>, _>>()?;
                    Ok(rows)
                })
                .await
                .unwrap();
            *resumed_notes.lock() = notes;
            run.end.end(Ending::Finished(Vec::new())).await;
            resumed_done.notify_one();
        })
    });
    Contribution::new("test_panicking_crawl")
        .with_driver(
            RunKind::Crawl,
            crawl_driver,
            Driving {
                ended_by: EndedBy::Driver,
                ..Driving::default()
            },
        )
        .with_run_state_tables(DRIVER_NOTES_TABLES)
        .with_run_end_observer(RunEndObserver::new(ObservedEnds(observed)))
        .with_handler(Handler::new(
            &PANICKING_CRAWL,
            move |params: Value, context: CallContext| {
                start_or_resume_panicking_crawl(
                    params,
                    context,
                    Arc::clone(&wrote),
                    Arc::clone(&resumed_done),
                    Arc::clone(&resumed_notes),
                )
            },
        ))
        .with_handler(Handler::new(
            &TRIGGER_DRIVER_PANIC,
            move |_: Value, _: CallContext| {
                let trigger = Arc::clone(&trigger);
                async move {
                    trigger.notify_one();
                    Ok::<Value, CallError>(json!({}))
                }
            },
        ))
}

struct CrawlPanicOutcome {
    finished: Value,
    stopped: Value,
    report: Value,
    resumed: Value,
    resumed_finished: Value,
    other_finished: Value,
}

async fn drive_crawl_panic_session(mut client: Client) -> CrawlPanicOutcome {
    opened(&mut client).await;
    call(&mut client, 1, "run.start", json!({ "run_id": "other" })).await;
    call(
        &mut client,
        2,
        "test.panicking_crawl",
        json!({ "run_id": "crawling" }),
    )
    .await;
    call(&mut client, 3, "test.trigger_driver_panic", json!({})).await;
    client
        .send(&[json!({
            "jsonrpc": "2.0", "id": 4, "method": "run.finish",
            "params": { "run_id": "crawling" },
        })])
        .await;
    let finished = tokio::time::timeout(OWED, reply(&mut client, 4))
        .await
        .expect("`run.finish` should return once the driver panics");
    let stopped = call(&mut client, 5, "run.stop", json!({ "run_id": "crawling" })).await;
    let report = call(
        &mut client,
        6,
        "run.report",
        json!({ "run_id": "crawling" }),
    )
    .await;
    let resumed = call(
        &mut client,
        7,
        "test.panicking_crawl",
        json!({ "run_id": "crawling" }),
    )
    .await;
    let resumed_finished = call(
        &mut client,
        8,
        "run.finish",
        json!({ "run_id": "crawling" }),
    )
    .await;
    let other_finished = call(&mut client, 9, "run.finish", json!({ "run_id": "other" })).await;
    CrawlPanicOutcome {
        finished,
        stopped,
        report,
        resumed,
        resumed_finished,
        other_finished,
    }
}

fn read_crash_reports(folder: &Path) -> BTreeMap<String, String> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().into_string().unwrap(),
                std::fs::read_to_string(entry.path()).unwrap(),
            )
        })
        .collect()
}

/// A crawl whose registered driver panics ends `failed` with
/// `engine_panicked` (`ended: run`), naming the crash report and never the
/// panic's text; `run.finish` and `run.stop` raise it; the "Run failed"
/// notification observer runs; a start with its Run ID resumes it from its
/// committed state; another live Run on the same engine finishes normally;
/// and the ops counter reads 1 for `run` (ADR 0148, #2429).
#[test]
fn a_crawl_whose_driver_panics_ends_failed_is_resumable_and_other_runs_go_on() {
    let env = TestEnv::new();
    let folder = env.home().join("crashes");
    let (metrics, registry, _provider) = metering();
    let trigger = Arc::new(Notify::new());
    let observed = Arc::new(crate::sync::AsyncMutex::new(Vec::new()));
    let engine = engine_with(
        Product::Collie,
        Some(panicking_crawl_contribution(trigger, Arc::clone(&observed))),
    )
    .with_metrics(metrics);
    let writing = folder.clone();
    let outcome = attached_with(
        &engine,
        || {
            let dependencies = dependencies(&env);
            record_panics(
                writing,
                "goodfetch-collie 0.1.0".to_owned(),
                dependencies.clock,
                Masks::new(),
            );
            dependencies
        },
        drive_crawl_panic_session,
    );
    let _ = std::panic::take_hook();
    let reports = read_crash_reports(&folder);

    let finish_data = &outcome.finished["error"]["data"];
    let report_name = finish_data["crash_report"].as_str().unwrap();
    let report_text = reports.get(report_name).cloned().unwrap_or_default();
    let ends = observed.try_lock().unwrap().clone();
    assert_eq!(
        (
            &finish_data["code"],
            &finish_data["ended"],
            &finish_data["id"],
            outcome.finished.to_string().contains(PANIC_TEXT),
            report_text.contains(PANIC_TEXT),
            &outcome.stopped["error"]["data"]["code"],
            &outcome.stopped["error"]["data"]["ended"],
            &outcome.report["result"]["lifecycle"],
            &outcome.report["result"]["error"]["code"],
            &outcome.report["result"]["error"]["details"]["ended"],
            &outcome.report["result"]["error"]["details"]["id"],
            outcome.report.to_string().contains(PANIC_TEXT),
        ),
        (
            &json!("engine_panicked"),
            &json!("run"),
            &json!("crawling"),
            false,
            true,
            &json!("engine_panicked"),
            &json!("run"),
            &json!("failed"),
            &json!("engine_panicked"),
            &json!("run"),
            &json!("crawling"),
            false,
        ),
        "finish={}\nstop={}\nreport={}",
        outcome.finished,
        outcome.stopped,
        outcome.report
    );
    assert_eq!(
        (
            ends.contains(&("crawling".to_owned(), Lifecycle::Failed)),
            &outcome.resumed["result"]["started_as"],
            &outcome.resumed["result"]["notes"],
            &outcome.resumed_finished["result"]["lifecycle"],
            &outcome.other_finished["result"]["lifecycle"],
            series(&registry).contains(r#"goodfetch_engine_panics_total{ended="run"} 1"#),
        ),
        (
            true,
            &json!("resumed"),
            &json!(["committed-before-panic"]),
            &json!("finished"),
            &json!("finished"),
            true,
        ),
        "resumed={}\nresumed_finished={}\nother={}\nends={ends:?}",
        outcome.resumed,
        outcome.resumed_finished,
        outcome.other_finished
    );
}

fn index_owner(env: &TestEnv, run_id: &str) -> Option<String> {
    let index = rusqlite::Connection::open(env.home().join("1").join("run-index.sqlite")).unwrap();
    index
        .query_row(
            "SELECT owner FROM runs WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn panicking_writer_contribution() -> Contribution {
    let held: Arc<crate::sync::AsyncMutex<Option<crate::run_state::RunState>>> =
        Arc::new(crate::sync::AsyncMutex::new(None));
    let held_for_start = Arc::clone(&held);
    Contribution::new("test_panicking_writer")
        .with_handler(Handler::new(
            &PANIC_RUN_WRITER,
            move |params: Value, context: CallContext| {
                let held = Arc::clone(&held_for_start);
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                    let started = context
                        .runs()
                        .start(Start {
                            run_id: Some(run_id),
                            tags: Tags::default(),
                            kind: RunKind::Collie,
                            needs: Product::Collie,
                            inputs: BTreeMap::new(),
                            ended_by: EndedBy::Finish,
                            initialize: None,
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
                        .unwrap();
                    let Started::New(run) = started else {
                        panic!("expected new Run");
                    };
                    let run_id_text = run.identity.id().to_string();
                    *held.lock().await = Some(run.state.clone());
                    Ok::<Value, CallError>(json!({ "run_id": run_id_text }))
                }
            },
        ))
        .with_handler(Handler::new(
            &TRIGGER_DRIVER_PANIC,
            move |_: Value, _: CallContext| {
                let held = Arc::clone(&held);
                async move {
                    // The closure runs on the `run-state-writer` actor;
                    // panicking here ends the writer actor, so the write
                    // returns `Closed`.
                    let state = held.lock().await.take().expect("Run started");
                    let _ = state.write::<(), _>(|_| panic!("{PANIC_TEXT}")).await;
                    Ok::<Value, CallError>(json!({}))
                }
            },
        ))
}

/// When a Run's run-file writer panics, its end cannot be written: the Run
/// is left interrupted (with no live writer), its Run index `owner` is cleared
/// from non-null to `NULL`, `run.list` still lists it as `running`,
/// `run.report` raises `run_interrupted`, a start with its Run ID resumes it,
/// and the ops counter reads 1 for `run` (ADR 0148, #2429).
#[rstest]
#[case::inline(BlockingPolicy::Inline)]
#[case::threads(BlockingPolicy::Threads)]
fn a_run_whose_run_file_writer_panics_is_interrupted_and_resumable(#[case] policy: BlockingPolicy) {
    let env = TestEnv::new();
    let (metrics, registry, _provider) = metering();
    let engine =
        engine_with(Product::Collie, Some(panicking_writer_contribution())).with_metrics(metrics);
    let env_ref = &env;
    let asked = CancellationToken::new();
    let asked_for_client = asked.clone();

    let (
        _,
        (
            owner_while_live,
            report,
            listed_before_resume,
            owner_after_panic,
            listed_via_rpc,
            resumed,
            finished,
        ),
    ) = daemon_within(
        &engine,
        &env,
        policy,
        draining(&asked),
        OWED,
        |dialer| async move {
            let mut client = daemon_opened(&dialer, cli_hello()).await;
            call(
                &mut client,
                1,
                "test.panic_run_writer",
                json!({ "run_id": "writer-panicked" }),
            )
            .await;
            let owner_while_live = index_owner(env_ref, "writer-panicked");
            call(&mut client, 2, "test.trigger_driver_panic", json!({})).await;
            let report = if policy == BlockingPolicy::Inline {
                client
                    .send(&[json!({
                        "jsonrpc": "2.0", "id": 3, "method": "run.report",
                        "params": { "run_id": "writer-panicked" },
                    })])
                    .await;
                tokio::time::timeout(OWED, reply(&mut client, 3)).await.ok()
            } else {
                Some(
                    call(
                        &mut client,
                        3,
                        "run.report",
                        json!({ "run_id": "writer-panicked" }),
                    )
                    .await,
                )
            };
            let listed_before_resume = index_row(env_ref, "writer-panicked");
            let owner_after_panic = index_owner(env_ref, "writer-panicked");
            let listed_via_rpc = call(&mut client, 4, "run.list", json!({})).await;
            let resumed = if report.is_some() {
                Some(
                    call(
                        &mut client,
                        5,
                        "run.start",
                        json!({ "run_id": "writer-panicked" }),
                    )
                    .await,
                )
            } else {
                None
            };
            let finished = if resumed.is_some() {
                Some(
                    call(
                        &mut client,
                        6,
                        "run.finish",
                        json!({ "run_id": "writer-panicked" }),
                    )
                    .await,
                )
            } else {
                None
            };
            client.close().await;
            asked_for_client.cancel();
            (
                owner_while_live,
                report,
                listed_before_resume,
                owner_after_panic,
                listed_via_rpc,
                resumed,
                finished,
            )
        },
    );

    let report = report.expect("`run.report` should not hang after the writer panics");
    let resumed = resumed.unwrap();
    let finished = finished.unwrap();
    let rpc_entry = listed_via_rpc["result"]["runs"]
        .as_array()
        .and_then(|runs| {
            runs.iter()
                .find(|entry| entry["run_id"] == json!("writer-panicked"))
        })
        .cloned();
    assert_eq!(
        (
            owner_while_live.is_some(),
            owner_after_panic,
            &report["error"]["data"]["code"],
            &listed_before_resume["lifecycle"],
            &listed_before_resume["verdict"],
            &listed_before_resume["completeness"],
            rpc_entry.as_ref().map(|entry| entry["lifecycle"].clone()),
            &resumed["result"]["started_as"],
            &finished["result"]["lifecycle"],
            series(&registry).contains(r#"goodfetch_engine_panics_total{ended="run"} 1"#),
        ),
        (
            true,
            None,
            &json!("run_interrupted"),
            &json!("running"),
            &json!(null),
            &json!(null),
            Some(json!("running")),
            &json!("resumed"),
            &json!("finished"),
            true,
        ),
        "owner_while_live={owner_while_live:?}\nreport={report}\nindex={listed_before_resume}\nrun.list={listed_via_rpc}\nresumed={resumed}\nfinished={finished}"
    );
}

/// A call that panics while changing the engine's masks.
const PANIC_IN_MASKS: Operation = Operation {
    name: "test.panic_in_masks",
    description: "Panics while holding the engine's masks write lock.",
    ..PANIC
};

/// A call that starts a Run and panics while holding that Run's charging lock.
const PANIC_IN_RUN_STATE: Operation = Operation {
    name: "test.panic_in_run_state",
    description: "Panics while holding one Run's own charging lock.",
    ..PANIC
};

/// A call that panics while changing the engine's masks stops the engine
/// through its table (`Err(Panicked)` -> exit code 1) with a crash report whose
/// text is withheld, and no later reader reads on past the interrupted masks
/// (ADR 0148, #2430).
#[test]
fn a_call_that_panics_while_changing_the_engines_masks_stops_the_engine_with_withheld_report() {
    let env = TestEnv::new();
    let folder = env.home().join("crashes");
    let masks = Masks::new();
    let (metrics, registry, _provider) = metering();
    let contribution = Contribution::new("test_panic_in_masks").with_handler(Handler::new(
        &PANIC_IN_MASKS,
        |_: Value, context: CallContext| async move {
            context
                .engine()
                .masks()
                .write_for_test(|| panic!("{PANIC_TEXT}"));
            Ok::<Value, CallError>(json!({}))
        },
    ));
    let engine = engine_with(Product::Collie, Some(contribution))
        .with_metrics(metrics)
        .with_masks(masks.clone());

    let (served, closed) = goodfetch_test_support::runtime().block_on(async {
        let deps = dependencies(&env);
        record_panics(
            folder.clone(),
            "goodfetch-collie 0.1.0".to_owned(),
            deps.clock,
            masks.clone(),
        );
        let (network, dialer) = transport::in_memory();
        let talk = async {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "masks-stopped" }),
            )
            .await;
            client.send(&[request(2, "test.panic_in_masks")]).await;
            let (_, closed) = until_closed(&mut client).await;
            if !closed {
                client.close().await;
            }
            closed
        };
        let (served, closed) = tokio::join!(
            tokio::time::timeout(OWED, engine.run_attached(Network::InMemory(network), deps),),
            talk
        );
        (served.map(|result| format!("{result:?}")), closed)
    });
    let _ = std::panic::take_hook();

    let reports: Vec<String> = std::fs::read_dir(&folder)
        .into_iter()
        .flatten()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect();
    let next_read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = masks.apply("still-secret", crate::mask::Scope::Kept);
    }));
    let row = run_row(&run_folder(&env, "masks-stopped"));
    let (report, resumed) = reported_then_resumed(&env, "masks-stopped");
    let metrics_text = series(&registry);
    assert_eq!(
        (
            served.ok(),
            closed,
            row["lifecycle"].clone(),
            report["error"]["data"]["code"].clone(),
            resumed["result"]["started_as"].clone(),
            reports.len(),
            reports
                .first()
                .is_some_and(|text| text.contains("(withheld:") && !text.contains(PANIC_TEXT)),
            next_read.is_err(),
            metrics_text.contains(r#"goodfetch_engine_panics_total{ended="engine"} 1"#),
            metrics_text.contains(r#"goodfetch_engine_panics_total{ended="run"}"#),
        ),
        (
            Some("Err(Panicked)".to_owned()),
            true,
            json!("running"),
            json!("run_interrupted"),
            json!("resumed"),
            1,
            true,
            true,
            true,
            false,
        ),
        "reports={reports:#?}\nrow={row}\nreport={report}\nresumed={resumed}\nmetrics={metrics_text:?}"
    );
}

/// A call that panics while changing one Run's own state fails that Run alone
/// with `engine_panicked` and leaves another live Run and the engine running
/// (ADR 0148, #2430).
#[test]
fn a_panic_while_changing_one_runs_own_state_fails_that_run_and_no_other() {
    let env = TestEnv::new();
    let (metrics, registry, _provider) = metering();
    let contribution = Contribution::new("test_panic_in_run_state").with_handler(Handler::new(
        &PANIC_IN_RUN_STATE,
        |params: Value, context: CallContext| async move {
            let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
            let started = context
                .runs()
                .start(Start {
                    run_id: Some(run_id),
                    tags: Tags::default(),
                    kind: RunKind::Collie,
                    needs: Product::Collie,
                    inputs: BTreeMap::new(),
                    ended_by: EndedBy::Finish,
                    initialize: None,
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
                .unwrap();
            let Started::New(run) = started else {
                panic!("expected new Run");
            };
            run.charging.lock_for_test(|| panic!("{PANIC_TEXT}"));
            Ok::<Value, CallError>(json!({}))
        },
    ));
    let engine = engine_with(Product::Collie, Some(contribution)).with_metrics(metrics);

    let (failed_call, failed_finish, healthy_finish) =
        attached_on(&engine, &env, |mut client: Client| async move {
            opened(&mut client).await;
            call(&mut client, 1, "run.start", json!({ "run_id": "healthy" })).await;
            let failed_call = call(
                &mut client,
                2,
                "test.panic_in_run_state",
                json!({ "run_id": "interrupted" }),
            )
            .await;
            client
                .send(&[json!({
                    "jsonrpc": "2.0", "id": 3, "method": "run.finish",
                    "params": { "run_id": "interrupted" },
                })])
                .await;
            let failed_finish = tokio::time::timeout(OWED, reply(&mut client, 3)).await.ok();
            let healthy_finish =
                call(&mut client, 4, "run.finish", json!({ "run_id": "healthy" })).await;
            (failed_call, failed_finish, healthy_finish)
        });

    let failed_finish = failed_finish.expect("interrupted Run should have failed");
    let interrupted_row = run_row(&run_folder(&env, "interrupted"));
    assert_eq!(
        (
            &failed_call["error"]["data"]["code"],
            &failed_finish["error"]["data"]["code"],
            &failed_finish["error"]["data"]["ended"],
            &failed_finish["error"]["data"]["id"],
            &interrupted_row["lifecycle"],
            &healthy_finish["result"]["lifecycle"],
            series(&registry).contains(r#"goodfetch_engine_panics_total{ended="run"} 1"#),
        ),
        (
            &json!("engine_panicked"),
            &json!("engine_panicked"),
            &json!("run"),
            &json!("interrupted"),
            &json!("failed"),
            &json!("finished"),
            true,
        ),
        "failed_call={failed_call}\nfailed_finish={failed_finish}\nhealthy_finish={healthy_finish}"
    );
}

/// A call that panics while reading a `KeptStore` (holding its `reader` lock).
const PANIC_IN_KEPT_STORE_READER: Operation = Operation {
    name: "test.panic_in_kept_store_reader",
    description: "Panics while holding a KeptStore reader lock.",
    ..PANIC
};

/// A call that panics while holding a `KeptStore`'s `reader` lock tells its
/// bound `TaskOwner` so the engine stops by its panic rule rather than
/// leaving the store poisoned while the engine keeps running (ADR 0148, #2430).
#[test]
fn a_call_that_panics_while_holding_a_kept_store_reader_ends_the_engine() {
    #[derive(Debug)]
    struct InMemoryFile(std::path::PathBuf);

    impl crate::sqlite_store::StoreFile for InMemoryFile {
        type Error = String;

        fn path(&self) -> &Path {
            &self.0
        }

        fn open(&self) -> Result<rusqlite::Connection, Self::Error> {
            rusqlite::Connection::open_in_memory().map_err(|error| error.to_string())
        }

        fn open_read(&self) -> Result<rusqlite::Connection, Self::Error> {
            rusqlite::Connection::open_in_memory().map_err(|error| error.to_string())
        }

        fn stopped(&self, stopped: &crate::tasks::ActorStopped) -> Self::Error {
            stopped.to_string()
        }
    }

    let env = TestEnv::new();
    let (metrics, registry, _provider) = metering();
    let contribution = Contribution::new("test_panic_in_kept_store").with_handler(Handler::new(
        &PANIC_IN_KEPT_STORE_READER,
        |_: Value, context: CallContext| async move {
            let store = crate::sqlite_store::KeptStore::of(
                InMemoryFile(std::path::PathBuf::from("in-memory.sqlite")),
                "test-kept-writer",
                Arc::clone(context.engine().owner()),
            );
            let _ = store
                .read(None, |_, _| -> Result<(), String> {
                    panic!("{PANIC_TEXT}")
                })
                .await;
            Ok::<Value, CallError>(json!({}))
        },
    ));
    let engine = engine_with(Product::Collie, Some(contribution)).with_metrics(metrics);

    let (served, closed) = goodfetch_test_support::runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let talk = async {
            let (reader, writer) = dialer.connect().await.unwrap().split();
            let mut client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            opened(&mut client).await;
            call(
                &mut client,
                1,
                "run.start",
                json!({ "run_id": "store-stopped" }),
            )
            .await;
            client
                .send(&[request(2, "test.panic_in_kept_store_reader")])
                .await;
            let (_, closed) = until_closed(&mut client).await;
            if !closed {
                client.close().await;
            }
            closed
        };
        let (served, closed) = tokio::join!(
            tokio::time::timeout(
                OWED,
                engine.run_attached(Network::InMemory(network), dependencies(&env)),
            ),
            talk
        );
        (served.map(|result| format!("{result:?}")), closed)
    });

    let stopped = run_row(&run_folder(&env, "store-stopped"));
    let (report, resumed) = reported_then_resumed(&env, "store-stopped");
    assert_eq!(
        (
            served.ok(),
            closed,
            stopped["lifecycle"].clone(),
            warnings(&report),
            resumed["result"]["started_as"].clone(),
            series(&registry).contains(r#"goodfetch_engine_panics_total{ended="engine"} 1"#),
        ),
        (
            Some("Err(Panicked)".to_owned()),
            true,
            json!("stopped"),
            vec![json!("engine_panicked")],
            json!("resumed"),
            true,
        ),
        "stopped={stopped}\nreport={report}\nresumed={resumed}"
    );
}
