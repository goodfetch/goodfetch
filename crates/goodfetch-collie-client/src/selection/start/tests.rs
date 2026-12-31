use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::connection::HelloParams;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
use tokio::sync::{Barrier, Notify};

use super::super::SelectionCancel;
use super::super::plan::{RunSelection, SelectedRunKind, SelectedRunSpec, new_planned_run_id};
use super::{
    DispatchDecision, StartOutcome, StartRunOutcome, StartSelectionOptions, UnsentReason,
    dispatch_planned_starts,
};
use crate::connection::{ClientConnection, ConnectionRuntime};
use crate::logging::engine_log_level;
use crate::sync::Mutex;
use crate::transport::{Dial, Endpoint, Link, Network};

struct OnceDial(Mutex<Option<DuplexStream>>);

impl Dial for OnceDial {
    fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
        let stream = self.0.lock().take();
        Box::pin(async move {
            let stream = stream.ok_or_else(|| io::Error::other("dialed more than once"))?;
            let (reader, writer) = tokio::io::split(stream);
            Ok(Link::new(reader, writer))
        })
    }
}

async fn write_line(writer: &mut tokio::io::WriteHalf<DuplexStream>, reply: &Value) {
    let mut raw = serde_json::to_vec(reply).unwrap();
    raw.push(b'\n');
    let _ = writer.write_all(&raw).await;
    let _ = writer.flush().await;
}

fn hello_reply(id: &Value, max_calls_in_flight: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol_version": PROTOCOL_VERSION,
            "product": "collie",
            "product_version": "0.1.0",
            "engine_instance": "test-engine",
            "max_calls_in_flight": max_calls_in_flight,
        }
    })
}

fn run_started_reply(id: &Value, run_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "run_id": run_id,
            "lifecycle": "running",
            "started_as": "new",
            "needs": "collie",
        }
    })
}

async fn open_in_memory_connection(client_end: DuplexStream) -> ClientConnection {
    let dial = OnceDial(Mutex::new(Some(client_end)));
    let mut hello: HelloParams = serde_json::from_value(json!({
        "protocol_version": PROTOCOL_VERSION,
        "surface": "rust",
        "product_version": "0.1.0",
        "needs": "collie",
    }))
    .unwrap();
    hello.log_level = Some(engine_log_level());
    let (connection, _) = ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::in_memory(dial),
        &Endpoint::InMemory,
        hello,
    )
    .await
    .expect("connect over in-memory duplex");
    connection
}

#[expect(
    clippy::disallowed_methods,
    reason = "unit test spawns an in-memory JSON-RPC peer task"
)]
async fn assert_cancelled_unpolled_start_is_uncertain<F, Fut>(
    label: &str,
    message: &str,
    answer_start_immediately: bool,
    before_cancel: F,
) where
    F: FnOnce(ClientConnection, Arc<Notify>) -> Fut,
    Fut: Future<Output = ClientConnection>,
{
    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let start_arrived = Arc::new(Notify::new());
    let peer_arrived = Arc::clone(&start_arrived);
    let peer = tokio::spawn(async move {
        let (reader, mut writer) = tokio::io::split(server_end);
        let mut lines = BufReader::new(reader).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let method = msg["method"].as_str().unwrap_or("");
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "hello" => write_line(&mut writer, &hello_reply(&id, 4)).await,
                "run.start" => {
                    if answer_start_immediately {
                        let run_id = msg["params"]["run_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        write_line(&mut writer, &run_started_reply(&id, &run_id)).await;
                    } else {
                        peer_arrived.notify_one();
                    }
                }
                "engine.info" => {
                    write_line(
                        &mut writer,
                        &json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                    )
                    .await;
                }
                _ => {}
            }
        }
    });

    let connection = open_in_memory_connection(client_end).await;
    let mut selection = RunSelection::new();
    selection.add(SelectedRunSpec::run().label(label));
    let review = selection.review();
    let cancel = SelectionCancel::new();

    let mut start_fut = Box::pin(selection.start_on_client(
        &review,
        &connection,
        StartSelectionOptions::new().cancel(cancel.clone()),
    ));
    let mut noop_cx = Context::from_waker(Waker::noop());
    assert!(
        matches!(start_fut.as_mut().poll(&mut noop_cx), Poll::Pending),
        "first poll submits run.start and suspends"
    );

    let connection = before_cancel(connection.clone(), start_arrived).await;
    cancel.cancel();

    let outcomes = start_fut.await.expect("valid review");
    assert_eq!(outcomes.len(), 1);
    assert!(
        matches!(&outcomes[0], StartRunOutcome::Uncertain { position: 0, .. }),
        "{message}, got {:?}",
        outcomes[0]
    );

    drop(connection);
    peer.abort();
}

