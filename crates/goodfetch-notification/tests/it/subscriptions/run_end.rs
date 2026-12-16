//! End-to-end Run-end Notification delivery tests (ADRs 0027 and 0129;
//! spec #608, issue 3955):
//!
//! 1. A `webhook` channel with no `.events` receives verified signed deliveries
//!    for Runs that fail, stop, are rejected, or end `incomplete`, and none for
//!    a green Run; `runs: tagged:<tag>` filters by Run tag.
//! 2. Every `email` provider (`smtp`, `ses`, `resend`, `postmark`, `sendgrid`,
//!    `mailgun`) is built from its `notifications.channels` entry, resolves its
//!    Secrets, and delivers a Run's failure to a local stand-in.
//! 3. Every chat & SNS channel (`slack`, `teams`, `discord`, `telegram`, `sns`)
//!    and an SDK `notification` handler is built from its entry, resolves its
//!    Secrets, and delivers a Run's failure to a local stand-in.
//! 4. A resumed or replayed Run never sends the same event twice (delivery
//!    ledger keyed by `(event_id, channel)`).
#![expect(
    clippy::disallowed_types,
    reason = "local httpmock stand-in receivers capture deliveries outside the engine (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use data_encoding::BASE64;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::{RunStateError, RunStateOptions};
use goodfetch_engine::run_trace::NotificationFailure;
use goodfetch_engine::runs::{CompletenessReason, Ending, ReportPart, Runs};
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::webhook_signing::{Received, Verifier, VerifyingKey};
use goodfetch_engine::{
    CallContext, CallError, Composition, Contribution, Dependencies, Engine, Handler, Identity,
};
use goodfetch_notification::channels::{
    BuildInputs, BuildOutcome, BuiltChannel, ProviderEndpoints, build_channel,
};
use goodfetch_notification::dispatch::{
    configured_channels, deterministic_event_id, queue_webhook_channels,
};
use goodfetch_notification::driver::Driver;
use goodfetch_notification::ledger::{Entry, Ledger, SinkOwner};
use goodfetch_notification::message::Message;
use goodfetch_notification::rate_limit::{BURST, INTERVAL, RateLimit};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, Product, ProtocolVersion, Reach, Stability, schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::{RUN_FILE, RUN_TRACE_NOTIFICATIONS};
use goodfetch_protocol::run::{AxisReason, Completeness, EndingError, RunId, RunReport, Verdict};
use goodfetch_test_support::TestEnv;
use httpmock::MockServer;
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use url::Url;

use crate::email::{HOST as SMTP_HOST, Script, Security, receiver as smtp_receiver, runtime};

const TEST_END_RUN: Operation = Operation {
    name: "test.end_run",
    description: "Test-only: ends a live Run as failed or incomplete.",
    class: OperationClass::IdempotentWrite,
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
    arrived_in: ProtocolVersion { major: 0, minor: 1 },
};

struct RejectRunId(String);

impl ReportPart for RejectRunId {
    fn fill(
        &self,
        _connection: &rusqlite::Connection,
        report: &mut RunReport,
    ) -> rusqlite::Result<()> {
        if report.run_id.as_str() == self.0 {
            report.verdict = Verdict::Rejected;
            report.verdict_reasons.push(AxisReason {
                code: "success_check_rejected".to_owned(),
                message: "The Run's success check rejected its result.".to_owned(),
                count: None,
                call_id: None,
            });
        }
        Ok(())
    }
}

async fn test_end_run(params: Value, context: CallContext) -> Result<Value, CallError> {
    let run_id = RunId::parse(params["run_id"].as_str().unwrap()).unwrap();
    let run = context.runs().live(run_id.clone()).await.unwrap();
    match params["outcome"].as_str().unwrap() {
        "failed" => {
            let error = EndingError {
                code: "navigation_failed".to_owned(),
                message: "The Run failed.".to_owned(),
                details: Map::new(),
            };
            run.end.end(Ending::Failed(error)).await;
        }
        "incomplete" => {
            let reason = CompletenessReason {
                completeness: Completeness::Incomplete,
                reason: AxisReason {
                    code: "work_left".to_owned(),
                    message: "Some work items remained unfinished.".to_owned(),
                    count: Some(1),
                    call_id: None,
                },
            };
            run.end.end(Ending::Finished(vec![reason])).await;
        }
        other => panic!("unexpected test outcome `{other}`"),
    }
    drop(run);
    let _ = context.runs().ended(run_id).await;
    Ok(json!({ "ended": true }))
}

fn test_driver_contribution(reject_run_id: Option<&str>) -> Contribution {
    let mut contribution = Contribution::new("test-run-end-driver")
        .with_handler(Handler::new(&TEST_END_RUN, test_end_run));
    if let Some(id) = reject_run_id {
        contribution = contribution.with_report_part(Arc::new(RejectRunId(id.to_owned())));
    }
    contribution
}

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

type RequestLog = Arc<Mutex<Vec<CapturedRequest>>>;

async fn mock_capture(server: &MockServer, status: u16, response_body: &'static str) -> RequestLog {
    let log: RequestLog = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&log);
    server
        .mock_async(move |when, then| {
            when.any_request();
            then.status(status)
                .respond_with(move |req: &httpmock::HttpMockRequest| {
                    let headers = req
                        .headers()
                        .iter()
                        .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap_or("").to_owned()))
                        .collect();
                    let body = String::from_utf8_lossy(req.body().as_ref()).into_owned();
                    captured.lock().unwrap().push(CapturedRequest {
                        path: req.uri().path().to_owned(),
                        headers,
                        body,
                    });
                    httpmock::HttpMockResponse {
                        status: Some(status),
                        headers: None,
                        body: Some(response_body.as_bytes().to_vec().into()),
                    }
                });
        })
        .await;
    log
}

fn env_map(pairs: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
    pairs
        .iter()
        .map(|(k, v)| (OsString::from(k), OsString::from(v)))
        .collect()
}

async fn send_rpc(
    reader: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    req: Value,
) -> Value {
    let mut line = serde_json::to_vec(&req).unwrap();
    line.push(b'\n');
    write.write_all(&line).await.unwrap();
    write.flush().await.unwrap();
    loop {
        let mut resp = String::new();
        reader.read_line(&mut resp).await.unwrap();
        let parsed: Value = serde_json::from_str(&resp).unwrap();
        if parsed.get("id") == req.get("id") {
            return parsed;
        }
    }
}

async fn run_engine_session<F, Fut>(
    env: &TestEnv,
    environment: BTreeMap<OsString, OsString>,
    endpoints: ProviderEndpoints,
    reject_run_id: Option<&str>,
    client_fn: F,
) where
    F: FnOnce(goodfetch_engine::transport::Connection) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    run_engine_session_with_clock(
        env,
        environment,
        endpoints,
        reject_run_id,
        Clock::system(),
        client_fn,
    )
    .await;
}

