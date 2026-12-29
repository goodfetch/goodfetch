//! Live actions on a Run owned by another engine in the same process (#1656):
//! `run.stop`, `run.checkpoint`, and `run.pause` of a Run whose writer lock
//! another engine holds are forwarded to the Run index row's `owner` and
//! answer the owner's result. The owner runs as a Daemon on a real Unix socket
//! in the test's folder, and the forwarding engine runs Attached on the same
//! Goodfetch home over the in-memory network.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::{DEADLINE_EXCEEDED, ProductVersion, StoppedBy};
use goodfetch_protocol::daemon::{DaemonEndpoint, DaemonRuntimeFile, DaemonToken};
use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject, ErrorResponse, RequestId, Version};
use goodfetch_protocol::run::{
    Completeness, Lifecycle, RunId, RunKind, RunReport, RunUsage, StopReason, Tags, Verdict,
};
use goodfetch_test_support::TestEnv;
use rusqlite::Connection;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

use super::daemon::{TOKEN, no_handover, options};
use super::run::call;
use super::{Client, attached_on, dependencies, engine, engine_with, hello};
use crate::call_error::CallError;
use crate::clock::Clock;
use crate::composition::{CallContext, Contribution, Handler};
use crate::daemon::DaemonOptions;
use crate::daemon::files::{DaemonFiles, FileLock};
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
                        safe_stopped.store(true, Ordering::SeqCst);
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

fn run_folder(env: &TestEnv, run_id: &str) -> PathBuf {
    env.home().join("1").join("runs").join(run_id)
}

fn lock_file(folder: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(folder.join("run.lock"))
        .unwrap()
}