#[test]
fn cancel_after_dispatch_without_caller_poll_and_after_reply_yields_uncertain() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        // Case 1: cancel after RPC actor dispatches `run.start` onto the wire
        // without polling the caller future in between (reply held open).
        assert_cancelled_unpolled_start_is_uncertain(
            "unpolled-in-flight",
            "dispatched start cancelled without caller poll must be Uncertain",
            false,
            |connection, start_arrived| async move {
                start_arrived.notified().await;
                connection
            },
        )
        .await;

        // Case 2: engine already replied (and RPC actor removed Pending/Permit) before
        // biased `SelectionCancel::race` drops the unpolled caller future.
        assert_cancelled_unpolled_start_is_uncertain(
            "already-answered",
            "already-answered start dropped by biased cancel must be Uncertain",
            true,
            |connection, _| async move {
                connection
                    .call::<Value>("engine.info", &json!({}))
                    .await
                    .expect("sync barrier call succeeds");
                connection
            },
        )
        .await;
    });
}

#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "unit test spawns an in-memory JSON-RPC peer and cancellation trigger task"
)]
fn cancel_before_dispatch_on_semaphore_and_calls_in_flight_writes_zero_frames_and_yields_unsent() {
    goodfetch_test_support::real_time_runtime().block_on(async {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let run_starts_sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let second_arrived = Arc::new(Notify::new());

        let peer_sent = Arc::clone(&run_starts_sent);
        let peer_notify = Arc::clone(&second_arrived);
        let peer = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server_end);
            let mut lines = BufReader::new(reader).lines();
            let mut start_count = 0usize;
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match method {
                    "hello" => write_line(&mut writer, &hello_reply(&id, 1)).await,
                    "run.start" => {
                        let run_id = msg["params"]["run_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        peer_sent.lock().push(run_id.clone());
                        start_count += 1;
                        if start_count == 1 {
                            write_line(&mut writer, &run_started_reply(&id, &run_id)).await;
                        } else {
                            // Hold the single max_calls_in_flight=1 slot open.
                            peer_notify.notify_one();
                        }
                    }
                    _ => {}
                }
            }
        });

        let connection = open_in_memory_connection(client_end).await;

        let mut selection = RunSelection::new();
        for _ in 0..4 {
            selection.add(SelectedRunSpec::run());
        }
        let review = selection.review();
        let cancel = SelectionCancel::new();
        let third_authorized = Arc::new(Notify::new());
        let auth_count = Arc::new(Mutex::new(0usize));

        let cancel_trigger = cancel.clone();
        let wait_second = Arc::clone(&second_arrived);
        let wait_third = Arc::clone(&third_authorized);
        let trigger = tokio::spawn(async move {
            // Wait deterministically until entry 2 is in-flight on the wire and entry 3
            // has acquired the freed semaphore slot (submitting synchronously into the
            // max_calls_in_flight=1 queue while entry 4 waits on max_concurrency=2).
            tokio::join!(wait_second.notified(), wait_third.notified());
            cancel_trigger.cancel();
        });

        let auth_notify = Arc::clone(&third_authorized);
        let outcomes = selection
            .start_on_client(
                &review,
                &connection,
                StartSelectionOptions::new()
                    .max_concurrency(2)
                    .cancel(cancel)
                    .authorize(move |_| {
                        let mut count = auth_count.lock();
                        *count += 1;
                        if *count == 3 {
                            auth_notify.notify_one();
                        }
                        DispatchDecision::allow()
                    }),
            )
            .await
            .expect("valid review");
        trigger.await.unwrap();

        assert_eq!(outcomes.len(), 4);
        let started = outcomes
            .iter()
            .filter(|o| matches!(o, StartRunOutcome::Started { .. }))
            .count();
        let uncertain = outcomes
            .iter()
            .filter(|o| matches!(o, StartRunOutcome::Uncertain { .. }))
            .count();
        let unsent_cancelled = outcomes
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    StartRunOutcome::Unsent {
                        reason: UnsentReason::Cancelled,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            (started, uncertain, unsent_cancelled),
            (1, 1, 2),
            "expected 1 started, 1 uncertain in-flight, 2 unsent cancelled; got {outcomes:?}"
        );
        assert_eq!(run_starts_sent.lock().len(), 2);

        drop(connection);
        peer.abort();
    });
}

