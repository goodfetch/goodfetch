//! The engine's logs through the client crate (ADR 0078), with the
//! Scripted engine as the Daemon playing the corpus's scripts of the
//! `logging` client conformance cases, which the TypeScript and Python
//! SDKs play too: `hello` carries the level the program's subscriber
//! records for `goodfetch::engine`, a start tells the engine that level
//! again only when it changed, and each `$/log` event reaches the
//! program's subscriber under `goodfetch::engine::…`. The Scripted engine
//! fails on a message it does not expect and on a step left unused, so
//! its clean exit says the crate sent exactly what the script holds.
//! These are Rust's `daemon` mode plays; `goodfetch-collie`'s
//! `sdk::logging` tests play the cases `linked`.

use std::fmt;
use std::time::Duration;

use goodfetch_collie_client::logging::{self, engine_log_level};
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::connection::{DaemonEndpoint, HelloParams};
use goodfetch_protocol::log::LogLevel;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::{CapturedLog, Process, TestEnv, capturing, case_logs, run_host_test};
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::field::{Field, Visit};
use tracing::subscriber::with_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt as _};

use crate::scripted_daemon::{daemon_hello, scripted_daemon_hearing};

fn hello_at_the_recorded_level() -> HelloParams {
    HelloParams {
        log_level: Some(engine_log_level()),
        ..daemon_hello()
    }
}

async fn connect(endpoint: DaemonEndpoint, hello: HelloParams) -> ClientConnection {
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        hello,
    )
    .await
    .unwrap();
    connection
}

async fn start_and_finish(connection: &ClientConnection, run_id: &str) {
    let run_id = RunId::parse(run_id).unwrap();
    let run = connection.start().run_id(&run_id).await.unwrap();
    run.finish().await.unwrap();
}

/// Waits for the Scripted engine to exit and checks it played its script
/// whole and was sent nothing else.
fn assert_played_whole(process: &Process) {
    let status = process.child().wait().unwrap();
    assert!(
        status.success(),
        "the Scripted engine played its script whole"
    );
}

fn recording(level: Level) -> (impl tracing::Subscriber + Send + Sync + use<>, CapturedLog) {
    capturing(&[("goodfetch", level)])
}

/// The `log-level-follows-the-logger` client conformance case, played by
/// the Scripted engine's Daemon: `hello` says the `debug` the program's
/// subscriber records, two starts at that level send no
/// `connection.set_log_level`, and the start after the program's
/// subscriber changed to `warn` sends it once, before its `run.start`.
/// Covers: story:11-26
#[test]
fn a_start_tells_the_engine_the_level_the_subscriber_records_only_when_it_changed() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "log-level-follows-the-logger",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::real_time_runtime();
    let (at_debug, _) = recording(Level::DEBUG);
    let (at_warn, _) = recording(Level::WARN);

    let process = with_default(at_debug, || {
        let hello = hello_at_the_recorded_level();
        case.check("hello carries the recorded level", || {
            assert_eq!(hello.log_level, Some(LogLevel::Debug));
        });
        let (process, endpoint) =
            scripted_daemon_hearing(&env, "run/log-level-follows-the-logger.json", &hello);
        let connection = runtime.block_on(connect(endpoint, hello));
        runtime.block_on(async {
            start_and_finish(&connection, "first").await;
            start_and_finish(&connection, "second").await;
        });
        with_default(at_warn, || {
            runtime.block_on(start_and_finish(&connection, "third"));
        });
        runtime.block_on(connection.close()).unwrap();
        process
    });

    case.check("the crate sent exactly the script's messages", || {
        assert_played_whole(&process);
    });
}