fn run_epoch_and_lifecycle(folder: &Path) -> (i64, String) {
    let file = Connection::open(folder.join("run.sqlite")).unwrap();
    file.query_row("SELECT epoch, lifecycle FROM run", [], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .unwrap()
}

fn index_owner(env: &TestEnv, run_id: &str) -> Option<String> {
    let index = Connection::open(env.home().join("1").join("run-index.sqlite")).unwrap();
    index
        .query_row(
            "SELECT owner FROM runs WHERE run_id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .unwrap()
}

fn publish_daemon(env: &TestEnv, endpoint: &DaemonEndpoint) -> FileLock {
    let version = ProductVersion::parse("1.0.0").unwrap();
    let files = DaemonFiles::of(&Home::new(env.home().to_owned()), &version);
    let serving_lock = files.serving_lock().unwrap();
    files
        .publish(&DaemonRuntimeFile {
            endpoint: endpoint.clone(),
            token: DaemonToken::new(TOKEN),
            version,
            pid: std::process::id(),
        })
        .unwrap();
    serving_lock
}

/// Starts a real Run on an owner Daemon at `owner.sock`, then drops the Daemon
/// without ending the Run so `run.sqlite` stays `running`, `run-index.sqlite`
/// keeps the Daemon's `owner`, and `run.lock` is released. Returns the RAII
/// socket folder, socket path, and endpoint the Daemon used.
fn daemon_killed_after_start(
    env: &TestEnv,
    run_id: &str,
) -> (tempfile::TempDir, PathBuf, DaemonEndpoint) {
    let sock_dir = transport::socket_folder("gf-fwd-", "owner.sock").unwrap();
    let sock_path = sock_dir.path().join("owner.sock");
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let endpoint = runtime.block_on(async {
        let (owner_listener, owner_endpoint) = Network::Os.listen(&sock_path).unwrap();
        let _serving_lock = publish_daemon(env, &owner_endpoint);
        let mut daemon_options: DaemonOptions = options(true, &no_handover());
        daemon_options.endpoint = owner_endpoint.clone();
        daemon_options.pid = std::process::id();

        let owner_engine = engine(Product::Collie);
        let owner_deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(env)
        };
        let serving = owner_engine.run_daemon(owner_listener, owner_deps, daemon_options);
        let start = async {
            let (reader, writer) = transport::connect_daemon(&owner_endpoint)
                .await
                .unwrap()
                .split();
            let mut client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            client.send(&[daemon_hello()]).await;
            let hello_reply = client.next().await.unwrap();
            assert!(hello_reply.get("result").is_some(), "{hello_reply}");
            let started = call(&mut client, 1, "run.start", json!({ "run_id": run_id })).await;
            assert!(started.get("result").is_some(), "{started}");
        };
        tokio::select! {
            served = serving => panic!("the owner engine ended early: {served:?}"),
            () = start => {}
        }
        owner_endpoint
    });
    drop(runtime);
    (sock_dir, sock_path, endpoint)
}

fn stopped_report(run_id: &str) -> Value {
    let report = RunReport {
        run_id: RunId::parse(run_id).unwrap(),
        lifecycle: Lifecycle::Stopped,
        stop_reason: Some(StopReason::Abort {
            by: StoppedBy::Program,
            person: None,
        }),
        verdict: Verdict::Verified,
        verdict_reasons: Vec::new(),
        completeness: Completeness::Incomplete,
        completeness_reasons: Vec::new(),
        started_at: SystemTime::UNIX_EPOCH,
        ended_at: SystemTime::UNIX_EPOCH,
        usage: RunUsage::default(),
        weakened: Vec::new(),
        plan: None,
        policy_version: None,
        settings: None,
        plugins: None,
        warnings: Vec::new(),
        recording: None,
        clean_up_rules: None,
        cache_mode: None,
        checkpoint: None,
        nothing_done: None,
        redone: None,
        uncertain_effects: None,
        error: None,
        kind_parts: serde_json::Map::new(),
    };
    serde_json::to_value(report).unwrap()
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
    let sock_dir = transport::socket_folder("gf-fwd-", "owner.sock").unwrap();
    runtime.block_on(async {
        let (owner_listener, owner_endpoint) = Network::Os
            .listen(&sock_dir.path().join("owner.sock"))
            .unwrap();
        let _serving_lock = publish_daemon(env, &owner_endpoint);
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
/// Covers: `operation:run.checkpoint`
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
/// Covers: `operation:run.stop`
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
/// Covers: `operation:run.pause`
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

fn deadline_exceeded_reply() -> Value {
    serde_json::to_value(ErrorResponse {
        jsonrpc: Version,
        id: Some(RequestId::Number(1)),
        error: ErrorObject {
            code: DEADLINE_EXCEEDED.group.json_rpc_class(),
            message: "The Run did not reach its next safe point in time.".to_owned(),
            data: ErrorData {
                code: DEADLINE_EXCEEDED.name.to_owned(),
                retryable: DEADLINE_EXCEEDED.retryable,
                details: serde_json::Map::from_iter([(
                    "waited_for".to_owned(),
                    json!("Run's next safe point"),
                )]),
            },
        },
    })
    .unwrap()
}

/// Rebinds the stand-in owner listener on the exact endpoint previously used:
/// Unix sockets reuse `sock_path`, while Windows TCP endpoints rebind the same
/// loopback port via [`Network::listen_at`] instead of taking a new ephemeral
/// port.
async fn rebind_endpoint(
    sock_path: &Path,
    endpoint: &DaemonEndpoint,
) -> std::io::Result<(transport::DaemonListener, DaemonEndpoint)> {
    match endpoint {
        DaemonEndpoint::Unix(_) => Network::Os.listen(sock_path),
        DaemonEndpoint::Tcp(address) => Network::Os.listen_at(*address).await,
    }
}

/// Runs a stand-in owner Daemon on `sock_path` that serves `planned_replies`
/// in order while an Attached forwarder executes `calls`, returning the
/// requests the stand-in received and the replies the forwarder answered.
fn with_stand_in_owner(
    env: &TestEnv,
    run_id: &str,
    planned_replies: &[Value],
    calls: &[Value],
) -> (Vec<Value>, Vec<Value>) {
    let (_sock_dir, sock_path, owner_endpoint) = daemon_killed_after_start(env, run_id);
    let _ = std::fs::remove_file(&sock_path);
    let owner_lock = lock_file(&run_folder(env, run_id));
    owner_lock.try_lock().unwrap();

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (mut stand_in, bound_endpoint) =
            rebind_endpoint(&sock_path, &owner_endpoint).await.unwrap();
        assert_eq!(bound_endpoint, owner_endpoint);
        let _serving_lock = publish_daemon(env, &owner_endpoint);

        let forwarder_engine = engine(Product::Collie);
        let forwarder_deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(env)
        };
        let (forwarder_network, forwarder_dialer) = transport::in_memory();
        let forwarder_serving =
            forwarder_engine.run_attached(Network::InMemory(forwarder_network), forwarder_deps);

        let stand_in_owner = async {
            let mut recorded = Vec::with_capacity(planned_replies.len());
            for reply in planned_replies {
                let (reader, mut writer) = stand_in.accept().await.unwrap().split();
                let mut lines = BufReader::new(reader).lines();
                let _hello = lines.next_line().await.unwrap().unwrap();
                writer
                    .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{}}\n")
                    .await
                    .unwrap();
                let request_line = lines.next_line().await.unwrap().unwrap();
                recorded.push(serde_json::from_str::<Value>(&request_line).unwrap());
                let mut line = serde_json::to_vec(reply).unwrap();
                line.push(b'\n');
                writer.write_all(&line).await.unwrap();
            }
            recorded
        };

        let caller = async {
            let (fwd_reader, fwd_writer) = forwarder_dialer.connect().await.unwrap().split();
            let mut forwarder = Client {
                lines: BufReader::new(fwd_reader).lines(),
                writer: fwd_writer,
            };
            forwarder.send(&[hello("collie", "0.1")]).await;
            let fwd_hello = forwarder.next().await.unwrap();
            assert!(fwd_hello.get("result").is_some(), "{fwd_hello}");
            let mut out = Vec::with_capacity(calls.len());
            for (index, params) in calls.iter().enumerate() {
                let id = i64::try_from(index + 1).unwrap();
                out.push(call(&mut forwarder, id, "run.stop", params.clone()).await);
            }
            out
        };

        let scenario = async { tokio::join!(stand_in_owner, caller) };
        tokio::select! {
            served = forwarder_serving => panic!("the forwarding engine ended early: {served:?}"),
            outcome = scenario => outcome,
        }
    })
}

