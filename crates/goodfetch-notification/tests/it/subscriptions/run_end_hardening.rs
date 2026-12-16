//! Regression tests for M5 #3955 hardening fixes:
//!
//! 1. Endpoint validation & `egress.no_private_endpoints = true` refusal on
//!    SES, SNS, and webhook channels before ledger claim, AWS signing, or
//!    connection — and zero panics in `Closing::end` on hostile endpoints.
//! 2. Storage-critical stop delivers a single `run_incomplete` (plus
//!    `run_stopped`) through the delivery ledger, honoring `runs: tagged:<tag>`
//!    and deduplicating on resume without duplicate `NotificationDispatcher`
//!    sends.
//! 3. `webhook` channel with `v2a` (`whsk_`) signing secret delivers verifiable
//!    Standard Webhooks `v2a` signatures using the channel name as endpoint ID.
//! 4. Non-matching `notifications.channels` (`runs: tagged:<tag>` or
//!    non-matching `events`) do not advance `journal_position` (`F2.transactions`).
#![expect(
    clippy::disallowed_types,
    reason = "local httpmock stand-in receivers and TestDisk filesystem source run outside the engine (ADR 0060)"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, UNIX_EPOCH};

use data_encoding::BASE64;
use goodfetch_engine::audit::AuditLog;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::governor::{FilesystemReading, FilesystemSource, System};
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::mask::Redaction;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::{Carried, Keychain, RunSecrets, Secrets};
use goodfetch_engine::settings::{Layers, Policy, Resolved, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::webhook_signing::{EndpointId, Received, SigningKey, Verifier};
use goodfetch_engine::{Composition, Dependencies, Engine, Identity};
use goodfetch_notification::channels::{
    BuildInputs, BuildOutcome, ProviderEndpoints, build_channel,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::notifications::{
    ChannelEmail, ChannelSes, ChannelSettings, ChannelSns, ChannelWebhook, EmailProvider,
};
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::TestEnv;
use httpmock::MockServer;
use rusqlite::Connection;
use secrecy::SecretString;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::Notify;

use crate::email::runtime;

const MB: u64 = 1_000_000;
const V2A_SECRET: &str = "whsk_4uKPjji/dhB8w6GW3YYDnIMYvXcdHrvH6lidTr4Z+EY=";

#[derive(Clone, Debug)]
struct CapturedRequest {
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
                    captured
                        .lock()
                        .unwrap()
                        .push(CapturedRequest { headers, body });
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

fn product_version() -> ProductVersion {
    ProductVersion::parse(env!("CARGO_PKG_VERSION")).unwrap()
}

fn run_sqlite_path(env: &TestEnv, run_id: &str) -> PathBuf {
    Home::new(env.home().to_path_buf())
        .runs(&product_version())
        .join(run_id)
        .join("run.sqlite")
}

#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test fixture writes operator-policy.toml once before starting the async runtime"
)]
fn write_operator_policy(env: &TestEnv, body: &str) {
    let dir = Home::new(env.home().to_path_buf()).per_major(&product_version());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("operator-policy.toml"),
        format!("version = \"0.1\"\n\n{body}"),
    )
    .unwrap();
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

async fn hello(
    reader: &mut BufReader<impl tokio::io::AsyncRead + Unpin>,
    write: &mut (impl tokio::io::AsyncWrite + Unpin),
) {
    let resp = send_rpc(
        reader,
        write,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "hello",
            "params": {
                "protocol_version": "0.1",
                "surface": "rust",
                "needs": "collie",
                "product_version": env!("CARGO_PKG_VERSION"),
            }
        }),
    )
    .await;
    assert!(resp.get("result").is_some(), "hello failed: {resp}");
}