async fn run_engine_session_with_clock<F, Fut>(
    env: &TestEnv,
    environment: BTreeMap<OsString, OsString>,
    endpoints: ProviderEndpoints,
    reject_run_id: Option<&str>,
    clock: Clock,
    client_fn: F,
) where
    F: FnOnce(goodfetch_engine::transport::Connection) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_notification::contribution_with_endpoints(
            endpoints,
        ))
        .with(test_driver_contribution(reject_run_id));
    run_composed_session(env, environment, &composition, clock, client_fn).await;
}

async fn run_composed_session<F, Fut>(
    env: &TestEnv,
    environment: BTreeMap<OsString, OsString>,
    composition: &Composition,
    clock: Clock,
    client_fn: F,
) where
    F: FnOnce(transport::Connection) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let engine = Engine::new(
        Identity {
            product: Product::Collie,
            product_version: ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap(),
            channel: goodfetch_engine::Channel::CratesIo,
        },
        composition,
    )
    .unwrap();
    let (network, dialer) = transport::in_memory();
    let deps = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        clock,
        entropy: Entropy::from_os().unwrap(),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::default(),
        run_state: RunStateOptions::default(),
        politeness: PolitenessOptions::default(),
        environment,
        keychain: Keychain::absent(),
    };
    let local = tokio::task::LocalSet::new();
    Box::pin(local.run_until(async move {
        let server_fut = Box::pin(engine.run_attached(Network::InMemory(network), deps));
        let client_fut = Box::pin(async move {
            let conn = dialer.connect().await.unwrap();
            client_fn(conn).await;
        });
        let (engine_res, ()) = tokio::join!(server_fut, client_fut);
        engine_res.unwrap();
    }))
    .await;
}

async fn hello(
    reader: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
    handlers: Option<Value>,
) {
    let mut params = json!({
        "protocol_version": "0.1",
        "surface": "rust",
        "needs": "collie",
        "product_version": env!("CARGO_PKG_VERSION"),
    });
    if let Some(handlers) = handlers {
        params["handlers"] = handlers;
    }
    let resp = send_rpc(
        reader,
        write,
        json!({ "jsonrpc": "2.0", "id": 1, "method": "hello", "params": params }),
    )
    .await;
    assert!(resp.get("result").is_some(), "hello failed: {resp}");
}

async fn drive_attention_runs(conn: goodfetch_engine::transport::Connection) {
    let (read, mut write) = conn.split();
    let mut reader = BufReader::new(read);
    hello(&mut reader, &mut write, None).await;

    let calls = [
        json!({ "jsonrpc": "2.0", "id": 10, "method": "run.start", "params": { "run_id": "failed-run", "tags": ["nightly"] } }),
        json!({ "jsonrpc": "2.0", "id": 11, "method": "test.end_run", "params": { "run_id": "failed-run", "outcome": "failed" } }),
        json!({ "jsonrpc": "2.0", "id": 12, "method": "run.start", "params": { "run_id": "stopped-run" } }),
        json!({ "jsonrpc": "2.0", "id": 13, "method": "run.stop", "params": { "run_id": "stopped-run" } }),
        json!({ "jsonrpc": "2.0", "id": 14, "method": "run.start", "params": { "run_id": "rejected-run" } }),
        json!({ "jsonrpc": "2.0", "id": 15, "method": "run.finish", "params": { "run_id": "rejected-run" } }),
        json!({ "jsonrpc": "2.0", "id": 16, "method": "run.start", "params": { "run_id": "incomplete-run" } }),
        json!({ "jsonrpc": "2.0", "id": 17, "method": "test.end_run", "params": { "run_id": "incomplete-run", "outcome": "incomplete" } }),
        json!({ "jsonrpc": "2.0", "id": 18, "method": "run.start", "params": { "run_id": "green-run", "tags": ["nightly"] } }),
        json!({ "jsonrpc": "2.0", "id": 19, "method": "run.finish", "params": { "run_id": "green-run" } }),
    ];
    for req in calls {
        let _ = send_rpc(&mut reader, &mut write, req).await;
    }
}

