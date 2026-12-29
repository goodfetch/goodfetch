//! Conformance tests for signed Webhook Sinks (ADRs 0008, 0017 and 0026;
//! issue 1166) against a real local HTTP receiver on loopback:
//! Standard Webhooks signature verification, replay delivery-ID preservation,
//! 256 KB batch cap, thin payload shape, retry schedule, HTTP 410 pause, and
//! `setting_invalid` refusal when `webhook.signing_secret` is absent.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests bind a local HTTP receiver and run on Tokio's runtime"
)]
#![expect(
    clippy::disallowed_types,
    reason = "local loopback HTTP test receiver records deliveries in std::sync::Mutex"
)]

use std::collections::{BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use futures_util::FutureExt as _;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::home::Home;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::runs::Ending;
use goodfetch_engine::settings::{Layers, Policy, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::webhook_signing::{
    EndpointId, ID_HEADER, Received, SIGNATURE_HEADER, Signer, SigningKey, TIMESTAMP_HEADER,
    Verifier, VerifyingKey,
};
use goodfetch_engine::{
    CallContext, CallError, Composition, Contribution, Dependencies, Engine, Handler, Identity,
    transport,
};
use goodfetch_notification::ledger::{Entry, Ledger};
use goodfetch_notification::rate_limit::{BURST, INTERVAL, RateLimit};
use goodfetch_protocol::catalog::{Operation, Product, schema_of};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::egress::EgressRule;
use goodfetch_protocol::foxhound::dataset::DatasetDeclaration;
use goodfetch_protocol::foxhound::sink::{SINK_PROBE, WebhookPayload};
use goodfetch_protocol::run::{Lifecycle, RunId, StopReason};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_sink::{
    Batch, DEFAULT_MAX_BATCH_BYTES, Delivered, DeliveryId, Driver, PauseReason, Primitives as _,
    RunCopy, Sinks, SmtpError, SmtpSink, Status, WebhookConfig, WebhookError, WebhookSink,
};
use goodfetch_test_support::{HeaderSource, HeldClock, HostileTables, TestEnv, webhook_signatures};
use http_body_util::{BodyExt as _, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use url::Url;

use crate::run_files::run_file;

/// Visibly fake 32-byte all-zero test key in Standard Webhooks `whsec_` format
/// (never a real or published vector).
const TEST_SIGNING_SECRET: &str = "whsec_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

#[derive(Clone, Debug)]
struct CapturedDelivery {
    id: Option<String>,
    timestamp: Option<String>,
    signature: Option<String>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

#[derive(Clone, Debug)]
struct ScriptedStatus {
    status: StatusCode,
    retry_after: Option<String>,
}

struct Receiver {
    address: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedDelivery>>>,
    task: tokio::task::JoinHandle<()>,
    reply: Option<Arc<HeldReply>>,
}

#[derive(Default)]
struct HeldReply {
    received: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Drop for Receiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Receiver {
    async fn start(script: Vec<ScriptedStatus>) -> Self {
        Self::listen(script, None).await
    }

    async fn listen(script: Vec<ScriptedStatus>, reply: Option<Arc<HeldReply>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let replies = Arc::new(Mutex::new(VecDeque::from(script)));
        let cap_clone = Arc::clone(&captured);
        let hold = reply.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let cap = Arc::clone(&cap_clone);
                let reps = Arc::clone(&replies);
                let hold = hold.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let hold = hold.clone();
                        let cap = Arc::clone(&cap);
                        let reps = Arc::clone(&reps);
                        async move {
                            let header = |name: &str| {
                                req.headers()
                                    .get(name)
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned)
                            };
                            let id = header(ID_HEADER);
                            let timestamp = header(TIMESTAMP_HEADER);
                            let signature = header(SIGNATURE_HEADER);
                            let headers = req
                                .headers()
                                .iter()
                                .filter_map(|(k, v)| {
                                    Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))
                                })
                                .collect();
                            let body = req.into_body().collect().await.unwrap().to_bytes().to_vec();
                            cap.lock().unwrap().push(CapturedDelivery {
                                id,
                                timestamp,
                                signature,
                                headers,
                                body,
                            });
                            if let Some(hold) = hold {
                                hold.received.notify_one();
                                hold.release.notified().await;
                            }
                            let reply =
                                reps.lock().unwrap().pop_front().unwrap_or(ScriptedStatus {
                                    status: StatusCode::OK,
                                    retry_after: None,
                                });
                            let mut builder = Response::builder().status(reply.status);
                            if let Some(ra) = reply.retry_after {
                                builder = builder.header("retry-after", ra);
                            }
                            Ok::<_, hyper::Error>(
                                builder.body(Full::new(Bytes::from_static(b"ok"))).unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            address,
            captured,
            task,
            reply,
        }
    }

    fn url(&self) -> Url {
        Url::parse(&format!("http://{}/hook", self.address)).unwrap()
    }

    fn deliveries(&self) -> Vec<CapturedDelivery> {
        self.captured.lock().unwrap().clone()
    }

    fn signed_notification(&self, clock: Clock) -> Value {
        let deliveries = self.deliveries();
        assert_eq!(deliveries.len(), 1);
        Self::verify_notification(&deliveries[0], clock)
    }

    fn verify_notification(alert: &CapturedDelivery, clock: Clock) -> Value {
        let (_, verifier) = test_signer_and_verifier();
        let now =
            i64::try_from(clock.wall().duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap();
        verifier
            .verify_signature(
                &Received {
                    id: alert.id.as_deref(),
                    timestamp: alert.timestamp.as_deref(),
                    signature: alert.signature.as_deref(),
                    body: &alert.body,
                },
                now,
            )
            .unwrap();
        let payload: Value = serde_json::from_slice(&alert.body).unwrap();
        assert_eq!(payload["type"], "notification.sink_failed");
        assert_eq!(payload["data"]["run_id"], "orders-run");
        payload
    }
}

fn test_signer_and_verifier() -> (Signer, Verifier) {
    let secret = SecretString::from(TEST_SIGNING_SECRET.to_owned());
    let signing = SigningKey::from_secret(&secret).unwrap();
    let verifying = VerifyingKey::from_secret(&secret).unwrap();
    (
        Signer::new(vec![signing], None).unwrap(),
        Verifier::new(vec![verifying], None).unwrap(),
    )
}

const END_WITH_FAILED_SINK: Operation = Operation {
    name: "test.end_with_failed_sink",
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    ..SINK_PROBE
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
enum AlertRun {
    Quiet,
    Booked,
    Shutdown,
    Resume,
    Refused,
    Unavailable,
    Stale(ActivationOrder),
    Missing,
    Discard,
    Before(Reopen),
    After(Reopen),
    Refresh,
    Interrupt,
    Acknowledge,
    Inspect,
    Delayed,
    Replacement,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
enum ActivationOrder {
    Ended,
    Reused,
    RefusalBeforeReuse,
    NoChannels,
    NoLedger,
    DuringPreparation,
}

#[derive(Default)]
struct ActivationPause {
    ready: tokio::sync::Notify,
    proceed: tokio::sync::Notify,
}

impl ActivationPause {
    async fn wait(&self) {
        self.ready.notify_one();
        self.proceed.notified().await;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
enum Reopen {
    Reuse,
    ChangeChannels,
    NoChannels,
    NoSinks,
    Refused,
}

impl AlertRun {
    async fn book_turns(self, limiter: &RateLimit) -> bool {
        let destinations: &[&str] = match self {
            Self::Booked | Self::Missing => &["127.0.0.1"],
            Self::Shutdown | Self::Discard | Self::Before(_) => &["127.0.0.1", "localhost"],
            Self::Interrupt | Self::Acknowledge => &["localhost"],
            Self::Quiet
            | Self::Resume
            | Self::Refused
            | Self::Unavailable
            | Self::Stale(_)
            | Self::Inspect
            | Self::After(_)
            | Self::Delayed
            | Self::Replacement => &[],
            Self::Refresh => unreachable!(),
        };
        let extra = if matches!(self, Self::Before(_)) {
            7
        } else {
            3
        };
        for &host in destinations {
            for _ in 0..BURST {
                limiter.wait_turn(host).await;
            }
            for _ in 0..extra {
                assert!(limiter.wait_turn(host).now_or_never().is_none());
            }
        }
        !destinations.is_empty()
    }
}

const QUEUED: Option<Entry> = Some(Entry::Waiting {
    attempt: 0,
    at: UNIX_EPOCH,
});
const DELIVERED: Option<Entry> = Some(Entry::Delivered { attempt: 0 });
const IN_FLIGHT: Option<Entry> = Some(Entry::Sending {
    attempt: 0,
    run_epoch: 1,
});

impl HeldReply {
    async fn receive(
        &self,
        case: AlertRun,
        run: &goodfetch_engine::runs::RunParts,
        event: &goodfetch_notification::message::EventId,
    ) {
        self.received.notified().await;
        let ledger = Ledger::new(run.state.clone());
        assert_eq!(ledger.entry(event, "ops").await.unwrap(), IN_FLIGHT);
        let mut commits = run.state.commits();
        let ready = match case {
            AlertRun::Interrupt => return,
            AlertRun::Acknowledge => {
                self.release.notify_one();
                "ops"
            }
            AlertRun::Delayed | AlertRun::Replacement => "spare",
            _ => unreachable!(),
        };
        while ledger.entry(event, ready).await.unwrap() != DELIVERED {
            commits.changed().await.unwrap();
        }
    }
}

async fn finish_delivery(
    delivery: &goodfetch_sink::Delivery,
    run: &goodfetch_engine::runs::RunParts,
    case: AlertRun,
    booked: bool,
    paused: bool,
) {
    let mut finish = std::pin::pin!(delivery.finish(!paused));
    if booked || matches!(case, AlertRun::Delayed | AlertRun::Replacement) {
        assert!(futures_util::poll!(&mut finish).is_pending());
        // Let the writer complete finish's seal before advancing the grace.
        run.state.seal().await.unwrap();
        assert!(futures_util::poll!(&mut finish).is_pending());
        tokio::time::advance(Duration::from_secs(2)).await;
    }
    if matches!(case, AlertRun::After(_)) {
        // A healthy destination also completes its final SQLite pass before
        // the grace. Keep the clock strictly before the first reservation.
        let clock = run.identity.clock();
        let bound = clock.now() + INTERVAL * 5;
        while futures_util::poll!(&mut finish).is_pending() {
            run.state.seal().await.unwrap();
            assert!(clock.now() < bound);
            tokio::time::advance(INTERVAL).await;
        }
    } else {
        finish.await;
    }
}

/// Release the discarded Run's response or let its reservation mature.
/// Neither is allowed to take even a maintenance epoch from its successor.
async fn finish_previous_sender(
    context: &CallContext,
    run: &goodfetch_engine::runs::RunParts,
    original: &TaskOwner,
    daemon: &TaskOwner,
    event: &goodfetch_notification::message::EventId,
    start: tokio::time::Instant,
    reply: Option<&HeldReply>,
) -> Value {
    let id = run.identity.id();
    let ledger = Ledger::new(run.state.clone());
    let epoch = context
        .runs()
        .progress(id.clone(), None)
        .await
        .unwrap()
        .epoch;
    if let Some(gate) = reply {
        // The receiver processes the two held requests in arrival order.
        gate.release.notify_one();
    } else {
        tokio::time::advance(start + INTERVAL * 6 - run.identity.clock().now()).await;
    }
    original.wait().await;
    assert_eq!(
        context
            .runs()
            .progress(id.clone(), None)
            .await
            .unwrap()
            .epoch,
        epoch
    );
    if let Some(gate) = reply {
        assert_eq!(ledger.entry(event, "ops").await.unwrap(), IN_FLIGHT);
        gate.release.notify_one();
    } else {
        assert_eq!(ledger.entry(event, "ops").await.unwrap(), QUEUED);
        assert_eq!(ledger.entry(event, "spare").await.unwrap(), QUEUED);
        tokio::time::advance(INTERVAL).await;
    }
    daemon.wait().await;
    assert_eq!(ledger.entry(event, "late").await.unwrap(), None);
    json!({
        "event":event.as_str(),
        "ops": ledger.entry(event, "ops").await.unwrap() == DELIVERED,
        "spare": ledger.entry(event, "spare").await.unwrap() == DELIVERED,
    })
}

struct AlertDelivery {
    delivery: goodfetch_sink::Delivery,
    daemon: Arc<TaskOwner>,
    limiter: Arc<RateLimit>,
    booked: bool,
    event: goodfetch_notification::message::EventId,
}

impl AlertDelivery {
    async fn prepare(
        case: AlertRun,
        context: &CallContext,
        run: &goodfetch_engine::runs::RunParts,
        original: &Arc<TaskOwner>,
    ) -> Self {
        let snapshot = context.engine().settings().snapshot().await;
        let settings = snapshot.resolved().unwrap();
        assert_eq!(
            settings.value(&goodfetch_protocol::foxhound::sink::SINKS)["orders"].is_object(),
            case != AlertRun::After(Reopen::NoSinks)
        );
        let turns = context.engine().notification_turns();
        let limiter = RateLimit::shared(Arc::clone(&turns), settings);
        let booked = case.book_turns(&limiter).await;
        let daemon = if matches!(case, AlertRun::After(_) | AlertRun::Replacement) {
            Arc::new(TaskOwner::root(BlockingPolicy::Inline))
        } else {
            Arc::clone(original)
        };
        let host = goodfetch_sink::DeliveryHost {
            notification_turns: turns,
            daemon: Some(Arc::clone(&daemon)),
            http_listener_origin: None,
            home_root: None,
        };
        let delivery =
            Sinks::new().deliver(run, settings, context.runs(), host, None, &BTreeSet::new());
        let event = goodfetch_notification::dispatch::deterministic_event_id(
            "sink",
            &[run.identity.id().as_str(), "orders", "1"],
            "sink_failed",
        );
        Self {
            delivery,
            daemon,
            limiter,
            booked,
            event,
        }
    }
}

async fn end_refused_delivery(
    delivery: &goodfetch_sink::Delivery,
    run: &goodfetch_engine::runs::RunParts,
    error: &CallError,
) {
    // CrawlRun ends a refused start with this final pass and driver command.
    delivery.finish(false).await;
    run.end
        .end(Ending::Failed(goodfetch_protocol::run::EndingError {
            code: error.code().to_owned(),
            message: error.message().to_owned(),
            details: error.details().cloned().unwrap_or_default(),
        }))
        .await;
}

async fn refused_start(
    case: AlertRun,
    context: &CallContext,
    run: &goodfetch_engine::runs::RunParts,
    delivery: &goodfetch_sink::Delivery,
    daemon: &TaskOwner,
) {
    let id = run.identity.id().clone();
    if case == AlertRun::Unavailable {
        run.end.end(Ending::Finished(Vec::new())).await;
        context.runs().ended(id.clone()).await.unwrap();
        context.runs().discard(id.clone()).await.unwrap();
    }
    let error = delivery.start().await.unwrap_err();
    end_refused_delivery(delivery, run, &error).await;
    if case == AlertRun::Unavailable {
        assert_eq!(error.code(), "run_state_unavailable");
    } else {
        assert_eq!(error.code(), "sink_guarantee_unmet");
        context.runs().ended(id).await.unwrap();
    }
    daemon.wait().await;
}

async fn stale_activation(
    order: ActivationOrder,
    pause: &ActivationPause,
    context: &CallContext,
    run: &goodfetch_engine::runs::RunParts,
    prepared: AlertDelivery,
) -> Value {
    let runs = context.runs();
    let id = run.identity.id().clone();
    let mut start = std::pin::pin!(prepared.delivery.start());
    assert_eq!(run.state.epoch(), 1);
    assert!(!run.end.is_decided());
    if order == ActivationOrder::DuringPreparation {
        // Suspend at the pending reader request, before probing the destination.
        assert!(futures_util::poll!(&mut start).is_pending());
    }
    pause.wait().await;
    assert!(run.end.is_decided());
    let started = start.await;
    if order == ActivationOrder::RefusalBeforeReuse {
        pause.wait().await;
    }
    let before = runs.live(id.clone()).await.is_ok();
    match &started {
        Ok(()) => prepared.delivery.finish(false).await,
        Err(error) => end_refused_delivery(&prepared.delivery, run, error).await,
    }
    prepared.daemon.wait().await;
    let current = runs.live(id.clone()).await.ok();
    let after = current.is_some();
    if let Some(replacement) = current {
        assert_eq!(runs.progress(id.clone(), None).await.unwrap().epoch, 1);
        assert!(!replacement.end.is_decided());
        replacement.end.end(Ending::Finished(Vec::new())).await;
        assert_eq!(
            runs.ended(id.clone()).await.unwrap().lifecycle,
            Lifecycle::Finished
        );
        let report = runs.report(id).await.unwrap();
        assert_eq!(report.lifecycle, Lifecycle::Finished);
        assert!(report.error.is_none());
    }
    for _ in 0..BURST {
        assert!(
            prepared
                .limiter
                .wait_turn("127.0.0.1")
                .now_or_never()
                .is_some()
        );
    }
    json!({
        "started":started.as_ref().map_or_else(CallError::code, |()| "ok"),
        "live_before_finish":before,
        "live_after_finish":after,
    })
}

async fn end_with_failed_sink(
    case: AlertRun,
    context: CallContext,
    original: Arc<TaskOwner>,
    reply: Option<Arc<HeldReply>>,
    pause: Arc<ActivationPause>,
) -> Result<Value, CallError> {
    if case == AlertRun::Refresh {
        context.engine().settings().refresh().await;
        return Ok(Value::Null);
    }
    let id = RunId::parse("orders-run").unwrap();
    let run = context.runs().live(id.clone()).await.unwrap();
    let prepared = AlertDelivery::prepare(case, &context, &run, &original).await;
    if let AlertRun::Stale(order) = case {
        return Ok(stale_activation(order, &pause, &context, &run, prepared)
            .boxed()
            .await);
    }
    let AlertDelivery {
        delivery,
        daemon,
        limiter,
        booked,
        event,
    } = prepared;
    let clock = run.identity.clock();
    let ledger = Ledger::new(run.state.clone());
    let start = clock.now();
    if matches!(case, AlertRun::Refused | AlertRun::Unavailable) {
        refused_start(case, &context, &run, &delivery, &daemon).await;
        return Ok(json!({"refused":true}));
    }
    if case == AlertRun::After(Reopen::Refused) {
        refused_start(case, &context, &run, &delivery, &daemon).await;
        return Ok(
            finish_previous_sender(&context, &run, &original, &daemon, &event, start, None).await,
        );
    }
    delivery.start().await.unwrap();
    if let Some(gate) = &reply
        && case != AlertRun::Inspect
    {
        gate.receive(case, &run, &event).await;
    }
    let paused = matches!(case, AlertRun::Before(why) if why != Reopen::Reuse)
        || matches!(
            case,
            AlertRun::Shutdown | AlertRun::Interrupt | AlertRun::Acknowledge
        );
    finish_delivery(&delivery, &run, case, booked, paused).await;
    if booked {
        assert_eq!(clock.now() - start, Duration::from_secs(2));
    }
    let before_end = ledger.entry(&event, "ops").await.unwrap();
    if matches!(case, AlertRun::Before(_) | AlertRun::After(_)) {
        assert_eq!(before_end, QUEUED);
        assert_eq!(ledger.entry(&event, "spare").await.unwrap(), QUEUED);
    }
    if paused {
        context
            .runs()
            .stop(id.clone(), StopReason::Pause, None)
            .await
            .unwrap();
        if !matches!(case, AlertRun::Before(_)) {
            daemon.stop().await;
        }
        if let Some(gate) = &reply {
            gate.release.notify_one();
            assert_eq!(ledger.entry(&event, "spare").await.unwrap(), QUEUED);
            return Ok(json!({"event":event.as_str()}));
        }
    } else {
        run.end.end(Ending::Finished(Vec::new())).await;
        context.runs().ended(id.clone()).await.unwrap();
    }
    match case {
        AlertRun::Before(_) => return Ok(json!({"queued":true})),
        AlertRun::Delayed => return Ok(Value::Null),
        AlertRun::After(_) | AlertRun::Replacement => {
            return Ok(finish_previous_sender(
                &context,
                &run,
                &original,
                &daemon,
                &event,
                start,
                reply.as_deref(),
            )
            .await);
        }
        AlertRun::Discard => {
            context.runs().discard(id).await.unwrap();
            tokio::time::advance(start + INTERVAL * 4 - clock.now()).await;
            daemon.wait().await;
            return Ok(json!({"discarded":true}));
        }
        _ => {}
    }
    Ok(ledger_outcome(case, &context, &run, &event, &daemon, &limiter, before_end).await)
}

async fn ledger_outcome(
    case: AlertRun,
    context: &CallContext,
    run: &goodfetch_engine::runs::RunParts,
    event: &goodfetch_notification::message::EventId,
    daemon: &TaskOwner,
    limiter: &RateLimit,
    before_end: Option<Entry>,
) -> Value {
    let ledger = Ledger::new(run.state.clone());
    if case == AlertRun::Missing {
        context
            .runs()
            .update_ended(run.identity.id().clone(), |db| {
                db.execute(
                    "DELETE FROM notification_deliveries WHERE channel = 'ops'",
                    [],
                )
            })
            .await
            .unwrap();
    }
    if matches!(case, AlertRun::Booked | AlertRun::Missing) {
        tokio::time::advance(INTERVAL * 2).await;
    }
    daemon.wait().await;
    if case == AlertRun::Inspect {
        assert_eq!(ledger.entry(event, "spare").await.unwrap(), DELIVERED);
        for _ in 0..BURST {
            assert!(limiter.wait_turn("127.0.0.1").now_or_never().is_some());
        }
        let ops = ledger.entry(event, "ops").await.unwrap();
        return json!({
            "delivered": ops == DELIVERED,
            "uncertain": ops == Some(Entry::Uncertain { attempt: 0 }),
        });
    }
    json!({
        "waiting": matches!(before_end, Some(Entry::Waiting { attempt: 0, .. })),
        "ops": ledger.entry(event, "ops").await.unwrap() == DELIVERED,
        "spare": ledger.entry(event, "spare").await.unwrap() == DELIVERED,
    })
}

async fn sink_reply(
    lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    id: u64,
) -> Value {
    loop {
        let reply: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        if reply["id"] == id {
            assert!(reply.get("result").is_some(), "{reply}");
            return reply["result"].clone();
        }
    }
}

async fn drive_sink_end(
    connection: transport::Connection,
    case: AlertRun,
    env: &TestEnv,
    pause: &ActivationPause,
) -> Value {
    let (read, mut write) = connection.split();
    let mut lines = BufReader::new(read).lines();
    let mut calls = vec![
        (
            "hello",
            json!({"protocol_version":"0.1","surface":"rust","needs":"foxhound","product_version":env!("CARGO_PKG_VERSION")}),
        ),
        (
            if matches!(case, AlertRun::Resume | AlertRun::Inspect) {
                "run.resume"
            } else {
                "run.start"
            },
            json!({"run_id":"orders-run"}),
        ),
        (END_WITH_FAILED_SINK.name, json!(case)),
    ];
    if matches!(case, AlertRun::Stale(_)) {
        calls.push(("run.abort", json!({"run_id":"orders-run"})));
    }
    if matches!(case, AlertRun::Before(Reopen::Reuse) | AlertRun::Delayed)
        || matches!(case, AlertRun::Stale(order) if order != ActivationOrder::Ended)
    {
        calls.push(("run.discard", json!({"run_id":"orders-run"})));
        calls.push(("run.start", json!({"run_id":"orders-run"})));
    } else if matches!(case, AlertRun::Before(_)) {
        calls.push((END_WITH_FAILED_SINK.name, json!(AlertRun::Refresh)));
        calls.push(("run.resume", json!({"run_id":"orders-run"})));
    }
    if let AlertRun::Before(why) = case {
        calls.push((END_WITH_FAILED_SINK.name, json!(AlertRun::After(why))));
    } else if case == AlertRun::Delayed {
        calls.push((END_WITH_FAILED_SINK.name, json!(AlertRun::Replacement)));
    }
    let mut result = Value::Null;
    let mut pending = None;
    for (id, (method, params)) in (1..).zip(calls) {
        let request = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        write
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        if matches!(case, AlertRun::Stale(_)) && method == END_WITH_FAILED_SINK.name {
            pause.ready.notified().await;
            pending = Some(id);
            continue;
        }
        result = sink_reply(&mut lines, id).await;
        if method == "run.start" {
            assert_eq!(result["started_as"], "new");
        }
        if method == "run.abort" {
            assert_eq!(result["lifecycle"], "stopped");
        }
        if method == "run.discard" && case == AlertRun::Stale(ActivationOrder::RefusalBeforeReuse) {
            pause.proceed.notify_one();
            pause.ready.notified().await;
        }
        if result["queued"] == true {
            let healthy = ALERT_CONFIG.replace("env:ORDERS", "env:HEALTHY");
            match case {
                AlertRun::Before(Reopen::ChangeChannels) => {
                    env.user_configuration(&healthy.replace(".ops]", ".late]"));
                }
                AlertRun::Before(Reopen::NoChannels) => {
                    env.user_configuration(
                        healthy.split_once("[settings.notifications").unwrap().0,
                    );
                }
                AlertRun::Before(Reopen::NoSinks) => env.user_configuration(""),
                AlertRun::Before(Reopen::Refused) => {
                    let broken = ALERT_CONFIG
                        .split_once("[settings.notifications")
                        .unwrap()
                        .0;
                    env.user_configuration(&format!(
                        "crawl.min_sink_guarantee = \"fenced\"\n{broken}"
                    ));
                }
                _ => {}
            }
        }
    }
    if let Some(id) = pending {
        assert!(!env.folder().join("orders.sqlite").try_exists().unwrap());
        pause.proceed.notify_one();
        return sink_reply(&mut lines, id).await;
    }
    result
}

const ALERT_CONFIG: &str = r#"
[settings.sinks.orders]
type = "sqlite"
datasets = ["default"]
destination = "env:ORDERS"

[settings.notifications.channels.ops]
type = "webhook"
url = "env:OPS"
events = ["sink_failed"]
webhook.secret = "env:SIGNING_KEY"

[settings.notifications.channels.spare]
type = "webhook"
url = "env:SPARE"
events = ["sink_failed"]
webhook.secret = "env:SIGNING_KEY"
"#;

async fn deliver_alert(
    env: &TestEnv,
    clock: Clock,
    ops: &Receiver,
    spare: &Receiver,
    case: AlertRun,
) -> Value {
    let destination = if matches!(
        case,
        AlertRun::Resume | AlertRun::Inspect | AlertRun::Unavailable | AlertRun::Stale(_)
    ) {
        env.folder().join("orders.sqlite")
    } else {
        env.folder().to_path_buf()
    };
    let original = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let reply = ops.reply.clone();
    let pause = Arc::new(ActivationPause::default());
    let handler_pause = Arc::clone(&pause);
    let mut composition = Composition::default().with(goodfetch_engine::contribution());
    if case != AlertRun::Stale(ActivationOrder::NoLedger) {
        composition = composition.with(goodfetch_notification::contribution());
    }
    let composition = composition.with(goodfetch_sink::contribution()).with(
        Contribution::new("sink-alert")
            .with_run_state_tables(goodfetch_dataset::TABLES)
            .with_handler(Handler::new(&END_WITH_FAILED_SINK, move |case, context| {
                end_with_failed_sink(
                    case,
                    context,
                    Arc::clone(&original),
                    reply.clone(),
                    Arc::clone(&handler_pause),
                )
            })),
    );
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
        channel: goodfetch_engine::Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition).unwrap();
    let deps = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        environment: [
            // Opening a directory as a SQLite file fails the Sink's probe.
            ("ORDERS".into(), destination.into_os_string()),
            (
                "HEALTHY".into(),
                env.folder().join("orders.sqlite").into_os_string(),
            ),
            ("OPS".into(), ops.url().as_str().into()),
            (
                "SPARE".into(),
                spare
                    .url()
                    .as_str()
                    .replace("127.0.0.1", "localhost")
                    .into(),
            ),
            ("SIGNING_KEY".into(), TEST_SIGNING_SECRET.into()),
        ]
        .into(),
        clock,
        entropy: goodfetch_engine::entropy::Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: goodfetch_engine::home::RunStateLocation::default(),
        run_state: goodfetch_engine::run_state::RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
    };
    let (network, dialer) = transport::in_memory();
    HeldClock::run(async {
        let server = engine.run_attached(transport::Network::InMemory(network), deps);
        let client =
            async { drive_sink_end(dialer.connect().await.unwrap(), case, env, &pause).await };
        // The last booked turn is at nine seconds on the held clock.
        let deadline = clock.now() + INTERVAL * 10;
        let (result, ledger) =
            tokio::time::timeout_at(deadline, async { tokio::join!(server, client) })
                .await
                .expect("Sink alert delivery did not finish after its reserved turn");
        result.unwrap();
        assert!(clock.now() < deadline);
        ledger
    })
    .await
}

/// Covers: `story:11-270`
#[rstest::rstest]
#[case::quiet(AlertRun::Quiet)]
#[case::booked(AlertRun::Booked)]
#[case::shutdown_and_resume(AlertRun::Shutdown)]
#[case::failed_start(AlertRun::Refused)]
#[case::deleted_while_waiting(AlertRun::Missing)]
#[case::discarded(AlertRun::Discard)]
fn first_sink_alert_survives_run_end(#[case] case: AlertRun) {
    let env = TestEnv::new();
    if case == AlertRun::Refused {
        env.user_configuration(&format!(
            "crawl.min_sink_guarantee = \"fenced\"\n{ALERT_CONFIG}"
        ));
    } else {
        env.user_configuration(ALERT_CONFIG);
    }
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let mut ledger = deliver_alert(&env, clock, &ops, &spare, case).await;
        if case == AlertRun::Discard {
            assert_eq!(ledger, json!({"discarded":true}));
            assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
            return;
        }
        if case == AlertRun::Missing {
            assert_eq!(ledger, json!({"waiting":true, "ops":false, "spare":true}));
            assert!(ops.deliveries().is_empty());
            assert_eq!(spare.deliveries().len(), 1);
            return;
        }
        if case == AlertRun::Shutdown {
            assert_eq!(ledger, json!({"waiting":true, "ops":false, "spare":false}));
            assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
            env.user_configuration(&format!(
                r#"{ALERT_CONFIG}
[settings.notifications.channels.late]
type = "webhook"
url = "env:OPS"
events = ["sink_failed"]
webhook.secret = "env:SIGNING_KEY"
"#
            ));
            ledger = deliver_alert(&env, clock, &ops, &spare, AlertRun::Resume).await;
        }
        assert_eq!(
            [ops.deliveries().len(), spare.deliveries().len()],
            [1, 1],
            "ledger {ledger}"
        );
        if case == AlertRun::Refused {
            assert_eq!(ledger, json!({"refused":true}));
        } else {
            assert_eq!(
                ledger,
                json!({"waiting":case == AlertRun::Booked, "ops":true, "spare":true})
            );
        }
        ops.signed_notification(clock);
        spare.signed_notification(clock);
    });
}

/// Covers: `story:11-270`
#[test]
fn a_failed_notification_activation_stops_the_last_sink_pass() {
    let env = TestEnv::new();
    env.user_configuration(ALERT_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let result = deliver_alert(&env, clock, &ops, &spare, AlertRun::Unavailable).await;
        assert_eq!(result, json!({"refused":true}));
        assert!(!env.folder().join("orders.sqlite").exists());
        assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
    });
}

/// Covers: `story:11-270`
#[rstest::rstest]
#[case::ended(ActivationOrder::Ended, false)]
#[case::reused(ActivationOrder::Reused, true)]
#[case::refusal_before_reuse(ActivationOrder::RefusalBeforeReuse, true)]
#[case::no_channels(ActivationOrder::NoChannels, true)]
#[case::no_ledger(ActivationOrder::NoLedger, true)]
#[case::during_preparation(ActivationOrder::DuringPreparation, true)]
fn an_ended_run_cannot_activate_a_sink_or_end_its_replacement(
    #[case] order: ActivationOrder,
    #[case] replacement: bool,
) {
    let env = TestEnv::new();
    let settings = if order == ActivationOrder::NoChannels {
        ALERT_CONFIG
            .split_once("[settings.notifications")
            .unwrap()
            .0
    } else {
        ALERT_CONFIG
    };
    env.user_configuration(settings);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let result = deliver_alert(&env, clock, &ops, &spare, AlertRun::Stale(order)).await;
        assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
        assert!(
            !env.folder().join("orders.sqlite").try_exists().unwrap(),
            "{result}"
        );
        assert_eq!(
            result,
            json!({
                "started":"run_state_unavailable",
                "live_before_finish":replacement,
                "live_after_finish":replacement,
            })
        );
    });
}

/// Covers: `story:11-268`
#[rstest::rstest]
#[case::reused(Reopen::Reuse)]
#[case::changed(Reopen::ChangeChannels)]
#[case::no_channels(Reopen::NoChannels)]
#[case::no_sinks(Reopen::NoSinks)]
#[case::refused(Reopen::Refused)]
fn an_earlier_run_cannot_send_a_queued_sink_notification(#[case] why: Reopen) {
    let env = TestEnv::new();
    env.user_configuration(ALERT_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let result = deliver_alert(&env, clock, &ops, &spare, AlertRun::Before(why)).await;
        match why {
            Reopen::Reuse => {
                assert_eq!(result["ops"], true);
                assert_eq!(result["spare"], true);
                let replacement = goodfetch_engine::clock::rfc3339(env.start_time() + INTERVAL * 2);
                assert_eq!(ops.signed_notification(clock)["timestamp"], replacement);
                assert_eq!(spare.signed_notification(clock)["timestamp"], replacement);
            }
            Reopen::ChangeChannels => {
                assert_eq!(result["ops"], false);
                assert_eq!(result["spare"], true);
                assert_eq!(
                    spare.signed_notification(clock)["data"]["event_id"],
                    result["event"]
                );
                assert!(ops.deliveries().is_empty());
            }
            Reopen::NoChannels | Reopen::NoSinks | Reopen::Refused => {
                assert_eq!(result["ops"], false);
                assert_eq!(result["spare"], false);
                assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
            }
        }
    });
}