/// `run.stop` forwards all three `StopTimeout` shapes (`Millis`, `None`/`null`,
/// and `Default`/omitted) verbatim to the live owner, propagates the owner's
/// `deadline_exceeded` error directly, and never escalates to `run.abort`
/// (#1656).
/// Covers: `operation:run.stop`, `error:deadline_exceeded`
#[test]
fn a_forwarded_stop_propagates_its_timeout_to_the_owner() {
    let env = TestEnv::new();
    let run_id = "owned-timeout";
    let ok_reply = json!({ "jsonrpc": "2.0", "id": 1, "result": stopped_report(run_id) });
    let (received, replies) = with_stand_in_owner(
        &env,
        run_id,
        &[deadline_exceeded_reply(), ok_reply.clone(), ok_reply],
        &[
            json!({ "run_id": run_id, "timeout": 60_000 }),
            json!({ "run_id": run_id, "timeout": null }),
            json!({ "run_id": run_id }),
        ],
    );

    // All three calls forwarded `run.stop` with their exact `timeout` shape.
    assert_eq!(received.len(), 3);
    assert_eq!(
        (
            received[0]["method"].clone(),
            received[0]["params"]["run_id"].clone(),
            received[0]["params"]["timeout"].clone(),
            replies[0]["error"]["data"]["code"].clone(),
        ),
        (
            json!("run.stop"),
            json!(run_id),
            json!(60_000),
            json!("deadline_exceeded"),
        ),
        "millis: req={}, reply={}",
        received[0],
        replies[0]
    );
    assert_eq!(
        (
            received[1]["method"].clone(),
            received[1]["params"].as_object().unwrap().get("timeout"),
            replies[1]["error"].clone(),
            replies[1]["result"]["run_id"].clone(),
        ),
        (
            json!("run.stop"),
            Some(&Value::Null),
            Value::Null,
            json!(run_id),
        ),
        "null: req={}, reply={}",
        received[1],
        replies[1]
    );
    assert_eq!(
        (
            received[2]["method"].clone(),
            received[2]["params"].as_object().unwrap().get("timeout"),
            replies[2]["error"].clone(),
            replies[2]["result"]["run_id"].clone(),
        ),
        (json!("run.stop"), None, Value::Null, json!(run_id)),
        "default: req={}, reply={}",
        received[2],
        replies[2]
    );
}