async fn run_engine_session<F, Fut>(
    env: &TestEnv,
    environment: BTreeMap<OsString, OsString>,
    governor: Option<System>,
    client_fn: F,
) where
    F: FnOnce(goodfetch_engine::transport::Connection) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_notification::contribution());
    let mut engine = Engine::new(
        Identity {
            product: Product::Collie,
            product_version: product_version(),
            channel: goodfetch_engine::Channel::CratesIo,
        },
        &composition,
    )
    .unwrap();
    if let Some(system) = governor {
        engine = engine.with_governor(system);
    }
    let (network, dialer) = transport::in_memory();
    let deps = Dependencies {
        home: Home::new(env.home().to_path_buf()),
        clock: Clock::system(),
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

/// Under `egress.no_private_endpoints = true`, SES, SNS, and webhook channels
/// targeting loopback stand-ins are refused at construction before any ledger
/// claim, AWS signing, or connection (`0` ledger rows, `0` requests), and
/// `Closing::end` completes cleanly without hanging or panicking.
///
/// Covers: `story:11-264`, `story:11-269`, `setting:notifications.channels`, `setting:egress.no_private_endpoints`
#[test]
fn private_endpoints_refused_before_ledger_claim_or_connection() {
    let env = TestEnv::new();
    let secret = format!("whsec_{}", BASE64.encode(&[0x44u8; 32]));
    write_operator_policy(&env, "[settings.egress]\nno_private_endpoints = true\n");

    runtime().block_on(async {
        let server = MockServer::start_async().await;
        let log = mock_capture(&server, 200, "ok").await;
        let base_url = server.base_url();
        let hook_url = server.url("/hook");

        env.user_configuration(&format!(
            r#"
[settings.notifications.channels.ses_priv]
type = "email"

[settings.notifications.channels.ses_priv.email]
provider = "ses"
to = ["ops@example.com"]
from = "goodfetch@example.com"

[settings.notifications.channels.ses_priv.email.ses]
region = "eu-west-1"
access_key_id = "env:AWS_KEY"
secret_access_key = "env:AWS_SECRET"
endpoint = "{base_url}"

[settings.notifications.channels.sns_priv]
type = "sns"

[settings.notifications.channels.sns_priv.sns]
topic_arn = "arn:aws:sns:eu-west-1:123456789012:alerts"
region = "eu-west-1"
access_key_id = "env:AWS_KEY"
secret_access_key = "env:AWS_SECRET"
endpoint = "{base_url}"

[settings.notifications.channels.hook_priv]
type = "webhook"
url = "env:HOOK_URL"

[settings.notifications.channels.hook_priv.webhook]
secret = "env:HOOK_SECRET"
"#
        ));

        run_engine_session(
            &env,
            env_map(&[
                ("AWS_KEY", "AKIAIOSFODNN7EXAMPLE"),
                ("AWS_SECRET", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
                ("HOOK_URL", &hook_url),
                ("HOOK_SECRET", &secret),
            ]),
            None,
            |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                hello(&mut reader, &mut write).await;
                let started = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 10, "method": "run.start", "params": { "run_id": "priv-refused-run" } }),
                )
                .await;
                assert_eq!(started["result"]["started_as"], "new");
                let stopped = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 11, "method": "run.stop", "params": { "run_id": "priv-refused-run" } }),
                )
                .await;
                assert_eq!(stopped["result"]["lifecycle"], "stopped");
            },
        )
        .await;

        assert_eq!(
            log.lock().unwrap().len(),
            0,
            "egress.no_private_endpoints must prevent every outbound connection"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "test opens SQLite directly to seed or inspect fixture database"
        )]
        let db = Connection::open(run_sqlite_path(&env, "priv-refused-run")).unwrap();
        let ledger_rows: i64 = db
            .prepare_cached("SELECT COUNT(*) FROM notification_deliveries")
            .unwrap()
            .query_row([], |row| row.get(0))
            .unwrap();
        assert_eq!(
            ledger_rows, 0,
            "refused SES/SNS/webhook channels must write 0 notification_deliveries rows"
        );
    });
}