/// Covers: `story:11-270`
#[test]
fn a_late_response_cannot_finish_the_replacement_runs_sink_notification() {
    let env = TestEnv::new();
    env.user_configuration(ALERT_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::listen(vec![], Some(Arc::new(HeldReply::default()))).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let result = deliver_alert(&env, clock, &ops, &spare, AlertRun::Delayed).await;
        let receipts = ops.deliveries();
        assert_eq!(receipts.len(), 2);
        let first = Receiver::verify_notification(&receipts[0], clock);
        let second = Receiver::verify_notification(&receipts[1], clock);
        assert_eq!(first["data"]["event_id"], second["data"]["event_id"]);
        assert_ne!(first["timestamp"], second["timestamp"]);
        assert_eq!(result["ops"], true);
        assert_eq!(result["spare"], true);
    });
}

/// Covers: `story:11-268`
#[rstest::rstest]
#[case::acknowledged(AlertRun::Acknowledge, true)]
#[case::interrupted(AlertRun::Interrupt, false)]
fn resuming_an_interrupted_sink_notification_preserves_uncertainty(
    #[case] case: AlertRun,
    #[case] delivered: bool,
) {
    let env = TestEnv::new();
    env.user_configuration(ALERT_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::listen(vec![], Some(Arc::new(HeldReply::default()))).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let first = deliver_alert(&env, clock, &ops, &spare, case).await;
        assert_eq!(
            ops.signed_notification(clock)["data"]["event_id"],
            first["event"]
        );
        assert!(spare.deliveries().is_empty());
        let resumed = deliver_alert(&env, clock, &ops, &spare, AlertRun::Inspect).await;
        assert_eq!(ops.deliveries().len(), 1);
        assert_eq!(
            spare.signed_notification(clock)["data"]["event_id"],
            first["event"]
        );
        assert_eq!(
            resumed,
            json!({"delivered": delivered, "uncertain": !delivered})
        );
    });
}

fn local_endpoint(clock: Clock) -> NotificationEndpoint {
    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    NotificationEndpoint::of(
        &resolved,
        clock,
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    )
}

fn verify_delivery(
    verifier: &Verifier,
    delivery: &CapturedDelivery,
    now_secs: i64,
) -> serde_json::Value {
    let checked = verifier
        .verify(
            &Received {
                id: delivery.id.as_deref(),
                timestamp: delivery.timestamp.as_deref(),
                signature: delivery.signature.as_deref(),
                body: &delivery.body,
            },
            now_secs,
        )
        .expect("Standard Webhooks signature must verify");
    json!({
        "run_epoch": checked.run_epoch,
        "data": checked.data,
    })
}

fn new_driver(
    receiver: &Receiver,
    clock: Clock,
    run: RunCopy,
    dataset: &str,
) -> Driver<WebhookSink> {
    let sink = WebhookSink::new(
        "hooks",
        receiver.url(),
        test_signer_and_verifier().0,
        local_endpoint(clock),
        clock,
        WebhookConfig::default(),
    )
    .unwrap();
    Driver::new("hooks", sink, run, vec![dataset.to_owned()]).with_clock(clock)
}