#[test]
fn dispatch_planned_starts_clamps_usize_max_concurrency_without_panicking() {
    let mut selection = RunSelection::new();
    selection.add(SelectedRunSpec::run().label("first"));
    selection.add(SelectedRunSpec::run().label("second"));
    let review = selection.review();

    let barrier = Arc::new(Barrier::new(2));
    let outcomes = goodfetch_test_support::real_time_runtime().block_on(async {
        tokio::time::timeout(
            Duration::from_secs(2),
            dispatch_planned_starts(
                review.planned(),
                usize::MAX,
                None,
                |_| DispatchDecision::allow(),
                |entry, dispatched| {
                    dispatched.mark_dispatched();
                    let run_id = entry.run_id.clone();
                    let barrier = Arc::clone(&barrier);
                    async move {
                        barrier.wait().await;
                        Ok(run_id)
                    }
                },
            ),
        )
        .await
        .expect("usize::MAX concurrency must dispatch both entries concurrently within 2s")
    });

    assert_eq!(outcomes.len(), 2);
    assert!(matches!(
        &outcomes[0],
        StartOutcome::Started { position: 0, run_id, run }
        if run_id == &review.planned()[0].run_id && run == run_id
    ));
    assert!(matches!(
        &outcomes[1],
        StartOutcome::Started { position: 1, run_id, run }
        if run_id == &review.planned()[1].run_id && run == run_id
    ));

    let mut single = RunSelection::new();
    single.add(SelectedRunSpec::run().label("only"));
    let single_review = single.review();
    let single_outcomes =
        goodfetch_test_support::real_time_runtime().block_on(dispatch_planned_starts(
            single_review.planned(),
            usize::MAX,
            None,
            |_| DispatchDecision::allow(),
            |entry, dispatched| {
                dispatched.mark_dispatched();
                let run_id = entry.run_id.clone();
                async move { Ok(run_id) }
            },
        ));
    assert_eq!(single_outcomes.len(), 1);
    assert!(matches!(
        &single_outcomes[0],
        StartOutcome::Started { position: 0, run_id, run }
        if run_id == &single_review.planned()[0].run_id && run == run_id
    ));
}

#[test]
fn planned_run_ids_are_distinct_26_char_lowercase_crockford_ulids() {
    let mut seen = HashSet::new();
    for _ in 0..128 {
        let id = new_planned_run_id();
        let raw = id.as_str();
        assert_eq!(raw.len(), 26);
        assert!(
            raw.bytes()
                .all(|byte| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&byte)),
            "unexpected character in ULID `{raw}`"
        );
        assert!(seen.insert(id));
    }
}

#[test]
fn selection_mutations_bump_revision_and_invalidate_stale_reviews() {
    let mut selection = RunSelection::new();
    let p0 = selection.add(
        SelectedRunSpec::run()
            .label("account-a")
            .session_name("sess-a")
            .credential("account", "a")
            .approve_effect("submit-order"),
    );
    let p1 = selection.add(
        SelectedRunSpec::recipe("checkout")
            .detached(true)
            .label("account-b")
            .session_name("sess-b")
            .credential("account", "b")
            .approve_effect("submit-order"),
    );
    let p2 = selection.add(SelectedRunSpec::run().label("account-c"));
    selection.deselect(p2).unwrap();

    let review = selection.review();
    assert_eq!(review.len(), 2);
    assert_eq!(review.planned()[0].position, p0);
    assert_eq!(review.planned()[1].position, p1);
    assert_ne!(review.planned()[0].run_id, review.planned()[1].run_id);
    assert_eq!(
        review.planned()[0].spec.session_name.as_deref(),
        Some("sess-a")
    );
    assert_eq!(
        review.planned()[1].spec.session_name.as_deref(),
        Some("sess-b")
    );
    assert_eq!(
        review.planned()[1].spec.kind,
        SelectedRunKind::Recipe {
            recipe: "checkout".to_owned(),
            detached: true,
        }
    );
    assert!(selection.verify_review(&review).is_ok());

    selection
        .set_effect_approvals(p0, ["submit-order", "send-receipt"])
        .unwrap();
    let err = selection.verify_review(&review).unwrap_err();
    assert_eq!(err.code().as_str(), "invalid_params");

    let refreshed = selection.review();
    assert!(selection.verify_review(&refreshed).is_ok());
    assert_ne!(refreshed.revision(), review.revision());

    selection
        .set_credentials(
            p0,
            BTreeMap::from([("account".to_owned(), "a-rotated".to_owned())]),
        )
        .unwrap();
    let after_creds = selection.review();
    assert_eq!(
        after_creds.planned()[0]
            .spec
            .credentials
            .get("account")
            .map(String::as_str),
        Some("a-rotated")
    );
    assert_eq!(
        after_creds.planned()[1]
            .spec
            .credentials
            .get("account")
            .map(String::as_str),
        Some("b")
    );
    assert_eq!(
        DispatchDecision::effect_approval_revoked("submit-order", "revoked"),
        DispatchDecision::Deny(UnsentReason::EffectApprovalRevoked {
            effect: "submit-order".to_owned(),
            reason: "revoked".to_owned(),
        })
    );
}