fn ses_channel_with_endpoint(endpoint: &str) -> ChannelSettings {
    ChannelSettings {
        channel_type: Some("email".to_owned()),
        email: Some(ChannelEmail {
            provider: Some(EmailProvider::Ses),
            to: Some(vec!["ops@example.com".to_owned()]),
            from: Some("goodfetch@example.com".to_owned()),
            ses: Some(ChannelSes {
                region: Some("eu-west-1".to_owned()),
                access_key_id: Some("env:AWS_KEY".to_owned()),
                secret_access_key: Some("env:AWS_SECRET".to_owned()),
                session_token: None,
                endpoint: Some(endpoint.to_owned()),
            }),
            ..ChannelEmail::default()
        }),
        ..ChannelSettings::default()
    }
}

fn sns_channel_with_endpoint(endpoint: &str) -> ChannelSettings {
    ChannelSettings {
        channel_type: Some("sns".to_owned()),
        sns: Some(ChannelSns {
            topic_arn: Some("arn:aws:sns:eu-west-1:123456789012:alerts".to_owned()),
            region: Some("eu-west-1".to_owned()),
            access_key_id: Some("env:AWS_KEY".to_owned()),
            secret_access_key: Some("env:AWS_SECRET".to_owned()),
            session_token: None,
            endpoint: Some(endpoint.to_owned()),
        }),
        ..ChannelSettings::default()
    }
}

fn webhook_channel_with_url(url_ref: &str) -> ChannelSettings {
    ChannelSettings {
        channel_type: Some("webhook".to_owned()),
        url: Some(url_ref.to_owned()),
        webhook: Some(ChannelWebhook {
            secret: Some("env:HOOK_SECRET".to_owned()),
            payload: None,
        }),
        ..ChannelSettings::default()
    }
}