async fn deliver_to(
    driver: &mut Driver<WebhookSink>,
    file: &rusqlite::Connection,
    sink: &WebhookSink,
) -> Status {
    Box::pin(driver.deliver_with(file, |batch| async move {
        sink.send_batch(&batch, Duration::from_secs(10)).await
    }))
    .await
    .unwrap()
}

/// Signed webhook deliveries verify under Standard Webhooks, a replayed
/// delivery keeps the exact same delivery ID, and batches never exceed 256 KB
/// (ADRs 0008, 0017 and 0026).
///
/// Covers: story:6-296, sink:webhook, story:3-91
#[tokio::test]
async fn signed_batch_verifies_replay_preserves_id_and_256kb_cap_holds() {
    let clock = Clock::system();
    let receiver = Receiver::start(Vec::new()).await;
    let (signer, verifier) = test_signer_and_verifier();
    let sink = WebhookSink::new(
        "hooks",
        receiver.url(),
        signer,
        local_endpoint(clock),
        clock,
        WebhookConfig::default(),
    )
    .unwrap();

    // 4 Records of 100 KB each (~400 KB total) must split so no POST exceeds 256 KB.
    let big = "a".repeat(100 * 1024);
    let file = run_file(&[(
        "items",
        (1..=4)
            .map(|n| json!({ "n": n, "blob": big }))
            .collect::<Vec<_>>(),
    )]);
    let run = RunCopy {
        run_id: "webhook-run".to_owned(),
        run_epoch: 3,
    };
    let mut driver = new_driver(&receiver, clock, run.clone(), "items");
    assert_eq!(
        deliver_to(&mut driver, &file, &sink).await,
        Status::Complete
    );

    let now_secs =
        i64::try_from(clock.wall().duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap();
    let deliveries = receiver.deliveries();
    assert!(
        deliveries.len() >= 2,
        "400 KB batch must split into multiple <= 256 KB requests, got {}",
        deliveries.len()
    );
    let mut seen_numbers = Vec::new();
    for delivery in &deliveries {
        assert!(
            delivery.body.len() <= DEFAULT_MAX_BATCH_BYTES,
            "webhook body {} exceeded 256 KB cap",
            delivery.body.len()
        );
        let checked = verify_delivery(&verifier, delivery, now_secs);
        assert_eq!(checked["run_epoch"], json!(3));
        assert_eq!(checked["data"]["shape"], json!("batch"));
        for rec in checked["data"]["records"].as_array().unwrap() {
            seen_numbers.push(rec["number"].as_u64().unwrap());
        }
    }
    assert_eq!(seen_numbers, vec![1, 2, 3, 4]);

    // Replaying the same batch produces the exact same `webhook-id`.
    let first_id = deliveries[0].id.clone().unwrap();
    let first_batch_count = deliveries.len();
    let mut replay_driver = new_driver(&receiver, clock, run, "items");
    assert_eq!(
        deliver_to(&mut replay_driver, &file, &sink).await,
        Status::Complete
    );
    let after_replay = receiver.deliveries();
    assert_eq!(after_replay.len(), first_batch_count * 2);
    assert_eq!(
        after_replay[first_batch_count].id.as_deref(),
        Some(first_id.as_str())
    );
}

/// Thin webhook payloads carry the record range (`from`, `through`, `count`)
/// and a `fetch_url` inside the signed Standard Webhooks envelope (ADR 0026).
///
/// Covers: story:6-296, sink:webhook
#[tokio::test]
async fn thin_payload_carries_record_range_and_fetch_url() {
    let clock = Clock::system();
    let receiver = Receiver::start(Vec::new()).await;
    let (signer, verifier) = test_signer_and_verifier();
    let sink = WebhookSink::new(
        "hooks",
        receiver.url(),
        signer,
        local_endpoint(clock),
        clock,
        WebhookConfig {
            payload: WebhookPayload::Thin,
            max_batch_bytes: DEFAULT_MAX_BATCH_BYTES,
            fetch_base_url: "https://api.example.test".to_owned(),
            ..WebhookConfig::default()
        },
    )
    .unwrap();
    let file = run_file(&[(
        "products",
        vec![json!({ "id": 1 }), json!({ "id": 2 }), json!({ "id": 3 })],
    )]);
    let mut driver = new_driver(
        &receiver,
        clock,
        RunCopy {
            run_id: "thin-run".to_owned(),
            run_epoch: 2,
        },
        "products",
    );
    assert_eq!(
        deliver_to(&mut driver, &file, &sink).await,
        Status::Complete
    );

    let now_secs =
        i64::try_from(clock.wall().duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap();
    let deliveries = receiver.deliveries();
    assert_eq!(deliveries.len(), 1);
    let checked = verify_delivery(&verifier, &deliveries[0], now_secs);
    assert_eq!(checked["run_epoch"], json!(2));
    assert_eq!(checked["data"]["type"], json!("records.available"));
    assert_eq!(checked["data"]["run_id"], json!("thin-run"));
    assert_eq!(checked["data"]["dataset"], json!("products"));
    assert_eq!(checked["data"]["from"], json!(1));
    assert_eq!(checked["data"]["to"], json!(3));
    assert_eq!(checked["data"]["count"], json!(3));
    assert_eq!(
        checked["data"]["fetch_url"],
        json!("https://api.example.test/v1/runs/thin-run/datasets/products/records?from=1&to=3")
    );
    assert!(checked["data"].get("records").is_none());
    assert!(checked["data"].get("token").is_none());
}

/// Webhook retries follow the Standard Webhooks schedule (honouring
/// `Retry-After`) and HTTP 410 Gone pauses the Sink (ADR 0026).
///
/// Covers: story:6-296, sink:webhook
#[tokio::test]
async fn webhook_retries_follow_schedule_and_410_pauses_the_sink() {
    let clock = Clock::system();
    let receiver = Receiver::start(vec![
        ScriptedStatus {
            status: StatusCode::SERVICE_UNAVAILABLE,
            retry_after: Some("7".to_owned()),
        },
        ScriptedStatus {
            status: StatusCode::OK,
            retry_after: None,
        },
        ScriptedStatus {
            status: StatusCode::GONE,
            retry_after: None,
        },
    ])
    .await;
    let (signer, _) = test_signer_and_verifier();
    let sink = WebhookSink::new(
        "hooks",
        receiver.url(),
        signer,
        local_endpoint(clock),
        clock,
        WebhookConfig::default(),
    )
    .unwrap();
    let file = run_file(&[("items", vec![json!({ "id": 1 })])]);
    let mut driver = new_driver(
        &receiver,
        clock,
        RunCopy {
            run_id: "retry-webhook".to_owned(),
            run_epoch: 1,
        },
        "items",
    );

    // 1. 503 with Retry-After: 7 -> Behind with retry_in == 7 s.
    let first = deliver_to(&mut driver, &file, &sink).await;
    assert!(
        matches!(first, Status::Behind { retry_in, .. } if retry_in == Duration::from_secs(7)),
        "{first:?}"
    );

    // 2. Retry succeeds with HTTP 200 and preserves exact same webhook-id.
    assert_eq!(
        deliver_to(&mut driver, &file, &sink).await,
        Status::Complete
    );
    let deliveries = receiver.deliveries();
    assert_eq!(deliveries[0].id, deliveries[1].id);

    // 3. HTTP 410 Gone pauses the Sink immediately.
    let file_gone = run_file(&[("items", vec![json!({ "id": 99 })])]);
    let mut gone_driver = new_driver(
        &receiver,
        clock,
        RunCopy {
            run_id: "gone-webhook".to_owned(),
            run_epoch: 1,
        },
        "items",
    );
    let paused = deliver_to(&mut gone_driver, &file_gone, &sink).await;
    assert!(
        matches!(
            paused,
            Status::Paused {
                reason: PauseReason::Gone,
                ..
            }
        ),
        "{paused:?}"
    );
}

/// A webhook Sink with no `webhook.signing_secret` is refused at start with
/// `setting_invalid` naming `sinks.<name>.webhook.signing_secret`, while one
/// carrying a Secret reference is accepted (ADRs 0008 and 0026).
///
/// Covers: story:6-296, sink:webhook
#[test]
fn webhook_without_signing_secret_is_refused_at_start_with_setting_invalid() {
    let serde_json::Value::Object(missing_secret) = json!({
        "sinks": {
            "hooks": {
                "type": "webhook",
                "destination": "env:HOOK_URL",
                "datasets": ["pages"]
            }
        }
    }) else {
        unreachable!("object");
    };
    let layers = Layers {
        run: Values::read(SettingsLayer::Run, &missing_secret, Product::Foxhound).unwrap(),
        ..Layers::default()
    };
    let declared = [DatasetDeclaration {
        name: "pages".to_owned(),
        schema: None,
        key: Vec::new(),
    }];
    let own = BTreeSet::from(["hooks".to_owned()]);
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
    let refusal = Sinks::new()
        .check(&resolved, &declared, &own, &BTreeSet::new())
        .expect_err("webhook without signing_secret must be refused");
    assert_eq!(refusal.code(), "setting_invalid");
    assert!(
        refusal
            .message()
            .contains("sinks.hooks.webhook.signing_secret"),
        "{refusal}"
    );

    let serde_json::Value::Object(with_secret) = json!({
        "sinks": {
            "hooks": {
                "type": "webhook",
                "destination": "env:HOOK_URL",
                "datasets": ["pages"],
                "webhook": {
                    "signing_secret": "env:HOOK_SIGNING_KEY"
                }
            }
        }
    }) else {
        unreachable!("object");
    };
    let ok_layers = Layers {
        run: Values::read(SettingsLayer::Run, &with_secret, Product::Foxhound).unwrap(),
        ..Layers::default()
    };
    let ok_resolved = resolve(&ok_layers, Product::Foxhound, Product::Foxhound).unwrap();
    Sinks::new()
        .check(&ok_resolved, &declared, &own, &BTreeSet::new())
        .expect("webhook with signing_secret is accepted");
}

fn endpoint_with_policy(clock: Clock, no_private_endpoints: bool) -> NotificationEndpoint {
    let policy_val = if no_private_endpoints {
        json!({ "egress": { "no_private_endpoints": true } })
    } else {
        json!({})
    };
    let serde_json::Value::Object(policy) = policy_val else {
        unreachable!("object");
    };
    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(SettingsLayer::OperatorPolicy, &policy, Product::Foxhound)
                .unwrap(),
            ..Policy::default()
        },
        ..Layers::default()
    };
    let resolved = resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap();
    NotificationEndpoint::of(
        &resolved,
        clock,
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    )
}

fn assert_header_invalid(
    err: &goodfetch_engine::hostile_input::HeaderValueInvalid,
    raw_value: &str,
) {
    assert_eq!(err.error().code(), "header_value_invalid");
    assert!(
        !err.error().message().contains(raw_value),
        "error message must not echo header value"
    );
}

/// Every Sink and webhook header case in ADR 0067's committed hostile-input
/// table (CR, LF, CRLF, NUL) is refused before any connection with
/// `header_value_invalid` without repeating the hostile value; a plain header
/// is delivered intact (positive control).
///
/// Covers: story:4-113, error:header_value_invalid
#[tokio::test]
async fn hostile_header_values_in_sink_and_webhook_headers_are_refused() {
    let _env = TestEnv::new();
    let clock = Clock::system();
    let receiver = Receiver::start(Vec::new()).await;
    let tables = HostileTables::committed().unwrap();
    let cases: Vec<_> = tables
        .header_values
        .cases
        .iter()
        .filter(|case| {
            matches!(
                case.input.source,
                HeaderSource::Sink | HeaderSource::Webhook
            )
        })
        .collect();
    assert_eq!(cases.len(), 8, "expected 4 sink + 4 webhook cases");

    for case in &cases {
        let (signer, _) = test_signer_and_verifier();
        let config = WebhookConfig {
            headers: vec![(case.input.name.clone(), case.input.value.clone())],
            ..WebhookConfig::default()
        };
        match WebhookSink::new(
            "hooks",
            receiver.url(),
            signer,
            local_endpoint(clock),
            clock,
            config,
        ) {
            Err(WebhookError::HeaderInvalid(invalid)) => {
                assert_header_invalid(&invalid, &case.input.value);
            }
            other => panic!("expected HeaderInvalid for {}, got {other:?}", case.name),
        }

        if case.input.source == HeaderSource::Sink {
            match SmtpSink::from_url(
                "mail",
                "smtp://127.0.0.1:2525?from=sender@example.test",
                Some(&case.input.value),
                local_endpoint(clock),
            ) {
                Err(SmtpError::HeaderInvalid(invalid)) => {
                    assert_header_invalid(&invalid, &case.input.value);
                }
                other => panic!("expected HeaderInvalid for {}, got {other:?}", case.name),
            }
        }
    }
    assert!(receiver.deliveries().is_empty());

    let (signer, _) = test_signer_and_verifier();
    let sink = WebhookSink::new(
        "hooks",
        receiver.url(),
        signer,
        local_endpoint(clock),
        clock,
        WebhookConfig {
            headers: vec![("X-Note".to_owned(), "plain".to_owned())],
            ..WebhookConfig::default()
        },
    )
    .unwrap();
    let batch = Batch {
        run: RunCopy {
            run_id: "plain-header-run".to_owned(),
            run_epoch: 1,
        },
        dataset: "items".to_owned(),
        declared_schema: None,
        records: std::sync::Arc::from([Delivered {
            delivery_id: DeliveryId::new("plain-header-run", "hooks", "items", 1),
            number: 1,
            committed_at: "2026-11-28T00:00:00Z".to_owned(),
            value: json!({ "ok": true }),
            key: None,
        }]),
    };
    sink.send_batch(&batch, Duration::from_secs(10))
        .await
        .unwrap();
    let deliveries = receiver.deliveries();
    assert_eq!(deliveries.len(), 1);
    assert!(
        deliveries[0]
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-note") && v == "plain"),
        "expected X-Note: plain in {:?}",
        deliveries[0].headers
    );
}

/// Invalid HTTP header names/values that pass CR/LF/NUL validation fail at
/// `WebhookSink::new` with `HeaderSyntax` instead of panicking on delivery.
#[tokio::test]
async fn webhook_sink_rejects_invalid_http_header_syntax_at_construction() {
    let clock = Clock::system();
    let url = Url::parse("http://127.0.0.1:18080/hook").unwrap();
    for (bad_name, bad_value) in [
        ("Bad Name", "ok"),
        ("", "ok"),
        ("A:B", "ok"),
        ("X-Ctrl", "bad\x07value"),
    ] {
        let (signer, _) = test_signer_and_verifier();
        match WebhookSink::new(
            "hooks",
            url.clone(),
            signer,
            local_endpoint(clock),
            clock,
            WebhookConfig {
                headers: vec![(bad_name.to_owned(), bad_value.to_owned())],
                ..WebhookConfig::default()
            },
        ) {
            Err(WebhookError::HeaderSyntax(_)) => {}
            other => {
                panic!("expected HeaderSyntax for ({bad_name:?}, {bad_value:?}), got {other:?}")
            }
        }
    }
}

/// Sink webhooks sign under Standard Webhooks using the shared vectors' keys
/// (`v1` and `v2a`) carrying the delivery ID and `run_epoch` (ADRs 0008 and
/// 0017).
///
/// Covers: story:4-116
#[tokio::test]
async fn webhook_sink_signs_with_vector_keys() {
    let clock = Clock::system();
    let receiver = Receiver::start(Vec::new()).await;
    let vectors = webhook_signatures();
    let now_secs =
        i64::try_from(clock.wall().duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap();

    for vector_name in ["v1_published", "v2a_published"] {
        let vector = vectors
            .signed
            .iter()
            .find(|v| v.name == vector_name)
            .unwrap_or_else(|| panic!("missing shared vector {vector_name}"));
        let keys: Vec<SigningKey> = vector
            .keys
            .iter()
            .map(|k| SigningKey::from_secret(&SecretString::from(k.clone())).unwrap())
            .collect();
        let verifying: Vec<VerifyingKey> = keys.iter().map(SigningKey::verifying_key).collect();
        let ep = vector
            .endpoint
            .as_deref()
            .map(|id| EndpointId::new(id).unwrap());
        let signer = Signer::new(keys, ep.clone()).unwrap();
        let verifier = Verifier::new(verifying, ep).unwrap();

        let sink = WebhookSink::new(
            "hooks",
            receiver.url(),
            signer,
            endpoint_with_policy(clock, false),
            clock,
            WebhookConfig::default(),
        )
        .unwrap();
        let batch = Batch {
            run: RunCopy {
                run_id: format!("vec-{vector_name}"),
                run_epoch: 4,
            },
            dataset: "pages".to_owned(),
            declared_schema: None,
            records: std::sync::Arc::from([Delivered {
                delivery_id: DeliveryId::new(&format!("vec-{vector_name}"), "hooks", "pages", 1),
                number: 1,
                committed_at: "2026-11-28T00:00:00Z".to_owned(),
                value: json!({ "vector": vector_name }),
                key: None,
            }]),
        };
        sink.send_batch(&batch, Duration::from_secs(10))
            .await
            .unwrap();
        let latest = receiver.deliveries().pop().unwrap();
        let checked = verify_delivery(&verifier, &latest, now_secs);
        assert_eq!(checked["run_epoch"], json!(4));
        assert_eq!(
            latest.id.as_deref(),
            Some(format!("vec-{vector_name}/hooks/pages/1").as_str())
        );
    }
}

/// Sink webhooks are refused on private addresses under
/// `egress.no_private_endpoints` with `PrivateAddress` and zero connections
/// recorded, while a globally reachable public endpoint passes egress
/// judgement/probe under the same policy (ADR 0017).
///
/// Covers: story:4-113, setting:egress.no_private_endpoints
#[tokio::test]
async fn webhook_sink_enforces_no_private_endpoints() {
    let clock = Clock::system();
    let receiver = Receiver::start(Vec::new()).await;
    let (signer, _) = test_signer_and_verifier();
    let mut blocked_sink = WebhookSink::new(
        "hooks",
        receiver.url(),
        signer,
        endpoint_with_policy(clock, true),
        clock,
        WebhookConfig::default(),
    )
    .unwrap();
    let run = RunCopy {
        run_id: "blocked-run".to_owned(),
        run_epoch: 1,
    };
    let probe_err = blocked_sink
        .probe(&run)
        .expect_err("private webhook must fail probe under no_private_endpoints");
    assert_eq!(
        blocked_sink.map_failure(probe_err).egress_rule(),
        Some(EgressRule::PrivateAddress)
    );
    let batch = Batch {
        run: run.clone(),
        dataset: "pages".to_owned(),
        declared_schema: None,
        records: std::sync::Arc::from([Delivered {
            delivery_id: DeliveryId::new("blocked-run", "hooks", "pages", 1),
            number: 1,
            committed_at: "2026-11-28T00:00:00Z".to_owned(),
            value: json!({ "blocked": true }),
            key: None,
        }]),
    };
    let send_err = blocked_sink
        .send_batch(&batch, Duration::from_secs(10))
        .await
        .expect_err("private webhook must be refused under no_private_endpoints");
    assert_eq!(send_err.egress_rule(), Some(EgressRule::PrivateAddress));
    assert!(
        receiver.deliveries().is_empty(),
        "zero connections may reach private receiver when blocked"
    );

    let (signer, _) = test_signer_and_verifier();
    let mut public_sink = WebhookSink::new(
        "hooks",
        Url::parse("https://93.184.216.34/hook").unwrap(),
        signer,
        endpoint_with_policy(clock, true),
        clock,
        WebhookConfig::default(),
    )
    .unwrap();
    public_sink
        .probe(&run)
        .expect("public webhook endpoint must be allowed under no_private_endpoints");
}

const FINISH_LIFETIME_OP: Operation = Operation {
    name: "test.finish_lifetime",
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    ..SINK_PROBE
};

const FINISH_LIFETIME_RUN_ID: &str = "finish-lifetime-run";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CancelledStartCase {
    EndedOnly,
    Reused,
    LiveStill,
}

async fn send_jsonrpc(
    write: &mut transport::ConnectionWriter,
    id: u64,
    method: &str,
    params: Value,
) {
    let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
    write
        .write_all(format!("{request}\n").as_bytes())
        .await
        .unwrap();
}

async fn hello_and_start_run(
    write: &mut transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    run_id: &str,
) {
    send_jsonrpc(
        write,
        1,
        "hello",
        json!({
            "protocol_version": "0.1",
            "surface": "rust",
            "needs": "foxhound",
            "product_version": env!("CARGO_PKG_VERSION"),
        }),
    )
    .await;
    let _ = sink_reply(lines, 1).await;
    send_jsonrpc(write, 2, "run.start", json!({"run_id": run_id})).await;
    assert_eq!(sink_reply(lines, 2).await["started_as"], "new");
}

async fn deliver_for_run(
    context: &CallContext,
    run: &goodfetch_engine::runs::RunParts,
) -> (goodfetch_sink::Delivery, Arc<TaskOwner>) {
    let snapshot = context.engine().settings().snapshot().await;
    let settings = snapshot.resolved().unwrap();
    let daemon = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let host = goodfetch_sink::DeliveryHost {
        notification_turns: context.engine().notification_turns(),
        daemon: Some(Arc::clone(&daemon)),
        http_listener_origin: None,
        home_root: None,
    };
    let delivery =
        Sinks::new().deliver(run, settings, context.runs(), host, None, &BTreeSet::new());
    (delivery, daemon)
}

async fn commit_default_records(
    run: &goodfetch_engine::runs::RunParts,
    first: i64,
    records: Vec<Value>,
) {
    run.state
        .write(move |db| {
            crate::run_files::commit(db, "default", first, &records);
            Ok(())
        })
        .await
        .unwrap();
}

fn destination_records(dest: &std::path::Path) -> (bool, Vec<Value>) {
    if !dest.try_exists().unwrap() {
        return (false, Vec::new());
    }
    let conn = rusqlite::Connection::open(dest).unwrap();
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='records')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let records = if has_table {
        crate::run_files::rows(dest)
            .into_iter()
            .map(|row| row.record)
            .collect()
    } else {
        Vec::new()
    };
    (true, records)
}