/// The `log-level-follows-the-logger` client conformance case's refusal,
/// played by the Scripted engine's Daemon: the engine refuses the `warn`
/// a start tells it, the start goes on and the crate warns under
/// `goodfetch::client`, and the next start tells the engine again, which
/// takes it.
/// Covers: story:11-26
#[test]
fn a_refused_level_lets_the_start_go_on_and_is_told_again_at_the_next_start() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "log-level-follows-the-logger",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::real_time_runtime();
    let (at_debug, _) = recording(Level::DEBUG);
    let (at_warn, warned) = recording(Level::WARN);

    let process = with_default(at_debug, || {
        let hello = hello_at_the_recorded_level();
        let (process, endpoint) =
            scripted_daemon_hearing(&env, "run/log-level-refused.json", &hello);
        let connection = runtime.block_on(connect(endpoint, hello));
        with_default(at_warn, || {
            runtime.block_on(async {
                start_and_finish(&connection, "first").await;
                start_and_finish(&connection, "second").await;
            });
        });
        runtime.block_on(connection.close()).unwrap();
        process
    });

    let warned = String::from_utf8(warned.written()).unwrap();
    let refusals: Vec<&str> = warned
        .lines()
        .filter(|line| {
            line.contains(&format!(" {}:", logging::CLIENT)) && line.contains("log_level=")
        })
        .collect();
    case.check("the refusal is warned once under goodfetch::client", || {
        assert_eq!(refusals.len(), 1, "{warned}");
        assert!(refusals[0].contains("WARN"), "{warned}");
        assert!(refusals[0].contains(r#"log_level="warn""#), "{warned}");
    });
    case.check("the crate sent exactly the script's messages", || {
        assert_played_whole(&process);
    });
}

/// The `engine-logs-reach-the-logger` client conformance case, played by
/// the Scripted engine's Daemon: `hello` says the `trace` the program's
/// subscriber records, and each `$/log` event the engine sends reaches
/// the subscriber at its level, under `goodfetch::engine` followed by its
/// target past `goodfetch`, with the engine's target, its fields and how
/// many events the engine dropped before it.
/// Covers: story:11-25
#[test]
fn each_engine_log_event_reaches_the_subscriber_under_goodfetch_engine() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "engine-logs-reach-the-logger",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let runtime = goodfetch_test_support::real_time_runtime();
    let expected = [
        json!({
            "level": "ERROR", "subscriber": "goodfetch::engine::rpc::dispatch",
            "message": "A call failed.", "target": "goodfetch::rpc::dispatch",
            "fields": {"operation": "run.start"},
        }),
        json!({
            "level": "WARN", "subscriber": "goodfetch::engine::page",
            "message": "A page was slow.", "target": "goodfetch::page", "dropped": 3,
        }),
        json!({
            "level": "INFO", "subscriber": "goodfetch::engine::run",
            "message": "A Run started.", "target": "goodfetch::run",
        }),
        json!({
            "level": "DEBUG", "subscriber": "goodfetch::engine::rpc::dispatch",
            "message": "A request arrived.", "target": "goodfetch::rpc::dispatch",
            "fields": {"id": 7, "method": "run.start"},
        }),
        json!({
            "level": "TRACE", "subscriber": "goodfetch::engine::page::cdp",
            "message": "A frame was read.", "target": "goodfetch::page::cdp",
        }),
    ];
    let (recorded, mut events) = watch::channel(Vec::new());
    let at_trace = tracing_subscriber::registry().with(EngineEvents(recorded));

    let process = with_default(at_trace, || {
        let hello = hello_at_the_recorded_level();
        case.check("hello carries the recorded level", || {
            assert_eq!(hello.log_level, Some(LogLevel::Trace));
        });
        let (process, endpoint) =
            scripted_daemon_hearing(&env, "connect/engine-logs-reach-the-logger.json", &hello);
        runtime.block_on(async {
            let connection = connect(endpoint, hello).await;
            tokio::time::timeout(
                Duration::from_secs(10),
                events.wait_for(|rows| rows.len() >= expected.len()),
            )
            .await
            .expect("all scripted events reach the subscriber")
            .expect("the subscriber remains installed");
            connection.close().await.unwrap();
        });
        process
    });

    case.check(
        "each event reaches the subscriber under goodfetch::engine",
        || assert_eq!(events.borrow().as_slice(), expected),
    );
    case.check("the crate sent exactly the script's messages", || {
        assert_played_whole(&process);
    });
}

const HOST_ENDPOINT: &str = "UNLOGGED_HOST_ENDPOINT";

/// A program with no subscriber writes nothing to stdout or stderr, even
/// for the engine's log events: [`unlogged_host`], a program of its own,
/// says `off` in `hello`, and the Scripted engine's Daemon still sends it
/// an error and a warning before its Run starts. TypeScript's and Python's
/// twins run a fixture program the same way.
/// Covers: story:11-25
#[test]
fn a_program_with_no_subscriber_sees_nothing_on_stdout_or_stderr() {
    let env = TestEnv::new();
    let hello = HelloParams {
        log_level: Some(LogLevel::Off),
        ..daemon_hello()
    };
    let (process, endpoint) = scripted_daemon_hearing(
        &env,
        "sdk-rust/connect/engine-logs-without-a-subscriber.json",
        &hello,
    );
    let endpoint = serde_json::to_string(&endpoint).unwrap();

    let host = run_host_test(
        &env,
        "logging::unlogged_host",
        &[(HOST_ENDPOINT, endpoint.as_ref())],
    )
    .unwrap();

    assert_eq!(
        (
            host.status.success(),
            host.stdout.as_str(),
            host.stderr.as_str()
        ),
        (true, "", ""),
    );
    assert_played_whole(&process);
}

/// The program with no subscriber: it connects to the Daemon its parent
/// names, with the level it records for the engine, which is `off`, then
/// starts a Run, whose start the engine answers after its two log events,
/// finishes it and closes.
#[test]
#[ignore = "run as a child by logging::a_program_with_no_subscriber_sees_nothing_on_stdout_or_stderr"]
#[expect(
    clippy::disallowed_methods,
    reason = "the host is a program of its own, whose parent names its Daemon in its environment"
)]
fn unlogged_host() {
    let endpoint = std::env::var(HOST_ENDPOINT).unwrap();
    let endpoint: DaemonEndpoint = serde_json::from_str(&endpoint).unwrap();
    goodfetch_test_support::real_time_runtime().block_on(async {
        let connection = connect(endpoint, hello_at_the_recorded_level()).await;
        start_and_finish(&connection, "first").await;
        connection.close().await.unwrap();
    });
}

struct EngineEvents(watch::Sender<Vec<Value>>);

impl<S: Subscriber> Layer<S> for EngineEvents {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let metadata = event.metadata();
        if metadata.target().starts_with(logging::ENGINE) {
            let mut row = LogRow(json!({
                "level": metadata.level().as_str(),
                "subscriber": metadata.target(),
            }));
            event.record(&mut row);
            self.0.send_modify(|rows| rows.push(row.0));
        }
    }
}

struct LogRow(Value);

impl Visit for LogRow {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0[field.name()] = value.into();
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0[field.name()] = value.into();
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        let text = format!("{value:?}");
        self.0[field.name()] = if field.name() == "fields" {
            serde_json::from_str(&text).unwrap_or(Value::String(text))
        } else {
            Value::String(text)
        };
    }
}