/// When the owner accepts `hello` and receives `run.stop` then disconnects
/// without answering, the forwarder answers `run_busy` and never escalates to
/// `run.abort` (#1656).
/// Covers: `operation:run.stop`, `error:run_busy`
#[test]
fn a_forwarded_stop_whose_owner_disconnects_after_receiving_it_does_not_abort() {
    let env = TestEnv::new();
    let run_id = "owned-disconnect";
    let (_sock_dir, sock_path, owner_endpoint) = daemon_killed_after_start(&env, run_id);
    let _ = std::fs::remove_file(&sock_path);

    let owner_lock = lock_file(&run_folder(&env, run_id));
    owner_lock.try_lock().unwrap();

    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (received, reply) = runtime.block_on(async {
        let (mut stand_in, bound_endpoint) =
            rebind_endpoint(&sock_path, &owner_endpoint).await.unwrap();
        assert_eq!(bound_endpoint, owner_endpoint);
        let _serving_lock = publish_daemon(&env, &owner_endpoint);

        let forwarder_engine = engine(Product::Collie);
        let forwarder_deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&env)
        };
        let (forwarder_network, forwarder_dialer) = transport::in_memory();
        let forwarder_serving =
            forwarder_engine.run_attached(Network::InMemory(forwarder_network), forwarder_deps);

        let stand_in_owner = async move {
            let (reader, mut writer) = stand_in.accept().await.unwrap().split();
            let mut lines = BufReader::new(reader).lines();
            let _hello = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"result\":{}}\n")
                .await
                .unwrap();
            let request_line = lines.next_line().await.unwrap().unwrap();
            // Drop both halves without replying so the forwarder sees EOF.
            drop(lines);
            drop(writer);
            (
                serde_json::from_str::<Value>(&request_line).unwrap(),
                stand_in,
            )
        };

        let caller = async {
            let (fwd_reader, fwd_writer) = forwarder_dialer.connect().await.unwrap().split();
            let mut forwarder = Client {
                lines: BufReader::new(fwd_reader).lines(),
                writer: fwd_writer,
            };
            forwarder.send(&[hello("collie", "0.1")]).await;
            let fwd_hello = forwarder.next().await.unwrap();
            assert!(fwd_hello.get("result").is_some(), "{fwd_hello}");
            call(&mut forwarder, 1, "run.stop", json!({ "run_id": run_id })).await
        };

        let scenario = async {
            let ((request, mut stand_in), reply) = tokio::join!(stand_in_owner, caller);
            // No second connection (such as a fallback `run.abort`) was opened.
            let extra = tokio::select! {
                biased;
                accepted = stand_in.accept() => Some(accepted.is_ok()),
                () = tokio::task::yield_now() => None,
            };
            assert!(
                extra.is_none(),
                "unexpected follow-up call after `run.stop`"
            );
            (request, reply)
        };

        tokio::select! {
            served = forwarder_serving => panic!("the forwarding engine ended early: {served:?}"),
            outcome = scenario => outcome,
        }
    });

    assert_eq!(
        (
            received["method"].clone(),
            reply["error"]["data"]["code"].clone(),
        ),
        (json!("run.stop"), json!("run_busy")),
        "req={received}, reply={reply}"
    );
}