async fn run_finish_lifetime_engine<F, Fut>(
    env: &TestEnv,
    clock: Clock,
    receivers: (&Receiver, &Receiver),
    dest: std::path::PathBuf,
    handler_fn: impl Fn(Value, CallContext) -> Fut + Send + Sync + 'static,
    drive: F,
) -> Value
where
    Fut: std::future::Future<Output = Result<Value, CallError>> + Send + 'static,
    F: FnOnce(
        transport::Connection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>>,
{
    let (ops, spare) = receivers;
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_notification::contribution())
        .with(goodfetch_sink::contribution())
        .with(
            Contribution::new("finish-lifetime-test")
                .with_run_state_tables(goodfetch_dataset::TABLES)
                .with_handler(Handler::new(&FINISH_LIFETIME_OP, handler_fn)),
        );
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
        channel: goodfetch_engine::Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition).unwrap();
    let deps = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        environment: [
            ("ORDERS".into(), dest.into_os_string()),
            ("OPS".into(), ops.url().as_str().into()),
            (
                "SPARE".into(),
                spare
                    .url()
                    .as_str()
                    .replace("127.0.0.1", "localhost")
                    .into(),
            ),
            ("SIGNING_KEY".into(), TEST_SIGNING_SECRET.into()),
        ]
        .into(),
        clock,
        entropy: goodfetch_engine::entropy::Entropy::seeded(env.seed()),
        blocking: BlockingPolicy::Inline,
        run_state_location: goodfetch_engine::home::RunStateLocation::default(),
        run_state: goodfetch_engine::run_state::RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
    };
    let (network, dialer) = transport::in_memory();
    HeldClock::run(async {
        let server = engine.run_attached(transport::Network::InMemory(network), deps);
        let client = async { drive(dialer.connect().await.unwrap()).await };
        let deadline = clock.now() + INTERVAL * 10;
        let (server_res, outcome) =
            tokio::time::timeout_at(deadline, async { tokio::join!(server, client) })
                .await
                .expect("finish lifetime test timed out on simulated clock");
        server_res.unwrap();
        assert!(clock.now() < deadline);
        outcome
    })
    .await
}

async fn finish_late_after_abort_and_reuse(
    context: CallContext,
    pause: Arc<ActivationPause>,
    dest: std::path::PathBuf,
    finished: bool,
) -> Result<Value, CallError> {
    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
    let run1 = context.runs().live(id.clone()).await.unwrap();
    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;

    delivery1.start().await.unwrap();
    assert_eq!(destination_records(&dest), (true, Vec::new()));

    pause.wait().await;
    let run2 = context.runs().live(id.clone()).await.unwrap();
    assert!(run1.end.is_decided());
    assert!(!run2.end.is_decided());
    commit_default_records(&run2, 1, vec![json!({"owner": "run-2"})]).await;
    assert_eq!(destination_records(&dest), (true, Vec::new()));

    delivery1.finish(finished).await;
    let ending = if finished {
        Ending::Finished(Vec::new())
    } else {
        Ending::Failed(goodfetch_protocol::run::EndingError {
            code: "limit_exceeded".to_owned(),
            message: "delayed limits.give refusal".to_owned(),
            details: serde_json::Map::new(),
        })
    };
    run1.end.end(ending).await;
    daemon1.wait().await;

    let (dest_exists, leaked_rows) = destination_records(&dest);
    let replacement = context.runs().live(id.clone()).await.ok();
    let replacement_live = replacement.is_some();
    if let Some(live_run2) = replacement {
        assert_eq!(
            context
                .runs()
                .progress(id.clone(), None)
                .await
                .unwrap()
                .epoch,
            1
        );
        assert!(!live_run2.end.is_decided());
        live_run2.end.end(Ending::Finished(Vec::new())).await;
        let ended = context.runs().ended(id.clone()).await.unwrap();
        assert_eq!(ended.lifecycle, Lifecycle::Finished);
        let report = context.runs().report(id).await.unwrap();
        assert_eq!(report.lifecycle, Lifecycle::Finished);
        assert!(report.error.is_none());
    }

    Ok(json!({
        "dest_exists": dest_exists,
        "leaked_rows": leaked_rows,
        "replacement_live": replacement_live,
    }))
}

/// Covers: `story:11-270`
#[rstest::rstest]
#[case::failed_stop(false)]
#[case::finished(true)]
fn late_finish_after_started_delivery_and_reuse_cannot_deliver_replacement_records(
    #[case] finished: bool,
) {
    let env = TestEnv::new();
    env.user_configuration(ALERT_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("late-finish.sqlite");
        let pause = Arc::new(ActivationPause::default());
        let handler_pause = Arc::clone(&pause);
        let handler_dest = dest.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                finish_late_after_abort_and_reuse(
                    context,
                    Arc::clone(&handler_pause),
                    handler_dest.clone(),
                    finished,
                )
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    hello_and_start_run(&mut write, &mut lines, FINISH_LIFETIME_RUN_ID).await;

                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    pause.ready.notified().await;

                    send_jsonrpc(
                        &mut write,
                        4,
                        "run.abort",
                        json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                    )
                    .await;
                    assert_eq!(sink_reply(&mut lines, 4).await["lifecycle"], "stopped");
                    send_jsonrpc(
                        &mut write,
                        5,
                        "run.discard",
                        json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                    )
                    .await;
                    let _ = sink_reply(&mut lines, 5).await;
                    send_jsonrpc(
                        &mut write,
                        6,
                        "run.start",
                        json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                    )
                    .await;
                    assert_eq!(sink_reply(&mut lines, 6).await["started_as"], "new");

                    pause.proceed.notify_one();
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "dest_exists": true,
                "leaked_rows": [],
                "replacement_live": true,
            })
        );
        assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
    });
}

async fn finish_after_cancelled_start(
    context: CallContext,
    pause: Arc<ActivationPause>,
    dest: std::path::PathBuf,
    case: CancelledStartCase,
) -> Result<Value, CallError> {
    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
    let run1 = context.runs().live(id.clone()).await.unwrap();
    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
    let delivery1 = Arc::new(delivery1);

    let start_owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let suspended = Arc::new(tokio::sync::Notify::new());
    let suspended_tx = Arc::clone(&suspended);
    let del_for_task = Arc::clone(&delivery1);
    let owner_token = start_owner.token().clone();
    start_owner.spawn(async move {
        let mut start_fut = std::pin::pin!(del_for_task.start());
        assert!(futures_util::poll!(&mut start_fut).is_pending());
        suspended_tx.notify_one();
        owner_token.cancelled().await;
    });
    suspended.notified().await;
    start_owner.stop().await;
    assert!(!dest.try_exists().unwrap());

    if case == CancelledStartCase::LiveStill {
        assert!(!run1.end.is_decided());
        commit_default_records(&run1, 1, vec![json!({"owner": "run-1"})]).await;
        delivery1.finish(false).await;
        let (dest_exists, leaked_rows) = destination_records(&dest);
        run1.end.end(Ending::Finished(Vec::new())).await;
        let ended = context.runs().ended(id).await.unwrap();
        assert_eq!(ended.lifecycle, Lifecycle::Finished);
        daemon1.wait().await;
        return Ok(json!({
            "dest_exists": dest_exists,
            "leaked_rows": leaked_rows,
            "replacement_live": false,
        }));
    }

    pause.wait().await;
    assert!(run1.end.is_decided());
    let run2 = if case == CancelledStartCase::Reused {
        let run2 = context.runs().live(id.clone()).await.unwrap();
        commit_default_records(&run2, 1, vec![json!({"owner": "run-2"})]).await;
        Some(run2)
    } else {
        None
    };
    assert!(!dest.try_exists().unwrap());

    delivery1.finish(false).await;
    run1.end
        .end(Ending::Failed(goodfetch_protocol::run::EndingError {
            code: "cancelled".to_owned(),
            message: "start owner cancelled".to_owned(),
            details: serde_json::Map::new(),
        }))
        .await;
    daemon1.wait().await;

    let (dest_exists, leaked_rows) = destination_records(&dest);
    let replacement_live = context.runs().live(id.clone()).await.is_ok();
    if let Some(live_run2) = run2
        && replacement_live
    {
        assert_eq!(
            context
                .runs()
                .progress(id.clone(), None)
                .await
                .unwrap()
                .epoch,
            1
        );
        live_run2.end.end(Ending::Finished(Vec::new())).await;
        let ended = context.runs().ended(id).await.unwrap();
        assert_eq!(ended.lifecycle, Lifecycle::Finished);
    }

    Ok(json!({
        "dest_exists": dest_exists,
        "leaked_rows": leaked_rows,
        "replacement_live": replacement_live,
    }))
}

/// Covers: `story:11-270`
#[rstest::rstest]
#[case::ended_only(CancelledStartCase::EndedOnly)]
#[case::reused(CancelledStartCase::Reused)]
#[case::live_still(CancelledStartCase::LiveStill)]
fn cancelled_start_owner_before_finish_cannot_open_destination_or_read_replacement(
    #[case] case: CancelledStartCase,
) {
    let env = TestEnv::new();
    env.user_configuration(ALERT_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("cancel-start.sqlite");
        let pause = Arc::new(ActivationPause::default());
        let handler_pause = Arc::clone(&pause);
        let handler_dest = dest.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                finish_after_cancelled_start(
                    context,
                    Arc::clone(&handler_pause),
                    handler_dest.clone(),
                    case,
                )
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    hello_and_start_run(&mut write, &mut lines, FINISH_LIFETIME_RUN_ID).await;

                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    if case != CancelledStartCase::LiveStill {
                        pause.ready.notified().await;
                        send_jsonrpc(
                            &mut write,
                            4,
                            "run.abort",
                            json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                        )
                        .await;
                        assert_eq!(sink_reply(&mut lines, 4).await["lifecycle"], "stopped");
                        if case == CancelledStartCase::Reused {
                            send_jsonrpc(
                                &mut write,
                                5,
                                "run.discard",
                                json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                            )
                            .await;
                            let _ = sink_reply(&mut lines, 5).await;
                            send_jsonrpc(
                                &mut write,
                                6,
                                "run.start",
                                json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                            )
                            .await;
                            assert_eq!(sink_reply(&mut lines, 6).await["started_as"], "new");
                        }
                        pause.proceed.notify_one();
                    }
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "dest_exists": false,
                "leaked_rows": [],
                "replacement_live": case == CancelledStartCase::Reused,
            })
        );
        assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
    });
}

/// Covers: `story:11-270`
#[rstest::rstest]
#[case::append_finished(false, true)]
#[case::append_graceful_stop(false, false)]
#[case::replace_finished(true, true)]
#[case::replace_graceful_stop(true, false)]
fn live_finish_delivers_committed_records_before_run_end(
    #[case] replace: bool,
    #[case] finished: bool,
) {
    let env = TestEnv::new();
    let config = if replace {
        ALERT_CONFIG.replace(
            "destination = \"env:ORDERS\"",
            "destination = \"env:ORDERS\"\nmode = \"replace\"\nkey = [\"seq\"]",
        )
    } else {
        ALERT_CONFIG.to_owned()
    };
    env.user_configuration(&config);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("live-finish.sqlite");
        let handler_dest = dest.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                let dest = handler_dest.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run = context.runs().live(id.clone()).await.unwrap();
                    let (delivery, daemon) = deliver_for_run(&context, &run).await;

                    delivery.start().await.unwrap();
                    commit_default_records(
                        &run,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                        ],
                    )
                    .await;
                    assert!(!run.end.is_decided());

                    delivery.finish(finished).await;
                    let (dest_exists, rows) = destination_records(&dest);

                    let ending = if finished {
                        Ending::Finished(Vec::new())
                    } else {
                        Ending::Stopped(StopReason::Pause)
                    };
                    run.end.end(ending).await;
                    let ended = context.runs().ended(id.clone()).await.unwrap();
                    let report = context.runs().report(id).await.unwrap();
                    daemon.wait().await;

                    let expected_lifecycle = if finished {
                        Lifecycle::Finished
                    } else {
                        Lifecycle::Stopped
                    };
                    assert_eq!(ended.lifecycle, expected_lifecycle);
                    assert_eq!(report.lifecycle, expected_lifecycle);
                    assert!(report.error.is_none());

                    Ok(json!({
                        "dest_exists": dest_exists,
                        "rows": rows,
                    }))
                }
            },
            |connection| {
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    hello_and_start_run(&mut write, &mut lines, FINISH_LIFETIME_RUN_ID).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        let expected_rows = if replace && !finished {
            Vec::new()
        } else {
            vec![
                json!({"owner": "run-1", "seq": 1}),
                json!({"owner": "run-1", "seq": 2}),
            ]
        };
        assert_eq!(
            outcome,
            json!({
                "dest_exists": true,
                "rows": expected_rows,
            })
        );
        assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
    });
}

const BACKLOG_CONFIG: &str = r#"
[settings.sinks.orders]
type = "sqlite"
datasets = ["default"]
destination = "env:ORDERS"
rate.per_second = 1
rate.burst = 1
batch.max_records = 1

[settings.notifications.channels.ops]
type = "webhook"
url = "env:OPS"
events = ["sink_failed"]
webhook.secret = "env:SIGNING_KEY"
"#;

