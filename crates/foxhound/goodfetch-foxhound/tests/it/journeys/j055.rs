//! J-055, "Start a flow when a crawl commits", on the `sdk-rust` surface
//! (ADRs 0026, 0027, 0049, 0063, 0067, 0095 and 0140; spec #611, issue 1525):
//! - A Foxhound crawl with a thin-webhook Sink (`webhook.payload: thin`) on a
//!   Daemon with `http_listener.enabled = true` delivers a signed Standard
//!   Webhooks `records.available` message carrying
//!   `{ type, run_id, dataset, from, to, count, fetch_url }` and never any
//!   Record or credential.
//! - Deduplication on `(run_id, dataset, from)` prevents a resumed Run from
//!   firing twice.
//! - `GET /v1/runs/<run>/datasets/<dataset>/records?from=<n>&to=<m>` returns
//!   `{ dataset, from, to, records, next }`, caps each answer at 1,000 Records
//!   and pages completely with `next`, and reads through the run file's read
//!   connections with zero writer reads (`F2.writer_reads = 0`).
//! - The route enforces every refusal of the Endpoint table (#375) over TLS
//!   and the `hello` version check identically to `POST /v1/rpc`.
#![expect(
    clippy::disallowed_methods,
    reason = "the Journey test starts the Foxhound Daemon, binds loopback servers, and reads the Audit log directly"
)]
#![expect(
    clippy::disallowed_types,
    reason = "loopback servers and direct HTTP/TLS checks run outside the Simulation (ADRs 0060 and 0067)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use goodfetch_collie::EngineChoice;
use goodfetch_counted_work::Row;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonOptions, Drain, Holds, Succession};
use goodfetch_engine::endpoint::{Authorities, Exposure, Termination};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::http_listener::HttpListenerOptions;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::ops::Ops;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::webhook_signing::{
    ID_HEADER, Received, SIGNATURE_HEADER, TIMESTAMP_HEADER, Verifier, VerifyingKey,
};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_foxhound::settings::{self, Settings, crawl, egress, fetch, network};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, DatasetDeclaration, Foxhound, Seed, SinkSettings,
    SinkType, SinkWebhook, WebhookPayload,
};
use goodfetch_protocol::catalog::{PROTOCOL_VERSION, Product};
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::{Lifecycle, RunId, StartedAs};
use goodfetch_test_client::{DaemonClient, Hello, HomeLayout};
use goodfetch_test_support::{
    AuditUnreadable, Canaries, Endpoint, EndpointRunner, JourneyRun, Listener, ListenerKind,
    ListenerTls, MESSAGE_DEADLINE, Rule, RuntimeFile, SecretKind, TestEnv, cli, real_time_runtime,
};
use schemars::JsonSchema;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use url::Url;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const VERSION: &str = env!("CARGO_PKG_VERSION");
const WEBHOOK_SECRET: &str = "whsec_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const SERVER_NAME: &str = "localhost";
const SENSITIVE_MARKER: &str = "J055-SENSITIVE-RECORD-PAYLOAD";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct ProductRecord {
    sku: String,
    title: String,
}