/// Programmatically constructed `ChannelSettings` carrying hostile endpoints
/// (`file://`, `wss://`, plain `http://` off loopback, `?query`, `user:pass@`,
/// or >65535-char URIs) are refused by `build_channel` as `BuildOutcome::Failed`
/// without panicking.
///
/// Covers: `story:11-264`, `setting:notifications.channels`
#[test]
fn build_channel_refuses_hostile_aws_and_webhook_endpoints_without_panic() {
    let overlong = format!("https://127.0.0.1:9/{}", "a".repeat(66_000));
    let hostile_aws: [&str; 6] = [
        "file:///tmp/x",
        "wss://wss-ses.example.com:443",
        "http://remote-ses.example.com:8080",
        "https://127.0.0.1:9/?Action=DeleteTopic&Injected=1",
        "https://user:secret@127.0.0.1:9/",
        &overlong,
    ];
    let resolved: Resolved = resolve(
        &Layers {
            operator_policy: Policy {
                settings: Values::read(
                    SettingsLayer::OperatorPolicy,
                    json!({}).as_object().unwrap(),
                    Product::Collie,
                )
                .unwrap(),
                ..Policy::default()
            },
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap();
    let env = TestEnv::new();
    let home = Home::new(env.home().to_path_buf());
    let clock = Clock::system();
    let owner = Arc::new(TaskOwner::root(BlockingPolicy::Inline));
    let audit = Arc::new(AuditLog::of(&home, None, Arc::clone(&owner)));
    let endpoint = NotificationEndpoint::of(&resolved, clock, owner.blocking_threads());
    let hook_secret = format!("whsec_{}", BASE64.encode(&[0x22u8; 32]));
    let run_secrets: RunSecrets = Secrets::new(
        Carried {
            environment: env_map(&[
                ("AWS_KEY", "AKIAIOSFODNN7EXAMPLE"),
                ("AWS_SECRET", "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY"),
                ("HOOK_SECRET", &hook_secret),
                ("BAD_HOOK_FILE", "file:///tmp/x"),
                ("BAD_HOOK_WSS", "wss://hooks.example.com/hook"),
            ]),
            keychain: Keychain::absent(),
            home,
            entropy: Entropy::from_os().unwrap(),
        },
        audit,
        Arc::clone(&owner),
        clock,
    )
    .for_run_under(&resolved, Duration::from_secs(30), Redaction::On);
    let overrides = ProviderEndpoints::default();
    let inputs = BuildInputs {
        run_id: None,
        secrets: &run_secrets,
        endpoint: &endpoint,
        clock,
        overrides: &overrides,
        plugin: None,
    };

    runtime().block_on(async {
        for bad in hostile_aws {
            let email_channel = ses_channel_with_endpoint(bad);
            assert!(
                matches!(
                    build_channel("ses_bad", &email_channel, &inputs).await,
                    BuildOutcome::Failed
                ),
                "SES must refuse endpoint `{}`",
                &bad[..bad.len().min(64)]
            );

            let topic_channel = sns_channel_with_endpoint(bad);
            assert!(
                matches!(
                    build_channel("sns_bad", &topic_channel, &inputs).await,
                    BuildOutcome::Failed
                ),
                "SNS must refuse endpoint `{}`",
                &bad[..bad.len().min(64)]
            );
        }

        for bad_ref in ["env:BAD_HOOK_FILE", "env:BAD_HOOK_WSS"] {
            let hook_channel = webhook_channel_with_url(bad_ref);
            assert!(
                matches!(
                    build_channel("hook_bad", &hook_channel, &inputs).await,
                    BuildOutcome::Failed
                ),
                "webhook must refuse `{bad_ref}`"
            );
        }
    });
}

#[derive(Clone, Debug)]
struct TestDisk {
    root: PathBuf,
    free: Arc<AtomicU64>,
    critical_reads: Arc<AtomicU64>,
    sampled: Arc<Notify>,
}

impl TestDisk {
    fn new(root: PathBuf, free: u64) -> Self {
        Self {
            root,
            free: Arc::new(AtomicU64::new(free)),
            critical_reads: Arc::new(AtomicU64::new(0)),
            sampled: Arc::new(Notify::new()),
        }
    }

    fn set_free(&self, bytes: u64) {
        self.critical_reads.store(0, Ordering::Release);
        self.free.store(bytes, Ordering::Release);
    }

    async fn wait_for_critical_samples(&self, count: u64) {
        while self.critical_reads.load(Ordering::Acquire) < count {
            self.sampled.notified().await;
        }
    }
}

impl FilesystemSource for TestDisk {
    fn identify(&self, folder: &Path) -> Option<u64> {
        folder.starts_with(&self.root).then_some(1)
    }

    fn read(&self, folder: &Path) -> Option<FilesystemReading> {
        if !folder.starts_with(&self.root) {
            return None;
        }
        let free = self.free.load(Ordering::Acquire);
        if free < MB {
            self.critical_reads.fetch_add(1, Ordering::AcqRel);
            self.sampled.notify_waiters();
        }
        Some(FilesystemReading {
            size: 100 * MB,
            free,
            inodes: None,
        })
    }
}

/// On a recorded critical storage stop, `SubscriptionRunEndObserver` delivers
/// `run_stopped` and a single `run_incomplete` through the ledger (respecting
/// `runs: tagged:<tag>` and deduplicating on resume) without a duplicate
/// `storage_critical_stop_notification` from `Recording::end`.
///
/// Covers: `story:11-264`, `story:11-269`, `setting:notifications.channels`, `setting:storage.critical_free`
#[test]
fn storage_critical_stop_delivers_single_run_incomplete_through_ledger() {
    let env = TestEnv::new();
    let secret = format!("whsec_{}", BASE64.encode(&[0x66u8; 32]));
    env.user_configuration(
        r#"
governor.sample_interval = 50
storage.low_free = 2000000
storage.critical_free = 1000000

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
        let nightly_server = MockServer::start_async().await;
        let ops_log = mock_capture(&ops_server, 200, "ok").await;
        let nightly_log = mock_capture(&nightly_server, 200, "ok").await;
        let ops_url = ops_server.url("/ops");
        let nightly_url = nightly_server.url("/nightly");
        let disk = TestDisk::new(env.home().to_path_buf(), 50 * MB);
        let toggle = disk.clone();

        run_engine_session(
            &env,
            env_map(&[
                ("HOOK_URL", &ops_url),
                ("NIGHTLY_URL", &nightly_url),
                ("HOOK_SECRET", &secret),
            ]),
            Some(System::os().with_filesystems(Arc::new(disk))),
            |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                hello(&mut reader, &mut write).await;

                // First critical storage stop on an untagged Run.
                let started = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 10, "method": "run.start", "params": { "run_id": "storage-stop-run" } }),
                )
                .await;
                assert_eq!(started["result"]["started_as"], "new");
                toggle.set_free(MB / 2);
                toggle.wait_for_critical_samples(2).await;
                let first_stop = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 11, "method": "run.finish", "params": { "run_id": "storage-stop-run" } }),
                )
                .await;
                assert_eq!(first_stop["result"]["lifecycle"], "stopped");
                assert_eq!(first_stop["result"]["completeness"], "incomplete");
                assert_eq!(first_stop["result"]["stop_reason"]["resource"], "storage");

                // Resume and hit critical storage stop again -> ledger deduplicates!
                toggle.set_free(50 * MB);
                let resumed = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 12, "method": "run.resume", "params": { "run_id": "storage-stop-run" } }),
                )
                .await;
                assert_eq!(resumed["result"]["started_as"], "resumed");
                toggle.set_free(MB / 2);
                toggle.wait_for_critical_samples(2).await;
                let second_stop = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 13, "method": "run.finish", "params": { "run_id": "storage-stop-run" } }),
                )
                .await;
                assert_eq!(second_stop["result"]["lifecycle"], "stopped");
                assert_eq!(second_stop["result"]["stop_reason"]["resource"], "storage");
            },
        )
        .await;

        let ops_deliveries = ops_log.lock().unwrap().clone();
        let types: Vec<String> = ops_deliveries
            .iter()
            .map(|req| {
                let body: Value = serde_json::from_str(&req.body).unwrap();
                body["type"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(
            types,
            vec!["notification.run_stopped", "notification.run_incomplete"],
            "expected exactly 1 run_stopped and 1 run_incomplete across both stops, got {types:?}"
        );
        assert_eq!(
            nightly_log.lock().unwrap().len(),
            0,
            "untagged Run must not notify `runs = \"tagged:nightly\"` channel"
        );
    });
}