async fn start_crawl_run(context: &CallContext, run_id: &str) -> goodfetch_engine::runs::RunParts {
    let id = RunId::parse(run_id).unwrap();
    let started = context
        .runs()
        .start(goodfetch_engine::runs::Start {
            run_id: Some(id),
            tags: goodfetch_protocol::run::Tags::default(),
            kind: goodfetch_protocol::run::RunKind::Crawl,
            needs: Product::Foxhound,
            inputs: std::collections::BTreeMap::new(),
            ended_by: goodfetch_engine::runs::EndedBy::Driver,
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
        .unwrap();
    match started {
        goodfetch_engine::runs::Started::New(parts) => parts,
        _ => panic!("expected Started::New for {run_id}"),
    }
}

fn sink_statuses_in_run(
    run: &goodfetch_engine::runs::RunParts,
) -> Vec<(String, goodfetch_protocol::foxhound::report::SinkStatus)> {
    let conn = rusqlite::Connection::open(run.identity.folder().join("run.sqlite")).unwrap();
    goodfetch_sink::report::reports(&conn)
        .unwrap()
        .into_iter()
        .map(|report| (report.name, report.status))
        .collect()
}

fn table_records(dest: &std::path::Path, table: &str) -> Vec<Value> {
    if !dest.try_exists().unwrap() {
        return Vec::new();
    }
    let conn = rusqlite::Connection::open(dest).unwrap();
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |row| row.get(0),
        )
        .unwrap();
    if !has_table {
        return Vec::new();
    }
    let cols = crate::run_files::user_columns(&conn, table);
    if cols.is_empty() {
        return Vec::new();
    }
    let select_cols = cols
        .iter()
        .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!("SELECT {select_cols} FROM \"{table}\" ORDER BY rowid");
    let mut stmt = conn.prepare(&sql).unwrap();
    stmt.query_map([], |row| crate::run_files::user_record_of(row, &cols, 0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap()
}

async fn send_hello(
    write: &mut transport::ConnectionWriter,
    lines: &mut tokio::io::Lines<BufReader<transport::ConnectionReader>>,
) {
    send_jsonrpc(
        write,
        1,
        "hello",
        json!({
            "protocol_version": "0.1",
            "surface": "rust",
            "needs": "foxhound",
            "product_version": env!("CARGO_PKG_VERSION"),
        }),
    )
    .await;
    let _ = sink_reply(lines, 1).await;
}

/// Daemon backlog delivery spawned by a live `Delivery::finish(true)` on a
/// `Behind` Sink must not read or deliver Records from a replacement Run
/// started under the same `RunId` after `run.discard`, nor overwrite the
/// replacement Run's stored report (`kind_parts["sinks"]`).
///
/// Covers: `story:6-292`, `story:11-270`
#[rstest::rstest]
#[case::run2_live(false)]
#[case::run2_ended(true)]
fn daemon_backlog_after_live_finish_true_and_discard_reuse(#[case] end_run2_first: bool) {
    let env = TestEnv::new();
    env.user_configuration(BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-reuse.sqlite");
        let pause = Arc::new(ActivationPause::default());
        let h_pause = Arc::clone(&pause);
        let h_dest = dest.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                let pause = Arc::clone(&h_pause);
                let dest = h_dest.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
                    delivery1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    assert_eq!(
                        destination_records(&dest).1,
                        vec![json!({"owner": "run-1", "seq": 1})]
                    );

                    delivery1.finish(true).await;
                    run1.end.end(Ending::Finished(Vec::new())).await;

                    // Client discards Run 1 before the 1s backlog retry wait elapses.
                    pause.wait().await;
                    let run2 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    commit_default_records(
                        &run2,
                        1,
                        vec![
                            json!({"owner": "run-2", "seq": 1}),
                            json!({"owner": "run-2", "seq": 2}),
                        ],
                    )
                    .await;
                    if end_run2_first {
                        run2.end.end(Ending::Finished(Vec::new())).await;
                        let before = context.runs().report(id.clone()).await.unwrap();
                        assert!(
                            before.kind_parts.get("sinks").is_none(),
                            "Run 2 had no Sinks of its own before stale backlog woke"
                        );
                    }

                    tokio::task::yield_now().await;
                    tokio::time::advance(Duration::from_secs(2)).await;
                    daemon1.wait().await;

                    let (_, dest_rows) = destination_records(&dest);
                    let leaked_run2_rows: Vec<Value> = dest_rows
                        .into_iter()
                        .filter(|row| row["owner"] == "run-2")
                        .collect();
                    let run2_report_sinks_corrupted = if end_run2_first {
                        let after = context.runs().report(id.clone()).await.unwrap();
                        after.kind_parts.get("sinks").is_some()
                    } else {
                        let live2 = context.runs().live(id.clone()).await.unwrap();
                        live2.end.end(Ending::Finished(Vec::new())).await;
                        let after = context.runs().report(id.clone()).await.unwrap();
                        assert_eq!(after.lifecycle, Lifecycle::Finished);
                        after.kind_parts.get("sinks").is_some()
                    };

                    Ok(json!({
                        "leaked_run2_rows": leaked_run2_rows,
                        "run2_report_sinks_corrupted": run2_report_sinks_corrupted,
                    }))
                }
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    pause.ready.notified().await;
                    send_jsonrpc(
                        &mut write,
                        4,
                        "run.discard",
                        json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                    )
                    .await;
                    let _ = sink_reply(&mut lines, 4).await;
                    pause.proceed.notify_one();
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "leaked_run2_rows": [],
                "run2_report_sinks_corrupted": false,
            })
        );
        assert!(ops.deliveries().is_empty() && spare.deliveries().is_empty());
    });
}

/// Even when replacement Run 2 configures the exact same Sink name (`orders`)
/// and enters `Behind` at the same `RunId`, `epoch = 1`, and paused clock tick,
/// Run 1's Daemon backlog must not read or deliver Run 2's Records while Run 2's
/// own Daemon backlog completes cleanly.
///
/// Covers: `story:6-292`, `story:11-270`
#[test]
fn daemon_backlog_ignores_replacement_run_with_same_sink_behind() {
    let env = TestEnv::new();
    env.user_configuration(BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-same-sink.sqlite");
        let pause = Arc::new(ActivationPause::default());
        let h_pause = Arc::clone(&pause);
        let h_dest = dest.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                let pause = Arc::clone(&h_pause);
                let dest = h_dest.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
                    delivery1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    delivery1.finish(true).await;
                    run1.end.end(Ending::Finished(Vec::new())).await;

                    pause.wait().await;
                    let run2 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let run2_values = Values::read(
                        SettingsLayer::UserConfiguration,
                        json!({
                            "sinks": {
                                "orders": {
                                    "type": "sqlite",
                                    "datasets": ["default"],
                                    "destination": "env:ORDERS",
                                    "target": "records_run2",
                                    "rate": { "per_second": 1, "burst": 1 },
                                    "batch": { "max_records": 1 },
                                }
                            }
                        })
                        .as_object()
                        .unwrap(),
                        Product::Foxhound,
                    )
                    .unwrap();
                    let run2_settings = resolve(
                        &Layers {
                            user_configuration: run2_values,
                            ..Layers::default()
                        },
                        Product::Foxhound,
                        Product::Foxhound,
                    )
                    .unwrap();
                    let daemon2 = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
                    let host2 = goodfetch_sink::DeliveryHost {
                        notification_turns: context.engine().notification_turns(),
                        daemon: Some(Arc::clone(&daemon2)),
                        http_listener_origin: None,
                        home_root: None,
                    };
                    let delivery2 = Sinks::new().deliver(
                        &run2,
                        &run2_settings,
                        context.runs(),
                        host2,
                        None,
                        &BTreeSet::new(),
                    );
                    delivery2.start().await.unwrap();
                    commit_default_records(
                        &run2,
                        1,
                        vec![
                            json!({"owner": "run-2", "seq": 1}),
                            json!({"owner": "run-2", "seq": 2}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run2)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    delivery2.finish(true).await;
                    run2.end.end(Ending::Finished(Vec::new())).await;

                    // Let both spawned backlog tasks register their timers before advancing.
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    daemon1.wait().await;
                    daemon2.wait().await;

                    let run1_rows = table_records(&dest, "records");
                    let run2_rows = table_records(&dest, "records_run2");
                    let report2 = context.runs().report(id).await.unwrap();
                    Ok(json!({
                        "run1_rows": run1_rows,
                        "run2_rows": run2_rows,
                        "run2_sink_status": report2.kind_parts["sinks"][0]["status"],
                    }))
                }
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    pause.ready.notified().await;
                    send_jsonrpc(
                        &mut write,
                        4,
                        "run.discard",
                        json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                    )
                    .await;
                    let _ = sink_reply(&mut lines, 4).await;
                    pause.proceed.notify_one();
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "run1_rows": [{"owner": "run-1", "seq": 1}],
                "run2_rows": [
                    {"owner": "run-2", "seq": 1},
                    {"owner": "run-2", "seq": 2},
                ],
                "run2_sink_status": "complete",
            })
        );
    });
}

/// Control: Daemon backlog delivery for an ended-but-not-discarded Run delivers
/// remaining Records across multiple retry passes (advancing maintenance epochs),
/// refreshes the stored Run report from `behind` to `complete`, and cleans up
/// its backlog ownership marker.
///
/// Covers: `story:6-292`
#[test]
fn daemon_backlog_delivers_ended_not_discarded_run_records_and_refreshes_report() {
    let env = TestEnv::new();
    env.user_configuration(BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-control.sqlite");
        let h_dest = dest.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                let dest = h_dest.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let run_folder = run1.identity.folder().to_path_buf();
                    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
                    delivery1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                            json!({"owner": "run-1", "seq": 3}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    delivery1.finish(true).await;
                    run1.end.end(Ending::Finished(Vec::new())).await;

                    let before = context.runs().report(id.clone()).await.unwrap();
                    assert_eq!(before.lifecycle, Lifecycle::Finished);
                    assert_eq!(before.kind_parts["sinks"][0]["status"], json!("behind"));
                    assert_eq!(
                        destination_records(&dest).1,
                        vec![json!({"owner": "run-1", "seq": 1})]
                    );

                    // Two 1-second retry waits deliver seq 2 (pass 1) and seq 3 (pass 2).
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    daemon1.wait().await;

                    let (_, rows) = destination_records(&dest);
                    let after = context.runs().report(id).await.unwrap();
                    let leftover_markers: Vec<String> = std::fs::read_dir(&run_folder)
                        .unwrap()
                        .filter_map(|entry| {
                            let name = entry.ok()?.file_name().to_string_lossy().into_owned();
                            name.starts_with('.').then_some(name)
                        })
                        .collect();

                    Ok(json!({
                        "rows": rows,
                        "status": after.kind_parts["sinks"][0]["status"],
                        "leftover_markers": leftover_markers,
                    }))
                }
            },
            |connection| {
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "rows": [
                    {"owner": "run-1", "seq": 1},
                    {"owner": "run-1", "seq": 2},
                    {"owner": "run-1", "seq": 3},
                ],
                "status": "complete",
                "leftover_markers": [],
            })
        );
    });
}

fn backlog_dotfiles_in(folder: &std::path::Path) -> Vec<String> {
    if !folder.exists() {
        return Vec::new();
    }
    let mut found: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().to_string_lossy().into_owned();
            name.starts_with(".sink-backlog-").then_some(name)
        })
        .collect();
    found.sort();
    found
}

async fn deliver_for_run_with_policy(
    context: &CallContext,
    run: &goodfetch_engine::runs::RunParts,
    policy: BlockingPolicy,
) -> (goodfetch_sink::Delivery, Arc<TaskOwner>) {
    let snapshot = context.engine().settings().snapshot().await;
    let settings = snapshot.resolved().unwrap();
    let daemon = Arc::new(TaskOwner::root(policy));
    let host = goodfetch_sink::DeliveryHost {
        notification_turns: context.engine().notification_turns(),
        daemon: Some(Arc::clone(&daemon)),
        http_listener_origin: None,
        home_root: None,
    };
    let delivery =
        Sinks::new().deliver(run, settings, context.runs(), host, None, &BTreeSet::new());
    (delivery, daemon)
}

async fn run_backlog_test_engine<F, Fut>(
    env: &TestEnv,
    clock: Clock,
    blocking: BlockingPolicy,
    use_held_clock: bool,
    extra_env: Vec<(String, std::ffi::OsString)>,
    handler_fn: impl Fn(Value, CallContext) -> Fut + Send + Sync + 'static,
    drive: F,
) -> Value
where
    Fut: std::future::Future<Output = Result<Value, CallError>> + Send + 'static,
    F: FnOnce(
        transport::Connection,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>>,
{
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_notification::contribution())
        .with(goodfetch_sink::contribution())
        .with(
            Contribution::new("backlog-regression")
                .with_run_state_tables(goodfetch_dataset::TABLES)
                .with_handler(Handler::new(&FINISH_LIFETIME_OP, handler_fn)),
        );
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
        channel: goodfetch_engine::Channel::CratesIo,
    };
    let engine = Engine::new(identity, &composition).unwrap();
    let mut environment: std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString> =
        std::collections::BTreeMap::new();
    environment.insert("SIGNING_KEY".into(), TEST_SIGNING_SECRET.into());
    for (k, v) in extra_env {
        environment.insert(k.into(), v);
    }
    let deps = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        environment,
        clock,
        entropy: goodfetch_engine::entropy::Entropy::seeded(env.seed()),
        blocking,
        run_state_location: goodfetch_engine::home::RunStateLocation::default(),
        run_state: goodfetch_engine::run_state::RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
    };
    let (network, dialer) = transport::in_memory();
    let run_both = async {
        let server = engine.run_attached(transport::Network::InMemory(network), deps);
        let client = async { drive(dialer.connect().await.unwrap()).await };
        let (server_res, outcome) = tokio::time::timeout(Duration::from_secs(30), async {
            tokio::join!(server, client)
        })
        .await
        .expect("backlog regression test timed out");
        server_res.unwrap();
        outcome
    };
    if use_held_clock {
        HeldClock::run(run_both).await
    } else {
        run_both.await
    }
}