/// `run.stop` of a Run whose recorded owner died (releasing `run.lock` while
/// leaving the Run `running` with its stale `owner` in the Run index) falls
/// back to local takeover at the next epoch (#1656).
/// Covers: `operation:run.stop`
#[test]
fn a_stop_of_a_run_whose_owner_died_falls_back_to_local_takeover() {
    let env = TestEnv::new();
    let run_id = "dead-owner";
    let (_sock_dir, sock_path, _) = daemon_killed_after_start(&env, run_id);
    let _ = std::fs::remove_file(&sock_path);

    let folder = run_folder(&env, run_id);
    assert!(index_owner(&env, run_id).is_some());
    assert_eq!(run_epoch_and_lifecycle(&folder), (1, "running".to_owned()));

    let stopped = attached_on(&engine(Product::Collie), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        call(&mut client, 1, "run.stop", json!({ "run_id": run_id })).await
    });

    assert_eq!(
        (
            stopped["error"].clone(),
            stopped["result"]["lifecycle"].clone(),
            stopped["result"]["stop_reason"].clone(),
            run_epoch_and_lifecycle(&folder),
            index_owner(&env, run_id),
        ),
        (
            Value::Null,
            json!("stopped"),
            json!({ "kind": "abort", "by": "program" }),
            (2, "stopped".to_owned()),
            None,
        ),
        "{stopped}"
    );
}

/// When another engine keeps `run.lock` on a live Run and the owner named in
/// the Run index is unreachable, both `run.stop` and `run.pause` answer
/// `run_busy` (never `run_not_found`) (#1656).
/// Covers: `operation:run.stop`, `operation:run.pause`, `error:run_busy`
#[test]
fn a_stop_and_pause_of_a_locked_run_whose_owner_is_unreachable_answer_run_busy() {
    let env = TestEnv::new();
    let run_id = "unreachable-locked";
    let (_sock_dir, sock_path, owner_endpoint) = daemon_killed_after_start(&env, run_id);
    let _ = std::fs::remove_file(&sock_path);
    // Keep the Daemon's runtime file published while its socket is absent so
    // `ToOwner::reach` resolves the endpoint and connect fails as `Unreachable`.
    let _serving_lock = publish_daemon(&env, &owner_endpoint);

    let owner_lock = lock_file(&run_folder(&env, run_id));
    owner_lock.try_lock().unwrap();

    let (stopped, paused) = attached_on(&engine(Product::Collie), &env, |mut client| async move {
        client.send(&[hello("collie", "0.1")]).await;
        client.next().await;
        let stopped = call(&mut client, 1, "run.stop", json!({ "run_id": run_id })).await;
        let paused = call(&mut client, 2, "run.pause", json!({ "run_id": run_id })).await;
        (stopped, paused)
    });

    assert_eq!(
        (
            stopped["error"]["data"]["code"].clone(),
            paused["error"]["data"]["code"].clone(),
        ),
        (json!("run_busy"), json!("run_busy")),
        "stop={stopped}, pause={paused}"
    );
}