#[test]
fn classify_start_error_uses_local_validation_origin_marker_and_preserves_across_transforms() {
    use goodfetch_protocol::catalog::SettingScope;
    use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
    use goodfetch_protocol::settings::{
        SETTING_INVALID, SettingInvalidDetails, SettingUnknownDetails,
    };

    use super::{StartFailureKind, classify_start_error};
    use crate::error::Error;
    use crate::settings::{Settings, timeout};

    let local_invalid = Error::setting_invalid(
        "bad setting".to_owned(),
        &SettingInvalidDetails {
            key: "timeout".to_owned(),
            layer: None,
            reason: "invalid".to_owned(),
            limit: None,
            fix: None,
        },
    )
    .in_call("run.start")
    .with_fix("use a positive timeout")
    .clone_without_source();
    assert!(matches!(
        classify_start_error(&local_invalid, false),
        StartFailureKind::Unsent(UnsentReason::InvalidInput)
    ));

    let local_unknown = Error::setting_unknown(
        "unknown var".to_owned(),
        &SettingUnknownDetails {
            key: "GOODFETCH_EXTRA".to_owned(),
            layer: Some(goodfetch_protocol::settings::SettingsLayer::Run),
            closest: None,
        },
        "remove it".to_owned(),
    );
    assert!(matches!(
        classify_start_error(&local_unknown, false),
        StartFailureKind::Unsent(UnsentReason::InvalidInput)
    ));

    let local_refused = Error::refused("run.start", "missing seed", "add a seed");
    assert!(matches!(
        classify_start_error(&local_refused, false),
        StartFailureKind::Unsent(UnsentReason::InvalidInput)
    ));

    let not_applicable = Settings::new()
        .set(timeout::RUN, Duration::from_secs(1))
        .within(SettingScope::Page)
        .unwrap_err();
    assert!(!not_applicable.is_answer());
    assert!(matches!(
        classify_start_error(&not_applicable, false),
        StartFailureKind::Unsent(UnsentReason::InvalidInput)
    ));

    let marked_sdk = Error::of_sdk(
        &goodfetch_protocol::key_value_store::VALUE_INVALID,
        "local sdk validation",
        "fix input",
        &json!({ "key": "k" }),
    )
    .mark_local_validation()
    .in_call("run.start")
    .with_fix("fix it")
    .clone_without_source();
    assert!(matches!(
        classify_start_error(&marked_sdk, false),
        StartFailureKind::Unsent(UnsentReason::InvalidInput)
    ));
    assert!(matches!(
        classify_start_error(&marked_sdk, true),
        StartFailureKind::Uncertain
    ));

    let unmarked_sdk = Error::of_sdk(
        &goodfetch_protocol::key_value_store::VALUE_INVALID,
        "runtime sdk error",
        "retry",
        &json!({ "key": "k" }),
    );
    assert!(matches!(
        classify_start_error(&unmarked_sdk, false),
        StartFailureKind::Uncertain
    ));

    let engine_answered_invalid = Error::answered(ErrorObject {
        code: SETTING_INVALID.group.json_rpc_class(),
        message: "engine refused setting".to_owned(),
        data: ErrorData {
            code: SETTING_INVALID.name.to_owned(),
            retryable: false,
            details: serde_json::Map::new(),
        },
    });
    assert!(matches!(
        classify_start_error(&engine_answered_invalid, true),
        StartFailureKind::Refused
    ));
}