fn verify_signed_events(
    deliveries: &[CapturedRequest],
    secret: &str,
    now_secs: i64,
) -> Vec<(String, String)> {
    verify_signatures(deliveries, secret, now_secs)
        .map(|parsed| {
            (
                parsed["data"]["run_id"].as_str().unwrap().to_owned(),
                parsed["type"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn verify_signatures(
    deliveries: &[CapturedRequest],
    secret: &str,
    now_secs: i64,
) -> impl Iterator<Item = Value> {
    let verifier = Verifier::new(
        vec![VerifyingKey::from_secret(&SecretString::from(secret.to_owned())).unwrap()],
        None,
    )
    .unwrap();
    deliveries.iter().map(move |delivery| {
        verifier
            .verify_signature(
                &Received {
                    id: delivery.header("webhook-id"),
                    timestamp: delivery.header("webhook-timestamp"),
                    signature: delivery.header("webhook-signature"),
                    body: delivery.body.as_bytes(),
                },
                now_secs,
            )
            .expect("every webhook delivery must carry a valid Standard Webhooks signature");
        serde_json::from_str(&delivery.body).unwrap()
    })
}

struct QueuedAlert {
    runs: Runs,
    ledger: Ledger,
    driver: Driver,
    channel: Box<BuiltChannel>,
}

async fn queue_sink_alert(context: &CallContext, message: Message) -> QueuedAlert {
    let runs = context.runs();
    let id = message.run_id.clone().unwrap();
    let run = runs.live(id.clone()).await.unwrap();
    let owner = SinkOwner::activate(&run.state, &run.entropy)
        .await
        .unwrap()
        .unwrap();
    let reader = runs.reader(id.clone()).await.unwrap();
    let ledger = Ledger::new(run.state.clone())
        .with_daemon(
            runs.clone(),
            id.clone(),
            Arc::new(goodfetch_sync::AsyncMutex::new(reader)),
        )
        .for_sink(owner, 1);
    let engine = context.engine();
    let settings = engine.settings().snapshot().await;
    let resolved = settings.resolved().unwrap();
    let channels = configured_channels(resolved);
    let clock = engine.clock();
    let inputs = BuildInputs {
        run_id: Some(&id),
        secrets: run.keys.secrets(),
        endpoint: &NotificationEndpoint::of(resolved, clock, engine.blocking_threads()),
        clock,
        overrides: &ProviderEndpoints::default(),
        plugin: None,
    };
    let (name, config) = &channels[0];
    let BuildOutcome::Built(channel) = build_channel(name, config, &inputs).await else {
        panic!("the configured webhook must resolve")
    };
    let limiter = RateLimit::shared(engine.notification_turns(), resolved);
    let queued = run
        .state
        .write(move |db| queue_webhook_channels(db, owner, 1, &channels, &message, &[]))
        .await
        .unwrap();
    assert!(queued);
    run.end.end(Ending::Finished(Vec::new())).await;
    runs.ended(id).await.unwrap();
    QueuedAlert {
        runs: runs.clone(),
        driver: Driver::new(ledger.clone(), limiter, clock),
        ledger,
        channel,
    }
}

/// Covers: `story:11-268`
#[test]
fn a_pending_sink_claim_cannot_take_an_epoch_from_a_replacement_run() {
    let env = TestEnv::new();
    env.user_configuration(
        r#"
[settings.notifications.channels.ops]
type = "webhook"
url = "env:HOOK_URL"
webhook.secret = "env:HOOK_SECRET"
"#,
    );
    runtime().block_on(async {
        let clock = Clock::system();
        let server = MockServer::start_async().await;
        let receipts = mock_capture(&server, 200, "ok").await;
        let secret = format!("whsec_{}", BASE64.encode(&[0x33u8; 32]));
        let url = server.url("/hook");
        let id = RunId::parse("orders-run").unwrap();
        let message = Message {
            event: goodfetch_protocol::notifications::NotificationEvent::from_static("sink_failed"),
            event_id: deterministic_event_id("sink", &[id.as_str(), "orders", "1"], "sink_failed"),
            run_id: Some(id.clone()),
            schedule_id: None,
            product: Product::Foxhound,
            title: "Sink `orders` failed".to_owned(),
            text: "The destination refused the batch.".to_owned(),
            link: None,
            occurred_at: clock.wall(),
        };
        let (send, mut queued) = tokio::sync::mpsc::channel(1);
        let alert = message.clone();
        let end = Handler::new(&TEST_END_RUN, move |_: Value, context: CallContext| {
            let (send, alert) = (send.clone(), alert.clone());
            async move {
                send.try_send(queue_sink_alert(&context, alert).await)
                    .unwrap();
                Ok::<_, CallError>(json!({}))
            }
        });
        let composition = Composition::default()
            .with(goodfetch_engine::contribution())
            .with(goodfetch_notification::contribution())
            .with(Contribution::new("sink-alert").with_handler(end));
        let environment = env_map(&[("HOOK_URL", &url), ("HOOK_SECRET", &secret)]);
        run_composed_session(&env, environment, &composition, clock, |conn| async {
            let (read, mut write) = conn.split();
            let mut reader = BufReader::new(read);
            hello(&mut reader, &mut write, None).await;
            let mut finish = async |first| {
                for (n, method) in [(first, "run.start"), (first + 1, TEST_END_RUN.name)] {
                    let request = json!({
                        "jsonrpc": "2.0", "id": n, "method": method,
                        "params": {"run_id": id.as_str()}
                    });
                    let response = send_rpc(&mut reader, &mut write, request).await;
                    assert!(response.get("result").is_some(), "{response}");
                }
                queued.try_recv().unwrap()
            };
            let old = finish(2).await;
            let runs = &old.runs;
            // Inline reads finish in this poll. Leave the claim waiting for
            // the registry, then discard through that same registry.
            let mut pending = std::pin::pin!(old.ledger.claim(&message.event_id, "ops", 0));
            assert!(futures_util::poll!(&mut pending).is_pending());
            runs.discard(id.clone()).await.unwrap();
            let replacement = finish(4).await;
            let epoch = runs.progress(id.clone(), None).await.unwrap().epoch;
            let result = pending.await;
            assert_eq!(runs.progress(id.clone(), None).await.unwrap().epoch, epoch);
            assert_eq!(result, Err(RunStateError::Closed));
            let delivered = replacement
                .channel
                .deliver_now(&replacement.driver, &message)
                .await
                .unwrap();
            assert_eq!(delivered, Entry::Delivered { attempt: 0 });
            assert_eq!(
                replacement
                    .ledger
                    .entry(&message.event_id, "ops")
                    .await
                    .unwrap(),
                Some(delivered)
            );
        })
        .await;
        let now =
            i64::try_from(clock.wall().duration_since(UNIX_EPOCH).unwrap().as_secs()).unwrap();
        assert_eq!(
            verify_signed_events(&receipts.lock().unwrap(), &secret, now),
            [(
                "orders-run".to_owned(),
                "notification.sink_failed".to_owned()
            )]
        );
    });
}

/// AC 1: A `webhook` channel with no `.events` receives verified signed
/// deliveries for a Run that fails, stops, is rejected, and one that ends
/// `incomplete`, and none for a green Run; `runs: tagged:<tag>` filters by tag.
///
/// Covers: `story:11-264`, `story:11-269`, `setting:notifications.channels`
#[test]
fn webhook_channel_with_no_events_receives_signed_attention_events_and_none_for_green_run() {
    let env = TestEnv::new();
    let secret = format!("whsec_{}", BASE64.encode(&[0x33u8; 32]));
    env.user_configuration(
        r#"
[settings.notifications.channels.ops]
type = "webhook"
url = "env:HOOK_URL"

[settings.notifications.channels.ops.webhook]
secret = "env:HOOK_SECRET"

[settings.notifications.channels.nightly_only]
type = "webhook"
url = "env:NIGHTLY_URL"
runs = "tagged:nightly"

[settings.notifications.channels.nightly_only.webhook]
secret = "env:HOOK_SECRET"
"#,
    );

    runtime().block_on(async {
        let ops_server = MockServer::start_async().await;
        let ops_log = mock_capture(&ops_server, 200, "ok").await;
        let nightly_server = MockServer::start_async().await;
        let nightly_log = mock_capture(&nightly_server, 200, "ok").await;
        let ops_url = ops_server.url("/ops");
        let nightly_url = nightly_server.url("/nightly");
        let now_secs = i64::try_from(
            Clock::system()
                .wall()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();

        run_engine_session(
            &env,
            env_map(&[
                ("HOOK_URL", &ops_url),
                ("NIGHTLY_URL", &nightly_url),
                ("HOOK_SECRET", &secret),
            ]),
            ProviderEndpoints::default(),
            Some("rejected-run"),
            drive_attention_runs,
        )
        .await;

        let ops_deliveries = ops_log.lock().unwrap().clone();
        let received_pairs = verify_signed_events(&ops_deliveries, &secret, now_secs);
        for expected in [
            ("failed-run", "notification.run_failed"),
            ("stopped-run", "notification.run_stopped"),
            ("rejected-run", "notification.verdict_rejected"),
            ("incomplete-run", "notification.run_incomplete"),
        ] {
            assert!(
                received_pairs.contains(&(expected.0.to_owned(), expected.1.to_owned())),
                "missing {expected:?}: {received_pairs:?}"
            );
        }
        assert!(
            !received_pairs.iter().any(|(run, _)| run == "green-run"),
            "green Run must receive no default-attention delivery: {received_pairs:?}"
        );

        let nightly_deliveries = nightly_log.lock().unwrap().clone();
        let nightly_pairs = verify_signed_events(&nightly_deliveries, &secret, now_secs);
        assert!(
            !nightly_pairs.is_empty() && nightly_pairs.iter().all(|(run, _)| run == "failed-run"),
            "runs = tagged:nightly must match only nightly failing Run: {nightly_pairs:?}"
        );
    });
}

fn write_all_email_channels_config(
    env: &TestEnv,
    ca_path: &str,
    smtp_port: u16,
    ses_endpoint: &str,
) {
    env.user_configuration(&format!(
        r#"
[settings.network.resolve]
"{SMTP_HOST}" = ["127.0.0.1"]

[settings.tls.trusted_cas]
"{SMTP_HOST}" = ['{ca_path}']

[settings.notifications.channels.email_smtp]
type = "email"
events = ["run_failed"]
[settings.notifications.channels.email_smtp.email]
provider = "smtp"
from = "goodfetch@example.com"
to = ["ops@example.com"]
[settings.notifications.channels.email_smtp.email.smtp]
host = "{SMTP_HOST}"
port = {smtp_port}
security = "tls"
username = "env:SMTP_USER"
password = "env:SMTP_PASS"

[settings.notifications.channels.email_ses]
type = "email"
events = ["run_failed"]
[settings.notifications.channels.email_ses.email]
provider = "ses"
from = "goodfetch@example.com"
to = ["ops@example.com"]
[settings.notifications.channels.email_ses.email.ses]
region = "eu-west-1"
access_key_id = "env:SES_ACCESS_KEY_ID"
secret_access_key = "env:SES_SECRET_ACCESS_KEY"
session_token = "env:SES_SESSION_TOKEN"
endpoint = "{ses_endpoint}"

[settings.notifications.channels.email_resend]
type = "email"
events = ["run_failed"]
[settings.notifications.channels.email_resend.email]
provider = "resend"
from = "goodfetch@example.com"
to = ["ops@example.com"]
api_key = "env:EMAIL_API_KEY"

[settings.notifications.channels.email_postmark]
type = "email"
events = ["run_failed"]
[settings.notifications.channels.email_postmark.email]
provider = "postmark"
from = "goodfetch@example.com"
to = ["ops@example.com"]
api_key = "env:EMAIL_API_KEY"

[settings.notifications.channels.email_sendgrid]
type = "email"
events = ["run_failed"]
[settings.notifications.channels.email_sendgrid.email]
provider = "sendgrid"
from = "goodfetch@example.com"
to = ["ops@example.com"]
api_key = "env:EMAIL_API_KEY"

[settings.notifications.channels.email_mailgun]
type = "email"
events = ["run_failed"]
[settings.notifications.channels.email_mailgun.email]
provider = "mailgun"
from = "goodfetch@example.com"
to = ["ops@example.com"]
api_key = "env:EMAIL_API_KEY"
[settings.notifications.channels.email_mailgun.email.mailgun]
domain = "mg.example.com"
region = "eu"
"#
    ));
}

fn assert_email_api_request(
    log: &RequestLog,
    expected_path: &str,
    auth_header: &str,
    auth_prefix: &str,
) {
    let reqs = log.lock().unwrap().clone();
    assert_eq!(reqs.len(), 1, "expected 1 request at {expected_path}");
    assert_eq!(reqs[0].path, expected_path);
    assert!(
        reqs[0]
            .header(auth_header)
            .is_some_and(|h| h.starts_with(auth_prefix)),
        "expected {auth_header} starting with `{auth_prefix}` at {expected_path}: {:?}",
        reqs[0].headers
    );
    assert!(reqs[0].body.contains("email-fail-run"));
}

/// AC 2: Every `email` provider (`smtp`, `ses`, `resend`, `postmark`,
/// `sendgrid`, `mailgun`) is built from its `notifications.channels` entry,
/// resolves its Secrets, and delivers a Run's failure to a local stand-in.
///
/// Covers: `story:11-264`, `story:11-269`, `setting:notifications.channels`
#[test]
fn email_channel_of_each_provider_resolves_secrets_and_delivers_run_failure_to_stand_in() {
    let env = TestEnv::new();
    let rt = runtime();
    let smtp = smtp_receiver(&rt, &env, Script::ok(Security::Tls));

    rt.block_on(async {
        let ses_server = MockServer::start_async().await;
        let ses_log = mock_capture(&ses_server, 200, r#"{"MessageId":"ses-1"}"#).await;
        let resend_server = MockServer::start_async().await;
        let resend_log = mock_capture(&resend_server, 200, r#"{"id":"re-1"}"#).await;
        let postmark_server = MockServer::start_async().await;
        let postmark_log = mock_capture(&postmark_server, 200, r#"{"MessageID":"pm-1"}"#).await;
        let sendgrid_server = MockServer::start_async().await;
        let sendgrid_log = mock_capture(&sendgrid_server, 202, "").await;
        let mailgun_server = MockServer::start_async().await;
        let mailgun_log = mock_capture(&mailgun_server, 200, r#"{"id":"mg-1"}"#).await;

        write_all_email_channels_config(
            &env,
            &smtp.authority.display().to_string(),
            smtp.port,
            &ses_server.base_url(),
        );
        let endpoints = ProviderEndpoints {
            resend: Some(Url::parse(&resend_server.base_url()).unwrap()),
            postmark: Some(Url::parse(&postmark_server.base_url()).unwrap()),
            sendgrid: Some(Url::parse(&sendgrid_server.base_url()).unwrap()),
            mailgun: Some(Url::parse(&mailgun_server.base_url()).unwrap()),
            telegram: None,
        };

        run_engine_session(
            &env,
            env_map(&[
                ("SMTP_USER", "smtp-user"),
                ("SMTP_PASS", "smtp-pass-secret"),
                ("SES_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE"),
                (
                    "SES_SECRET_ACCESS_KEY",
                    "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                ),
                ("SES_SESSION_TOKEN", "ses-temp-token"),
                ("EMAIL_API_KEY", "test-email-api-key"),
            ]),
            endpoints,
            None,
            |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                hello(&mut reader, &mut write, None).await;
                let _ = send_rpc(&mut reader, &mut write, json!({ "jsonrpc": "2.0", "id": 20, "method": "run.start", "params": { "run_id": "email-fail-run" } })).await;
                let _ = send_rpc(&mut reader, &mut write, json!({ "jsonrpc": "2.0", "id": 21, "method": "test.end_run", "params": { "run_id": "email-fail-run", "outcome": "failed" } })).await;
            },
        )
        .await;

        let smtp_seen = smtp.seen.lock().unwrap().clone();
        assert_eq!(smtp_seen.connections, 1);
        assert!(smtp_seen.commands.iter().any(|c| c.starts_with("AUTH PLAIN")));
        assert!(smtp_seen.data.contains("email-fail-run"));

        let ses_reqs = ses_log.lock().unwrap().clone();
        assert_eq!(ses_reqs.len(), 1);
        assert_eq!(ses_reqs[0].path, "/v2/email/outbound-emails");
        assert!(ses_reqs[0].header("authorization").is_some_and(|h| {
            h.contains("AKIAIOSFODNN7EXAMPLE") && h.contains("/eu-west-1/ses/aws4_request")
        }));
        assert_eq!(
            ses_reqs[0].header("x-amz-security-token"),
            Some("ses-temp-token")
        );

        assert_email_api_request(
            &resend_log,
            "/emails",
            "authorization",
            "Bearer test-email-api-key",
        );
        assert_email_api_request(
            &postmark_log,
            "/email",
            "x-postmark-server-token",
            "test-email-api-key",
        );
        assert_email_api_request(
            &sendgrid_log,
            "/v3/mail/send",
            "authorization",
            "Bearer test-email-api-key",
        );
        assert_email_api_request(
            &mailgun_log,
            "/v3/mg.example.com/messages",
            "authorization",
            "Basic ",
        );
    });
}

fn write_chat_sns_sdk_config(env: &TestEnv, sns_endpoint: &str) {
    env.user_configuration(&format!(
        r#"
[settings.notifications.channels.chat_slack]
type = "slack"
url = "env:SLACK_URL"
events = ["run_failed"]

[settings.notifications.channels.chat_teams]
type = "teams"
url = "env:TEAMS_URL"
events = ["run_failed"]

[settings.notifications.channels.chat_discord]
type = "discord"
url = "env:DISCORD_URL"
events = ["run_failed"]

[settings.notifications.channels.chat_telegram]
type = "telegram"
events = ["run_failed"]
[settings.notifications.channels.chat_telegram.telegram]
chat_id = "-1001234567890"
bot_token = "env:TELEGRAM_BOT_TOKEN"

[settings.notifications.channels.aws_sns]
type = "sns"
events = ["run_failed"]
[settings.notifications.channels.aws_sns.sns]
topic_arn = "arn:aws:sns:eu-west-1:123456789012:run-events"
region = "eu-west-1"
access_key_id = "env:SNS_ACCESS_KEY_ID"
secret_access_key = "env:SNS_SECRET_ACCESS_KEY"
endpoint = "{sns_endpoint}"

[settings.notifications.channels.custom_sdk]
events = ["run_failed"]
"#
    ));
}

async fn drive_sdk_notification_client(
    conn: goodfetch_engine::transport::Connection,
    sdk_capture: Arc<Mutex<Vec<Value>>>,
) -> (
    BufReader<transport::ConnectionReader>,
    transport::ConnectionWriter,
) {
    let (read, mut write) = conn.split();
    let mut reader = BufReader::new(read);
    hello(
        &mut reader,
        &mut write,
        Some(json!({ "notification": ["custom_sdk"] })),
    )
    .await;

    let _ = send_rpc(
        &mut reader,
        &mut write,
        json!({ "jsonrpc": "2.0", "id": 30, "method": "run.start", "params": { "run_id": "chat-sns-fail-run" } }),
    )
    .await;

    let end_req = json!({
        "jsonrpc": "2.0",
        "id": 31,
        "method": "test.end_run",
        "params": { "run_id": "chat-sns-fail-run", "outcome": "failed" }
    });
    let mut line = serde_json::to_vec(&end_req).unwrap();
    line.push(b'\n');
    write.write_all(&line).await.unwrap();
    write.flush().await.unwrap();

    loop {
        let mut incoming = String::new();
        reader.read_line(&mut incoming).await.unwrap();
        let msg: Value = serde_json::from_str(&incoming).unwrap();
        if msg.get("method").and_then(Value::as_str) == Some("notification.send") {
            sdk_capture.lock().unwrap().push(msg["params"].clone());
            let reply = json!({
                "jsonrpc": "2.0",
                "id": msg["id"],
                "result": { "delivered": true }
            });
            let mut reply_line = serde_json::to_vec(&reply).unwrap();
            reply_line.push(b'\n');
            write.write_all(&reply_line).await.unwrap();
            write.flush().await.unwrap();
        } else if msg.get("id") == Some(&json!(31)) {
            assert!(msg.get("result").is_some(), "{msg}");
            return (reader, write);
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "the engine advances to a Notification destination's next turn on a paused Clock (ADR 0059)"
)]
fn notification_clock(env: &TestEnv) -> Clock {
    Clock::paused(env.start_time())
}

/// A real Run-end delivery takes one of the destination's five turns.
/// Building a second engine from the same composition gives it a fresh burst.
///
/// Covers: `story:11-270`
#[test]
fn run_end_spends_one_engine_turn_even_when_two_engines_share_a_composition() {
    const TURNS: Operation = Operation {
        name: "test.notification_turns",
        description: "Counts remaining turns for the SDK handler before the first refill.",
        ..TEST_END_RUN
    };
    let driver = test_driver_contribution(None).with_handler(Handler::new(
        &TURNS,
        |_: Value, context: CallContext| async move {
            let engine = context.engine();
            let clock = engine.clock();
            let until = clock.now() + Duration::from_millis(500);
            let settings = engine.settings().snapshot().await;
            let rate_limit =
                RateLimit::shared(engine.notification_turns(), settings.resolved().unwrap());
            let mut turns = 0;
            for _ in 0..5 {
                tokio::select! {
                    () = rate_limit.wait_turn("sdk:custom_sdk") => turns += 1,
                    () = clock.sleep_until(until) => break,
                }
            }
            Ok::<Value, CallError>(json!({ "turns": turns }))
        },
    ));
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_notification::contribution())
        .with(driver);

    goodfetch_test_support::runtime().block_on(async {
        for _ in 0..2 {
            let env = TestEnv::new();
            env.user_configuration(
                r#"
[settings.notifications.channels.custom_sdk]
events = ["run_failed"]
"#,
            );
            run_composed_session(
                &env,
                BTreeMap::new(),
                &composition,
                notification_clock(&env),
                |conn| async move {
                    let capture = Arc::new(Mutex::new(Vec::new()));
                    let (mut reader, mut writer) =
                        drive_sdk_notification_client(conn, Arc::clone(&capture)).await;
                    assert_eq!(capture.lock().unwrap().len(), 1);
                    let reply = send_rpc(
                        &mut reader,
                        &mut writer,
                        json!({ "jsonrpc": "2.0", "id": 32, "method": TURNS.name, "params": {} }),
                    )
                    .await;
                    assert_eq!(reply["result"]["turns"], 4, "{reply}");
                },
            )
            .await;
        }
    });
}

/// A Limit's threshold Notification waits behind the turns the engine already
/// gave to its destination, as a Run-end delivery does.
///
/// Covers: `story:11-270`
#[test]
fn a_limit_threshold_waits_for_its_destinations_engine_turn() {
    const CHARGE: Operation = Operation {
        name: "test.charge_behind_booked_turns",
        description: "Books a destination's next turns, then crosses a Limit's threshold.",
        ..TEST_END_RUN
    };
    let driver = test_driver_contribution(None).with_handler(Handler::new(
        &CHARGE,
        |_: Value, context: CallContext| async move {
            let run_id = RunId::parse("threshold-run").unwrap();
            let run = context.runs().live(run_id).await.unwrap();
            let engine = context.engine();
            let rate_limit = RateLimit::shared(engine.notification_turns(), run.identity.settings().unwrap().resolved());
            for _ in 0..BURST {
                rate_limit.wait_turn("127.0.0.1").await;
            }
            let clock = engine.clock();
            let asked = clock.now();
            let mut charge = std::pin::pin!(run.charging.charge("requests", 1));
            tokio::select! {
                result = &mut charge => panic!("threshold completed before the first refill: {result:?}"),
                () = clock.sleep(INTERVAL / 2) => {}
            }
            let (result, held) = goodfetch_test_support::with_the_blocking_pool_held(async {
                tokio::time::advance(asked + INTERVAL - clock.now()).await;
                charge.await
            }).await;
            assert!(held);
            result.unwrap();
            assert_eq!(clock.now() - asked, INTERVAL);
            Ok::<Value, CallError>(json!({}))
        },
    ));
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_notification::contribution())
        .with(driver);
    let env = TestEnv::new();
    env.user_configuration(
        r#"
[settings.notifications.channels.ops]
type = "webhook"
url = "env:HOOK_URL"
events = ["limit_threshold"]

[settings.notifications.channels.ops.webhook]
secret = "env:HOOK_SECRET"
"#,
    );
    let secret = format!("whsec_{}", BASE64.encode(&[0x33u8; 32]));

    goodfetch_test_support::runtime().block_on(async {
        let server = MockServer::start_async().await;
        let log = mock_capture(&server, 200, "ok").await;
        let url = server.url("/ops");
        let clock = notification_clock(&env);
        run_composed_session(
            &env,
            env_map(&[("HOOK_URL", &url), ("HOOK_SECRET", &secret)]),
            &composition,
            clock,
            |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                hello(&mut reader, &mut write, None).await;
                let calls = [
                    (
                        "usage.set",
                        json!({ "scope": "install", "usage_kind": "requests", "amount": 2 }),
                    ),
                    ("run.start", json!({ "run_id": "threshold-run" })),
                    (CHARGE.name, json!({})),
                ];
                for (id, (method, params)) in (40..).zip(calls) {
                    let reply = send_rpc(
                        &mut reader,
                        &mut write,
                        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }),
                    )
                    .await;
                    assert!(reply.get("result").is_some(), "{method}: {reply}");
                }
                let now = i64::try_from(clock.wall().duration_since(UNIX_EPOCH).unwrap().as_secs())
                    .unwrap();
                let deliveries = log.lock().unwrap();
                let receipts = verify_signatures(&deliveries, &secret, now).collect::<Vec<_>>();
                assert_eq!(receipts.len(), 1);
                assert_eq!(receipts[0]["type"], "notification.limit_threshold");
            },
        )
        .await;
    });
}

/// AC 3: `slack`, `teams`, `discord`, `telegram`, `sns`, and an SDK
/// `notification` handler channel are each built from their entries, resolve
/// their Secrets, and deliver a Run's failure to a local stand-in.
///
/// Covers: `story:11-264`, `story:11-269`, `setting:notifications.channels`
#[test]
fn chat_sns_and_sdk_handler_channels_deliver_run_failure_to_stand_in() {
    let env = TestEnv::new();
    let bot_token = "123456:ABC-DEF1234ghIkl-zyx57W2v1u123ew11";
    let sns_ok = r#"<PublishResponse xmlns="https://sns.amazonaws.com/doc/2010-03-31/"><PublishResult><MessageId>sns-1</MessageId></PublishResult></PublishResponse>"#;

    runtime().block_on(async {
        let slack_server = MockServer::start_async().await;
        let slack_log = mock_capture(&slack_server, 200, "ok").await;
        let teams_server = MockServer::start_async().await;
        let teams_log = mock_capture(&teams_server, 202, "").await;
        let discord_server = MockServer::start_async().await;
        let discord_log = mock_capture(&discord_server, 204, "").await;
        let telegram_server = MockServer::start_async().await;
        let telegram_log = mock_capture(&telegram_server, 200, r#"{"ok":true}"#).await;
        let sns_server = MockServer::start_async().await;
        let sns_log = mock_capture(&sns_server, 200, sns_ok).await;

        let slack_url = slack_server.url("/services/T0/B0/XXXX");
        let teams_url = teams_server.url("/workflows/abc/triggers/manual/paths/invoke");
        let discord_url = discord_server.url("/api/webhooks/1/tok");
        write_chat_sns_sdk_config(&env, &sns_server.base_url());

        let endpoints = ProviderEndpoints {
            telegram: Some(Url::parse(&telegram_server.base_url()).unwrap()),
            ..ProviderEndpoints::default()
        };
        let sdk_received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let sdk_capture = Arc::clone(&sdk_received);

        run_engine_session(
            &env,
            env_map(&[
                ("SLACK_URL", &slack_url),
                ("TEAMS_URL", &teams_url),
                ("DISCORD_URL", &discord_url),
                ("TELEGRAM_BOT_TOKEN", bot_token),
                ("SNS_ACCESS_KEY_ID", "AKIAIOSFODNN7EXAMPLE"),
                (
                    "SNS_SECRET_ACCESS_KEY",
                    "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY",
                ),
            ]),
            endpoints,
            None,
            |conn| async move {
                let _ = drive_sdk_notification_client(conn, sdk_capture).await;
            },
        )
        .await;

        for (label, log) in [
            ("Slack", &slack_log),
            ("Teams", &teams_log),
            ("Discord", &discord_log),
        ] {
            let reqs = log.lock().unwrap().clone();
            assert_eq!(reqs.len(), 1, "expected 1 {label} request");
            assert!(reqs[0].body.contains("chat-sns-fail-run"));
        }

        let telegram_reqs = telegram_log.lock().unwrap().clone();
        assert_eq!(telegram_reqs.len(), 1);
        assert_eq!(
            telegram_reqs[0].path,
            format!("/bot{bot_token}/sendMessage")
        );
        assert!(telegram_reqs[0].body.contains("-1001234567890"));
        assert!(telegram_reqs[0].body.contains("chat-sns-fail-run"));

        let sns_reqs = sns_log.lock().unwrap().clone();
        assert_eq!(sns_reqs.len(), 1);
        assert!(sns_reqs[0].header("authorization").is_some_and(|h| {
            h.contains("AKIAIOSFODNN7EXAMPLE") && h.contains("/eu-west-1/sns/aws4_request")
        }));
        assert!(
            sns_reqs[0].body.contains("Action=Publish")
                && sns_reqs[0].body.contains("chat-sns-fail-run")
        );

        let sdk_calls = sdk_received.lock().unwrap().clone();
        assert_eq!(sdk_calls.len(), 1);
        assert_eq!(sdk_calls[0]["handler"], "custom_sdk");
        assert_eq!(sdk_calls[0]["event"], "run_failed");
        assert!(
            sdk_calls[0]["text"]
                .as_str()
                .unwrap_or_default()
                .contains("chat-sns-fail-run")
        );
    });
}

/// AC 4: A resumed or replayed Run sends no event twice — the delivery ledger
/// keyed by `(event_id, channel)` in the Run's state suppresses duplicates.
///
/// Covers: `story:11-264`, `story:11-269`, `setting:notifications.channels`
#[test]
fn resumed_or_replayed_run_sends_no_event_twice() {
    let env = TestEnv::new();
    let secret = format!("whsec_{}", BASE64.encode(&[0x55u8; 32]));
    env.user_configuration(
        r#"
[settings.notifications.channels.ops]
type = "webhook"
url = "env:HOOK_URL"

[settings.notifications.channels.ops.webhook]
secret = "env:HOOK_SECRET"
"#,
    );

    runtime().block_on(async {
        let server = MockServer::start_async().await;
        let log = mock_capture(&server, 200, "ok").await;
        let url = server.url("/hook");

        // Epoch 1: start Run and stop it -> delivers `run_stopped` and `run_incomplete` once.
        run_engine_session(
            &env,
            env_map(&[("HOOK_URL", &url), ("HOOK_SECRET", &secret)]),
            ProviderEndpoints::default(),
            None,
            |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                hello(&mut reader, &mut write, None).await;
                let started = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 40, "method": "run.start", "params": { "run_id": "resume-once-run" } }),
                )
                .await;
                assert_eq!(started["result"]["started_as"], "new");
                let stopped = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 41, "method": "run.stop", "params": { "run_id": "resume-once-run" } }),
                )
                .await;
                assert_eq!(stopped["result"]["lifecycle"], "stopped");
            },
        )
        .await;

        let after_first = log.lock().unwrap().len();
        assert_eq!(
            after_first, 2,
            "first stop must deliver run_stopped and run_incomplete once each"
        );

        // Epoch 2: resume the same Run ID and stop it again -> ledger suppresses both events!
        run_engine_session(
            &env,
            env_map(&[("HOOK_URL", &url), ("HOOK_SECRET", &secret)]),
            ProviderEndpoints::default(),
            None,
            |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                hello(&mut reader, &mut write, None).await;
                let resumed = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 42, "method": "run.start", "params": { "run_id": "resume-once-run" } }),
                )
                .await;
                assert_eq!(resumed["result"]["started_as"], "resumed");
                let stopped = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 43, "method": "run.stop", "params": { "run_id": "resume-once-run" } }),
                )
                .await;
                assert_eq!(stopped["result"]["lifecycle"], "stopped");
            },
        )
        .await;

        assert_eq!(
            log.lock().unwrap().len(),
            after_first,
            "resumed Run must not send any event twice"
        );
    });
}

