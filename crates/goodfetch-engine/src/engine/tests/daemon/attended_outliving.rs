//! Attended Session Runs outliving their owning SDK Connection on a Daemon
//! until `session.attended.unwatched_stop` elapses with nobody watching and
//! nobody holding control (ADRs 0078 and 0151; ticket #1964), driven through
//! the engine's public Daemon interface on the paused `Clock`.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::attended::SESSION_ATTENDED_UNWATCHED_STOP;
use goodfetch_protocol::run::RunId;
use goodfetch_test_support::TestEnv;
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::engine_with;
use super::super::run::{call, index_row, run_folder, run_row};
use super::{MINUTE, TOKEN, answers, cli_hello, daemon, hello_with, opened, sdk_hello, the_pick};
use crate::call_error::CallError;
use crate::checkpoint::CHECKPOINT_FILE;
use crate::composition::{CallContext, Contribution, Handler};
use crate::daemon::DaemonOptions;
use crate::runs::{AttendedSessionGuard, AttendedWatchGuard, ProgramHandlerGuard};
use crate::sync::Mutex;

const OPEN_ATTENDED: Operation = Operation {
    name: "test.open_attended",
    description: "Registers an open Attended Session on a live Run using its resolved `session.attended.unwatched_stop`.",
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

const SET_ATTENDED_STATE: Operation = Operation {
    name: "test.set_attended_state",
    description: "Updates held/live_view_watchers/automation_running on a test Attended Session.",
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

const WATCH_ATTENDED: Operation = Operation {
    name: "test.watch_attended",
    description: "Holds a Run-level watcher on an Attended Run until cancelled.",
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

const ARM_HANDLER: Operation = Operation {
    name: "test.arm_handler",
    description: "Arms a program handler (as `page.route` does) on a Run until cancelled.",
    class: OperationClass::Effect,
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

#[derive(Deserialize)]
struct OpenAttendedParams {
    run_id: String,
    session_id: String,
}

#[derive(Deserialize)]
struct SetStateParams {
    run_id: String,
    session_id: String,
    held: bool,
    watchers: usize,
}

#[derive(Deserialize)]
struct RunOnlyParams {
    run_id: String,
}

/// Test contribution exposing `RunParts.attended` operations for paused-Clock
/// Daemon tests without needing a browser binary.
fn attended_contribution() -> Contribution {
    let guards: Arc<Mutex<BTreeMap<String, AttendedSessionGuard>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let open_guards = Arc::clone(&guards);
    Contribution::new("test-attended")
        .with_handler(Handler::new(
            &OPEN_ATTENDED,
            move |params: OpenAttendedParams, context: CallContext| {
                let guards = Arc::clone(&open_guards);
                async move {
                    let run_id = RunId::parse(&params.run_id).unwrap();
                    let parts = context.runs().live(run_id).await.unwrap();
                    let unwatched_stop =
                        parts
                            .identity
                            .settings()
                            .map_or(Some(Duration::from_secs(3600)), |s| {
                                s.resolved()
                                    .get::<Option<Duration>>(&SESSION_ATTENDED_UNWATCHED_STOP)
                            });
                    let guard = parts
                        .attended
                        .register_session(SessionId(params.session_id.clone()), unwatched_stop);
                    guards.lock().insert(params.session_id, guard);
                    Ok::<Value, CallError>(json!({ "ok": true }))
                }
            },
        ))
        .with_handler(Handler::new(
            &SET_ATTENDED_STATE,
            |params: SetStateParams, context: CallContext| async move {
                let run_id = RunId::parse(&params.run_id).unwrap();
                let parts = context.runs().live(run_id).await.unwrap();
                parts.attended.update_session_turn(
                    &SessionId(params.session_id),
                    params.held,
                    params.watchers,
                    false,
                );
                Ok::<Value, CallError>(json!({ "ok": true }))
            },
        ))
        .with_handler(Handler::new(
            &WATCH_ATTENDED,
            |params: RunOnlyParams, context: CallContext| async move {
                let run_id = RunId::parse(&params.run_id).unwrap();
                let parts = context.runs().live(run_id).await.unwrap();
                let _watch: AttendedWatchGuard = parts.attended.watch();
                std::future::pending::<()>().await;
                Ok::<Value, CallError>(json!({ "ok": true }))
            },
        ))
        .with_handler(Handler::new(
            &ARM_HANDLER,
            |params: RunOnlyParams, context: CallContext| async move {
                let run_id = RunId::parse(&params.run_id).unwrap();
                let parts = context.runs().live(run_id).await.unwrap();
                let _handler: Option<ProgramHandlerGuard> = parts
                    .attended
                    .arm_program_handler(context.runs().connection_id());
                std::future::pending::<()>().await;
                Ok::<Value, CallError>(json!({ "ok": true }))
            },
        ))
}

/// On the paused Clock, an Attended Session Run outlives its dropped SDK
/// Connection, counts in `daemon.status` and keeps the Daemon off its idle
/// stop, and once `session.attended.unwatched_stop` elapses with nobody
/// watching and nobody holding control it checkpoints and stops `stopped`
/// (resumable), after which the Daemon stops idle.
///
/// Covers: `setting:session.attended.unwatched_stop`, `setting:session.attended.enabled`, `operation:daemon.status`, `operation:run.resume`
#[test]
fn attended_run_outlives_dropped_connection_and_stops_resumably_past_unwatched_stop() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(attended_contribution()));
    let opts = DaemonOptions {
        idle_timeout: 5 * MINUTE,
        ..the_pick()
    };

    let (end, (status_mid, resumed_as, after_idle)) =
        daemon(&engine, &env, opts, |dialer| async move {
            let mut sdk = opened(&dialer, sdk_hello()).await;
            let started = call(
                &mut sdk,
                1,
                "run.start",
                json!({
                    "run_id": "att-unwatched",
                    "settings": {
                        "session": {
                            "attended": {
                                "enabled": true,
                                "unwatched_stop": 20 * 60 * 1000
                            }
                        }
                    }
                }),
            )
            .await;
            assert!(started.get("result").is_some(), "{started}");
            let opened_s = call(
                &mut sdk,
                2,
                "test.open_attended",
                json!({ "run_id": "att-unwatched", "session_id": "att-unwatched:1" }),
            )
            .await;
            assert!(opened_s.get("result").is_some(), "{opened_s}");

            // Drop the owning SDK Connection.
            sdk.close().await;
            while sdk.next().await.is_some() {}

            // Advance past daemon.idle_timeout (5m) but under unwatched_stop (20m):
            // the Run and Daemon MUST both still be alive!
            tokio::time::sleep(12 * MINUTE).await;
            let mut checker = opened(&dialer, cli_hello()).await;
            let status_mid = call(&mut checker, 1, "daemon.status", json!({})).await;
            checker.close().await;
            while checker.next().await.is_some() {}

            // Advance past unwatched_stop (20m total from disconnect -> 10m more = 22m):
            // Run stops resumably with a Checkpoint, then wait 1m (still under 5m idle_timeout)
            // to inspect and prove `run.resume` works, then finish & let Daemon go idle.
            tokio::time::sleep(10 * MINUTE).await;
            let mut resumer = opened(&dialer, cli_hello()).await;
            let report = call(
                &mut resumer,
                1,
                "run.report",
                json!({ "run_id": "att-unwatched" }),
            )
            .await;
            assert_eq!(report["result"]["lifecycle"], json!("stopped"), "{report}");
            assert_eq!(
                report["result"]["stop_reason"]["kind"],
                json!("pause"),
                "{report}"
            );
            assert!(
                report["result"]["checkpoint"].is_object(),
                "checkpoint missing: {report}"
            );
            let resumed = call(
                &mut resumer,
                2,
                "run.resume",
                json!({ "run_id": "att-unwatched" }),
            )
            .await;
            assert!(
                resumed.get("result").is_some(),
                "run.resume failed: {resumed}"
            );
            let resumed_as = resumed["result"]["started_as"].clone();
            call(
                &mut resumer,
                3,
                "run.finish",
                json!({ "run_id": "att-unwatched" }),
            )
            .await;
            resumer.close().await;
            while resumer.next().await.is_some() {}

            // Now that the Run ended, Daemon stops idle past 5m.
            tokio::time::sleep(6 * MINUTE).await;
            let after_idle = answers(&dialer).await;
            (
                status_mid["result"]["live_runs"].clone(),
                resumed_as,
                after_idle,
            )
        });

    assert_eq!(status_mid, json!(1));
    assert_eq!(resumed_as, json!("resumed"));
    assert!(!after_idle);
    assert!(matches!(end, crate::daemon::DaemonEnd::Idle), "{end:?}");
    assert!(
        run_folder(&env, "att-unwatched")
            .join(CHECKPOINT_FILE)
            .exists(),
        "expected Checkpoint file on disk"
    );
}

/// Anyone watching (Live view watcher, `session.control` watcher, or
/// Run-scoped `events.subscribe`) or holding control keeps an outliving
/// Attended Run alive past `session.attended.unwatched_stop`; once watching
/// and control end, a fresh `unwatched_stop` elapses and stops it.
///
/// Covers: `setting:session.attended.unwatched_stop`
#[test]
fn watching_or_holding_control_keeps_outliving_attended_run_alive() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(attended_contribution()));

    let (_, (live_while_held, live_while_watched, live_while_events_sub, final_row)) = daemon(
        &engine,
        &env,
        the_pick(),
        |dialer| async move {
            let mut sdk = opened(&dialer, sdk_hello()).await;
            call(
                &mut sdk,
                1,
                "run.start",
                json!({
                    "run_id": "att-watched",
                    "settings": {
                        "session": {
                            "attended": {
                                "enabled": true,
                                "unwatched_stop": 5 * 60 * 1000
                            }
                        }
                    }
                }),
            )
            .await;
            call(
                &mut sdk,
                2,
                "test.open_attended",
                json!({ "run_id": "att-watched", "session_id": "att-watched:1" }),
            )
            .await;
            sdk.close().await;
            while sdk.next().await.is_some() {}

            // 1) Holding control keeps it alive well past unwatched_stop (5m).
            let mut ctrl = opened(&dialer, sdk_hello()).await;
            call(
                &mut ctrl,
                1,
                "test.set_attended_state",
                json!({ "run_id": "att-watched", "session_id": "att-watched:1", "held": true, "watchers": 0 }),
            )
            .await;
            tokio::time::sleep(15 * MINUTE).await;
            let live_while_held =
                call(&mut ctrl, 2, "daemon.status", json!({})).await["result"]["live_runs"].clone();

            // 2) Release control, keep a Live view watcher -> still alive past 5m.
            call(
                &mut ctrl,
                3,
                "test.set_attended_state",
                json!({ "run_id": "att-watched", "session_id": "att-watched:1", "held": false, "watchers": 1 }),
            )
            .await;
            tokio::time::sleep(15 * MINUTE).await;
            let live_while_watched =
                call(&mut ctrl, 4, "daemon.status", json!({})).await["result"]["live_runs"].clone();

            // 3) Live view watcher leaves, but Run-level watcher (`session.control(after)`-equivalent) stays open -> still alive past 5m.
            let mut watcher = opened(&dialer, sdk_hello()).await;
            watcher
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "test.watch_attended",
                    "params": { "run_id": "att-watched" }
                })])
                .await;
            let _ = call(&mut watcher, 2, "daemon.status", json!({})).await;
            call(
                &mut ctrl,
                5,
                "test.set_attended_state",
                json!({ "run_id": "att-watched", "session_id": "att-watched:1", "held": false, "watchers": 0 }),
            )
            .await;
            ctrl.close().await;
            while ctrl.next().await.is_some() {}
            tokio::time::sleep(15 * MINUTE).await;
            assert_eq!(
                call(&mut watcher, 3, "daemon.status", json!({})).await["result"]["live_runs"],
                json!(1)
            );

            // 4) Run-level watcher leaves, while Run-scoped `events.subscribe` stays open -> still alive past 5m.
            let mut sub = opened(&dialer, sdk_hello()).await;
            sub.send(&[json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "events.subscribe",
                "params": { "run_id": "att-watched" }
            })])
            .await;
            tokio::task::yield_now().await;
            watcher.close().await;
            while watcher.next().await.is_some() {}
            tokio::time::sleep(15 * MINUTE).await;
            let mut check2 = opened(&dialer, cli_hello()).await;
            let live_while_events_sub =
                call(&mut check2, 1, "daemon.status", json!({})).await["result"]["live_runs"]
                    .clone();

            // 5) Drop the subscriber -> unwatched_stop starts fresh: still alive at 4m, stopped past 5m.
            sub.close().await;
            while sub.next().await.is_some() {}
            tokio::time::sleep(4 * MINUTE).await;
            assert_eq!(
                call(&mut check2, 2, "daemon.status", json!({})).await["result"]["live_runs"],
                json!(1)
            );
            tokio::time::sleep(2 * MINUTE).await;
            let final_row = call(
                &mut check2,
                3,
                "run.report",
                json!({ "run_id": "att-watched" }),
            )
            .await;
            call(&mut check2, 4, "daemon.stop", json!({})).await;
            check2.close().await;
            (
                live_while_held,
                live_while_watched,
                live_while_events_sub,
                final_row,
            )
        },
    );

    assert_eq!(live_while_held, json!(1));
    assert_eq!(live_while_watched, json!(1));
    assert_eq!(live_while_events_sub, json!(1));
    assert_eq!(final_row["result"]["lifecycle"], json!("stopped"));
    assert_eq!(final_row["result"]["stop_reason"]["kind"], json!("pause"));
}