struct ConditionalHold {
    match_substring: Mutex<Option<String>>,
    hold_status: Mutex<StatusCode>,
    default_status: Mutex<StatusCode>,
    held_body_response: Mutex<String>,
    default_body_response: Mutex<String>,
    received: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl ConditionalHold {
    fn new(default_status: StatusCode) -> Arc<Self> {
        Arc::new(Self {
            match_substring: Mutex::new(None),
            hold_status: Mutex::new(StatusCode::OK),
            default_status: Mutex::new(default_status),
            held_body_response: Mutex::new("held-reply".to_owned()),
            default_body_response: Mutex::new("default-reply".to_owned()),
            received: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }

    fn arm(&self, substring: &str, status: StatusCode, body: &str) {
        *self.match_substring.lock().unwrap() = Some(substring.to_owned());
        *self.hold_status.lock().unwrap() = status;
        body.clone_into(&mut self.held_body_response.lock().unwrap());
    }

    fn disarm(&self) {
        *self.match_substring.lock().unwrap() = None;
    }

    fn set_default(&self, status: StatusCode, body: &str) {
        *self.default_status.lock().unwrap() = status;
        body.clone_into(&mut self.default_body_response.lock().unwrap());
    }
}

struct ConditionalReceiver {
    address: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedDelivery>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ConditionalReceiver {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ConditionalReceiver {
    async fn start(control: Arc<ConditionalHold>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let cap = Arc::clone(&cap_clone);
                let ctrl = Arc::clone(&control);
                tokio::spawn(async move {
                    let service = service_fn(move |req: Request<Incoming>| {
                        let cap = Arc::clone(&cap);
                        let ctrl = Arc::clone(&ctrl);
                        async move {
                            let header = |name: &str| {
                                req.headers()
                                    .get(name)
                                    .and_then(|v| v.to_str().ok())
                                    .map(str::to_owned)
                            };
                            let id = header(ID_HEADER);
                            let timestamp = header(TIMESTAMP_HEADER);
                            let signature = header(SIGNATURE_HEADER);
                            let headers = req
                                .headers()
                                .iter()
                                .filter_map(|(k, v)| {
                                    Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned()))
                                })
                                .collect();
                            let body = req.into_body().collect().await.unwrap().to_bytes().to_vec();
                            let body_str = String::from_utf8_lossy(&body).into_owned();
                            cap.lock().unwrap().push(CapturedDelivery {
                                id,
                                timestamp,
                                signature,
                                headers,
                                body,
                            });
                            let should_hold = {
                                let guard = ctrl.match_substring.lock().unwrap();
                                guard.as_deref().is_some_and(|sub| body_str.contains(sub))
                            };
                            let (status, resp_body) = if should_hold {
                                ctrl.received.notify_one();
                                ctrl.release.notified().await;
                                let s = *ctrl.hold_status.lock().unwrap();
                                let b = ctrl.held_body_response.lock().unwrap().clone();
                                (s, b)
                            } else {
                                let s = *ctrl.default_status.lock().unwrap();
                                let b = ctrl.default_body_response.lock().unwrap().clone();
                                (s, b)
                            };
                            Ok::<_, hyper::Error>(
                                Response::builder()
                                    .status(status)
                                    .body(Full::new(Bytes::from(resp_body)))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        Self {
            address,
            captured,
            task,
        }
    }

    fn url(&self) -> Url {
        Url::parse(&format!("http://{}/hook", self.address)).unwrap()
    }

    fn deliveries(&self) -> Vec<CapturedDelivery> {
        self.captured.lock().unwrap().clone()
    }
}

const WEBHOOK_DEAD_LETTER_CONFIG: &str = r#"
[settings.sinks.hook]
type = "webhook"
datasets = ["default"]
destination = "env:HOOK_URL"
webhook.signing_secret = "env:SIGNING_KEY"
batch.max_records = 1
"#;

/// Regression 1: Discarding a Past Run and reusing the same `RunId` while a
/// calling Run's `retry_past_runs_dead_letters` HTTP retry is in flight must
/// neither delete Past Run 2's undelivered dead letter (on 200 OK) nor
/// overwrite its stored `record` JSON / attempt count (on 422).
///
/// Covers: `story:6-292`, `story:11-270`
#[rstest::rstest]
#[case::old_retry_succeeds_200(StatusCode::OK)]
#[case::old_retry_rejected_422(StatusCode::UNPROCESSABLE_ENTITY)]
fn past_run_dead_letter_retry_fences_discard_and_same_run_id_reuse(
    #[case] old_retry_status: StatusCode,
) {
    let env = TestEnv::new();
    env.user_configuration(WEBHOOK_DEAD_LETTER_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let control = ConditionalHold::new(StatusCode::UNPROCESSABLE_ENTITY);
        control.set_default(StatusCode::UNPROCESSABLE_ENTITY, "past-1-reject");
        let receiver = ConditionalReceiver::start(Arc::clone(&control)).await;
        let pause = Arc::new(ActivationPause::default());
        let h_pause = Arc::clone(&pause);
        let h_control = Arc::clone(&control);
        let hook_url = receiver.url();

        let outcome = run_backlog_test_engine(
            &env,
            Clock::paused(env.start_time()),
            BlockingPolicy::Threads,
            true,
            vec![("HOOK_URL".into(), hook_url.as_str().into())],
            move |_params, context| {
                let pause = Arc::clone(&h_pause);
                let control = Arc::clone(&h_control);
                async move {
                    let past_id = RunId::parse("past-dl-run").unwrap();
                    let caller_id = RunId::parse("caller-dl-run").unwrap();

                    let past1 = start_crawl_run(&context, past_id.as_str()).await;
                    let (del_past1, daemon_past1) =
                        deliver_for_run_with_policy(&context, &past1, BlockingPolicy::Threads)
                            .await;
                    del_past1.start().await.unwrap();
                    commit_default_records(
                        &past1,
                        1,
                        vec![json!({"owner": "past-1-DISCARDED", "seq": 1})],
                    )
                    .await;
                    del_past1.finish(true).await;
                    past1.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(past_id.clone()).await.unwrap();
                    drop(past1);
                    daemon_past1.wait().await;

                    let past1_report = context.runs().report(past_id.clone()).await.unwrap();
                    assert_eq!(past1_report.kind_parts["sinks"][0]["dead_letters"], json!(1));

                    control.set_default(StatusCode::UNPROCESSABLE_ENTITY, "past-2-reject");
                    control.arm("past-1-DISCARDED", old_retry_status, "old-retry-reply");

                    let caller = start_crawl_run(&context, caller_id.as_str()).await;
                    let (del_caller, daemon_caller) =
                        deliver_for_run_with_policy(&context, &caller, BlockingPolicy::Threads)
                            .await;
                    del_caller.start().await.unwrap();
                    control.received.notified().await;

                    pause.wait().await;

                    let past2 = start_crawl_run(&context, past_id.as_str()).await;
                    let past2_folder = past2.identity.folder().to_path_buf();
                    let (del_past2, daemon_past2) =
                        deliver_for_run_with_policy(&context, &past2, BlockingPolicy::Threads)
                            .await;
                    del_past2.start().await.unwrap();
                    commit_default_records(
                        &past2,
                        1,
                        vec![json!({"owner": "past-2-UNDELIVERED", "seq": 1})],
                    )
                    .await;
                    del_past2.finish(true).await;
                    past2.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(past_id.clone()).await.unwrap();
                    daemon_past2.wait().await;

                    let before_dl = {
                        let conn =
                            rusqlite::Connection::open(past2_folder.join("run.sqlite")).unwrap();
                        goodfetch_sink::dead_letters::list(&conn, "hook").unwrap()
                    };
                    assert_eq!(before_dl.len(), 1);
                    let expected_reason = before_dl[0].reason.clone();

                    control.set_default(StatusCode::OK, "caller-ok");
                    control.disarm();
                    control.release.notify_one();

                    del_caller.finish(true).await;
                    caller.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(caller_id).await.unwrap();
                    daemon_caller.wait().await;

                    let after_dl = {
                        let conn =
                            rusqlite::Connection::open(past2_folder.join("run.sqlite")).unwrap();
                        goodfetch_sink::dead_letters::list(&conn, "hook").unwrap()
                    };
                    let after_report = context.runs().report(past_id).await.unwrap();

                    Ok(json!({
                        "after_dl_count": after_dl.len(),
                        "after_dl_value": after_dl.first().map(|d| d.value.clone()),
                        "after_dl_attempts": after_dl.first().map(|d| d.attempts),
                        "reason_unchanged": after_dl.first().is_some_and(|d| d.reason == expected_reason),
                        "after_report_dead_letters": after_report.kind_parts["sinks"][0]["dead_letters"],
                    }))
                }
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    pause.ready.notified().await;
                    send_jsonrpc(
                        &mut write,
                        4,
                        "run.discard",
                        json!({"run_id": "past-dl-run"}),
                    )
                    .await;
                    let discard_reply = sink_reply(&mut lines, 4).await;
                    assert!(discard_reply.get("run_id").is_some());
                    pause.proceed.notify_one();
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "after_dl_count": 1,
                "after_dl_value": {"owner": "past-2-UNDELIVERED", "seq": 1},
                "after_dl_attempts": 1,
                "reason_unchanged": true,
                "after_report_dead_letters": 1,
            })
        );
    });
}

/// Regression 2: Reopening a Run in the same folder during Daemon backlog wait
/// (via `run.retry_failed` or `run.stop` + `run.resume`, even with no Sinks
/// configured in epoch 2) advances `run.live_epoch` and fences out stale
/// epoch-1 backlog delivery and SQLite mutations.
///
/// Covers: `story:6-292`, `story:11-270`
#[rstest::rstest]
#[case::retry_failed(false, true)]
#[case::stop_and_resume(true, false)]
fn daemon_backlog_fences_same_folder_reopen_during_wait(
    #[case] end_stopped: bool,
    #[case] retry_failed: bool,
) {
    let env = TestEnv::new();
    env.user_configuration(BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-reopen-fence.sqlite");
        let h_dest = dest.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                let dest = h_dest.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let run_folder = run1.identity.folder().to_path_buf();
                    let (del1, daemon1) = deliver_for_run(&context, &run1).await;
                    del1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1-epoch-1", "seq": 1}),
                            json!({"owner": "run-1-epoch-1", "seq": 2}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    del1.finish(true).await;
                    let first_ending = if end_stopped {
                        Ending::Stopped(StopReason::Pause)
                    } else {
                        Ending::Finished(Vec::new())
                    };
                    run1.end.end(first_ending).await;
                    let _ = context.runs().ended(id.clone()).await.unwrap();

                    let resumed = context
                        .runs()
                        .resume(goodfetch_engine::runs::Resume {
                            run_id: id.clone(),
                            checkpoint: None,
                            checkpoint_interval: None,
                            timeout: None,
                            settings: None,
                            retry_failed,
                            redeclared: goodfetch_engine::runs::ReopenRedeclared::ALL,
                            detached: false,
                            accept_plugin_change: Vec::new(),
                            accepted_by: None,
                        })
                        .await
                        .unwrap();
                    let goodfetch_engine::runs::Resumed::New {
                        run: run_reopened, ..
                    } = resumed
                    else {
                        panic!("expected Resumed::New");
                    };
                    assert!(run_reopened.state.epoch() >= 2);
                    commit_default_records(
                        &run_reopened,
                        3,
                        vec![json!({"owner": "run-1-epoch-2-no-sink", "seq": 3})],
                    )
                    .await;
                    run_reopened.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(id.clone()).await.unwrap();
                    let epoch_after_reopen_end: i64 = {
                        let conn =
                            rusqlite::Connection::open(run_folder.join("run.sqlite")).unwrap();
                        conn.query_row("SELECT epoch FROM run", [], |row| row.get(0))
                            .unwrap()
                    };

                    for _ in 0..5 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    daemon1.wait().await;

                    let epoch_after_stale_backlog: i64 = {
                        let conn =
                            rusqlite::Connection::open(run_folder.join("run.sqlite")).unwrap();
                        conn.query_row("SELECT epoch FROM run", [], |row| row.get(0))
                            .unwrap()
                    };
                    let (_, rows) = destination_records(&dest);
                    let leaked_epoch2_rows: Vec<Value> = rows
                        .iter()
                        .filter(|r| r["owner"] == "run-1-epoch-2-no-sink")
                        .cloned()
                        .collect();
                    Ok(json!({
                        "epoch_after_reopen_end": epoch_after_reopen_end,
                        "epoch_after_stale_backlog": epoch_after_stale_backlog,
                        "leaked_epoch2_rows": leaked_epoch2_rows,
                        "dotfiles": backlog_dotfiles_in(&run_folder),
                    }))
                }
            },
            |connection| {
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(outcome["leaked_epoch2_rows"], json!([]));
        assert_eq!(
            outcome["epoch_after_stale_backlog"],
            outcome["epoch_after_reopen_end"]
        );
        assert_eq!(outcome["dotfiles"], json!([]));
    });
}

/// Regression 3: SQLite-native backlog fencing creates zero `.sink-backlog-*`
/// dotfiles in the Run folder at any point during backlog wait, checkpoint
/// export, or multi-pass completion.
///
/// Covers: `story:6-292`
#[test]
fn daemon_backlog_checkpoint_and_multipass_leave_no_dotfiles() {
    let env = TestEnv::new();
    env.user_configuration(BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-no-dotfiles.sqlite");
        let cp_path = env.folder().join("backlog-checkpoint.sqlite");
        let h_dest = dest.clone();
        let h_cp = cp_path.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                let dest = h_dest.clone();
                let cp_path = h_cp.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let run_folder = run1.identity.folder().to_path_buf();
                    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
                    delivery1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                            json!({"owner": "run-1", "seq": 3}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    delivery1.finish(true).await;
                    run1.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(id.clone()).await.unwrap();

                    let dotfiles_during_wait = backlog_dotfiles_in(&run_folder);
                    let cp = context
                        .runs()
                        .checkpoint(id.clone(), Some(cp_path.clone()))
                        .await
                        .unwrap();
                    assert!(cp.size > 0);
                    let raw_cp = std::fs::read(&cp_path).unwrap();
                    let leaked_in_bytes = raw_cp
                        .windows(b".sink-backlog-".len())
                        .any(|w| w == b".sink-backlog-");

                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    daemon1.wait().await;

                    let (_, rows) = destination_records(&dest);
                    let after = context.runs().report(id).await.unwrap();
                    Ok(json!({
                        "dotfiles_during_wait": dotfiles_during_wait,
                        "dotfiles_after": backlog_dotfiles_in(&run_folder),
                        "leaked_in_bytes": leaked_in_bytes,
                        "rows": rows,
                        "status": after.kind_parts["sinks"][0]["status"],
                    }))
                }
            },
            |connection| {
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "dotfiles_during_wait": [],
                "dotfiles_after": [],
                "leaked_in_bytes": false,
                "rows": [
                    {"owner": "run-1", "seq": 1},
                    {"owner": "run-1", "seq": 2},
                    {"owner": "run-1", "seq": 3},
                ],
                "status": "complete",
            })
        );
    });
}

/// Regression 4: Once a calling Run is aborted (`end.is_decided()`),
/// `Driver::retry_dead_letters_while` stops before sending any remaining
/// past-Run dead-letter entries outbound and leaves the past Run untouched.
///
/// Covers: `story:6-292`, `story:11-270`
#[test]
fn calling_run_abort_stops_further_outbound_past_run_dead_letter_retries() {
    let env = TestEnv::new();
    env.user_configuration(WEBHOOK_DEAD_LETTER_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let control = ConditionalHold::new(StatusCode::UNPROCESSABLE_ENTITY);
        control.set_default(StatusCode::UNPROCESSABLE_ENTITY, "past-victim-reject");
        let receiver = ConditionalReceiver::start(Arc::clone(&control)).await;
        let pause = Arc::new(ActivationPause::default());
        let h_pause = Arc::clone(&pause);
        let h_control = Arc::clone(&control);
        let hook_url = receiver.url();

        let outcome = run_backlog_test_engine(
            &env,
            Clock::paused(env.start_time()),
            BlockingPolicy::Threads,
            true,
            vec![("HOOK_URL".into(), hook_url.as_str().into())],
            move |_params, context| {
                let pause = Arc::clone(&h_pause);
                let control = Arc::clone(&h_control);
                async move {
                    let past_id = RunId::parse("past-victim").unwrap();
                    let caller_id = RunId::parse("caller-reuse").unwrap();

                    let past = start_crawl_run(&context, past_id.as_str()).await;
                    let past_folder = past.identity.folder().to_path_buf();
                    let (del_past, daemon_past) =
                        deliver_for_run_with_policy(&context, &past, BlockingPolicy::Threads).await;
                    del_past.start().await.unwrap();
                    commit_default_records(
                        &past,
                        1,
                        vec![
                            json!({"owner": "victim-rec-1", "seq": 1}),
                            json!({"owner": "victim-rec-2", "seq": 2}),
                        ],
                    )
                    .await;
                    del_past.finish(true).await;
                    past.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(past_id.clone()).await.unwrap();
                    daemon_past.wait().await;

                    control.set_default(StatusCode::OK, "ok");
                    control.arm("victim-rec-1", StatusCode::OK, "ok");

                    let caller1 = start_crawl_run(&context, caller_id.as_str()).await;
                    let (del_caller1, daemon_caller1) =
                        deliver_for_run_with_policy(&context, &caller1, BlockingPolicy::Threads)
                            .await;
                    del_caller1.start().await.unwrap();
                    control.received.notified().await;

                    pause.ready.notify_one();
                    while !caller1.end.is_decided() {
                        tokio::task::yield_now().await;
                    }

                    control.disarm();
                    control.release.notify_one();

                    pause.proceed.notified().await;
                    del_caller1.finish(false).await;
                    daemon_caller1.wait().await;

                    let caller2 = start_crawl_run(&context, caller_id.as_str()).await;
                    commit_default_records(
                        &caller2,
                        1,
                        vec![json!({"owner": "caller-2", "seq": 1})],
                    )
                    .await;
                    caller2.end.end(Ending::Finished(Vec::new())).await;

                    let past_dl = {
                        let conn =
                            rusqlite::Connection::open(past_folder.join("run.sqlite")).unwrap();
                        goodfetch_sink::dead_letters::list(&conn, "hook").unwrap()
                    };
                    let past_report = context.runs().report(past_id).await.unwrap();
                    let caller2_report = context.runs().report(caller_id).await.unwrap();

                    Ok(json!({
                        "past_dl_count": past_dl.len(),
                        "past_report_dead_letters": past_report.kind_parts["sinks"][0]["dead_letters"],
                        "caller2_lifecycle": format!("{:?}", caller2_report.lifecycle),
                        "caller2_sinks": caller2_report.kind_parts.get("sinks"),
                    }))
                }
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    pause.ready.notified().await;
                    send_jsonrpc(
                        &mut write,
                        4,
                        "run.abort",
                        json!({"run_id": "caller-reuse"}),
                    )
                    .await;
                    assert_eq!(sink_reply(&mut lines, 4).await["lifecycle"], "stopped");
                    send_jsonrpc(
                        &mut write,
                        5,
                        "run.discard",
                        json!({"run_id": "caller-reuse"}),
                    )
                    .await;
                    let _ = sink_reply(&mut lines, 5).await;
                    pause.proceed.notify_one();
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        let victim2_calls = receiver
            .deliveries()
            .iter()
            .filter(|d| String::from_utf8_lossy(&d.body).contains("victim-rec-2"))
            .count();

        assert_eq!(
            outcome,
            json!({
                "past_dl_count": 2,
                "past_report_dead_letters": 2,
                "caller2_lifecycle": "Finished",
                "caller2_sinks": Value::Null,
            })
        );
        assert_eq!(
            victim2_calls, 1,
            "aborted Calling Run 1 must not send post-abort retry for victim-rec-2"
        );
    });
}

/// Regression 5: Transient `RunError::InUse` contention on the final backlog
/// pass retries in place and persists `Complete` once `run.lock` clears, while
/// `daemon.stop()` breaks out of the retry sleep promptly.
///
/// Covers: `story:6-292`
#[rstest::rstest]
#[case::recovers_after_release(false)]
#[case::exits_promptly_on_daemon_stop(true)]
fn daemon_backlog_retries_in_use_lock_contention_on_final_pass(#[case] stop_during_retry: bool) {
    let env = TestEnv::new();
    env.user_configuration(BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-in-use-retry.sqlite");
        let h_dest = dest.clone();

        let outcome = run_backlog_test_engine(
            &env,
            clock,
            BlockingPolicy::Inline,
            true,
            vec![
                ("ORDERS".into(), dest.into_os_string()),
                ("OPS".into(), ops.url().as_str().into()),
            ],
            move |_params, context| {
                let dest = h_dest.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let run_folder = run1.identity.folder().to_path_buf();
                    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
                    delivery1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    delivery1.finish(true).await;
                    run1.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(id.clone()).await.unwrap();

                    let lock_file = std::fs::OpenOptions::new()
                        .create(true)
                        .truncate(false)
                        .write(true)
                        .open(run_folder.join("run.lock"))
                        .unwrap();
                    lock_file.try_lock().unwrap();

                    // Advance past 1s backlog wake + all 5 `retried` sleeps in `Editing::lock`
                    // so attempt 0 returns `RunError::InUse`.
                    for _ in 0..6 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    for _ in 0..8 {
                        tokio::task::yield_now().await;
                    }
                    if stop_during_retry {
                        daemon1.token().cancel();
                        for _ in 0..2 {
                            tokio::task::yield_now().await;
                            tokio::time::advance(Duration::from_secs(1)).await;
                        }
                        daemon1.wait().await;
                        drop(lock_file);
                    } else {
                        drop(lock_file);
                        for _ in 0..8 {
                            tokio::task::yield_now().await;
                            tokio::time::advance(Duration::from_secs(1)).await;
                        }
                        daemon1.wait().await;
                    }

                    let (_, rows) = destination_records(&dest);
                    let after = context.runs().report(id).await.unwrap();
                    Ok(json!({
                        "row_count": rows.len(),
                        "status": after.kind_parts["sinks"][0]["status"],
                        "dotfiles": backlog_dotfiles_in(&run_folder),
                    }))
                }
            },
            |connection| {
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(outcome["row_count"], json!(2));
        assert_eq!(outcome["dotfiles"], json!([]));
        if stop_during_retry {
            assert_eq!(outcome["status"], json!("behind"));
        } else {
            assert_eq!(outcome["status"], json!("complete"));
        }
    });
}

/// Regression 6: Dropping `Delivery::finish(true)` mid-flight leaves zero
/// orphaned dotfiles or dangling state, and `run.checkpoint` / `run.discard`
/// both succeed cleanly afterwards.
///
/// Covers: `story:6-292`
#[rstest::rstest]
#[case::drop_on_first_spawn_step(false)]
#[case::drop_after_two_polls(true)]
fn cancelled_delivery_finish_leaves_no_orphaned_dotfiles(#[case] drop_after_two_polls: bool) {
    let env = TestEnv::new();
    env.user_configuration(BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let ops = Receiver::start(vec![]).await;
        let spare = Receiver::start(vec![]).await;
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-cancelled-finish.sqlite");
        let cp_path = env.folder().join("cancelled-finish-cp.sqlite");
        let pause = Arc::new(ActivationPause::default());
        let h_pause = Arc::clone(&pause);
        let h_cp = cp_path.clone();

        let outcome = run_finish_lifetime_engine(
            &env,
            clock,
            (&ops, &spare),
            dest,
            move |_params, context| {
                let pause = Arc::clone(&h_pause);
                let cp_path = h_cp.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let run_folder = run1.identity.folder().to_path_buf();
                    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
                    delivery1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }

                    {
                        let mut fut = std::pin::pin!(delivery1.finish(true));
                        let max_polls = if drop_after_two_polls { 2 } else { 1 };
                        for _ in 0..max_polls {
                            if futures_util::poll!(&mut fut).is_ready() {
                                break;
                            }
                            tokio::task::yield_now().await;
                            if !backlog_dotfiles_in(&run_folder).is_empty() {
                                break;
                            }
                        }
                    }

                    run1.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(id.clone()).await.unwrap();
                    for _ in 0..4 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    daemon1.wait().await;

                    let dotfiles = backlog_dotfiles_in(&run_folder);
                    let cp = context.runs().checkpoint(id, Some(cp_path)).await.unwrap();
                    pause.wait().await;

                    Ok(json!({
                        "dotfiles": dotfiles,
                        "checkpoint_size_positive": cp.size > 0,
                        "folder_exists_after_discard": run_folder.exists(),
                    }))
                }
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    pause.ready.notified().await;
                    send_jsonrpc(
                        &mut write,
                        4,
                        "run.discard",
                        json!({"run_id": FINISH_LIFETIME_RUN_ID}),
                    )
                    .await;
                    let discard_reply = sink_reply(&mut lines, 4).await;
                    assert!(discard_reply.get("run_id").is_some());
                    pause.proceed.notify_one();
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "dotfiles": [],
                "checkpoint_size_positive": true,
                "folder_exists_after_discard": false,
            })
        );
    });
}

const MULTI_SINK_REPLACE_BACKLOG_CONFIG: &str = r#"
[settings.sinks.alpha]
type = "sqlite"
datasets = ["default"]
destination = "env:ORDERS"
target = "alpha_target"
mode = "replace"
key = ["seq"]
rate.per_second = 1
rate.burst = 1
batch.max_records = 1