fn run_folder(env: &TestEnv, run_id: &str) -> std::path::PathBuf {
    let version = ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap();
    Home::new(env.home().to_path_buf())
        .runs(&version)
        .join(run_id)
}

#[expect(
    clippy::disallowed_methods,
    reason = "integration test reads trace files back from disk after engine shutdown"
)]
fn read_notification_failures(env: &TestEnv, run_id: &str) -> Vec<NotificationFailure> {
    let path = run_folder(env, run_id).join(RUN_TRACE_NOTIFICATIONS);
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!("expected `{}` to exist: {error}", path.display());
    });
    raw.lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn read_ledger_row(
    env: &TestEnv,
    run_id: &str,
    event_id: &str,
    channel: &str,
) -> (String, u32, Option<String>) {
    #[expect(
        clippy::disallowed_methods,
        reason = "test opens SQLite directly to seed or inspect fixture database"
    )]
    let conn = rusqlite::Connection::open(run_folder(env, run_id).join(RUN_FILE)).unwrap();
    let mut stmt = conn
        .prepare_cached(
            "SELECT state, attempt, failure FROM notification_deliveries WHERE event_id = ?1 AND channel = ?2",
        )
        .unwrap();
    stmt.query_row(rusqlite::params![event_id, channel], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?))
    })
    .unwrap()
}

