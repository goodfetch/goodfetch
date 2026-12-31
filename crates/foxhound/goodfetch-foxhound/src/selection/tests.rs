#![expect(
    clippy::disallowed_methods,
    reason = "unit tests drive an in-memory JSON-RPC mock peer on tokio::test"
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use goodfetch_collie_client::logging::engine_log_level;
use goodfetch_collie_client::transport::{Dial, Endpoint, Link, Network};
use goodfetch_collie_client::{
    ClientConnection, ConnectionRuntime, DispatchDecision, SelectionCancel, UnsentReason,
};
use goodfetch_protocol::catalog::PROTOCOL_VERSION;
use goodfetch_protocol::connection::HelloParams;
use goodfetch_protocol::foxhound::crawl::{CrawlExtraction, ExtractionFollow};
use goodfetch_protocol::foxhound::declaration::ExtractionFields;
use goodfetch_protocol::page::{Asked, FormatsRequest, MarkdownFormat};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
use tokio::sync::Notify;

use super::{
    CrawlSelection, SelectedCrawlSpec, StartCrawlOutcome, StartCrawlSelectionOptions,
    dispatch_crawls,
};
use crate::Seed;
use crate::crawl_requests::CrawlRequests;
use crate::sync::Mutex;

struct FoxhoundDuplexDial(Mutex<Option<DuplexStream>>);

impl Dial for FoxhoundDuplexDial {
    fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
        let taken = self.0.lock().take();
        Box::pin(async move {
            let duplex = taken.ok_or_else(|| io::Error::other("single-use duplex exhausted"))?;
            let (rx, tx) = tokio::io::split(duplex);
            Ok(Link::new(rx, tx))
        })
    }
}

async fn send_json_frame(tx: &mut tokio::io::WriteHalf<DuplexStream>, payload: &Value) {
    let mut encoded = serde_json::to_vec(payload).expect("serialize test JSON-RPC frame");
    encoded.push(b'\n');
    let _ = tx.write_all(&encoded).await;
    let _ = tx.flush().await;
}

fn code_free_spec() -> SelectedCrawlSpec {
    let extraction = CrawlExtraction {
        formats: FormatsRequest {
            markdown: Some(MarkdownFormat::Asked(Asked)),
            ..FormatsRequest::default()
        },
        follow: ExtractionFollow::default(),
        fields: ExtractionFields::default(),
    };
    SelectedCrawlSpec::new(
        extraction,
        [Seed::named("https://example.test/start", "page")],
    )
    .expect("valid code-free crawl spec")
    .detached(true)
}

#[test]
fn setters_bump_revision_and_invalidate_review() {
    let mut selection = CrawlSelection::new();
    let pos = selection.add(code_free_spec());
    let before_creds = selection.review();
    selection
        .set_credentials(pos, BTreeMap::from([("k".to_owned(), "v".to_owned())]))
        .expect("valid position");
    assert!(selection.verify_review(&before_creds).is_err());

    let before_session = selection.review();
    selection
        .set_session_name(pos, Some("sess-crawl".to_owned()))
        .expect("valid position");
    assert!(selection.verify_review(&before_session).is_err());

    let fresh = selection.review();
    assert_eq!(
        fresh.planned()[0].spec.session_name.as_deref(),
        Some("sess-crawl")
    );
    assert_eq!(
        fresh.planned()[0]
            .spec
            .credentials
            .get("k")
            .map(String::as_str),
        Some("v")
    );
}

fn hello_reply(id: &Value, max_calls_in_flight: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocol_version": PROTOCOL_VERSION,
            "product": "foxhound",
            "product_version": "0.1.0",
            "engine_instance": "test-engine",
            "max_calls_in_flight": max_calls_in_flight,
        }
    })
}

fn crawl_started_reply(id: &Value, run_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "run_id": run_id,
            "lifecycle": "running",
            "started_as": "new",
            "needs": "foxhound",
        }
    })
}