[settings.sinks.beta]
type = "sqlite"
datasets = ["default"]
destination = "env:ORDERS"
target = "beta_target"
mode = "append"
rate.per_second = 1
rate.burst = 1
batch.max_records = 1
"#;

/// Sibling Sinks of one Run (`replace` + `append`, with no Notification
/// channels subscribed) serialize post-Run `persist_backlog_pass` edits via
/// `ended_edit`, complete across multiple passes, swap `replace` once on the
/// final pass, and leave zero dotfiles.
///
/// Covers: `story:6-292`
#[test]
fn daemon_backlog_multipass_replace_and_append_sinks_serialize_ended_edits() {
    let env = TestEnv::new();
    env.user_configuration(MULTI_SINK_REPLACE_BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-multi-replace.sqlite");
        let h_dest = dest.clone();

        let outcome = run_backlog_test_engine(
            &env,
            clock,
            BlockingPolicy::Inline,
            true,
            vec![("ORDERS".into(), dest.into_os_string())],
            move |_params, context| {
                let dest = h_dest.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let run_folder = run1.identity.folder().to_path_buf();
                    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
                    delivery1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                            json!({"owner": "run-1", "seq": 3}),
                            json!({"owner": "run-1", "seq": 4}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![
                            (
                                "alpha".to_owned(),
                                goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                            ),
                            (
                                "beta".to_owned(),
                                goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                            ),
                        ]
                    {
                        tokio::task::yield_now().await;
                    }
                    delivery1.finish(true).await;
                    run1.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(id.clone()).await.unwrap();

                    assert_eq!(table_records(&dest, "alpha_target"), Vec::<Value>::new());
                    assert_eq!(table_records(&dest, "beta_target").len(), 1);
                    assert_eq!(backlog_dotfiles_in(&run_folder), Vec::<String>::new());

                    for _ in 0..8 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    daemon1.wait().await;

                    let report = context.runs().report(id).await.unwrap();
                    Ok(json!({
                        "alpha_target": table_records(&dest, "alpha_target"),
                        "beta_target": table_records(&dest, "beta_target"),
                        "alpha_status": report.kind_parts["sinks"][0]["status"],
                        "beta_status": report.kind_parts["sinks"][1]["status"],
                        "dotfiles": backlog_dotfiles_in(&run_folder),
                    }))
                }
            },
            |connection| {
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        let expected_rows = json!([
            {"owner": "run-1", "seq": 1},
            {"owner": "run-1", "seq": 2},
            {"owner": "run-1", "seq": 3},
            {"owner": "run-1", "seq": 4},
        ]);
        assert_eq!(
            outcome,
            json!({
                "alpha_target": expected_rows,
                "beta_target": expected_rows,
                "alpha_status": "complete",
                "beta_status": "complete",
                "dotfiles": [],
            })
        );
    });
}

const KEYED_BACKLOG_CONFIG: &str = r#"
[settings.sinks.orders]
type = "sqlite"
datasets = ["default"]
destination = "env:ORDERS"
mode = "upsert"
key = ["seq"]
rate.per_second = 1
rate.burst = 1
batch.max_records = 1
"#;

/// Regression 7: When a read-only SQLite transaction holds a WAL snapshot
/// across `Editing::truncate_with_retry` so `Runs::update_ended_if` returns
/// `Err(RunError::InUse)` after `write_backlog_state` has already committed,
/// `persist_backlog_pass` must not re-run `write_backlog_state` (neither
/// incrementing `sink_dead_letters.attempts` nor duplicating
/// `sink_notifications`).
///
/// Covers: `story:6-292`, `story:11-270`
#[test]
fn daemon_backlog_post_commit_in_use_does_not_duplicate_dead_letters_or_notifications() {
    let env = TestEnv::new();
    env.user_configuration(KEYED_BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let clock = Clock::paused(env.start_time());
        let dest = env.folder().join("backlog-post-commit-in-use.sqlite");
        let h_dest = dest.clone();

        let outcome = run_backlog_test_engine(
            &env,
            clock,
            BlockingPolicy::Inline,
            true,
            vec![("ORDERS".into(), dest.into_os_string())],
            move |_params, context| {
                let dest = h_dest.clone();
                async move {
                    let id = RunId::parse(FINISH_LIFETIME_RUN_ID).unwrap();
                    let run1 = start_crawl_run(&context, FINISH_LIFETIME_RUN_ID).await;
                    let run_folder = run1.identity.folder().to_path_buf();
                    let (delivery1, daemon1) = deliver_for_run(&context, &run1).await;
                    delivery1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "run-1", "seq": 1}),
                            json!({"owner": "run-1", "seq": 2}),
                            json!({"owner": "run-1"}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "orders".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    delivery1.finish(true).await;
                    run1.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(id.clone()).await.unwrap();

                    // Confirm the backlog pass has not yet written any dead
                    // letter or `sink_recovered` notification before we hold a
                    // read-only WAL snapshot.
                    {
                        let conn =
                            rusqlite::Connection::open(run_folder.join("run.sqlite")).unwrap();
                        assert_eq!(
                            goodfetch_sink::dead_letters::list(&conn, "orders").unwrap(),
                            Vec::new()
                        );
                        let before_events: Vec<String> =
                            goodfetch_sink::report::list_notifications(&conn)
                                .unwrap()
                                .into_iter()
                                .map(|(_, event, _)| event)
                                .collect();
                        assert_eq!(before_events, vec!["sink_behind".to_owned()]);
                    }

                    // Hold a read-only SQLite transaction without holding
                    // `run.lock`: `write_backlog_state` commits new WAL frames,
                    // then `Editing::truncate_with_retry` fails with
                    // `RunError::InUse` because `PRAGMA wal_checkpoint(TRUNCATE)`
                    // cannot pass this reader's WAL snapshot.
                    let wal_reader = rusqlite::Connection::open_with_flags(
                        run_folder.join("run.sqlite"),
                        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                    )
                    .unwrap();
                    wal_reader
                        .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM run;")
                        .unwrap();

                    // Advance past the 1s backlog wake, all 5 `truncate_with_retry`
                    // sleeps (~1s total), and `persist_in_use_delay(0)` (250ms).
                    for _ in 0..8 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    let wal_blocked = std::fs::metadata(run_folder.join("run.sqlite-wal"))
                        .is_ok_and(|meta| meta.len() > 0);
                    drop(wal_reader);

                    for _ in 0..8 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    daemon1.wait().await;

                    let (dead_letter_attempts, notification_events) = {
                        let conn =
                            rusqlite::Connection::open(run_folder.join("run.sqlite")).unwrap();
                        let attempts: Vec<u64> =
                            goodfetch_sink::dead_letters::list(&conn, "orders")
                                .unwrap()
                                .into_iter()
                                .map(|entry| entry.attempts)
                                .collect();
                        let events: Vec<String> = goodfetch_sink::report::list_notifications(&conn)
                            .unwrap()
                            .into_iter()
                            .map(|(_, event, _)| event)
                            .collect();
                        (attempts, events)
                    };
                    let (_, rows) = destination_records(&dest);
                    let report = context.runs().report(id).await.unwrap();
                    Ok(json!({
                        "wal_blocked": wal_blocked,
                        "dead_letter_attempts": dead_letter_attempts,
                        "notification_events": notification_events,
                        "rows": rows,
                        "status": report.kind_parts["sinks"][0]["status"],
                        "report_dead_letters": report.kind_parts["sinks"][0]["dead_letters"],
                    }))
                }
            },
            |connection| {
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        assert_eq!(
            outcome,
            json!({
                "wal_blocked": true,
                "dead_letter_attempts": [1],
                "notification_events": ["sink_behind", "sink_recovered"],
                "rows": [
                    {"owner": "run-1", "seq": 1},
                    {"owner": "run-1", "seq": 2},
                ],
                "status": "complete_with_rejections",
                "report_dead_letters": 1,
            })
        );
    });
}

const WEBHOOK_MIDPASS_BACKLOG_CONFIG: &str = r#"
[settings.sinks.hook]
type = "webhook"
datasets = ["default"]
destination = "env:HOOK_URL"
webhook.signing_secret = "env:SIGNING_KEY"
rate.per_second = 1
rate.burst = 3
batch.max_records = 1
"#;

#[derive(Clone, Copy)]
enum MidPassFenceAction {
    DiscardUnlinked,
    DiscardAndStartGen2,
    ReopenRetryFailed,
}

/// Regression 8: While `deliver_backlog` is mid-pass inside `deliver_pass_while`
/// (Chunk 1 in outbound HTTP flight, Chunks 2 and 3 ready with token-bucket
/// headroom), breaking the Run's fence via `run.discard` (unlinked `run.sqlite`,
/// with or without a Gen2 replacement under the same `RunId`) or same-inode
/// `run.retry_failed` (`live_epoch` bump) must stop immediately before sending
/// Chunk 2 or Chunk 3 outbound.
///
/// Covers: `story:6-292`, `story:11-270`
#[rstest::rstest]
#[case::discard_unlinked(MidPassFenceAction::DiscardUnlinked)]
#[case::discard_and_start_gen2(MidPassFenceAction::DiscardAndStartGen2)]
#[case::reopen_retry_failed(MidPassFenceAction::ReopenRetryFailed)]
fn daemon_backlog_mid_pass_fence_stops_outbound_chunks_on_discard_replace_and_reopen(
    #[case] action: MidPassFenceAction,
) {
    let env = TestEnv::new();
    env.user_configuration(WEBHOOK_MIDPASS_BACKLOG_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let control = ConditionalHold::new(StatusCode::OK);
        control.set_default(StatusCode::OK, "ok");
        let receiver = ConditionalReceiver::start(Arc::clone(&control)).await;
        let pause = Arc::new(ActivationPause::default());
        let h_pause = Arc::clone(&pause);
        let h_control = Arc::clone(&control);
        let hook_url = receiver.url();
        let needs_discard = matches!(
            action,
            MidPassFenceAction::DiscardUnlinked | MidPassFenceAction::DiscardAndStartGen2
        );

        let outcome = run_backlog_test_engine(
            &env,
            Clock::paused(env.start_time()),
            BlockingPolicy::Threads,
            true,
            vec![("HOOK_URL".into(), hook_url.as_str().into())],
            move |_params, context| {
                let pause = Arc::clone(&h_pause);
                let control = Arc::clone(&h_control);
                async move {
                    let id = RunId::parse("midpass-backlog").unwrap();
                    let run1 = start_crawl_run(&context, id.as_str()).await;
                    let run_folder = run1.identity.folder().to_path_buf();
                    let (del1, daemon1) =
                        deliver_for_run_with_policy(&context, &run1, BlockingPolicy::Threads).await;
                    del1.start().await.unwrap();
                    commit_default_records(
                        &run1,
                        1,
                        vec![
                            json!({"owner": "midpass-rec-1", "seq": 1}),
                            json!({"owner": "midpass-rec-2", "seq": 2}),
                            json!({"owner": "midpass-rec-3", "seq": 3}),
                            json!({"owner": "midpass-rec-4", "seq": 4}),
                        ],
                    )
                    .await;
                    while sink_statuses_in_run(&run1)
                        != vec![(
                            "hook".to_owned(),
                            goodfetch_protocol::foxhound::report::SinkStatus::Behind,
                        )]
                    {
                        tokio::task::yield_now().await;
                    }
                    del1.finish(true).await;
                    // Advance past the 1 s retry wait and refill all 3 burst
                    // tokens while `run1` is still live (keeping `HeldClock`
                    // continuously active so real I/O and blocking threads can
                    // never trigger paused-clock auto-advance), so
                    // `deliver_backlog` wakes from `clock.sleep(1s)` and parks
                    // on `run_reader.changed()` with full burst headroom.
                    for _ in 0..3 {
                        tokio::task::yield_now().await;
                        tokio::time::advance(Duration::from_secs(1)).await;
                    }
                    tokio::task::yield_now().await;

                    control.arm("midpass-rec-1", StatusCode::OK, "chunk-1-ok");
                    run1.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(id.clone()).await.unwrap();
                    drop(run1);
                    control.received.notified().await;

                    let mut epoch_after_reopen_end: Option<i64> = None;
                    match action {
                        MidPassFenceAction::DiscardUnlinked => {
                            pause.wait().await;
                        }
                        MidPassFenceAction::DiscardAndStartGen2 => {
                            pause.wait().await;
                            let run2 = start_crawl_run(&context, id.as_str()).await;
                            commit_default_records(
                                &run2,
                                1,
                                vec![json!({"owner": "gen2-rec-1", "seq": 1})],
                            )
                            .await;
                            run2.end.end(Ending::Finished(Vec::new())).await;
                            let _ = context.runs().ended(id.clone()).await.unwrap();
                        }
                        MidPassFenceAction::ReopenRetryFailed => {
                            let resumed = context
                                .runs()
                                .resume(goodfetch_engine::runs::Resume {
                                    run_id: id.clone(),
                                    checkpoint: None,
                                    checkpoint_interval: None,
                                    timeout: None,
                                    settings: None,
                                    retry_failed: true,
                                    redeclared: goodfetch_engine::runs::ReopenRedeclared::ALL,
                                    detached: false,
                                    accept_plugin_change: Vec::new(),
                                    accepted_by: None,
                                })
                                .await
                                .unwrap();
                            let goodfetch_engine::runs::Resumed::New {
                                run: run_reopened, ..
                            } = resumed
                            else {
                                panic!("expected Resumed::New");
                            };
                            assert!(run_reopened.state.epoch() >= 2);
                            commit_default_records(
                                &run_reopened,
                                5,
                                vec![json!({"owner": "epoch2-rec-1", "seq": 5})],
                            )
                            .await;
                            run_reopened.end.end(Ending::Finished(Vec::new())).await;
                            let _ = context.runs().ended(id.clone()).await.unwrap();
                            let conn =
                                rusqlite::Connection::open(run_folder.join("run.sqlite")).unwrap();
                            let epoch: i64 = conn
                                .query_row("SELECT epoch FROM run", [], |row| row.get(0))
                                .unwrap();
                            epoch_after_reopen_end = Some(epoch);
                        }
                    }

                    control.disarm();
                    control.release.notify_one();
                    daemon1.wait().await;

                    let dotfiles = backlog_dotfiles_in(&run_folder);
                    let extra = match action {
                        MidPassFenceAction::DiscardUnlinked => json!({
                            "folder_exists": run_folder.exists(),
                        }),
                        MidPassFenceAction::DiscardAndStartGen2 => {
                            let report = context.runs().report(id).await.unwrap();
                            json!({
                                "gen2_sinks": report.kind_parts.get("sinks"),
                            })
                        }
                        MidPassFenceAction::ReopenRetryFailed => {
                            let conn =
                                rusqlite::Connection::open(run_folder.join("run.sqlite")).unwrap();
                            let epoch_after: i64 = conn
                                .query_row("SELECT epoch FROM run", [], |row| row.get(0))
                                .unwrap();
                            json!({
                                "epoch_unchanged": Some(epoch_after) == epoch_after_reopen_end,
                            })
                        }
                    };
                    Ok(json!({
                        "dotfiles": dotfiles,
                        "extra": extra,
                    }))
                }
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    if needs_discard {
                        pause.ready.notified().await;
                        send_jsonrpc(
                            &mut write,
                            4,
                            "run.discard",
                            json!({"run_id": "midpass-backlog"}),
                        )
                        .await;
                        let reply = sink_reply(&mut lines, 4).await;
                        assert!(reply.get("run_id").is_some());
                        pause.proceed.notify_one();
                    }
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        let deliveries = receiver.deliveries();
        let count_matching = |needle: &str| {
            deliveries
                .iter()
                .filter(|d| String::from_utf8_lossy(&d.body).contains(needle))
                .count()
        };
        assert_eq!(count_matching("midpass-rec-1"), 2);
        assert_eq!(
            count_matching("midpass-rec-2"),
            1,
            "midpass-rec-2 must not be sent outbound after fence broke"
        );
        assert_eq!(
            count_matching("midpass-rec-3"),
            1,
            "midpass-rec-3 must not be sent outbound after fence broke"
        );
        assert_eq!(count_matching("midpass-rec-4"), 0);
        assert_eq!(count_matching("gen2-rec-1"), 0);
        assert_eq!(count_matching("epoch2-rec-1"), 0);
        assert_eq!(outcome["dotfiles"], json!([]));
        match action {
            MidPassFenceAction::DiscardUnlinked => {
                assert_eq!(outcome["extra"], json!({"folder_exists": false}));
            }
            MidPassFenceAction::DiscardAndStartGen2 => {
                assert_eq!(outcome["extra"], json!({"gen2_sinks": Value::Null}));
            }
            MidPassFenceAction::ReopenRetryFailed => {
                assert_eq!(outcome["extra"], json!({"epoch_unchanged": true}));
            }
        }
    });
}

#[derive(Clone, Copy)]
enum PastRunMidBatchAction {
    DiscardUnlinked,
    DiscardAndStartGen2,
    ReopenRetryFailed,
    StoppedIntact,
}

/// Regression 9: While `retry_past_run_dead_letters` is mid-batch inside
/// `retry_dead_letters_while` (entry 1 in outbound HTTP flight, entries 2 and 3
/// queued next), discarding or reopening `past_run` (`run.discard`, optional
/// Gen2 replacement, or `run.retry_failed`) must stop immediately before sending
/// entry 2 or entry 3 outbound, while an intact `Stopped` past Run still retries
/// and clears all its dead letters.
///
/// Covers: `story:6-292`, `story:11-270`
#[rstest::rstest]
#[case::discard_unlinked(PastRunMidBatchAction::DiscardUnlinked)]
#[case::discard_and_start_gen2(PastRunMidBatchAction::DiscardAndStartGen2)]
#[case::reopen_retry_failed(PastRunMidBatchAction::ReopenRetryFailed)]
#[case::stopped_past_run_intact_retries_all(PastRunMidBatchAction::StoppedIntact)]
fn past_run_dead_letter_mid_batch_fence_stops_outbound_retries_on_discard_replace_and_reopen(
    #[case] action: PastRunMidBatchAction,
) {
    let env = TestEnv::new();
    env.user_configuration(WEBHOOK_DEAD_LETTER_CONFIG);
    goodfetch_test_support::runtime().block_on(async {
        let control = ConditionalHold::new(StatusCode::UNPROCESSABLE_ENTITY);
        control.set_default(StatusCode::UNPROCESSABLE_ENTITY, "past-reject");
        let receiver = ConditionalReceiver::start(Arc::clone(&control)).await;
        let pause = Arc::new(ActivationPause::default());
        let h_pause = Arc::clone(&pause);
        let h_control = Arc::clone(&control);
        let hook_url = receiver.url();
        let needs_discard = matches!(
            action,
            PastRunMidBatchAction::DiscardUnlinked | PastRunMidBatchAction::DiscardAndStartGen2
        );

        let outcome = run_backlog_test_engine(
            &env,
            Clock::paused(env.start_time()),
            BlockingPolicy::Threads,
            true,
            vec![("HOOK_URL".into(), hook_url.as_str().into())],
            move |_params, context| {
                let pause = Arc::clone(&h_pause);
                let control = Arc::clone(&h_control);
                async move {
                    let past_id = RunId::parse("past-midbatch").unwrap();
                    let caller_id = RunId::parse("caller-midbatch").unwrap();

                    let past1 = start_crawl_run(&context, past_id.as_str()).await;
                    let past_folder = past1.identity.folder().to_path_buf();
                    let (del_past1, daemon_past1) =
                        deliver_for_run_with_policy(&context, &past1, BlockingPolicy::Threads)
                            .await;
                    del_past1.start().await.unwrap();
                    commit_default_records(
                        &past1,
                        1,
                        vec![
                            json!({"owner": "past-dl-1", "seq": 1}),
                            json!({"owner": "past-dl-2", "seq": 2}),
                            json!({"owner": "past-dl-3", "seq": 3}),
                        ],
                    )
                    .await;
                    if matches!(action, PastRunMidBatchAction::StoppedIntact) {
                        del_past1.finish(false).await;
                        past1.end.end(Ending::Stopped(StopReason::Pause)).await;
                    } else {
                        del_past1.finish(true).await;
                        past1.end.end(Ending::Finished(Vec::new())).await;
                    }
                    let _ = context.runs().ended(past_id.clone()).await.unwrap();
                    drop(past1);
                    daemon_past1.wait().await;

                    let past1_report = context.runs().report(past_id.clone()).await.unwrap();
                    assert_eq!(
                        past1_report.kind_parts["sinks"][0]["dead_letters"],
                        json!(3)
                    );

                    control.set_default(StatusCode::OK, "ok");
                    control.arm("past-dl-1", StatusCode::OK, "dl-1-ok");

                    let caller = start_crawl_run(&context, caller_id.as_str()).await;
                    let (del_caller, daemon_caller) =
                        deliver_for_run_with_policy(&context, &caller, BlockingPolicy::Threads)
                            .await;
                    del_caller.start().await.unwrap();
                    control.received.notified().await;

                    match action {
                        PastRunMidBatchAction::DiscardUnlinked => {
                            pause.wait().await;
                        }
                        PastRunMidBatchAction::DiscardAndStartGen2 => {
                            pause.wait().await;
                            let past2 = start_crawl_run(&context, past_id.as_str()).await;
                            commit_default_records(
                                &past2,
                                1,
                                vec![json!({"owner": "past2-rec-1", "seq": 1})],
                            )
                            .await;
                            past2.end.end(Ending::Finished(Vec::new())).await;
                            let _ = context.runs().ended(past_id.clone()).await.unwrap();
                        }
                        PastRunMidBatchAction::ReopenRetryFailed => {
                            let resumed = context
                                .runs()
                                .resume(goodfetch_engine::runs::Resume {
                                    run_id: past_id.clone(),
                                    checkpoint: None,
                                    checkpoint_interval: None,
                                    timeout: None,
                                    settings: None,
                                    retry_failed: true,
                                    redeclared: goodfetch_engine::runs::ReopenRedeclared::ALL,
                                    detached: false,
                                    accept_plugin_change: Vec::new(),
                                    accepted_by: None,
                                })
                                .await
                                .unwrap();
                            let goodfetch_engine::runs::Resumed::New {
                                run: past_reopened, ..
                            } = resumed
                            else {
                                panic!("expected Resumed::New");
                            };
                            assert!(past_reopened.state.epoch() >= 2);
                            past_reopened.end.end(Ending::Finished(Vec::new())).await;
                            let _ = context.runs().ended(past_id.clone()).await.unwrap();
                        }
                        PastRunMidBatchAction::StoppedIntact => {}
                    }

                    control.disarm();
                    control.release.notify_one();

                    del_caller.finish(true).await;
                    caller.end.end(Ending::Finished(Vec::new())).await;
                    let _ = context.runs().ended(caller_id).await.unwrap();
                    daemon_caller.wait().await;

                    let result = match action {
                        PastRunMidBatchAction::DiscardUnlinked => json!({
                            "folder_exists": past_folder.exists(),
                        }),
                        PastRunMidBatchAction::DiscardAndStartGen2 => {
                            let report = context.runs().report(past_id).await.unwrap();
                            json!({
                                "past2_sinks": report.kind_parts.get("sinks"),
                            })
                        }
                        PastRunMidBatchAction::ReopenRetryFailed
                        | PastRunMidBatchAction::StoppedIntact => {
                            let conn =
                                rusqlite::Connection::open(past_folder.join("run.sqlite")).unwrap();
                            let remaining =
                                goodfetch_sink::dead_letters::list(&conn, "hook").unwrap();
                            json!({
                                "remaining_dead_letters": remaining.len(),
                            })
                        }
                    };
                    Ok(result)
                }
            },
            move |connection| {
                let pause = Arc::clone(&pause);
                Box::pin(async move {
                    let (read, mut write) = connection.split();
                    let mut lines = BufReader::new(read).lines();
                    send_hello(&mut write, &mut lines).await;
                    send_jsonrpc(&mut write, 3, FINISH_LIFETIME_OP.name, json!({})).await;
                    if needs_discard {
                        pause.ready.notified().await;
                        send_jsonrpc(
                            &mut write,
                            4,
                            "run.discard",
                            json!({"run_id": "past-midbatch"}),
                        )
                        .await;
                        let reply = sink_reply(&mut lines, 4).await;
                        assert!(reply.get("run_id").is_some());
                        pause.proceed.notify_one();
                    }
                    sink_reply(&mut lines, 3).await
                })
            },
        )
        .await;

        let deliveries = receiver.deliveries();
        let count_matching = |needle: &str| {
            deliveries
                .iter()
                .filter(|d| String::from_utf8_lossy(&d.body).contains(needle))
                .count()
        };
        assert_eq!(count_matching("past-dl-1"), 2);
        match action {
            PastRunMidBatchAction::StoppedIntact => {
                assert_eq!(count_matching("past-dl-2"), 2);
                assert_eq!(count_matching("past-dl-3"), 2);
                assert_eq!(outcome, json!({"remaining_dead_letters": 0}));
            }
            PastRunMidBatchAction::DiscardUnlinked => {
                assert_eq!(
                    count_matching("past-dl-2"),
                    1,
                    "past-dl-2 must not be retried outbound after past_run discard"
                );
                assert_eq!(
                    count_matching("past-dl-3"),
                    1,
                    "past-dl-3 must not be retried outbound after past_run discard"
                );
                assert_eq!(outcome, json!({"folder_exists": false}));
            }
            PastRunMidBatchAction::DiscardAndStartGen2 => {
                assert_eq!(
                    count_matching("past-dl-2"),
                    1,
                    "past-dl-2 must not be retried outbound after past_run discard+replace"
                );
                assert_eq!(
                    count_matching("past-dl-3"),
                    1,
                    "past-dl-3 must not be retried outbound after past_run discard+replace"
                );
                assert_eq!(outcome, json!({"past2_sinks": Value::Null}));
            }
            PastRunMidBatchAction::ReopenRetryFailed => {
                assert_eq!(
                    count_matching("past-dl-2"),
                    1,
                    "past-dl-2 must not be retried outbound after past_run reopen"
                );
                assert_eq!(
                    count_matching("past-dl-3"),
                    1,
                    "past-dl-3 must not be retried outbound after past_run reopen"
                );
                assert_eq!(outcome, json!({"remaining_dead_letters": 3}));
            }
        }
    });
}

const PROBE_SUPERSEDED_START: Operation = Operation {
    name: "test.probe_superseded_start",
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    ..SINK_PROBE
};

/// Run startup `probe_and_record` stops a superseded Sink silently without
/// recording `SinkStatus::Failed`, failing `crawl.min_sink_guarantee`,
/// triggering `crawl.on_sink_failure: stop`, or emitting any failure
/// Notification (ADR 0026; #5162).
#[test]
fn run_startup_probe_supersession_stops_sink_silently() {
    let env = TestEnv::new();
    env.user_configuration(
        r#"
crawl.min_sink_guarantee = "fenced"
crawl.on_sink_failure = "stop"

[settings.sinks.superseded]
datasets = ["default"]

[settings.notifications.channels.ops]
type = "webhook"
url = "env:OPS"
events = ["sink_failed", "sink_auth_expired"]
webhook.secret = "env:SIGNING_KEY"
"#,
    );
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let ops = Receiver::start(vec![]).await;
        let clock = Clock::system();
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_notification::contribution())
            .with(goodfetch_sink::contribution())
            .with(
                Contribution::new("sink-superseded-probe")
                    .with_run_state_tables(goodfetch_dataset::TABLES)
                    .with_handler(Handler::new(
                        &PROBE_SUPERSEDED_START,
                        |_params: Value, context: CallContext| async move {
                            let id = RunId::parse("superseded-run").unwrap();
                            let run = context.runs().live(id).await.unwrap();
                            let snapshot = context.engine().settings().snapshot().await;
                            let settings = snapshot.resolved().unwrap();
                            let host = goodfetch_sink::DeliveryHost {
                                notification_turns: context.engine().notification_turns(),
                                daemon: None,
                                http_listener_origin: None,
                                home_root: None,
                            };
                            let delivery = Sinks::new().deliver(
                                &run,
                                settings,
                                context.runs(),
                                host,
                                None,
                                &BTreeSet::new(),
                            );
                            delivery.start().await?;
                            let failure_reason = delivery.failure_reason();
                            delivery.finish(true).await;
                            let reports = run
                                .state
                                .read(goodfetch_sink::report::reports)
                                .await
                                .unwrap();
                            let notification_rows: i64 = run
                                .state
                                .read(|conn| {
                                    conn.query_row(
                                        "SELECT COUNT(*) FROM sink_notifications",
                                        [],
                                        |row| row.get(0),
                                    )
                                })
                                .await
                                .unwrap();
                            run.end.end(Ending::Finished(Vec::new())).await;
                            Ok(json!({
                                "failure_reason": failure_reason,
                                "report_count": reports.len(),
                                "notification_rows": notification_rows,
                            }))
                        },
                    )),
            );
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
            channel: goodfetch_engine::Channel::CratesIo,
        };
        let engine = Engine::new(identity, &composition).unwrap();
        let deps = Dependencies {
            home: Home::new(env.home().to_path_buf()),
            environment: [
                ("OPS".into(), ops.url().as_str().into()),
                ("SIGNING_KEY".into(), TEST_SIGNING_SECRET.into()),
            ]
            .into(),
            clock,
            entropy: goodfetch_engine::entropy::Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Threads,
            run_state_location: goodfetch_engine::home::RunStateLocation::default(),
            run_state: goodfetch_engine::run_state::RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
        };
        let (network, dialer) = transport::in_memory();
        let seen_methods: Arc<Mutex<Vec<String>>> = Arc::default();
        let methods_for_client = Arc::clone(&seen_methods);
        let server = engine.run_attached(transport::Network::InMemory(network), deps);
        let client = async move {
            let connection = dialer.connect().await.unwrap();
            let (read, mut write) = connection.split();
            let mut lines = BufReader::new(read).lines();

            let hello = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "foxhound",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "handlers": { "sink": ["superseded"] }
                }
            });
            write
                .write_all(format!("{hello}\n").as_bytes())
                .await
                .unwrap();
            let _ = sink_reply(&mut lines, 1).await;

            let start = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "run.start",
                "params": { "run_id": "superseded-run" }
            });
            write
                .write_all(format!("{start}\n").as_bytes())
                .await
                .unwrap();
            let _ = sink_reply(&mut lines, 2).await;

            let call = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": PROBE_SUPERSEDED_START.name,
                "params": {}
            });
            write
                .write_all(format!("{call}\n").as_bytes())
                .await
                .unwrap();

            loop {
                let raw = lines.next_line().await.unwrap().unwrap();
                let msg: Value = serde_json::from_str(&raw).unwrap();
                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    methods_for_client.lock().unwrap().push(method.to_owned());
                    let reply = match method {
                        "sink.probe" => json!({
                            "jsonrpc": "2.0",
                            "id": msg["id"],
                            "result": {
                                "guarantee_class": "fenced",
                                "delivered": {},
                                "superseded_run_epoch": 2
                            }
                        }),
                        other => panic!("superseded Sink must not receive `{other}`"),
                    };
                    write
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                } else if msg["id"] == 3 {
                    assert!(msg.get("result").is_some(), "{msg}");
                    return msg["result"].clone();
                }
            }
        };
        let (server_res, outcome) = tokio::join!(server, client);
        server_res.unwrap();
        assert_eq!(
            outcome,
            json!({
                "failure_reason": Value::Null,
                "report_count": 0,
                "notification_rows": 0,
            })
        );
        assert!(ops.deliveries().is_empty());
        assert_eq!(*seen_methods.lock().unwrap(), vec!["sink.probe"]);
    });
}