#[expect(
    clippy::disallowed_methods,
    reason = "integration test reads run.trace zip archive from disk after engine shutdown"
)]
fn assert_trace_archive_contains_notifications(archive_path: &str) {
    let archive_bytes = std::fs::read(archive_path).unwrap();
    assert!(archive_bytes.starts_with(b"PK\x03\x04"));
    assert!(
        archive_bytes
            .windows(b"notifications.jsonl".len())
            .any(|window| window == b"notifications.jsonl"),
        "run.trace archive must include trace/notifications.jsonl"
    );
}

async fn drive_failed_run_epoch(
    conn: goodfetch_engine::transport::Connection,
    run_id: &str,
    expected_started: &str,
    fetch_trace: bool,
) -> Option<String> {
    let (read, mut write) = conn.split();
    let mut reader = BufReader::new(read);
    hello(&mut reader, &mut write, None).await;
    let started = send_rpc(
        &mut reader,
        &mut write,
        json!({ "jsonrpc": "2.0", "id": 50, "method": "run.start", "params": { "run_id": run_id } }),
    )
    .await;
    assert_eq!(started["result"]["started_as"], expected_started);
    let _ = send_rpc(
        &mut reader,
        &mut write,
        json!({ "jsonrpc": "2.0", "id": 51, "method": "test.end_run", "params": { "run_id": run_id, "outcome": "failed" } }),
    )
    .await;
    if !fetch_trace {
        return None;
    }
    let trace_resp = send_rpc(
        &mut reader,
        &mut write,
        json!({ "jsonrpc": "2.0", "id": 52, "method": "run.trace", "params": { "run_id": run_id } }),
    )
    .await;
    Some(
        trace_resp["result"]["trace"]["location"]
            .as_str()
            .unwrap_or_else(|| panic!("expected run.trace location: {trace_resp}"))
            .to_owned(),
    )
}