/// Local `run.stop` with `expected_instance` rejects discard-and-reuse with
/// non-retryable `run_conflict` (`reason: "run_replaced"`) without touching
/// the replacement Run, while accepting the replacement's own instance (#4833 AC3).
#[test]
fn local_stop_with_expected_instance_rejects_discard_and_reuse_leaving_replacement_untouched() {
    let env = TestEnv::new();
    let run_id = "reuse-local";
    let (mismatch, still_running, matched) =
        attached_on(&engine(Product::Collie), &env, |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            let started1 = call(&mut client, 1, "run.start", json!({ "run_id": run_id })).await;
            assert!(started1.get("result").is_some(), "{started1}");
            let list1 = call(&mut client, 2, "run.list", json!({ "run_ids": [run_id] })).await;
            let instance1 = list1["result"]["runs"][0]["run_instance"]
                .as_str()
                .expect("run.list returns run_instance")
                .to_owned();

            let stopped1 = call(
                &mut client,
                3,
                "run.stop",
                json!({ "run_id": run_id, "expected_instance": instance1 }),
            )
            .await;
            assert!(stopped1.get("result").is_some(), "{stopped1}");
            let discarded = call(&mut client, 4, "run.discard", json!({ "run_id": run_id })).await;
            assert!(discarded.get("result").is_some(), "{discarded}");

            // Start a brand-new replacement Run reusing the exact same Run ID.
            let started2 = call(&mut client, 5, "run.start", json!({ "run_id": run_id })).await;
            assert!(started2.get("result").is_some(), "{started2}");
            let list2 = call(&mut client, 6, "run.list", json!({ "run_ids": [run_id] })).await;
            let instance2 = list2["result"]["runs"][0]["run_instance"]
                .as_str()
                .expect("replacement Run carries new run_instance")
                .to_owned();
            assert_ne!(
                instance1, instance2,
                "discard+reuse must mint a new RunInstance"
            );

            // Stale selection stop against instance1 must fail without stopping instance2.
            let mismatch = call(
                &mut client,
                7,
                "run.stop",
                json!({ "run_id": run_id, "expected_instance": instance1 }),
            )
            .await;
            let still_running =
                call(&mut client, 8, "run.progress", json!({ "run_id": run_id })).await;
            let matched = call(
                &mut client,
                9,
                "run.stop",
                json!({ "run_id": run_id, "expected_instance": instance2 }),
            )
            .await;
            (mismatch, still_running, matched)
        });

    assert_eq!(
        (
            mismatch["error"]["data"]["code"].clone(),
            mismatch["error"]["data"]["retryable"].clone(),
            mismatch["error"]["data"]["reason"].clone(),
            still_running["result"]["lifecycle"].clone(),
            matched["result"]["lifecycle"].clone(),
        ),
        (
            json!("run_conflict"),
            json!(false),
            json!("run_replaced"),
            json!("running"),
            json!("stopped"),
        ),
        "mismatch={mismatch}, progress={still_running}, matched={matched}"
    );
}

