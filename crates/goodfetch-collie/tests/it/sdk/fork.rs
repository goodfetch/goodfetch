//! The `connection-used-after-fork` client conformance case (ADR 0078;
//! issue 3062): a Connection belongs to the process that opened it. A child
//! created by `fork` inherits a copy of its parent's Connection and of the
//! Run under it, whose engine and tasks stay the parent's: each use in the
//! child fails with `connection_forked` at once, before it sends anything,
//! telling it to connect in the child, and a Connection the child opens
//! works. Linked, the child's async uses fail; attached, the client crate's
//! Connection to the Scripted engine, playing the Attached engine, fails
//! the child's blocking uses, and the Scripted engine's record shows the
//! child sent it nothing. Python's `test_forks_and_interrupts.py` is its
//! twin. Windows has no `fork`, so the case runs on Unix alone
//! (`platforms = ["unix"]`).

use goodfetch_collie::{Collie, Error, RunId, Tags};
use goodfetch_collie_client::transport::{AttachedEngine, Endpoint, Network};
use goodfetch_collie_client::{ClientConnection, ConnectionRuntime, blocking};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_test_support::{
    ATTACHED_RECORD, ForkErrorFields, TestEnv, case_logs, fork_outcome_json,
    forked_error_json as forked, in_a_forked_child, poll_at_once as at_once, real_time_runtime,
};
use serde_json::{Value, json};

use super::options;
use super::scripted::{attached_hello, client_methods, install_script};

/// The Run the parent starts before it forks.
const NIGHTLY: &str = "nightly";

/// The case, linked: in the child, starting a Run, finishing and closing
/// the parent's Run, a raw call and closing the parent's Connection each
/// fail with `connection_forked` at once, while a Connection the child
/// opens to its own linked engine starts and finishes a Run; the parent's
/// Run and Connection still work after.
/// Covers: `story:11-23`
#[test]
fn a_connection_used_after_fork_fails_in_the_child_which_connects_on_its_own_linked() {
    let _case = ClientCaseRun::start(
        case_logs().as_deref(),
        "connection-used-after-fork",
        RustMode::Linked,
    )
    .unwrap();
    let (env, child_env) = (TestEnv::new(), TestEnv::new());
    let nightly = RunId::parse(NIGHTLY).unwrap();
    let (collie, run) = real_time_runtime().block_on(async {
        let collie = Collie::connect(options(&env)).await.unwrap();
        let run = collie.start().run_id(&nightly).await.unwrap();
        (collie, run)
    });

    let reported = in_a_forked_child(&env.folder().join("child.json"), || {
        let uses = [
            failure(at_once(collie.start()).map(drop)),
            failure(at_once(run.finish()).map(drop)),
            failure(at_once(collie.call("config.explain")).map(drop)),
            failure(at_once(run.close())),
            failure(at_once(collie.close())),
        ];
        let own =
            goodfetch_collie::blocking::Collie::connect(options(&child_env)).and_then(|own| {
                let report = own.start().send()?.finish().send()?;
                own.close()?;
                Ok(report.lifecycle)
            });
        json!({ "uses": uses, "own": format!("{own:?}") })
    });

    let parent = real_time_runtime().block_on(async {
        let report = run.finish().await.map(|report| report.lifecycle);
        (report, collie.close().await)
    });
    assert_eq!(
        reported,
        json!({
            "uses": [
                forked(Some("run.start")),
                forked(Some("run.finish")),
                forked(Some("config.explain")),
                forked(Some("run.abort")),
                forked(None),
            ],
            "own": "Ok(Finished)",
        })
    );
    assert!(
        matches!(parent, (Ok(Lifecycle::Finished), Ok(()))),
        "{parent:?}"
    );
}