/// Issue #3892 AC 1: A Run whose channel fails transiently (HTTP 503), then
/// delivers (HTTP 200 after resume past the 5s backoff), records exactly one
/// counted failure (`ops`, `server_error`) in `trace/notifications.jsonl` and
/// its `run.trace` archive next to the settled `delivered` ledger row.
///
/// Covers: `story:11-270`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "test uses Clock::paused to advance past the 5s retry schedule without sleeping (ADR 0059)"
)]
fn transient_run_end_delivery_failure_then_delivery_counts_one_failure_in_run_trace() {
    let env = TestEnv::new();
    let secret = format!("whsec_{}", BASE64.encode(&[0x66u8; 32]));
    env.user_configuration(
        r#"
[settings.notifications.channels.ops]
type = "webhook"
url = "env:HOOK_URL"
events = ["run_failed"]

[settings.notifications.channels.ops.webhook]
secret = "env:HOOK_SECRET"
"#,
    );

    runtime().block_on(async {
        let server = MockServer::start_async().await;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_for_mock = Arc::clone(&hits);
        server
            .mock_async(move |when, then| {
                when.any_request();
                then.respond_with(move |_req: &httpmock::HttpMockRequest| {
                    let count = hits_for_mock.fetch_add(1, Ordering::SeqCst);
                    let status = if count == 0 { 503 } else { 200 };
                    httpmock::HttpMockResponse {
                        status: Some(status),
                        headers: None,
                        body: Some(b"ok".to_vec().into()),
                    }
                });
            })
            .await;
        let url = server.url("/hook");
        let base_time = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

        // Epoch 1: Run fails -> webhook returns 503 (transient server_error) -> scheduled for +5s.
        run_engine_session_with_clock(
            &env,
            env_map(&[("HOOK_URL", &url), ("HOOK_SECRET", &secret)]),
            ProviderEndpoints::default(),
            None,
            Clock::paused(base_time),
            |conn| async move {
                let _ = drive_failed_run_epoch(conn, "transient-fail-run", "new", false).await;
            },
        )
        .await;

        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            read_ledger_row(
                &env,
                "transient-fail-run",
                "run_transient-fail-run_run_failed",
                "ops"
            ),
            ("waiting".to_owned(), 1, None)
        );
        let after_epoch_1 = read_notification_failures(&env, "transient-fail-run");
        assert_eq!(after_epoch_1.len(), 1);
        assert_eq!(after_epoch_1[0].channel, "ops");
        assert_eq!(after_epoch_1[0].failure, "server_error");
        assert_eq!(
            after_epoch_1[0].event_id,
            "run_transient-fail-run_run_failed"
        );
        assert_eq!(after_epoch_1[0].event, "run_failed");
        assert_eq!(after_epoch_1[0].attempt, 0);
        assert!(after_epoch_1[0].transient);

        // Epoch 2: Resume past the 5s retry delay -> webhook returns 200 -> settled delivered, still 1 failure counted.
        let trace_location: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let trace_location_capture = Arc::clone(&trace_location);
        run_engine_session_with_clock(
            &env,
            env_map(&[("HOOK_URL", &url), ("HOOK_SECRET", &secret)]),
            ProviderEndpoints::default(),
            None,
            Clock::paused(base_time + Duration::from_secs(10)),
            |conn| async move {
                *trace_location_capture.lock().unwrap() =
                    drive_failed_run_epoch(conn, "transient-fail-run", "resumed", true).await;
            },
        )
        .await;

        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            read_ledger_row(
                &env,
                "transient-fail-run",
                "run_transient-fail-run_run_failed",
                "ops"
            ),
            ("delivered".to_owned(), 1, None)
        );
        let after_epoch_2 = read_notification_failures(&env, "transient-fail-run");
        assert_eq!(after_epoch_2.len(), 1);
        assert_eq!(after_epoch_2[0].channel, "ops");
        assert_eq!(after_epoch_2[0].failure, "server_error");

        let archive_path = trace_location.lock().unwrap().clone().unwrap();
        assert_trace_archive_contains_notifications(&archive_path);
    });
}