/// A `webhook` channel configured with a `v2a` (`whsk_`) signing secret builds
/// and delivers a valid Standard Webhooks `v2a` signature verified with the
/// channel's name as endpoint ID.
///
/// Covers: `story:11-269`, `story:11-272`, `setting:notifications.channels`
#[test]
fn webhook_channel_with_v2a_whsk_signing_secret_delivers_verifiable_signature() {
    let env = TestEnv::new();
    env.user_configuration(
        r#"
[settings.notifications.channels.ops_v2a]
type = "webhook"
url = "env:HOOK_URL"

[settings.notifications.channels.ops_v2a.webhook]
secret = "env:HOOK_SECRET"
"#,
    );

    runtime().block_on(async {
        let server = MockServer::start_async().await;
        let log = mock_capture(&server, 200, "ok").await;
        let hook_url = server.url("/v2a");

        run_engine_session(
            &env,
            env_map(&[("HOOK_URL", &hook_url), ("HOOK_SECRET", V2A_SECRET)]),
            None,
            |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                hello(&mut reader, &mut write).await;
                let _ = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 10, "method": "run.start", "params": { "run_id": "v2a-run" } }),
                )
                .await;
                let _ = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 11, "method": "run.stop", "params": { "run_id": "v2a-run" } }),
                )
                .await;
            },
        )
        .await;

        let deliveries = log.lock().unwrap().clone();
        assert_eq!(
            deliveries.len(),
            2,
            "v2a webhook channel must deliver run_stopped and run_incomplete"
        );
        let key = SigningKey::from_secret(&SecretString::from(V2A_SECRET.to_owned())).unwrap();
        let verifier = Verifier::new(
            vec![key.verifying_key()],
            Some(EndpointId::new("ops_v2a").unwrap()),
        )
        .unwrap();
        let now_secs = i64::try_from(
            Clock::system()
                .wall()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
        )
        .unwrap();
        for delivery in &deliveries {
            let sig = delivery
                .header("webhook-signature")
                .expect("missing webhook-signature header");
            assert!(sig.starts_with("v2a,"), "expected v2a signature, got {sig}");
            verifier
                .verify_signature(
                    &Received {
                        id: delivery.header("webhook-id"),
                        timestamp: delivery.header("webhook-timestamp"),
                        signature: Some(sig),
                        body: delivery.body.as_bytes(),
                    },
                    now_secs,
                )
                .expect("v2a webhook signature must verify with channel name as endpoint ID");
        }
    });
}