/// A `null` `session.attended.unwatched_stop` never stops an outliving
/// Attended Run, even after many hours with nobody watching and nobody holding
/// control.
///
/// Covers: `setting:session.attended.unwatched_stop`
#[test]
fn null_unwatched_stop_never_stops_outliving_attended_run() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(attended_contribution()));

    let (_, live_after_24h) = daemon(&engine, &env, the_pick(), |dialer| async move {
        let mut sdk = opened(&dialer, sdk_hello()).await;
        call(
            &mut sdk,
            1,
            "run.start",
            json!({
                "run_id": "att-null",
                "settings": {
                    "session": {
                        "attended": {
                            "enabled": true,
                            "unwatched_stop": null
                        }
                    }
                }
            }),
        )
        .await;
        call(
            &mut sdk,
            2,
            "test.open_attended",
            json!({ "run_id": "att-null", "session_id": "att-null:1" }),
        )
        .await;
        sdk.close().await;
        while sdk.next().await.is_some() {}

        tokio::time::sleep(24 * 60 * MINUTE).await;
        let mut checker = opened(&dialer, cli_hello()).await;
        let status = call(&mut checker, 1, "daemon.status", json!({})).await;
        call(
            &mut checker,
            2,
            "run.finish",
            json!({ "run_id": "att-null" }),
        )
        .await;
        call(&mut checker, 3, "daemon.stop", json!({})).await;
        checker.close().await;
        status["result"]["live_runs"].clone()
    });

    assert_eq!(live_after_24h, json!(1));
}