/// Issue #3892 AC 2: A permanent Notification failure (HTTP 410 `gone`) is
/// counted once in `trace/notifications.jsonl` and is not recounted on resume.
///
/// Covers: `story:11-270`
#[test]
fn permanent_run_end_delivery_failure_is_counted_once_across_resume() {
    let env = TestEnv::new();
    let secret = format!("whsec_{}", BASE64.encode(&[0x77u8; 32]));
    env.user_configuration(
        r#"
[settings.notifications.channels.ops]
type = "webhook"
url = "env:HOOK_URL"
events = ["run_failed"]

[settings.notifications.channels.ops.webhook]
secret = "env:HOOK_SECRET"
"#,
    );

    runtime().block_on(async {
        let server = MockServer::start_async().await;
        let log = mock_capture(&server, 410, "gone").await;
        let url = server.url("/gone");

        for (epoch, expected_started) in [(1, "new"), (2, "resumed")] {
            run_engine_session(
                &env,
                env_map(&[("HOOK_URL", &url), ("HOOK_SECRET", &secret)]),
                ProviderEndpoints::default(),
                None,
                move |conn| async move {
                    let (read, mut write) = conn.split();
                    let mut reader = BufReader::new(read);
                    hello(&mut reader, &mut write, None).await;
                    let started = send_rpc(
                        &mut reader,
                        &mut write,
                        json!({ "jsonrpc": "2.0", "id": 60 + epoch, "method": "run.start", "params": { "run_id": "permanent-fail-run" } }),
                    )
                    .await;
                    assert_eq!(started["result"]["started_as"], expected_started);
                    let _ = send_rpc(
                        &mut reader,
                        &mut write,
                        json!({ "jsonrpc": "2.0", "id": 70 + epoch, "method": "test.end_run", "params": { "run_id": "permanent-fail-run", "outcome": "failed" } }),
                    )
                    .await;
                },
            )
            .await;
        }

        assert_eq!(log.lock().unwrap().len(), 1);
        assert_eq!(
            read_ledger_row(&env, "permanent-fail-run", "run_permanent-fail-run_run_failed", "ops"),
            ("failed".to_owned(), 0, Some("gone".to_owned()))
        );
        let recorded = read_notification_failures(&env, "permanent-fail-run");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].channel, "ops");
        assert_eq!(recorded[0].failure, "gone");
        assert_eq!(recorded[0].event_id, "run_permanent-fail-run_run_failed");
        assert_eq!(recorded[0].event, "run_failed");
        assert_eq!(recorded[0].attempt, 0);
        assert!(!recorded[0].transient);
    });
}