async fn open_in_memory_connection(client_end: DuplexStream) -> ClientConnection {
    let mut params: HelloParams = serde_json::from_value(json!({
        "protocol_version": PROTOCOL_VERSION,
        "surface": "rust",
        "product_version": "0.1.0",
        "needs": "foxhound",
    }))
    .unwrap();
    params.log_level = Some(engine_log_level());
    ClientConnection::open(
        ConnectionRuntime::driven(tokio::runtime::Handle::current()),
        &Network::in_memory(FoxhoundDuplexDial(Mutex::new(Some(client_end)))),
        &Endpoint::InMemory,
        params,
    )
    .await
    .expect("connect over in-memory duplex")
    .0
}

async fn spawn_foxhound_peer(
    max_calls_in_flight: u64,
    mut on_crawl_start: impl FnMut(Value, String) -> Option<Value> + Send + 'static,
) -> (ClientConnection, tokio::task::JoinHandle<()>) {
    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let peer = tokio::spawn(async move {
        let (rx, mut tx) = tokio::io::split(server_end);
        let mut lines = BufReader::new(rx).lines();
        while let Ok(Some(raw)) = lines.next_line().await {
            let frame: Value = serde_json::from_str(&raw).unwrap();
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            match frame["method"].as_str() {
                Some("hello") => {
                    send_json_frame(&mut tx, &hello_reply(&id, max_calls_in_flight)).await;
                }
                Some("crawl.start") => {
                    let run_id = frame["params"]["run_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    if let Some(reply) = on_crawl_start(id, run_id) {
                        send_json_frame(&mut tx, &reply).await;
                    }
                }
                Some("engine.info") => {
                    send_json_frame(&mut tx, &json!({"jsonrpc": "2.0", "id": id, "result": {}}))
                        .await;
                }
                _ => {}
            }
        }
    });
    let connection = open_in_memory_connection(client_end).await;
    (connection, peer)
}