/// A Run with an active program handler (such as a route handler) or an
/// ADR 0104 SDK handler stops with its Connection as ADR 0078 says, even when
/// holding an Attended Session; and an unattended Run stops with its Connection
/// as before.
///
/// Covers: `setting:session.attended.unwatched_stop`
#[test]
fn attended_run_with_program_handler_and_unattended_run_stop_with_connection() {
    let env = TestEnv::new();
    let engine = engine_with(Product::Collie, Some(attended_contribution()));

    let (_, (live_after_handler_drop, live_after_unattended_drop, live_after_sdk_handler_drop)) =
        daemon(&engine, &env, the_pick(), |dialer| async move {
            // 1) Attended Run with armed program handler drops -> stops immediately.
            let mut c_handler = opened(&dialer, sdk_hello()).await;
            call(
                &mut c_handler,
                1,
                "run.start",
                json!({
                    "run_id": "att-handler",
                    "settings": { "session": { "attended": { "enabled": true } } }
                }),
            )
            .await;
            call(
                &mut c_handler,
                2,
                "test.open_attended",
                json!({ "run_id": "att-handler", "session_id": "att-handler:1" }),
            )
            .await;
            c_handler
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "test.arm_handler",
                    "params": { "run_id": "att-handler" }
                })])
                .await;
            // Ensure test.arm_handler is registered before closing the Connection.
            let _ = call(&mut c_handler, 4, "daemon.status", json!({})).await;
            c_handler.close().await;
            while c_handler.next().await.is_some() {}

            let mut checker = opened(&dialer, cli_hello()).await;
            let live_after_handler_drop =
                call(&mut checker, 1, "daemon.status", json!({})).await["result"]["live_runs"]
                    .clone();

            // 2) Plain unattended Run drops -> stops immediately as before.
            let mut c_plain = opened(&dialer, sdk_hello()).await;
            call(
                &mut c_plain,
                1,
                "run.start",
                json!({ "run_id": "plain-run" }),
            )
            .await;
            c_plain.close().await;
            while c_plain.next().await.is_some() {}
            let live_after_unattended_drop = call(&mut checker, 2, "daemon.status", json!({}))
                .await["result"]["live_runs"]
                .clone();

            // 3) Attended Run whose handler was explicitly cancelled before close DOES outlive.
            let mut c_unrouted = opened(&dialer, sdk_hello()).await;
            call(
                &mut c_unrouted,
                1,
                "run.start",
                json!({
                    "run_id": "att-unrouted",
                    "settings": { "session": { "attended": { "enabled": true } } }
                }),
            )
            .await;
            call(
                &mut c_unrouted,
                2,
                "test.open_attended",
                json!({ "run_id": "att-unrouted", "session_id": "att-unrouted:1" }),
            )
            .await;
            c_unrouted
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "test.arm_handler",
                    "params": { "run_id": "att-unrouted" }
                })])
                .await;
            let _ = call(&mut c_unrouted, 4, "daemon.status", json!({})).await;
            c_unrouted
                .send(&[json!({
                    "jsonrpc": "2.0",
                    "method": "$/cancel",
                    "params": { "id": 3 }
                })])
                .await;
            let cancelled = c_unrouted.next().await.unwrap();
            assert_eq!(cancelled["id"], json!(3), "{cancelled}");
            c_unrouted.close().await;
            while c_unrouted.next().await.is_some() {}
            assert_eq!(
                call(&mut checker, 30, "daemon.status", json!({})).await["result"]["live_runs"],
                json!(1)
            );
            call(
                &mut checker,
                31,
                "run.finish",
                json!({ "run_id": "att-unrouted" }),
            )
            .await;

            // 4) Attended Run whose Connection declared an ADR 0104 SDK handler stops immediately.
            let mut sdk_with_handlers = hello_with("collie", "0.1", "sdk_typescript", Some(TOKEN));
            sdk_with_handlers["params"]["handlers"] = json!({ "extract": ["custom"] });
            let mut c_sdk = opened(&dialer, sdk_with_handlers).await;
            call(
                &mut c_sdk,
                1,
                "run.start",
                json!({
                    "run_id": "att-sdk-handler",
                    "settings": { "session": { "attended": { "enabled": true } } }
                }),
            )
            .await;
            call(
                &mut c_sdk,
                2,
                "test.open_attended",
                json!({ "run_id": "att-sdk-handler", "session_id": "att-sdk-handler:1" }),
            )
            .await;
            c_sdk.close().await;
            while c_sdk.next().await.is_some() {}
            let live_after_sdk_handler_drop = call(&mut checker, 3, "daemon.status", json!({}))
                .await["result"]["live_runs"]
                .clone();

            call(&mut checker, 4, "daemon.stop", json!({})).await;
            checker.close().await;
            (
                live_after_handler_drop,
                live_after_unattended_drop,
                live_after_sdk_handler_drop,
            )
        });

    assert_eq!(live_after_handler_drop, json!(0));
    assert_eq!(live_after_unattended_drop, json!(0));
    assert_eq!(live_after_sdk_handler_drop, json!(0));
    assert_eq!(
        index_row(&env, "att-handler")["lifecycle"],
        json!("stopped")
    );
    assert_eq!(
        run_row(&run_folder(&env, "att-handler"))["stop_reason"]["kind"],
        json!("abort")
    );
    assert_eq!(index_row(&env, "plain-run")["lifecycle"], json!("stopped"));
    assert_eq!(
        index_row(&env, "att-sdk-handler")["lifecycle"],
        json!("stopped")
    );
}
