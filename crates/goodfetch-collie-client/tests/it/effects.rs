//! Declared Effects (`run.effect`, ADRs 0106 and 0112; issue 1287): the
//! `effects-declared-and-journalled` client conformance case played against
//! the Scripted engine as a Daemon.

use goodfetch_collie_client::testing::FakeError;
use goodfetch_collie_client::transport::{Endpoint, Network};
use goodfetch_collie_client::{
    BoxError, ClientConnection, ConnectionRuntime, Effect, EffectResult, Error, ErrorCode, Run,
};
use goodfetch_conformance::{ClientCaseRun, RustMode};
use goodfetch_protocol::catalog::ErrorGroup;
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::run::{RunId, UncertainEffect};
use goodfetch_test_support::{TestEnv, case_logs, real_time_runtime};
use serde::{Deserialize, Serialize};

use crate::scripted_daemon::{daemon_hello, scripted_daemon};
use crate::start::{code_group_retryable, failure};

const RUN_ID: &str = "01ke6p4ym0j8x3v5wq2rtbn7hc";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OrderOutput {
    order_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct NotifyOutput {
    sent: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BigOutput {
    data: String,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct BodyError(&'static str);

struct Played {
    first_result: EffectResult<OrderOutput>,
    first_effect: Effect,
    journal_result: EffectResult<OrderOutput>,
    journal_runs: usize,
    uncertain_from_close: Error,
    uncertain_on_next_open: Error,
    reconciled_result: EffectResult<OrderOutput>,
    reconciled_runs: usize,
    repeatable_first_err: BoxError,
    repeatable_second_result: EffectResult<NotifyOutput>,
    repeatable_keys: Vec<String>,
    key_invalid_err: Error,
    key_reused_err: Error,
    output_invalid_err: Error,
    cancelled_err: Error,
}

async fn play_errors_and_cancel(run: &Run) -> (Error, Error, Error, Error) {
    let key_invalid_err = failure(
        run.effect("a".repeat(256), |_effect: Effect| async {
            Ok::<OrderOutput, Error>(OrderOutput {
                order_id: "x".to_owned(),
            })
        })
        .await,
    );
    let key_reused_err = failure(
        run.effect("dup-1", |_effect: Effect| async {
            Ok::<OrderOutput, Error>(OrderOutput {
                order_id: "x".to_owned(),
            })
        })
        .await,
    );
    let output_invalid_err = failure(
        run.effect("big-1", |_effect: Effect| async {
            Ok::<BigOutput, Error>(BigOutput {
                data: "too-large".to_owned(),
            })
        })
        .await,
    );
    let cancelled_err = failure(
        run.effect("cancel-1", |_effect: Effect| async {
            Err::<OrderOutput, Error>(Error::fake(
                ErrorCode::CALL_CANCELLED,
                "cancelled by caller",
            ))
        })
        .await,
    );
    (
        key_invalid_err,
        key_reused_err,
        output_invalid_err,
        cancelled_err,
    )
}

async fn play(endpoint: DaemonEndpoint) -> Played {
    let run_id = RunId::parse(RUN_ID).unwrap();
    let (connection, _said) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::Os,
        &Endpoint::Daemon(endpoint),
        daemon_hello(),
    )
    .await
    .unwrap();
    let run = connection.start().run_id(&run_id).await.unwrap();

    let mut captured_first = None;
    let first_slot = &mut captured_first;
    let first_result: EffectResult<OrderOutput> = run
        .effect("order-1", |effect: Effect| async move {
            *first_slot = Some(effect);
            Ok::<_, Error>(OrderOutput {
                order_id: "ord-42".to_owned(),
            })
        })
        .await
        .unwrap();

    let mut journal_runs = 0_usize;
    let journal_result: EffectResult<OrderOutput> = run
        .effect("order-1", |_effect: Effect| async {
            journal_runs += 1;
            Ok::<_, Error>(OrderOutput {
                order_id: "should-not-run".to_owned(),
            })
        })
        .await
        .unwrap();

    let uncertain_from_close = run
        .effect("charge-1", |_effect: Effect| async {
            Err::<OrderOutput, BoxError>(Box::new(BodyError("gateway timeout")))
        })
        .await
        .unwrap_err();
    let uncertain_from_close: Error = *uncertain_from_close.downcast::<Error>().unwrap();

    let uncertain_on_next_open = failure(
        run.effect("charge-1", |_effect: Effect| async {
            Ok::<OrderOutput, Error>(OrderOutput {
                order_id: "never".to_owned(),
            })
        })
        .await,
    );

    let mut reconciled_runs = 0_usize;
    let reconciled_result: EffectResult<OrderOutput> = run
        .effect("charge-1", |_effect: Effect| async {
            reconciled_runs += 1;
            Ok::<_, Error>(OrderOutput {
                order_id: "never".to_owned(),
            })
        })
        .await
        .unwrap();

    let mut repeatable_keys = Vec::new();
    let rep_keys_1 = &mut repeatable_keys;
    let repeatable_first_err = run
        .effect("notify-1", |effect: Effect| async move {
            rep_keys_1.push(effect.idempotency_key().to_owned());
            Err::<NotifyOutput, BoxError>(Box::new(BodyError("temporary network blip")))
        })
        .repeatable()
        .await
        .unwrap_err();

    let rep_keys_2 = &mut repeatable_keys;
    let repeatable_second_result: EffectResult<NotifyOutput> = run
        .effect("notify-1", |effect: Effect| async move {
            rep_keys_2.push(effect.idempotency_key().to_owned());
            Ok::<_, Error>(NotifyOutput { sent: true })
        })
        .repeatable()
        .await
        .unwrap();

    let (key_invalid_err, key_reused_err, output_invalid_err, cancelled_err) =
        play_errors_and_cancel(&run).await;

    let _ = run.finish().await.unwrap();
    connection.close().await.unwrap();

    Played {
        first_result,
        first_effect: captured_first.unwrap(),
        journal_result,
        journal_runs,
        uncertain_from_close,
        uncertain_on_next_open,
        reconciled_result,
        reconciled_runs,
        repeatable_first_err,
        repeatable_second_result,
        repeatable_keys,
        key_invalid_err,
        key_reused_err,
        output_invalid_err,
        cancelled_err,
    }
}

fn verify(case: &mut ClientCaseRun, played: &Played, exit: std::process::ExitStatus) {
    case.check(
        "first declaration runs body once with key and idempotency_key; restart returns journal without running body",
        || {
            assert_eq!(played.first_effect.key(), "order-1");
            assert_eq!(played.first_effect.idempotency_key(), "idem-order-1");
            assert!(matches!(played.first_result, EffectResult::Performed { .. }));
            assert_eq!(played.first_result.output(), Some(&OrderOutput { order_id: "ord-42".to_owned() }));
            assert_eq!(played.journal_runs, 0);
            assert!(matches!(played.journal_result, EffectResult::Journal { .. }));
            assert_eq!(played.journal_result.output(), Some(&OrderOutput { order_id: "ord-42".to_owned() }));
        },
    );
    case.check(
        "body that failed after send raises non-retryable effect_uncertain until reconciled",
        || {
            assert_eq!(
                code_group_retryable(&played.uncertain_from_close),
                (ErrorCode::EFFECT_UNCERTAIN, ErrorGroup::Page, false)
            );
            let details = played
                .uncertain_from_close
                .details::<UncertainEffect>()
                .expect("UncertainEffect details");
            assert_eq!(details.key.as_deref(), Some("charge-1"));
            assert!(details.request.is_none());
            assert_eq!(
                code_group_retryable(&played.uncertain_on_next_open),
                (ErrorCode::EFFECT_UNCERTAIN, ErrorGroup::Page, false)
            );
            assert_eq!(played.reconciled_runs, 0);
            assert!(matches!(
                played.reconciled_result,
                EffectResult::Reconciled {
                    ref reconciled_by,
                    ..
                } if reconciled_by == "alice"
            ));
            assert!(played.reconciled_result.output().is_none());
        },
    );
    case.check(
        "repeatable propagates original error and re-runs with the same idempotency_key",
        || {
            assert_eq!(
                played.repeatable_first_err.to_string(),
                "temporary network blip"
            );
            assert_eq!(
                played.repeatable_keys,
                vec!["idem-notify-1".to_owned(), "idem-notify-1".to_owned()]
            );
            assert!(matches!(
                played.repeatable_second_result,
                EffectResult::Performed { .. }
            ));
        },
    );
    case.check(
        "key over 255 chars, reused key, and oversized output raise named ProgramError codes",
        || {
            assert_eq!(
                code_group_retryable(&played.key_invalid_err),
                (ErrorCode::EFFECT_KEY_INVALID, ErrorGroup::Program, false)
            );
            assert_eq!(
                code_group_retryable(&played.key_reused_err),
                (ErrorCode::EFFECT_KEY_REUSED, ErrorGroup::Program, false)
            );
            assert_eq!(
                code_group_retryable(&played.output_invalid_err),
                (ErrorCode::EFFECT_OUTPUT_INVALID, ErrorGroup::Program, false)
            );
        },
    );
    case.check(
        "cancelled body sends cut_short and propagates original error unchanged",
        || {
            assert_eq!(
                code_group_retryable(&played.cancelled_err),
                (ErrorCode::CALL_CANCELLED, ErrorGroup::Unavailable, false)
            );
        },
    );
    case.check(
        "scripted engine saw the exact expected effect.open and effect.close sequence",
        || {
            assert!(
                exit.success(),
                "scripted engine exited with {exit} (script mismatch)"
            );
        },
    );
}

/// The `effects-declared-and-journalled` client conformance case, played
/// against the Scripted engine as a Daemon (ADRs 0106 and 0112).
/// Covers: story:11-134, story:11-135, story:11-136, story:11-137, operation:effect.open, operation:effect.close, error:effect_key_invalid, error:effect_key_reused, error:effect_output_invalid, error:effect_uncertain
#[expect(
    clippy::doc_markdown,
    reason = "Covers: lists bare Feature IDs as xtask features check expects"
)]
#[test]
fn effects_declared_and_journalled_over_daemon() {
    let mut case = ClientCaseRun::start(
        case_logs().as_deref(),
        "effects-declared-and-journalled",
        RustMode::Daemon,
    )
    .unwrap();
    let env = TestEnv::new();
    let (process, endpoint) = scripted_daemon(&env, "run/effects.json");
    let played = real_time_runtime().block_on(play(endpoint));
    let exit = process.child().wait().unwrap();
    verify(&mut case, &played, exit);
}

/// A panic unwinding out of a `blocking::Run::effect` body arms `CutShortGuard`
/// and sends `effect.close` with `ended: "cut_short"` so the Effect entry is
/// never left stuck open when the unwind is caught (ADRs 0081 and 0106).
#[test]
fn blocking_effect_unwind_sends_cut_short() {
    use std::num::NonZeroUsize;

    use tokio::io::AsyncWriteExt as _;
    use tokio_util::task::TaskTracker;

    let (network, mut lines, mut writer) = crate::connection::scripted();
    let one = NonZeroUsize::MIN;
    let server_rt = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let conn_rt = goodfetch_runtime::named(goodfetch_runtime::Threads {
        workers: Some(one),
        blocking: one,
    })
    .unwrap();
    let tasks = TaskTracker::new();
    let server = tasks.spawn_on(
        async move {
            let hello_line = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&crate::connection::reply(
                    &hello_line,
                    &serde_json::json!({
                        "protocol_version": "0.1",
                        "product": "collie",
                        "product_version": "0.0.0",
                        "engine_instance": "01J0000000000000000000000",
                    }),
                ))
                .await
                .unwrap();
            let start_line = lines.next_line().await.unwrap().unwrap();
            writer
                .write_all(&crate::connection::reply(
                    &start_line,
                    &serde_json::json!({
                        "run_id": RUN_ID,
                        "started_as": "new",
                        "lifecycle": "running",
                        "needs": "collie",
                    }),
                ))
                .await
                .unwrap();
            let open_line = lines.next_line().await.unwrap().unwrap();
            let open_msg: serde_json::Value = serde_json::from_str(&open_line).unwrap();
            assert_eq!(open_msg["method"], "effect.open");
            writer
                .write_all(&crate::connection::reply(
                    &open_line,
                    &serde_json::json!({
                        "answer": "perform",
                        "entry": "entry-panic-1",
                        "idempotency_key": "idem-panic-1",
                    }),
                ))
                .await
                .unwrap();
            let close_line = lines.next_line().await.unwrap().unwrap();
            serde_json::from_str::<serde_json::Value>(&close_line).unwrap()
        },
        server_rt.handle(),
    );

    let (conn, _said) = server_rt
        .block_on(ClientConnection::open(
            ConnectionRuntime::owned(conn_rt),
            &network,
            &Endpoint::InMemory,
            crate::connection::hello(),
        ))
        .unwrap();
    let blocking = goodfetch_collie_client::blocking::ClientConnection::from(conn);
    let run = blocking.start().send().unwrap();
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _ = run
            .effect("panic-1", |_effect: Effect| -> Result<(), Error> {
                panic!("blocking body boom");
            })
            .send();
    }));
    assert!(panicked.is_err(), "expected blocking body panic to unwind");
    let close_msg = server_rt.block_on(server).unwrap();
    assert_eq!(close_msg["method"], "effect.close");
    assert_eq!(close_msg["params"]["entry"], "entry-panic-1");
    assert_eq!(close_msg["params"]["outcome"]["ended"], "cut_short");
    tasks.close();
    server_rt.block_on(tasks.wait());
}