/// Configuring `notifications.channels` that do not match an untagged green
/// Run (`runs = "tagged:nightly"` or `events = ["run_failed"]`) must not open
/// an extra synced SQLite transaction (`journal_position` stays identical to a
/// Run with no channels configured, preserving `F2.transactions`).
///
/// Covers: `story:11-264`, `setting:notifications.channels`
#[test]
fn non_matching_notification_channels_add_zero_extra_run_state_transactions() {
    let baseline_env = TestEnv::new();
    let configured_env = TestEnv::new();
    let secret = format!("whsec_{}", BASE64.encode(&[0x77u8; 32]));
    configured_env.user_configuration(
        r#"
[settings.notifications.channels.nightly]
type = "webhook"
url = "env:HOOK_URL"
runs = "tagged:nightly"

[settings.notifications.channels.nightly.webhook]
secret = "env:HOOK_SECRET"

[settings.notifications.channels.failures_only]
type = "webhook"
url = "env:HOOK_URL"
events = ["run_failed"]

[settings.notifications.channels.failures_only.webhook]
secret = "env:HOOK_SECRET"
"#,
    );

    runtime().block_on(async {
        async fn run_green(env: &TestEnv, extra_env: BTreeMap<OsString, OsString>) -> i64 {
            run_engine_session(env, extra_env, None, |conn| async move {
                let (read, mut write) = conn.split();
                let mut reader = BufReader::new(read);
                hello(&mut reader, &mut write).await;
                let started = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 10, "method": "run.start", "params": { "run_id": "green-f2-run" } }),
                )
                .await;
                assert_eq!(started["result"]["started_as"], "new");
                let finished = send_rpc(
                    &mut reader,
                    &mut write,
                    json!({ "jsonrpc": "2.0", "id": 11, "method": "run.finish", "params": { "run_id": "green-f2-run" } }),
                )
                .await;
                assert_eq!(finished["result"]["lifecycle"], "finished");
            })
            .await;
            #[expect(
                clippy::disallowed_methods,
                reason = "test opens SQLite directly to seed or inspect fixture database"
            )]
            let db = Connection::open(run_sqlite_path(env, "green-f2-run")).unwrap();
            let pos: i64 = db
                .prepare_cached("SELECT journal_position FROM run")
                .unwrap()
                .query_row([], |row| row.get(0))
                .unwrap();
            pos
        }

        let server = MockServer::start_async().await;
        let log = mock_capture(&server, 200, "ok").await;
        let hook_url = server.url("/unused");

        let baseline_pos = run_green(&baseline_env, BTreeMap::new()).await;
        let configured_pos = run_green(
            &configured_env,
            env_map(&[("HOOK_URL", &hook_url), ("HOOK_SECRET", &secret)]),
        )
        .await;

        assert_eq!(
            configured_pos, baseline_pos,
            "non-matching notification channels must not advance journal_position (baseline={baseline_pos}, configured={configured_pos})"
        );
        assert_eq!(
            log.lock().unwrap().len(),
            0,
            "non-matching channels must deliver 0 webhooks"
        );
    });
}
