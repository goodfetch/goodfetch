//! Live actions on a Run owned by another engine in the same process (#1656):
//! `run.stop`, `run.checkpoint`, and `run.pause` of a Run whose writer lock
//! another engine holds are forwarded to the Run index row's `owner` and
//! answer the owner's result. The owner runs as a Daemon on a real Unix socket
//! in the test's folder, and the forwarding engine runs Attached on the same
//! Goodfetch home over the in-memory network.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::{DaemonRuntimeFile, DaemonToken};
use goodfetch_protocol::run::{RunId, RunKind, Tags};
use goodfetch_test_support::TestEnv;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, BufReader};

use super::daemon::{TOKEN, no_handover, options};
use super::run::call;
use super::{Client, dependencies, engine, engine_with, hello};
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::composition::{CallContext, Contribution, Handler};
use crate::daemon::DaemonOptions;
use crate::daemon::files::DaemonFiles;
use crate::engine::Dependencies;
use crate::home::Home;
use crate::runs::{EndedBy, Ending, Start, Started};
use crate::sync::AtomicBool;
use crate::transport::{self, Network};

/// Starts a Run whose driver waits for a safe-point stop, recording whether it
/// saw `identity.stopping()` rather than an immediate abort cancellation.
const DRIVE: Operation = Operation {
    name: "test.drive_forwarded",
    description: "Starts a Run whose driver ends once stopped at a safe point.",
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

fn driver_contribution(safe_stopped: Arc<AtomicBool>) -> Contribution {
    Contribution::new("test-forwarded-actions").with_handler(Handler::new(
        &DRIVE,
        move |params: Value, context: CallContext| {
            let safe_stopped = Arc::clone(&safe_stopped);
            async move {
                let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
                let slow = params["slow"].as_bool() == Some(true);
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
                        safe_stopped.store(true, Ordering::SeqCst);
                        if slow {
                            identity.clock().sleep(Duration::from_secs(10)).await;
                        }
                        driver.end.end(Ending::Stopped(reason)).await;
                    };
                    tokio::select! {
                        () = identity.owner().cancelled() => {}
                        () = stopping => {}
                    }
                });
                Ok::<Value, CallError>(json!({ "run_id": run.identity.id() }))
            }
        },
    ))
}

fn daemon_hello() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 0,
        "method": "hello",
        "params": {
            "protocol_version": "0.1",
            "surface": "rust",
            "product_version": "0.1.0",
            "needs": "collie",
            "token": TOKEN,
        },
    })
}

/// Runs two engines in the same process sharing `env`: an owner Daemon on a
/// real Unix socket and an Attached forwarding engine on an in-memory
/// transport. `body` gets clients to the owner and to the forwarder.
fn with_owner_and_forwarder<F, Fut, T>(env: &TestEnv, safe_stopped: Arc<AtomicBool>, body: F) -> T
where
    F: FnOnce(Client, Client) -> Fut,
    Fut: Future<Output = T>,
{
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (owner_listener, owner_endpoint) = Network::Os
            .listen(&env.folder().join("owner.sock"))
            .unwrap();
        let version = ProductVersion::parse("1.0.0").unwrap();
        let files = DaemonFiles::of(&Home::new(env.home().to_owned()), &version);
        let _serving_lock = files.serving_lock().unwrap();
        files
            .publish(&DaemonRuntimeFile {
                endpoint: owner_endpoint.clone(),
                token: DaemonToken::new(TOKEN),
                version,
                pid: std::process::id(),
            })
            .unwrap();
        let mut daemon_options: DaemonOptions = options(true, &no_handover());
        daemon_options.endpoint = owner_endpoint.clone();
        daemon_options.pid = std::process::id();

        let owner_engine = engine_with(Product::Collie, Some(driver_contribution(safe_stopped)));
        let owner_deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(env)
        };
        let forwarder_engine = engine(Product::Collie);
        let forwarder_deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(env)
        };

        let (forwarder_network, forwarder_dialer) = transport::in_memory();

        let owner_serving = owner_engine.run_daemon(owner_listener, owner_deps, daemon_options);
        let forwarder_serving =
            forwarder_engine.run_attached(Network::InMemory(forwarder_network), forwarder_deps);

        let scenario = async {
            let (owner_reader, owner_writer) = transport::connect_daemon(&owner_endpoint)
                .await
                .unwrap()
                .split();
            let mut owner_client = Client {
                lines: BufReader::new(owner_reader).lines(),
                writer: owner_writer,
            };
            owner_client.send(&[daemon_hello()]).await;
            let owner_hello = owner_client.next().await.unwrap();
            assert!(owner_hello.get("result").is_some(), "{owner_hello}");

            let (fwd_reader, fwd_writer) = forwarder_dialer.connect().await.unwrap().split();
            let mut forwarder_client = Client {
                lines: BufReader::new(fwd_reader).lines(),
                writer: fwd_writer,
            };
            forwarder_client.send(&[hello("collie", "0.1")]).await;
            let fwd_hello = forwarder_client.next().await.unwrap();
            assert!(fwd_hello.get("result").is_some(), "{fwd_hello}");

            body(owner_client, forwarder_client).await
        };

        tokio::select! {
            served = owner_serving => panic!("the owner engine ended early: {served:?}"),
            served = forwarder_serving => panic!("the forwarding engine ended early: {served:?}"),
            result = scenario => result,
        }
    })
}