#[derive(Clone, Debug)]
struct CapturedHttp {
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

/// Stops the Daemon rooted at `home` when the guard drops so no Daemon outlives a test.
struct StopsHome(std::path::PathBuf);

impl Drop for StopsHome {
    fn drop(&mut self) {
        let _ = std::process::Command::new(FOXHOUND)
            .env("GOODFETCH_HOME", &self.0)
            .args(["daemon", "stop"])
            .output();
    }
}

fn json_of(env: &TestEnv, arguments: &[&str], extra_env: &[(&str, &str)]) -> Value {
    let mut command = cli(env, FOXHOUND).args(arguments);
    for (k, v) in extra_env {
        command = command.env(k, v);
    }
    let output = command.run().unwrap();
    assert_eq!(
        output.exit,
        Some(0),
        "stdout: {}\nstderr: {}",
        output.stdout,
        output.stderr
    );
    serde_json::from_str(&output.stdout).unwrap()
}

fn daemon_http_listener_address(env: &TestEnv) -> SocketAddr {
    let found = RuntimeFile::read(&RuntimeFile::path(env.home(), VERSION)).unwrap();
    let mut client = DaemonClient::opened(
        &found.endpoint,
        &Hello::needing(Product::Foxhound)
            .surface(Surface::Rust)
            .token(&found.token),
    );
    let status = client.call(1, "daemon.status", &json!({}));
    status["result"]["http_listener"]
        .as_str()
        .expect("http_listener address in daemon.status")
        .parse()
        .unwrap()
}

fn daemon_token(env: &TestEnv) -> String {
    RuntimeFile::read(&RuntimeFile::path(env.home(), VERSION))
        .unwrap()
        .token
}

fn http_listener_token(env: &TestEnv) -> String {
    json_of(env, &["daemon", "http-listener-token", "--json"], &[])["token"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn raw_http_get(address: SocketAddr, target: &str, headers: &[(&str, &str)]) -> (u16, Value) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut request = format!("GET {target} HTTP/1.1\r\nConnection: close\r\n");
    let mut has_host = false;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("host") {
            has_host = true;
        }
        let _ = write!(request, "{name}: {value}\r\n");
    }
    if !has_host {
        let _ = write!(request, "Host: {address}\r\n");
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, response_body) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let parsed: Value = serde_json::from_str(response_body).unwrap();
    (status, parsed)
}

async fn start_webhook_receiver() -> (
    SocketAddr,
    Arc<Mutex<Vec<CapturedHttp>>>,
    Arc<Notify>,
    oneshot::Sender<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received: Arc<Mutex<Vec<CapturedHttp>>> = Arc::default();
    let captured = Arc::clone(&received);
    let delivered = Arc::new(Notify::new());
    let delivered_tx = Arc::clone(&delivered);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let captured = Arc::clone(&captured);
                    let delivered = Arc::clone(&delivered_tx);
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            let Ok(n) = stream.read(&mut tmp).await else { return };
                            if n == 0 { return; }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let head = String::from_utf8_lossy(&buf[..header_end]);
                        let mut headers = BTreeMap::new();
                        let mut content_len = 0usize;
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                let key = k.trim().to_ascii_lowercase();
                                let val = v.trim().to_owned();
                                if key == "content-length" {
                                    content_len = val.parse().unwrap_or(0);
                                }
                                headers.insert(key, val);
                            }
                        }
                        while buf.len() < header_end + content_len {
                            let Ok(n) = stream.read(&mut tmp).await else { return };
                            if n == 0 { break; }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let body = buf[header_end..buf.len().min(header_end + content_len)].to_vec();
                        captured.lock().unwrap().push(CapturedHttp { headers, body });
                        delivered.notify_waiters();

                        let response = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            }
        }
    });
    (addr, received, delivered, stop_tx)
}

async fn start_page_server() -> (SocketAddr, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let _ = stream.read(&mut buf).await;
                        let body = "<html><body><h1>Product</h1></body></html>";
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            }
        }
    });
    (addr, stop_tx)
}

fn crawl_settings(dataset_name: &str, thin_sink: Option<(&str, &str)>) -> Settings {
    let mut base = Settings::new()
        .set(
            network::RESOLVE,
            BTreeMap::from([("site.test".to_owned(), vec!["127.0.0.1".to_owned()])]),
        )
        .set(
            egress::PRIVATE_RANGES,
            vec!["site.test".to_owned(), "127.0.0.1".to_owned()],
        )
        .set(fetch::TIER, fetch::Tier::Http)
        .set(crawl::MAX_REQUESTS, 4u64);
    if let Some((url_env, secret_env)) = thin_sink {
        let mut sinks = BTreeMap::new();
        sinks.insert(
            "thin-flow".to_owned(),
            SinkSettings {
                sink_type: Some(SinkType::Webhook),
                datasets: vec![dataset_name.to_owned()],
                mode: None,
                key: None,
                deliver: None,
                destination: Some(format!("env:{url_env}")),
                target: None,
                files: None,
                schema: None,
                rate: None,
                batch: None,
                webhook: Some(SinkWebhook {
                    signing_secret: Some(format!("env:{secret_env}")),
                    payload: Some(WebhookPayload::Thin),
                    max_batch_bytes: None,
                }),
                embedding: None,
                image: None,
            },
        );
        base = base.set(settings::SINKS, sinks);
    }
    base
}

fn foxhound_daemon_options(
    env: &TestEnv,
    extra_env: &[(&str, String)],
    settings: Settings,
) -> ConnectOptions {
    let mut environment: BTreeMap<OsString, OsString> = env.env_os();
    for (k, v) in extra_env {
        environment.insert(OsString::from(*k), OsString::from(v));
    }
    ConnectOptions::default()
        .engine(EngineChoice::Daemon)
        .no_project()
        .environment(environment)
        .settings(settings)
}