/// Forwarded `run.stop` forwards `expected_instance` verbatim to the owning
/// Daemon, which verifies continuity atomically and rejects a stale instance
/// after discard-and-reuse without touching the replacement Run (#4833 AC3).
#[test]
fn forwarded_stop_with_expected_instance_rejects_discard_and_reuse_at_owner() {
    let env = TestEnv::new();
    let run_id = "reuse-forwarded";
    let sock_dir = transport::socket_folder("gf-fwd-", "owner-reuse.sock").unwrap();
    let sock_path = sock_dir.path().join("owner-reuse.sock");
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mismatch, still_running, matched) = runtime.block_on(async {
        let (owner_listener, owner_endpoint) = Network::Os.listen(&sock_path).unwrap();
        let _serving_lock = publish_daemon(&env, &owner_endpoint);
        let mut daemon_options: DaemonOptions = options(true, &no_handover());
        daemon_options.endpoint = owner_endpoint.clone();
        daemon_options.pid = std::process::id();

        let owner_engine = engine(Product::Collie);
        let owner_deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&env)
        };
        let owner_serving = owner_engine.run_daemon(owner_listener, owner_deps, daemon_options);

        let forwarder_engine = engine(Product::Collie);
        let forwarder_deps = Dependencies {
            clock: Clock::system(),
            ..dependencies(&env)
        };
        let (forwarder_network, forwarder_dialer) = transport::in_memory();
        let forwarder_serving =
            forwarder_engine.run_attached(Network::InMemory(forwarder_network), forwarder_deps);

        let scenario = async {
            let (reader, writer) = transport::connect_daemon(&owner_endpoint)
                .await
                .unwrap()
                .split();
            let mut owner_client = Client {
                lines: BufReader::new(reader).lines(),
                writer,
            };
            owner_client.send(&[daemon_hello()]).await;
            let hello_reply = owner_client.next().await.unwrap();
            assert!(hello_reply.get("result").is_some(), "{hello_reply}");

            // Start instance 1 on owner, record run_instance, stop + discard, start instance 2.
            let s1 = call(
                &mut owner_client,
                1,
                "run.start",
                json!({ "run_id": run_id }),
            )
            .await;
            assert!(s1.get("result").is_some(), "{s1}");
            let p1 = call(
                &mut owner_client,
                2,
                "run.progress",
                json!({ "run_id": run_id }),
            )
            .await;
            let instance1 = p1["result"]["run_instance"].as_str().unwrap().to_owned();
            let st1 = call(
                &mut owner_client,
                3,
                "run.stop",
                json!({ "run_id": run_id }),
            )
            .await;
            assert!(st1.get("result").is_some(), "{st1}");
            let d1 = call(
                &mut owner_client,
                4,
                "run.discard",
                json!({ "run_id": run_id }),
            )
            .await;
            assert!(d1.get("result").is_some(), "{d1}");
            let s2 = call(
                &mut owner_client,
                5,
                "run.start",
                json!({ "run_id": run_id }),
            )
            .await;
            assert!(s2.get("result").is_some(), "{s2}");
            let p2 = call(
                &mut owner_client,
                6,
                "run.progress",
                json!({ "run_id": run_id }),
            )
            .await;
            let instance2 = p2["result"]["run_instance"].as_str().unwrap().to_owned();
            assert_ne!(instance1, instance2);

            // Connect to the forwarding engine and send a stale forwarded stop for instance1.
            let (fwd_reader, fwd_writer) = forwarder_dialer.connect().await.unwrap().split();
            let mut forwarder = Client {
                lines: BufReader::new(fwd_reader).lines(),
                writer: fwd_writer,
            };
            forwarder.send(&[hello("collie", "0.1")]).await;
            assert!(forwarder.next().await.unwrap().get("result").is_some());

            let mismatch = call(
                &mut forwarder,
                10,
                "run.stop",
                json!({ "run_id": run_id, "expected_instance": instance1 }),
            )
            .await;
            let still_running = call(
                &mut owner_client,
                7,
                "run.progress",
                json!({ "run_id": run_id }),
            )
            .await;
            let matched = call(
                &mut forwarder,
                11,
                "run.stop",
                json!({ "run_id": run_id, "expected_instance": instance2 }),
            )
            .await;
            (mismatch, still_running, matched)
        };

        tokio::select! {
            served = owner_serving => panic!("owner ended early: {served:?}"),
            served = forwarder_serving => panic!("forwarder ended early: {served:?}"),
            outcome = scenario => outcome,
        }
    });

    assert_eq!(
        (
            mismatch["error"]["data"]["code"].clone(),
            mismatch["error"]["data"]["reason"].clone(),
            still_running["result"]["lifecycle"].clone(),
            matched["result"]["lifecycle"].clone(),
        ),
        (
            json!("run_conflict"),
            json!("run_replaced"),
            json!("running"),
            json!("stopped"),
        ),
        "mismatch={mismatch}, progress={still_running}, matched={matched}"
    );
}