const PROBE_TRANSIENT_START: Operation = Operation {
    name: "test.probe_transient_start",
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    ..SINK_PROBE
};

/// Run startup `probe_and_record` starts a Sink `Behind` on retryable
/// (`Transient`) probe failures when `crawl.min_sink_guarantee` is unset
/// (without stopping delivery or tripping `crawl.on_sink_failure: stop`), and
/// still refuses Run start with `sink_guarantee_unmet` when a minimum
/// guarantee is required (ADR 0026).
#[rstest::rstest]
#[case::without_minimum(false)]
#[case::with_minimum(true)]
fn run_startup_transient_probe_starts_behind_unless_minimum_guarantee_set(
    #[case] require_fenced: bool,
) {
    let env = TestEnv::new();
    let min_line = if require_fenced {
        "crawl.min_sink_guarantee = \"fenced\"\n"
    } else {
        ""
    };
    env.user_configuration(&format!(
        r#"{min_line}crawl.on_sink_failure = "stop"

[settings.sinks.flaky]
datasets = ["default"]
"#
    ));
    let rt = goodfetch_runtime::multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let clock = Clock::system();
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_notification::contribution())
            .with(goodfetch_sink::contribution())
            .with(
                Contribution::new("sink-transient-probe")
                    .with_run_state_tables(goodfetch_dataset::TABLES)
                    .with_handler(Handler::new(
                        &PROBE_TRANSIENT_START,
                        |_params: Value, context: CallContext| async move {
                            let id = RunId::parse("transient-probe-run").unwrap();
                            let run = context.runs().live(id).await.unwrap();
                            let snapshot = context.engine().settings().snapshot().await;
                            let settings = snapshot.resolved().unwrap();
                            let host = goodfetch_sink::DeliveryHost {
                                notification_turns: context.engine().notification_turns(),
                                daemon: None,
                                http_listener_origin: None,
                                home_root: None,
                            };
                            let delivery = Sinks::new().deliver(
                                &run,
                                settings,
                                context.runs(),
                                host,
                                None,
                                &BTreeSet::new(),
                            );
                            let start_err = delivery
                                .start()
                                .await
                                .err()
                                .map(|error| error.code().to_owned());
                            let failure_reason = delivery.failure_reason();
                            delivery.finish(true).await;
                            let reports = run
                                .state
                                .read(goodfetch_sink::report::reports)
                                .await
                                .unwrap();
                            let notifications = run
                                .state
                                .read(goodfetch_sink::report::list_notifications)
                                .await
                                .unwrap();
                            run.end.end(Ending::Finished(Vec::new())).await;
                            Ok(json!({
                                "start_err": start_err,
                                "failure_reason": failure_reason,
                                "status": reports.first().map(|r| r.status),
                                "events": notifications.into_iter().map(|n| n.1).collect::<Vec<_>>(),
                            }))
                        },
                    )),
            );
        let identity = Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
            channel: goodfetch_engine::Channel::CratesIo,
        };
        let engine = Engine::new(identity, &composition).unwrap();
        let deps = Dependencies {
            home: Home::new(env.home().to_path_buf()),
            environment: std::collections::BTreeMap::new(),
            clock,
            entropy: goodfetch_engine::entropy::Entropy::seeded(env.seed()),
            blocking: BlockingPolicy::Threads,
            run_state_location: goodfetch_engine::home::RunStateLocation::default(),
            run_state: goodfetch_engine::run_state::RunStateOptions::default(),
            politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
        };
        let (network, dialer) = transport::in_memory();
        let server = engine.run_attached(transport::Network::InMemory(network), deps);
        let client = async move {
            let connection = dialer.connect().await.unwrap();
            let (read, mut write) = connection.split();
            let mut lines = BufReader::new(read).lines();

            let hello = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "hello",
                "params": {
                    "protocol_version": "0.1",
                    "surface": "rust",
                    "needs": "foxhound",
                    "product_version": env!("CARGO_PKG_VERSION"),
                    "handlers": { "sink": ["flaky"] }
                }
            });
            write
                .write_all(format!("{hello}\n").as_bytes())
                .await
                .unwrap();
            let _ = sink_reply(&mut lines, 1).await;

            let start = json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "run.start",
                "params": { "run_id": "transient-probe-run" }
            });
            write
                .write_all(format!("{start}\n").as_bytes())
                .await
                .unwrap();
            let _ = sink_reply(&mut lines, 2).await;

            let call = json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": PROBE_TRANSIENT_START.name,
                "params": {}
            });
            write
                .write_all(format!("{call}\n").as_bytes())
                .await
                .unwrap();

            loop {
                let raw = lines.next_line().await.unwrap().unwrap();
                let msg: Value = serde_json::from_str(&raw).unwrap();
                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    assert_eq!(method, "sink.probe");
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": msg["id"],
                        "error": {
                            "code": -32000,
                            "message": "temporary lock",
                            "data": {
                                "code": "sink_handler_failed",
                                "details": { "sink_failure_kind": "transient" }
                            }
                        }
                    });
                    write
                        .write_all(format!("{reply}\n").as_bytes())
                        .await
                        .unwrap();
                } else if msg["id"] == 3 {
                    assert!(msg.get("result").is_some(), "{msg}");
                    return msg["result"].clone();
                }
            }
        };
        let (server_res, outcome) = tokio::join!(server, client);
        server_res.unwrap();
        if require_fenced {
            assert_eq!(
                outcome,
                json!({
                    "start_err": "sink_guarantee_unmet",
                    "failure_reason": Value::Null,
                    "status": "failed",
                    "events": ["sink_failed"],
                })
            );
        } else {
            assert_eq!(
                outcome,
                json!({
                    "start_err": Value::Null,
                    "failure_reason": Value::Null,
                    "status": "behind",
                    "events": ["sink_behind"],
                })
            );
        }
    });
}