async fn run_commit_crawl(
    env: &TestEnv,
    page_addr: SocketAddr,
    dataset_name: &'static str,
    record_count: usize,
    thin_sink: Option<(&str, &str)>,
    extra_env: &[(&str, String)],
) -> String {
    let opts = foxhound_daemon_options(env, extra_env, crawl_settings(dataset_name, thin_sink));
    Foxhound::scope(opts, async |foxhound| {
        let mut crawl_def = Crawl::new();
        let seed_label = crawl_def.label::<()>("catalog").unwrap();
        let dataset = crawl_def
            .dataset(DatasetDeclaration::<ProductRecord>::new(dataset_name))
            .unwrap();
        let dataset_h = dataset.clone();
        crawl_def
            .handle(&seed_label, move |ctx: CrawlContext<()>| {
                let dataset = dataset_h.clone();
                async move {
                    for index in 1..=record_count {
                        ctx.push(
                            &dataset,
                            &ProductRecord {
                                sku: format!("SKU-{index}"),
                                title: format!("{SENSITIVE_MARKER}-{index}"),
                            },
                        )
                        .await?;
                    }
                    Ok(())
                }
            })
            .unwrap();

        let crawl_run = foxhound
            .start_crawl(
                &crawl_def,
                [Seed::new(
                    format!("http://site.test:{}/catalog", page_addr.port()),
                    &seed_label,
                    (),
                )],
            )
            .await?;
        let run_id = crawl_run.id().to_string();
        let _report = crawl_def.serve(&crawl_run).await?;
        Ok(run_id)
    })
    .await
    .unwrap()
}

fn reason(rule: Rule) -> Option<&'static str> {
    Some(match rule {
        Rule::TokenMissing | Rule::TokenInQueryString | Rule::OriginMissingWithoutHeaderToken => {
            "token_missing"
        }
        Rule::TokenWrong
        | Rule::TokenFromAnotherListener
        | Rule::TokenExpired
        | Rule::TokenRevoked
        | Rule::TokenScopedElsewhere => "token_wrong",
        Rule::HostForeign => "host_foreign",
        Rule::OriginForeign => "origin_foreign",
        Rule::PlainWhereTlsConfigured => "tls_required",
        Rule::SetupRequired => "setup_required",
        Rule::OriginMissing
        | Rule::HelloNotFirst
        | Rule::ProbesAnswerStatusOnly
        | Rule::CertificateUnknownAuthority
        | Rule::CertificateRevoked
        | Rule::CertificateExpired => return None,
    })
}

fn audit_refusals(env: &TestEnv, listener: &str, expected_reason: &str) -> usize {
    let home = Home::new(env.home().to_path_buf());
    let Ok(connection) = rusqlite::Connection::open(home.audit_log()) else {
        return 0;
    };
    let Ok(mut statement) = connection.prepare("SELECT entry FROM entries ORDER BY sequence")
    else {
        return 0;
    };
    statement
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|entry| serde_json::from_str::<Value>(&entry.unwrap()).unwrap())
        .filter(|entry| {
            entry["kind"] == json!("endpoint_authentication_failed")
                && entry["details"] == json!({ "listener": listener, "reason": expected_reason })
        })
        .count()
}