/// Valid resume increments `epoch` while keeping `run_instance` unchanged, so
/// stopping with the original `expected_instance` succeeds (#4833 AC3).
#[test]
fn stop_with_expected_instance_survives_valid_resume_across_epoch_change() {
    let env = TestEnv::new();
    let run_id = "resume-continuity";
    let (epoch1, epoch2, instance1, instance2, stopped) =
        attached_on(&engine(Product::Collie), &env, |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            assert!(
                call(&mut client, 1, "run.start", json!({ "run_id": run_id }))
                    .await
                    .get("result")
                    .is_some()
            );
            let p1 = call(&mut client, 2, "run.progress", json!({ "run_id": run_id })).await;
            let epoch1 = p1["result"]["epoch"].as_u64().unwrap();
            let instance1 = p1["result"]["run_instance"].as_str().unwrap().to_owned();

            // Pause then resume the Run (epoch advances 1 -> 2, run_instance unchanged).
            assert!(
                call(&mut client, 3, "run.pause", json!({ "run_id": run_id }))
                    .await
                    .get("result")
                    .is_some()
            );
            assert!(
                call(&mut client, 4, "run.start", json!({ "run_id": run_id }))
                    .await
                    .get("result")
                    .is_some()
            );
            let p2 = call(&mut client, 5, "run.progress", json!({ "run_id": run_id })).await;
            let epoch2 = p2["result"]["epoch"].as_u64().unwrap();
            let instance2 = p2["result"]["run_instance"].as_str().unwrap().to_owned();

            let stopped = call(
                &mut client,
                6,
                "run.stop",
                json!({ "run_id": run_id, "expected_instance": instance1 }),
            )
            .await;
            (epoch1, epoch2, instance1, instance2, stopped)
        });

    assert_eq!(epoch1, 1);
    assert_eq!(epoch2, 2);
    assert_eq!(instance1, instance2);
    assert_eq!(
        stopped["result"]["lifecycle"],
        json!("stopped"),
        "{stopped}"
    );
}

/// A `run.stop` whose timeout expires after the owner accepted the stop still
/// finishes stopping the Run, which a subsequent `run.report` observes (#4833 AC3).
#[test]
fn stop_timeout_after_receipt_still_completes_stop_at_owner() {
    let env = TestEnv::new();
    let run_id = "timeout-after-receipt";
    let release = Arc::new(tokio::sync::Notify::new());
    let received_stop = Arc::new(tokio::sync::Notify::new());
    let release_driver = Arc::clone(&release);
    let notify_stop = Arc::clone(&received_stop);

    let contribution = Contribution::new("test-delayed-stop").with_handler(Handler::new(
        &DRIVE,
        move |params: Value, context: CallContext| {
            let release_driver = Arc::clone(&release_driver);
            let notify_stop = Arc::clone(&notify_stop);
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
                        notify_stop.notify_one();
                        release_driver.notified().await;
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
    ));

    let (timed_out, report) = attached_on(
        &engine_with(Product::Collie, Some(contribution)),
        &env,
        |mut client| async move {
            client.send(&[hello("collie", "0.1")]).await;
            client.next().await;

            assert!(
                call(
                    &mut client,
                    1,
                    "test.drive_forwarded",
                    json!({ "run_id": run_id })
                )
                .await
                .get("result")
                .is_some()
            );
            let timed_out = call(
                &mut client,
                2,
                "run.stop",
                json!({ "run_id": run_id, "timeout": 1 }),
            )
            .await;
            // Owner already received the stop; once its safe point completes, report shows Stopped.
            received_stop.notified().await;
            release.notify_one();
            let report = call(&mut client, 3, "run.report", json!({ "run_id": run_id })).await;
            (timed_out, report)
        },
    );

    assert_eq!(
        (
            timed_out["error"]["data"]["code"].clone(),
            report["result"]["lifecycle"].clone(),
        ),
        (json!(DEADLINE_EXCEEDED.name), json!("stopped")),
        "timed_out={timed_out}, report={report}"
    );
}