/// `run.checkpoint` of a live Run owned by another engine is forwarded to the
/// owner and answers the owner's Checkpoint (#1656).
/// Covers: operation:run.checkpoint
#[test]
fn a_checkpoint_of_a_live_run_owned_by_another_engine_is_forwarded_to_its_owner() {
    let env = TestEnv::new();
    let safe_stopped = Arc::new(AtomicBool::new(false));

    let checkpointed = with_owner_and_forwarder(
        &env,
        Arc::clone(&safe_stopped),
        |mut owner, mut forwarder| async move {
            let started = call(
                &mut owner,
                1,
                "test.drive_forwarded",
                json!({ "run_id": "owned-checkpoint" }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");

            call(
                &mut forwarder,
                1,
                "run.checkpoint",
                json!({ "run_id": "owned-checkpoint" }),
            )
            .await
        },
    );

    let location = checkpointed["result"]["location"]
        .as_str()
        .unwrap_or_else(|| panic!("expected forwarded checkpoint, got: {checkpointed}"));
    assert_eq!(
        (
            checkpointed["error"].clone(),
            checkpointed["result"]["run_id"].clone(),
            Path::new(location).is_file(),
        ),
        (Value::Null, json!("owned-checkpoint"), true),
        "{checkpointed}"
    );
}

/// `run.stop` of a live Run owned by another engine is forwarded to the owner
/// as a safe-point stop (not an immediate abort) and answers the owner's
/// Run report (#1656).
/// Covers: operation:run.stop
#[test]
fn a_stop_of_a_live_run_owned_by_another_engine_is_forwarded_to_its_owner() {
    let env = TestEnv::new();
    let safe_stopped = Arc::new(AtomicBool::new(false));

    let stopped = with_owner_and_forwarder(
        &env,
        Arc::clone(&safe_stopped),
        |mut owner, mut forwarder| async move {
            let started = call(
                &mut owner,
                1,
                "test.drive_forwarded",
                json!({ "run_id": "owned-stop" }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");

            call(
                &mut forwarder,
                1,
                "run.stop",
                json!({ "run_id": "owned-stop" }),
            )
            .await
        },
    );

    assert_eq!(
        (
            stopped["error"].clone(),
            stopped["result"]["lifecycle"].clone(),
            stopped["result"]["stop_reason"].clone(),
            stopped["result"]["checkpoint"].is_object(),
            safe_stopped.load(Ordering::SeqCst),
        ),
        (
            Value::Null,
            json!("stopped"),
            json!({ "kind": "abort", "by": "program" }),
            true,
            true,
        ),
        "{stopped}"
    );
}

/// `run.pause` of a live Run owned by another engine is forwarded to the owner
/// and answers the owner's paused Run report with its Checkpoint (#1656).
/// Covers: operation:run.pause
#[test]
fn a_pause_of_a_live_run_owned_by_another_engine_is_forwarded_to_its_owner() {
    let env = TestEnv::new();
    let safe_stopped = Arc::new(AtomicBool::new(false));

    let paused = with_owner_and_forwarder(
        &env,
        Arc::clone(&safe_stopped),
        |mut owner, mut forwarder| async move {
            let started = call(
                &mut owner,
                1,
                "test.drive_forwarded",
                json!({ "run_id": "owned-pause" }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");

            call(
                &mut forwarder,
                1,
                "run.pause",
                json!({ "run_id": "owned-pause" }),
            )
            .await
        },
    );

    assert_eq!(
        (
            paused["error"].clone(),
            paused["result"]["lifecycle"].clone(),
            paused["result"]["stop_reason"].clone(),
            paused["result"]["checkpoint"].is_object(),
        ),
        (
            Value::Null,
            json!("stopped"),
            json!({ "kind": "pause" }),
            true,
        ),
        "{paused}"
    );
}

/// `run.stop` with an explicit `timeout` forwards that timeout to the owner
/// and propagates `deadline_exceeded` when the owner's safe point takes longer
/// (#1656).
/// Covers: operation:run.stop, error:deadline_exceeded
#[test]
fn a_forwarded_stop_propagates_its_timeout_to_the_owner() {
    let env = TestEnv::new();
    let safe_stopped = Arc::new(AtomicBool::new(false));

    let stopped = with_owner_and_forwarder(
        &env,
        Arc::clone(&safe_stopped),
        |mut owner, mut forwarder| async move {
            let started = call(
                &mut owner,
                1,
                "test.drive_forwarded",
                json!({ "run_id": "owned-slow-stop", "slow": true }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");

            call(
                &mut forwarder,
                1,
                "run.stop",
                json!({ "run_id": "owned-slow-stop", "timeout": 100 }),
            )
            .await
        },
    );

    assert_eq!(
        (
            stopped["error"]["data"]["code"].clone(),
            safe_stopped.load(Ordering::SeqCst),
        ),
        (json!("deadline_exceeded"), true),
        "{stopped}"
    );
}