fn audit_verifier<'env>(
    env: &'env TestEnv,
    listener: &'static str,
) -> impl FnMut(ListenerKind, Rule) -> Result<bool, AuditUnreadable> + 'env {
    let mut seen: BTreeMap<&'static str, usize> = BTreeMap::new();
    move |_, rule| {
        let Some(expected_reason) = reason(rule) else {
            return Err(AuditUnreadable::new(format!(
                "{rule:?} is no refusal of {listener}"
            )));
        };
        let earlier = seen.get(expected_reason).copied().unwrap_or(0);
        let deadline = Instant::now() + MESSAGE_DEADLINE;
        loop {
            let now = audit_refusals(env, listener, expected_reason);
            if now > earlier || Instant::now() > deadline {
                seen.insert(expected_reason, now);
                return Ok(now > earlier);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn provision_ops_token(env: &TestEnv, canaries: &mut Canaries) -> String {
    let token = canaries.plant(SecretKind::EndpointToken).value().to_owned();
    let layout = HomeLayout::of(env.home());
    std::fs::create_dir_all(layout.per_major()).unwrap();
    std::fs::write(layout.daemon_file(DaemonFile::OpsToken), &token).unwrap();
    token
}

#[expect(
    clippy::too_many_lines,
    reason = "stop-and-resume thin-webhook crawl helper sets up both epoch 1 and epoch 2 crawls sequentially"
)]
async fn run_resumed_thin_crawl(
    env: &TestEnv,
    page_addr: SocketAddr,
    thin_sink: (&str, &str),
    extra_env: &[(&str, String)],
    webhook_hits: &Arc<Mutex<Vec<CapturedHttp>>>,
    webhook_delivered: &Arc<Notify>,
) -> String {
    let run_id = RunId::parse("j055-thin-resume").unwrap();
    let first_url = format!("http://site.test:{}/catalog", page_addr.port());
    let hold_url = format!("http://site.test:{}/hold", page_addr.port());

    // 1. Start the Crawl Run, commit 3 Records, wait for the Daemon's real
    //    thin-webhook delivery on epoch 1, then stop cleanly.
    let opts = foxhound_daemon_options(env, extra_env, crawl_settings("products", Some(thin_sink)));
    let hits_for_first = Arc::clone(webhook_hits);
    let delivered_for_first = Arc::clone(webhook_delivered);
    let ready_to_stop = Arc::new(Notify::new());
    let ready_tx = Arc::clone(&ready_to_stop);
    let hold_url_first = hold_url.clone();
    let first_url_start = first_url.clone();
    let run_id_first = run_id.clone();
    Foxhound::scope(opts, async |foxhound| {
        let mut crawl_def = Crawl::new();
        let catalog = crawl_def.label::<()>("catalog").unwrap();
        let hold = crawl_def.label::<()>("hold").unwrap();
        let hold_h = hold.clone();
        let products = crawl_def
            .dataset(DatasetDeclaration::<ProductRecord>::new("products"))
            .unwrap();
        let products_h = products.clone();
        crawl_def
            .handle(&catalog, move |ctx: CrawlContext<()>| {
                let products = products_h.clone();
                let hold_label = hold_h.clone();
                let next_url = hold_url_first.clone();
                async move {
                    for index in 1..=3 {
                        ctx.push(
                            &products,
                            &ProductRecord {
                                sku: format!("SKU-{index}"),
                                title: format!("{SENSITIVE_MARKER}-{index}"),
                            },
                        )
                        .await?;
                    }
                    ctx.enqueue(next_url, &hold_label, ()).await?;
                    Ok(())
                }
            })
            .unwrap();
        crawl_def
            .handle(&hold, move |_ctx: CrawlContext<()>| {
                let hits = Arc::clone(&hits_for_first);
                let delivered = Arc::clone(&delivered_for_first);
                let ready = Arc::clone(&ready_tx);
                async move {
                    while hits.lock().unwrap().is_empty() {
                        delivered.notified().await;
                    }
                    ready.notify_one();
                    std::future::pending::<()>().await;
                    Ok(())
                }
            })
            .unwrap();

        let crawl_run = foxhound
            .start_crawl(&crawl_def, [Seed::new(&first_url_start, &catalog, ())])
            .run_id(&run_id_first)
            .await?;
        assert_eq!(crawl_run.started_as(), StartedAs::New);
        tokio::select! {
            served = crawl_def.serve(&crawl_run) => panic!("crawl ended before stop: {served:?}"),
            () = ready_to_stop.notified() => {}
        }
        let stopped = crawl_run.stop().await?.into_inner();
        assert_eq!(stopped.report.lifecycle, Lifecycle::Stopped);
        Ok(())
    })
    .await
    .unwrap();

    // 2. Resume the same Crawl Run on the Daemon: `WebhookSink` is AtLeastOnce,
    //    so resuming re-delivers the committed range on `run_epoch == 2`.
    let opts2 =
        foxhound_daemon_options(env, extra_env, crawl_settings("products", Some(thin_sink)));
    let run_id_second = run_id.clone();
    Foxhound::scope(opts2, async |foxhound| {
        let mut crawl_def = Crawl::new();
        let catalog = crawl_def.label::<()>("catalog").unwrap();
        let hold = crawl_def.label::<()>("hold").unwrap();
        let _products = crawl_def
            .dataset(DatasetDeclaration::<ProductRecord>::new("products"))
            .unwrap();
        crawl_def
            .handle(&catalog, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        crawl_def
            .handle(&hold, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();

        let resumed = foxhound
            .start_crawl(&crawl_def, [Seed::new(&first_url, &catalog, ())])
            .run_id(&run_id_second)
            .await?;
        assert_eq!(resumed.started_as(), StartedAs::Resumed);
        let report = crawl_def.serve(&resumed).await?;
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        Ok(())
    })
    .await
    .unwrap();

    run_id.as_str().to_owned()
}

fn verify_thin_delivery(
    hits: &[CapturedHttp],
) -> (BTreeMap<String, String>, Vec<u8>, Value, usize) {
    assert!(
        hits.len() >= 2,
        "expected at least two real thin-webhook deliveries across stop + resume, got {}",
        hits.len()
    );
    let key = VerifyingKey::from_secret(&SecretString::from(WEBHOOK_SECRET.to_owned())).unwrap();
    let verifier = Verifier::new(vec![key], None).unwrap();
    let now_secs = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();

    let mut seen_ranges = BTreeSet::new();
    let mut epochs = BTreeSet::new();
    let mut fired = 0usize;
    let mut first_payload = None;

    for hit in hits {
        let checked = verifier
            .verify(
                &Received {
                    id: hit.headers.get(ID_HEADER).map(String::as_str),
                    timestamp: hit.headers.get(TIMESTAMP_HEADER).map(String::as_str),
                    signature: hit.headers.get(SIGNATURE_HEADER).map(String::as_str),
                    body: &hit.body,
                },
                now_secs,
            )
            .expect("thin webhook Standard Webhooks signature verifies");
        epochs.insert(checked.run_epoch);
        let delivery = checked.data;
        let dedup_key = (
            delivery["run_id"].as_str().unwrap().to_owned(),
            delivery["dataset"].as_str().unwrap().to_owned(),
            delivery["from"].as_u64().unwrap(),
        );
        if seen_ranges.insert(dedup_key) {
            fired += 1;
        }
        if first_payload.is_none() {
            first_payload = Some(delivery);
        }
    }

    assert!(
        epochs.len() >= 2,
        "expected distinct run_epoch values across stop + resume deliveries, got {epochs:?}"
    );
    let first = &hits[0];
    (
        first.headers.clone(),
        first.body.clone(),
        first_payload.expect("at least one verified payload"),
        fired,
    )
}

struct InProcessPick;

impl Succession for InProcessPick {
    fn is_pick(&self) -> bool {
        true
    }

    fn begin_handover(&self) -> Box<dyn Send> {
        Box::new(())
    }
}

fn measure_http_records_writer_reads(
    env: &TestEnv,
    rt: &tokio::runtime::Runtime,
    big_run_id: &str,
) -> u64 {
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let engine = Engine::new(
        Identity {
            product: Product::Foxhound,
            product_version: ProductVersion::parse(VERSION).expect("valid package version"),
            channel: Channel::CratesIo,
        },
        &goodfetch_foxhound::composition(),
    )
    .unwrap()
    .with_metrics(metrics);
    let token = "j055-f2-in-process-token";
    let path = format!("/v1/runs/{big_run_id}/datasets/bulk/records?from=1&to=1000");

    rt.block_on(async {
        let (in_mem, _dialer) = transport::in_memory();
        let (sock_listener, _) = Network::InMemory(in_mem)
            .listen(Path::new("j055-f2.sock"))
            .unwrap();
        let (http_listener, http_endpoint) = Network::Os
            .listen_at(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .unwrap();
        let DaemonEndpoint::Tcp(http_addr) = http_endpoint else {
            panic!("expected TCP HTTP listener");
        };
        let options = DaemonOptions {
            token: token.to_owned(),
            endpoint: DaemonEndpoint::Tcp(http_addr),
            pid: std::process::id(),
            idle_timeout: Duration::from_millis(50),
            keep_alive: false,
            holds: Holds::new(),
            succession: Arc::new(InProcessPick),
            drain: Drain {
                asked: None,
                grace: Duration::from_secs(1),
            },
            install: None,
            ops: Ops::default(),
            websocket: None,
            accounts: None,
            live_view: None,
            http_listener: Some(HttpListenerOptions {
                listener: http_listener,
                bound: http_addr,
                token: SecretString::from(token.to_owned()),
                exposure: Exposure {
                    authorities: Authorities::loopback(http_addr),
                    termination: Termination::Plain,
                },
            }),
        };
        let dependencies = Dependencies {
            home: Home::new(env.home().to_path_buf()),
            clock: Clock::system(),
            entropy: Entropy::seeded(55),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
            environment: env.env_os(),
            keychain: Keychain::absent(),
        };
        let daemon_task = tokio::spawn(async move {
            engine
                .run_daemon(sock_listener, dependencies, options)
                .await
        });
        let auth = format!("Bearer {token}");
        let (status, body) = tokio::task::spawn_blocking(move || {
            raw_http_get(http_addr, &path, &[("Authorization", &auth)])
        })
        .await
        .unwrap();
        assert_eq!(status, 200, "in-process HTTP Records route failed: {body}");
        assert_eq!(body["records"].as_array().unwrap().len(), 1_000);
        let _ = daemon_task.await.unwrap();
    });
    work.read(Row::WriterReads)
}

fn fetch_and_page_records(
    env: &TestEnv,
    rt: &tokio::runtime::Runtime,
    address: SocketAddr,
    http_token: &str,
    fetch_url: &str,
    page_addr: SocketAddr,
) -> (Value, Value, Value, u64) {
    let parsed = Url::parse(fetch_url).expect("absolute fetch_url");
    let path_and_query = format!(
        "{}{}",
        parsed.path(),
        parsed.query().map(|q| format!("?{q}")).unwrap_or_default()
    );
    let auth = format!("Bearer {http_token}");
    let (status, fetched_products) =
        raw_http_get(address, &path_and_query, &[("Authorization", &auth)]);
    assert_eq!(status, 200, "fetch_url GET failed: {fetched_products}");

    let big_run_id = rt.block_on(run_commit_crawl(env, page_addr, "bulk", 1_250, None, &[]));
    let first_path = format!("/v1/runs/{big_run_id}/datasets/bulk/records?from=1&to=1250");
    let (status_1, page_1) = raw_http_get(address, &first_path, &[("Authorization", &auth)]);
    assert_eq!(status_1, 200, "first page failed: {page_1}");
    let next_from = page_1["next"]
        .as_u64()
        .expect("next cursor after 1,000 Records");
    let second_path =
        format!("/v1/runs/{big_run_id}/datasets/bulk/records?from={next_from}&to=1250");
    let (status_2, page_2) = raw_http_get(address, &second_path, &[("Authorization", &auth)]);
    assert_eq!(status_2, 200, "second page failed: {page_2}");

    let writer_reads = measure_http_records_writer_reads(env, rt, &big_run_id);
    (fetched_products, page_1, page_2, writer_reads)
}

fn exercise_refusals_and_tls_endpoint_table(
    env: &TestEnv,
    rt: &tokio::runtime::Runtime,
    address: SocketAddr,
    http_token: &str,
    thin_run_id: &str,
    page_addr: SocketAddr,
) -> (Vec<u16>, Option<String>, bool) {
    let target = format!("/v1/runs/{thin_run_id}/datasets/products/records?from=1&to=3");
    let auth = format!("Bearer {http_token}");

    let (s_missing, _) = raw_http_get(address, &target, &[]);
    let (s_wrong, _) = raw_http_get(address, &target, &[("Authorization", "Bearer wrong")]);
    let (s_query, _) = raw_http_get(address, &format!("{target}&token={http_token}"), &[]);
    let (s_host, _) = raw_http_get(
        address,
        &target,
        &[("Authorization", &auth), ("Host", "evil.example:9999")],
    );
    let (s_origin, _) = raw_http_get(
        address,
        &target,
        &[("Authorization", &auth), ("Origin", "https://evil.example")],
    );
    let (s_proto, proto_body) = raw_http_get(
        address,
        &target,
        &[
            ("Authorization", &auth),
            ("Goodfetch-Protocol", "999.0"),
            ("Goodfetch-Product", Product::Foxhound.as_str()),
        ],
    );
    let proto_error_code = proto_body["error"]["data"]["code"]
        .as_str()
        .map(ToOwned::to_owned);

    json_of(env, &["daemon", "rotate-token", "--json"], &[]);
    json_of(env, &["daemon", "start", "--json"], &[]);
    let address_after = daemon_http_listener_address(env);
    let next_token = http_listener_token(env);
    let (s_expired, _) = raw_http_get(address_after, &target, &[("Authorization", &auth)]);
    let (s_next_ok, _) = raw_http_get(
        address_after,
        &target,
        &[("Authorization", &format!("Bearer {next_token}"))],
    );
    let refusal_statuses = vec![
        s_missing, s_wrong, s_query, s_expired, s_host, s_origin, s_proto, s_next_ok,
    ];

    let tls_env = TestEnv::new();
    let cert_file = tls_env.folder().join("daemon.crt");
    let key_file = tls_env.folder().join("daemon.key");
    let key_pair = rcgen::KeyPair::generate().unwrap();
    let generated = rcgen::CertificateParams::new(vec![SERVER_NAME.to_owned()])
        .unwrap()
        .self_signed(&key_pair)
        .unwrap();
    std::fs::write(&cert_file, generated.pem()).unwrap();
    std::fs::write(&key_file, key_pair.serialize_pem()).unwrap();
    let mut canaries = Canaries::new(tls_env.seed());
    let ops_token = provision_ops_token(&tls_env, &mut canaries);
    tls_env.user_configuration(&format!(
        "daemon.idle_timeout = 60000\n\
         daemon.tls.cert_file = \"{}\"\n\
         daemon.tls.key_file = \"{}\"\n\
         http_listener.enabled = true\n\
         http_listener.port = 0\n\
         egress.private_ranges = [\"site.test\", \"127.0.0.1\"]\n",
        cert_file.display(),
        key_file.display(),
    ));
    let _stops_tls = StopsHome(tls_env.home().to_path_buf());
    json_of(&tls_env, &["daemon", "start", "--json"], &[]);
    let tls_run_id = rt.block_on(run_commit_crawl(
        &tls_env,
        page_addr,
        "products",
        3,
        None,
        &[],
    ));
    let tls_http_addr = daemon_http_listener_address(&tls_env);
    let tls_http_token = http_listener_token(&tls_env);
    let tls_daemon_token = daemon_token(&tls_env);
    let tls = ListenerTls::new(SERVER_NAME, generated.der().to_vec());
    let listener = Listener::new(
        ListenerKind::HttpListener,
        Endpoint::HttpGet {
            address: tls_http_addr,
            path: format!("/v1/runs/{tls_run_id}/datasets/products/records?from=1&to=3"),
            protocol: PROTOCOL_VERSION.to_string(),
            product: Product::Foxhound.as_str().to_owned(),
        },
        tls_http_token,
    )
    .with_other_listener_token(tls_daemon_token)
    .with_scoped_elsewhere_token(ops_token)
    .with_revoked_token("revoked-http-listener-token")
    .over_tls(tls);

    let ran = EndpointRunner::new(audit_verifier(&tls_env, "http_listener")).run(&listener);
    assert_eq!(
        ran,
        Ok(()),
        "EndpointRunner failed on Records route: {ran:?}"
    );
    (refusal_statuses, proto_error_code, true)
}

/// J-055: Start a flow when a crawl commits.
///
#[derive(Default)]
struct J055Observed {
    http_address: Option<SocketAddr>,
    http_token: String,
    daemon_token: String,
    thin_run_id: String,
    thin_payload: Option<Value>,
    thin_headers: BTreeMap<String, String>,
    thin_raw_body: Vec<u8>,
    dedup_fired_count: usize,
    fetched_products: Option<Value>,
    paged_first: Option<Value>,
    paged_second: Option<Value>,
    writer_reads_on_records_read: u64,
    refusal_statuses: Vec<u16>,
    proto_error_code: Option<String>,
    tls_endpoint_table_ok: bool,
}

fn assert_thin_delivery_clean(obs: &J055Observed) {
    let payload = obs.thin_payload.as_ref().unwrap();
    let address = obs.http_address.unwrap();
    let expected_url = format!(
        "http://{address}/v1/runs/{}/datasets/products/records?from=1&to=3",
        obs.thin_run_id
    );
    assert_eq!(payload["type"], json!("records.available"));
    assert_eq!(payload["run_id"], json!(obs.thin_run_id));
    assert_eq!(payload["dataset"], json!("products"));
    assert_eq!(payload["from"], json!(1));
    assert_eq!(payload["to"], json!(3));
    assert_eq!(payload["count"], json!(3));
    assert_eq!(payload["fetch_url"], json!(expected_url));

    let body_text = String::from_utf8_lossy(&obs.thin_raw_body);
    assert!(
        !body_text.contains(SENSITIVE_MARKER),
        "Record leaked: {body_text}"
    );
    assert!(
        !body_text.contains(&obs.http_token),
        "HTTP token leaked: {body_text}"
    );
    assert!(
        !body_text.contains(&obs.daemon_token),
        "Daemon token leaked: {body_text}"
    );
    assert!(
        !body_text.contains(WEBHOOK_SECRET),
        "Webhook secret leaked: {body_text}"
    );
    assert!(
        !body_text.contains("SKU-1"),
        "Record SKU leaked: {body_text}"
    );
    for (k, v) in &obs.thin_headers {
        assert!(
            !v.contains(&obs.http_token),
            "HTTP token leaked in header {k}"
        );
        assert!(
            !v.contains(WEBHOOK_SECRET),
            "Webhook secret leaked in header {k}"
        );
    }
    assert_eq!(obs.dedup_fired_count, 1);
}

fn assert_records_paged(obs: &J055Observed) {
    let products = obs.fetched_products.as_ref().unwrap();
    assert_eq!(products["dataset"], json!("products"));
    assert_eq!(products["from"], json!(1));
    assert_eq!(products["to"], json!(3));
    assert_eq!(products["next"], Value::Null);
    let product_rows = products["records"].as_array().unwrap();
    assert_eq!(product_rows.len(), 3);
    assert_eq!(product_rows[0]["value"]["sku"], json!("SKU-1"));
    assert_eq!(product_rows[2]["value"]["sku"], json!("SKU-3"));

    let p1 = obs.paged_first.as_ref().unwrap();
    assert_eq!(p1["dataset"], json!("bulk"));
    assert_eq!(p1["from"], json!(1));
    assert_eq!(p1["to"], json!(1000));
    assert_eq!(p1["next"], json!(1001));
    assert_eq!(p1["records"].as_array().unwrap().len(), 1000);
    assert_eq!(p1["records"][0]["number"], json!(1));
    assert_eq!(p1["records"][999]["number"], json!(1000));

    let p2 = obs.paged_second.as_ref().unwrap();
    assert_eq!(p2["dataset"], json!("bulk"));
    assert_eq!(p2["from"], json!(1001));
    assert_eq!(p2["to"], json!(1250));
    assert_eq!(p2["next"], Value::Null);
    assert_eq!(p2["records"].as_array().unwrap().len(), 250);
    assert_eq!(p2["records"][0]["number"], json!(1001));
    assert_eq!(p2["records"][249]["number"], json!(1250));

    assert_eq!(obs.writer_reads_on_records_read, 0);
}

fn start_daemon_and_commit_thin_crawl(
    env: &TestEnv,
    rt: &tokio::runtime::Runtime,
    webhook_url: &str,
    page_addr: SocketAddr,
    webhook_hits: &Arc<Mutex<Vec<CapturedHttp>>>,
    webhook_delivered: &Arc<Notify>,
    obs: &mut J055Observed,
) {
    json_of(
        env,
        &["daemon", "start", "--json"],
        &[
            ("J055_WEBHOOK_URL", webhook_url),
            ("J055_WEBHOOK_SECRET", WEBHOOK_SECRET),
        ],
    );
    obs.http_address = Some(daemon_http_listener_address(env));
    obs.http_token = http_listener_token(env);
    obs.daemon_token = daemon_token(env);
    let extra_env = vec![
        ("J055_WEBHOOK_URL", webhook_url.to_owned()),
        ("J055_WEBHOOK_SECRET", WEBHOOK_SECRET.to_owned()),
    ];
    obs.thin_run_id = rt.block_on(run_resumed_thin_crawl(
        env,
        page_addr,
        ("J055_WEBHOOK_URL", "J055_WEBHOOK_SECRET"),
        &extra_env,
        webhook_hits,
        webhook_delivered,
    ));
    let deadline = Instant::now() + Duration::from_secs(15);
    while webhook_hits.lock().unwrap().len() < 2 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Covers: story:11-1140, story:11-1144
#[test]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-055",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-055's sdk-rust variant starts");

    let rt = real_time_runtime();
    let (webhook_addr, webhook_hits, webhook_delivered, stop_webhook) =
        rt.block_on(start_webhook_receiver());
    let (page_addr, stop_page) = rt.block_on(start_page_server());
    let webhook_url = format!("http://{webhook_addr}/flow-hook");
    let mut obs = J055Observed {
        writer_reads_on_records_read: u64::MAX,
        ..J055Observed::default()
    };

    run.env().user_configuration(
        "daemon.idle_timeout = 60000\n\
         http_listener.enabled = true\n\
         http_listener.port = 0\n\
         egress.private_ranges = [\"site.test\", \"127.0.0.1\"]\n",
    );
    let _stops_main = StopsHome(run.env().home().to_path_buf());

    run.step(
        "Start a Foxhound Daemon with `http_listener.enabled = true`, configure a crawl with a thin-webhook Sink (`webhook.payload: thin`), and commit Records to a Dataset",
        |run| {
            start_daemon_and_commit_thin_crawl(
                run.env(),
                &rt,
                &webhook_url,
                page_addr,
                &webhook_hits,
                &webhook_delivered,
                &mut obs,
            );
        },
    );

    run.step(
        "Verify the signed Standard Webhooks `records.available` delivery, inspect it for zero Records and zero credentials, and replay the same `(run_id, dataset, from)` after a Run resume",
        |_| {
            let hits = webhook_hits.lock().unwrap().clone();
            let (h, b, p, f) = verify_thin_delivery(&hits);
            (obs.thin_headers, obs.thin_raw_body, obs.thin_payload, obs.dedup_fired_count) =
                (h, b, Some(p), f);
        },
    );

    run.step(
        "Fetch the committed Records through `fetch_url` (`GET /v1/runs/<run>/datasets/<dataset>/records?from=<n>&to=<m>`) and page with `next` over a Dataset larger than 1,000 Records",
        |run| {
            let fetch_url = obs.thin_payload.as_ref().unwrap()["fetch_url"].as_str().unwrap();
            let (p, p1, p2, wr) = fetch_and_page_records(
                run.env(), &rt, obs.http_address.unwrap(), &obs.http_token, fetch_url, page_addr,
            );
            (obs.fetched_products, obs.paged_first, obs.paged_second, obs.writer_reads_on_records_read) =
                (Some(p), Some(p1), Some(p2), wr);
        },
    );

    run.step(
        "Exercise missing/wrong/expired/query tokens (401), foreign `Host`/`Origin` (403), refused `Goodfetch-Protocol` (400), and the full Endpoint table (#375) over TLS against the Records route",
        |run| {
            (obs.refusal_statuses, obs.proto_error_code, obs.tls_endpoint_table_ok) =
                exercise_refusals_and_tls_endpoint_table(
                    run.env(), &rt, obs.http_address.unwrap(), &obs.http_token, &obs.thin_run_id, page_addr,
                );
        },
    );

    run.check(
        "One signed `records.available` message is delivered per committed range with no Record or credential, and deduplication on `(run_id, dataset, from)` prevents a resumed Run from firing twice",
        |_| assert_thin_delivery_clean(&obs),
    );
    run.check(
        "The Records route returns `{ dataset, from, to, records, next }` capped at 1,000 Records per answer, pages completely with `next`, and reads through the run file's read connections with zero writer reads",
        |_| assert_records_paged(&obs),
    );
    run.check(
        "Every token, `Host`, `Origin`, TLS, and `hello` version refusal on the Records route matches `POST /v1/rpc` and passes the Endpoint table (#375)",
        |_| {
            assert_eq!(obs.refusal_statuses, vec![401, 401, 401, 401, 403, 403, 400, 200]);
            assert_eq!(obs.proto_error_code.as_deref(), Some("protocol_version_unsupported"));
            assert!(obs.tls_endpoint_table_ok);
        },
    );

    let _ = stop_webhook.send(());
    let _ = stop_page.send(());

    run.finish()
        .expect("J-055's document is written")
        .assert_proved();
}