/// The case, attached: in the child, starting a Run, finishing and closing
/// the parent's Run, a raw call and closing the parent's Connection, each
/// through `blocking`, fail with `connection_forked`, naming each call's
/// operation as async calls do, and send the Scripted engine nothing,
/// while the child's own Connection to a Scripted engine of its own starts
/// and finishes a Run; the parent's close of its Run still reaches its
/// engine.
/// Covers: `story:11-23`, `error:connection_forked`
#[test]
fn a_connection_used_after_fork_fails_in_the_child_which_connects_on_its_own_attached() {
    let (env, child_env) = (TestEnv::new(), TestEnv::new());
    let engine = scripted_engine(&env, "run/closed-while-running.json");
    let child_engine = scripted_engine(&child_env, "run/started-and-finished.json");
    let nightly = RunId::parse(NIGHTLY).unwrap();
    let connection = blocking::ClientConnection::from(open(&engine));
    let run = connection
        .start()
        .run_id(&nightly)
        .tags(Tags::parse(["shop"]).unwrap())
        .send()
        .unwrap();

    let reported = in_a_forked_child(&env.folder().join("child.json"), || {
        let uses = [
            failure(connection.start().send().map(drop)),
            failure(run.finish().send().map(drop)),
            failure(connection.raw_call("config.explain").send().map(drop)),
            failure(run.close()),
            failure(connection.close()),
        ];
        let (lifecycle, closed) = own_connection_in_child(&child_engine);
        json!({ "uses": uses, "own": format!("{lifecycle:?} {closed:?}") })
    });

    let closed = (run.close(), connection.close());
    assert_eq!(
        reported,
        json!({
            "uses": [
                forked(Some("run.start")),
                forked(Some("run.finish")),
                forked(Some("config.explain")),
                forked(Some("run.abort")),
                forked(None),
            ],
            "own": "Ok(Finished) Ok(())",
        })
    );
    assert!(matches!(closed, (Ok(()), Ok(()))), "{closed:?}");
    assert_eq!(
        client_methods(&env.home().join(ATTACHED_RECORD)),
        ["hello", "run.start", "run.abort"]
    );
    assert_eq!(
        client_methods(&child_env.home().join(ATTACHED_RECORD)),
        ["hello", "run.start", "run.finish"]
    );
}

/// The forked child's own blocking Connection to the Attached engine
/// `engine`, opened in the child on a runtime it owns: starts and finishes
/// a Run, then closes. Returns the Run's lifecycle and the close's outcome.
#[cfg(not(target_os = "macos"))]
fn own_connection_in_child(engine: &Endpoint) -> (Result<Lifecycle, Error>, Result<(), Error>) {
    let own = blocking::ClientConnection::from(open(engine));
    let lifecycle = own
        .start()
        .send()
        .and_then(|run| run.finish().send())
        .map(|report| report.lifecycle);
    (lifecycle, own.close())
}

/// The forked child's own Connection to the Attached engine `engine`,
/// async on a single-thread runtime: starts and finishes a Run, then
/// closes. On macOS, a multi-thread runtime created after `fork()` in a
/// multi-threaded parent trapped with `SIGTRAP` in the release run, so the
/// blocking open of the other platforms, whose Connection owns a
/// multi-thread runtime, is not proven there.
#[cfg(target_os = "macos")]
fn own_connection_in_child(engine: &Endpoint) -> (Result<Lifecycle, Error>, Result<(), Error>) {
    let runtime = real_time_runtime();
    runtime.block_on(async {
        let (own, _said) = ClientConnection::open(
            ConnectionRuntime::driven(runtime.handle().clone()),
            &Network::Os,
            engine,
            attached_hello(),
        )
        .await
        .unwrap();
        let lifecycle = match own.start().await {
            Ok(run) => run.finish().await.map(|report| report.lifecycle),
            Err(error) => Err(error),
        };
        (lifecycle, own.close().await)
    })
}

/// How `used` ended, as the child reports it.
fn failure(used: Result<(), Error>) -> Value {
    fork_outcome_json(used, |error| ForkErrorFields {
        code: error.code().as_str().to_owned(),
        group: format!("{:?}", error.group()),
        retryable: error.retryable(),
        operation: error.operation(),
        fix: error.fix(),
    })
}

/// The client crate's Connection to the Attached engine `engine`, on a
/// runtime it owns, so it works between the test's blocking calls.
fn open(engine: &Endpoint) -> ClientConnection {
    let one = std::num::NonZeroUsize::MIN;
    let owned = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    real_time_runtime().block_on(async {
        let (connection, _said) = ClientConnection::open(
            ConnectionRuntime::owned(owned),
            &Network::Os,
            engine,
            attached_hello(),
        )
        .await
        .unwrap();
        connection
    })
}

/// The Scripted engine as the Attached engine of `env`'s home, playing
/// `script` with this crate's `hello`.
fn scripted_engine(env: &TestEnv, script: &str) -> Endpoint {
    Endpoint::Attached(AttachedEngine {
        executable: install_script(env, script),
        environment: env.env_os(),
    })
}