/// Issue #3892: A delivery failure on a `notification.subscribe` webhook
/// subscription is counted in the Run trace alongside its settled ledger row.
///
/// Covers: `story:11-270`
#[test]
fn subscribed_webhook_delivery_failure_is_counted_in_run_trace() {
    let env = TestEnv::new();

    runtime().block_on(async {
        let server = MockServer::start_async().await;
        let log = mock_capture(&server, 401, "unauthorized").await;
        let url = server.url("/sub-hook");

        run_engine_session(
            &env,
            BTreeMap::new(),
            ProviderEndpoints::default(),
            None,
            move |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                let hello_resp = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "method": "hello",
                        "params": {
                            "protocol_version": "0.1",
                            "surface": "http_listener",
                            "needs": "collie",
                            "product_version": env!("CARGO_PKG_VERSION")
                        }
                    }),
                )
                .await;
                assert!(hello_resp.get("result").is_some(), "hello failed: {hello_resp}");
                let sub_resp = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({
                        "jsonrpc": "2.0",
                        "id": 80,
                        "method": "notification.subscribe",
                        "params": {
                            "channel": "n8n-trigger",
                            "url": url,
                            "events": ["run_failed"]
                        }
                    }),
                )
                .await;
                assert_eq!(sub_resp["result"]["created"], true);
                let _ = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 81, "method": "run.start", "params": { "run_id": "sub-fail-run" } }),
                )
                .await;
                let _ = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 82, "method": "test.end_run", "params": { "run_id": "sub-fail-run", "outcome": "failed" } }),
                )
                .await;
            },
        )
        .await;

        assert_eq!(log.lock().unwrap().len(), 1);
        assert_eq!(
            read_ledger_row(&env, "sub-fail-run", "run_sub-fail-run_run_failed", "n8n-trigger"),
            ("failed".to_owned(), 0, Some("unauthorized".to_owned()))
        );
        let recorded = read_notification_failures(&env, "sub-fail-run");
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].channel, "n8n-trigger");
        assert_eq!(recorded[0].failure, "unauthorized");
        assert_eq!(recorded[0].event_id, "run_sub-fail-run_run_failed");
        assert_eq!(recorded[0].event, "run_failed");
        assert_eq!(recorded[0].attempt, 0);
        assert!(!recorded[0].transient);
    });
}