async fn verify_unpolled_crawl_cancel_is_uncertain(reply_before_cancel: bool) {
    let dispatched_signal = Arc::new(Notify::new());
    let signal = Arc::clone(&dispatched_signal);
    let (connection, peer) = spawn_foxhound_peer(4, move |id, run_id| {
        if reply_before_cancel {
            Some(crawl_started_reply(&id, &run_id))
        } else {
            signal.notify_one();
            None
        }
    })
    .await;

    let mut selection = CrawlSelection::new();
    selection.add(code_free_spec());
    let review = selection.review();
    let cancel = SelectionCancel::new();
    let crawl_requests = Arc::new(CrawlRequests::default());
    let options = StartCrawlSelectionOptions::new().cancel(cancel.clone());

    let mut pending = Box::pin(dispatch_crawls(
        review.planned(),
        &connection,
        &crawl_requests,
        &options,
    ));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(pending.as_mut().poll(&mut cx), Poll::Pending));

    if reply_before_cancel {
        connection
            .call::<Value>("engine.info", &json!({}))
            .await
            .expect("barrier RPC succeeds");
    } else {
        dispatched_signal.notified().await;
    }
    cancel.cancel();

    let outcomes = pending.await;
    assert_eq!(outcomes.len(), 1);
    assert!(
        matches!(
            &outcomes[0],
            StartCrawlOutcome::Uncertain { position: 0, .. }
        ),
        "reply_before_cancel={reply_before_cancel} must yield Uncertain, got {:?}",
        outcomes[0]
    );
    drop(connection);
    peer.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_after_dispatch_without_caller_poll_and_after_reply_yields_uncertain() {
    verify_unpolled_crawl_cancel_is_uncertain(false).await;
    verify_unpolled_crawl_cancel_is_uncertain(true).await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_races_semaphore_wait_queue_wait_and_in_flight_crawl_start() {
    let crawl_starts_sent: Arc<Mutex<Vec<String>>> = Arc::default();
    let second_arrived = Arc::new(Notify::new());
    let peer_sent = Arc::clone(&crawl_starts_sent);
    let peer_notify = Arc::clone(&second_arrived);
    let mut start_count = 0usize;
    let (connection, peer) = spawn_foxhound_peer(1, move |id, run_id| {
        peer_sent.lock().push(run_id.clone());
        start_count += 1;
        if start_count == 1 {
            Some(crawl_started_reply(&id, &run_id))
        } else {
            peer_notify.notify_one();
            None
        }
    })
    .await;

    let mut selection = CrawlSelection::new();
    for _ in 0..4 {
        selection.add(code_free_spec());
    }
    let review = selection.review();
    let cancel = SelectionCancel::new();
    let third_authorized = Arc::new(Notify::new());
    let auth_count = Arc::new(Mutex::new(0usize));

    let cancel_trigger = cancel.clone();
    let wait_second = Arc::clone(&second_arrived);
    let wait_third = Arc::clone(&third_authorized);
    let cancel_task = tokio::spawn(async move {
        let _ = tokio::join!(wait_second.notified(), wait_third.notified());
        cancel_trigger.cancel();
    });

    let crawl_requests = Arc::new(CrawlRequests::default());
    let notify_on_third = Arc::clone(&third_authorized);
    let outcomes = dispatch_crawls(
        review.planned(),
        &connection,
        &crawl_requests,
        &StartCrawlSelectionOptions::new()
            .max_concurrency(2)
            .cancel(cancel)
            .authorize(move |_| {
                let mut count = auth_count.lock();
                let seen = *count;
                *count += 1;
                drop(count);
                if seen == 2 {
                    notify_on_third.notify_one();
                }
                DispatchDecision::allow()
            }),
    )
    .await;
    cancel_task.await.unwrap();

    let counts = outcomes
        .iter()
        .fold((0, 0, 0), |(st, unc, uns), item| match item {
            StartCrawlOutcome::Started { .. } => (st + 1, unc, uns),
            StartCrawlOutcome::Uncertain { .. } => (st, unc + 1, uns),
            StartCrawlOutcome::Unsent {
                reason: UnsentReason::Cancelled,
                ..
            } => (st, unc, uns + 1),
            _ => (st, unc, uns),
        });
    assert_eq!(outcomes.len(), 4);
    assert_eq!(
        counts,
        (1, 1, 2),
        "expected 1 started, 1 uncertain in-flight, 2 unsent cancelled; got {outcomes:?}"
    );
    assert_eq!(crawl_starts_sent.lock().len(), 2);

    drop(connection);
    peer.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_dispatch_honors_max_concurrency_authorize_and_detached() {
    let (client_end, server_end) = tokio::io::duplex(64 * 1024);
    let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
    let peer_seen = Arc::clone(&seen);

    let peer = tokio::spawn(async move {
        let (reader, mut writer) = tokio::io::split(server_end);
        let mut lines = BufReader::new(reader).lines();
        let mut held: Vec<(Value, String)> = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            let msg: Value = serde_json::from_str(&line).unwrap();
            let method = msg["method"].as_str().unwrap_or("");
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            match method {
                "hello" => send_json_frame(&mut writer, &hello_reply(&id, 4)).await,
                "crawl.start" => {
                    let run_id = msg["params"]["run_id"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    let detached = msg["params"]["detached"].as_bool().unwrap_or(false);
                    peer_seen.lock().push((run_id.clone(), detached));
                    // Hold the first crawl.start until a second arrives concurrently.
                    held.push((id, run_id));
                    if held.len() == 2 {
                        for (held_id, held_run_id) in held.drain(..) {
                            send_json_frame(
                                &mut writer,
                                &crawl_started_reply(&held_id, &held_run_id),
                            )
                            .await;
                        }
                    }
                }
                _ => {}
            }
        }
    });

    let connection = open_in_memory_connection(client_end).await;

    let mut selection = CrawlSelection::new();
    selection.add(code_free_spec().label("allow-0"));
    selection.add(code_free_spec().label("allow-1"));
    selection.add(code_free_spec().label("deny-2"));
    let review = selection.review();
    let denied_id = review.planned()[2].run_id.as_str().to_owned();

    let crawl_requests = Arc::new(CrawlRequests::default());
    let outcomes = dispatch_crawls(
        review.planned(),
        &connection,
        &crawl_requests,
        &StartCrawlSelectionOptions::new()
            .max_concurrency(2)
            .dispatch_timeout(std::time::Duration::from_secs(2))
            .authorize(|planned| {
                if planned.spec.label.as_deref() == Some("deny-2") {
                    DispatchDecision::permission_revoked("revoked before crawl dispatch")
                } else {
                    DispatchDecision::allow()
                }
            }),
    )
    .await;

    assert_eq!(outcomes.len(), 3);
    assert!(matches!(
        &outcomes[0],
        StartCrawlOutcome::Started { position: 0, .. }
    ));
    assert!(matches!(
        &outcomes[1],
        StartCrawlOutcome::Started { position: 1, .. }
    ));
    assert!(matches!(
        &outcomes[2],
        StartCrawlOutcome::Unsent {
            position: 2,
            reason: UnsentReason::PermissionRevoked { .. },
            error: None,
            ..
        }
    ));

    let sent = seen.lock().clone();
    assert_eq!(sent.len(), 2, "denied crawl must not be sent: {sent:?}");
    assert!(
        sent.iter()
            .all(|(id, detached)| id != &denied_id && *detached)
    );

    drop(outcomes);
    drop(connection);
    peer.abort();
}

#[test]
fn foxhound_pre_send_validation_errors_classify_as_unsent_invalid_input() {
    use goodfetch_collie_client::{StartFailureKind, classify_start_error};
    use goodfetch_protocol::foxhound::error_code;

    use crate::Crawl;

    struct FailingPayload;
    impl serde::Serialize for FailingPayload {
        fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("cannot serialize"))
        }
    }
    impl<'de> serde::Deserialize<'de> for FailingPayload {
        fn deserialize<D: serde::Deserializer<'de>>(_d: D) -> Result<Self, D::Error> {
            Ok(Self)
        }
    }

    // 1. Unhandled Label (`label_unhandled`) produced before crawl.start is sent.
    let mut crawl = Crawl::new();
    let handled = crawl.label::<()>("handled").expect("declare handled label");
    crawl
        .handle(&handled, |_| async { Ok(()) })
        .expect("attach handler");
    let _unhandled = crawl
        .label::<()>("unhandled")
        .expect("declare unhandled label");
    let unhandled_err =
        SelectedCrawlSpec::new(&crawl, [Seed::new("https://example.test/", &handled, ())])
            .unwrap_err();
    assert_eq!(unhandled_err.code(), error_code::LABEL_UNHANDLED);
    assert!(matches!(
        classify_start_error(&unhandled_err, false),
        StartFailureKind::Unsent(UnsentReason::InvalidInput)
    ));

    // 2. Unknown Label (`label_unknown`) from another crawl.
    let mut other = Crawl::new();
    let foreign = other.label::<()>("foreign").expect("declare foreign label");
    let unknown_err = crawl.handle(&foreign, |_| async { Ok(()) }).unwrap_err();
    assert_eq!(unknown_err.code(), error_code::LABEL_UNKNOWN);
    assert!(matches!(
        classify_start_error(&unknown_err, false),
        StartFailureKind::Unsent(UnsentReason::InvalidInput)
    ));

    // 3. Local Payload refusal (`payload_invalid`) on pre-send serialization.
    let mut payload_crawl = Crawl::new();
    let payload_label = payload_crawl
        .label::<FailingPayload>("with-payload")
        .expect("declare payload label");
    payload_crawl
        .handle(&payload_label, |_| async { Ok(()) })
        .expect("attach handler");
    let payload_err = SelectedCrawlSpec::new(
        &payload_crawl,
        [Seed::new(
            "https://example.test/",
            &payload_label,
            FailingPayload,
        )],
    )
    .unwrap_err();
    assert_eq!(payload_err.code(), error_code::PAYLOAD_INVALID);
    assert!(matches!(
        classify_start_error(&payload_err, false),
        StartFailureKind::Unsent(UnsentReason::InvalidInput)
    ));
}
