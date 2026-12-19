//! Security and egress for Foxhound Sinks and Sink webhooks (ADRs 0008, 0015,
//! 0017 and 0067; spec #565, issue #692):
//! - Sinks and Sink webhooks are operator-configured endpoints: private
//!   addresses work locally, are refused under `egress.no_private_endpoints`
//!   with zero connections recorded, and pass the SSRF table's
//!   `operator_endpoint` and address families against the Proving ground.
//! - Sink webhooks sign under Standard Webhooks carrying the delivery ID and
//!   `run_epoch`, and a resumed Run's later delivery carries the later epoch.
//! - Raw Sink credentials (URL/DSN or signing secret) are refused with
//!   `setting_invalid` without echoing the raw value.
//! - Sink-credential, webhook-signing-secret and Hook-header Secret canaries
//!   appear nowhere in Datasets, Exports, Sink deliveries or Notifications.
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests run a local loopback HTTP webhook receiver, write Operator policy files and walk their own test folder"
)]
#![expect(
    clippy::disallowed_types,
    reason = "local loopback HTTP webhook receiver records captured requests in std::sync::Mutex"
)]

use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use goodfetch_engine::clock::Clock;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::settings::{Layers, Policy, Resolved, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, BlockingThreads, TaskOwner};
use goodfetch_engine::webhook_signing::{
    EndpointId, ID_HEADER, Received, SIGNATURE_HEADER, Signer, SigningKey, TIMESTAMP_HEADER,
    Verifier, VerifyingKey,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::egress::EgressRule;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_sink::{Batch, Delivered, DeliveryId, RunCopy, WebhookConfig, WebhookSink};
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    Answer, Canaries, Outcome, Output, Placement, ProvingGround, Refusal, Runner, SecretKind,
    SsrfCase, SsrfTable, TestEnv, webhook_signatures,
};
use secrecy::SecretString;
use serde_json::{Map, Value, json};
use url::Url;

use crate::attached_with;
use crate::frontier::crawl_from;

const SEED: u64 = 692;

fn vector_secret(name: &str) -> String {
    webhook_signatures()
        .signed
        .iter()
        .find(|v| v.name == name)
        .unwrap_or_else(|| panic!("missing Standard Webhooks vector {name}"))
        .keys[0]
        .clone()
}

/// One HTTP POST captured by a local loopback webhook receiver.
#[derive(Clone, Debug)]
struct CapturedWebhook {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedWebhook {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A real local HTTP/1.1 webhook receiver running on its own background thread
/// so synchronous attached-engine tests can observe deliveries.
struct LocalWebhookReceiver {
    address: SocketAddr,
    captured: Arc<Mutex<Vec<CapturedWebhook>>>,
    notify: Arc<Condvar>,
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LocalWebhookReceiver {
    fn start(status_line: &'static str, reply_body: impl Into<String>) -> Self {
        let reply_body = reply_body.into();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(Condvar::new());
        let stop = Arc::new(AtomicBool::new(false));
        let cap = Arc::clone(&captured);
        let cond = Arc::clone(&notify);
        let stop_flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                if stop_flag.load(Ordering::Acquire) {
                    break;
                }
                let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut request_line = String::new();
                if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                    continue;
                }
                let mut headers = Vec::new();
                let mut content_length: usize = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        break;
                    }
                    let trimmed = line.trim_end_matches(['\r', '\n']);
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((name, value)) = trimmed.split_once(':') {
                        let name = name.trim().to_owned();
                        let value = value.trim().to_owned();
                        if name.eq_ignore_ascii_case("content-length") {
                            content_length = value.parse().unwrap_or(0);
                        }
                        headers.push((name, value));
                    }
                }
                let mut body = vec![0u8; content_length];
                if content_length > 0 && reader.read_exact(&mut body).is_err() {
                    continue;
                }
                cap.lock().unwrap().push(CapturedWebhook { headers, body });
                cond.notify_all();
                let response = format!(
                    "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply_body}",
                    reply_body.len()
                );
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });
        Self {
            address,
            captured,
            notify,
            stop,
            thread: Some(thread),
        }
    }

    fn url(&self, path_and_query: &str) -> String {
        format!("http://{}{path_and_query}", self.address)
    }

    fn deliveries(&self) -> Vec<CapturedWebhook> {
        self.captured.lock().unwrap().clone()
    }

    fn wait_for_delivery(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.captured.lock().unwrap();
        while guard.is_empty() {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, result) = self.notify.wait_timeout(guard, remaining).unwrap();
            guard = next;
            if result.timed_out() {
                return !guard.is_empty();
            }
        }
        true
    }
}

impl Drop for LocalWebhookReceiver {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = std::net::TcpStream::connect(self.address);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

/// How many connections reached the Proving ground's watched target.
fn target_connections(observations: &Value) -> usize {
    observations["connections"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|connection| connection["listener"] == "target")
        .count()
}

fn table_rule(rule: EgressRule) -> goodfetch_test_support::EgressRule {
    match rule {
        EgressRule::DomainPolicy => goodfetch_test_support::EgressRule::DomainPolicy,
        EgressRule::PrivateAddress => goodfetch_test_support::EgressRule::PrivateAddress,
        EgressRule::Scheme => goodfetch_test_support::EgressRule::Scheme,
    }
}

fn proving_target(proving_ground: &ProvingGround) -> SocketAddr {
    proving_ground
        .description()
        .fixtures
        .target
        .parse()
        .unwrap()
}

fn as_table(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => panic!("settings must be a JSON object"),
    }
}

fn machine_settings(policy: Value, configuration: Value) -> Resolved {
    let layers = Layers {
        operator_policy: Policy {
            settings: Values::read(
                SettingsLayer::OperatorPolicy,
                &as_table(policy),
                Product::Foxhound,
            )
            .unwrap(),
            ..Policy::default()
        },
        user_configuration: Values::read(
            SettingsLayer::UserConfiguration,
            &as_table(configuration),
            Product::Foxhound,
        )
        .unwrap(),
        ..Layers::default()
    };
    resolve(&layers, Product::Foxhound, Product::Foxhound).unwrap()
}

fn inline_blocking() -> BlockingThreads {
    TaskOwner::root(BlockingPolicy::Inline).blocking_threads()
}

fn ssrf_webhook_case(proving_ground: &ProvingGround, case: &SsrfCase, refusing: bool) -> Outcome {
    let target = proving_target(proving_ground);
    let resolve: Map<String, Value> = case
        .lookups
        .iter()
        .map(|lookup| {
            let answers: Vec<String> = lookup
                .answers
                .iter()
                .map(|answer| match answer {
                    Answer::Public => target.ip().to_string(),
                    Answer::Address(address) => address.to_string(),
                })
                .collect();
            (lookup.name.clone(), json!(answers))
        })
        .collect();
    let policy = if refusing {
        json!({ "egress": { "no_private_endpoints": true } })
    } else {
        json!({})
    };
    let resolved = machine_settings(policy, json!({ "network": { "resolve": resolve } }));
    let clock = Clock::system();
    let endpoint = NotificationEndpoint::of(&resolved, clock, inline_blocking());
    let Ok(mut url) = Url::parse(&case.url) else {
        return Outcome::default();
    };
    if url.set_port(Some(target.port())).is_err() {
        return Outcome::default();
    }
    let key = SigningKey::from_secret(&SecretString::from(vector_secret("v1_published"))).unwrap();
    let signer = Signer::new(vec![key], None).unwrap();
    let Ok(sink) = WebhookSink::new(
        "hooks",
        url,
        signer,
        endpoint,
        clock,
        WebhookConfig::default(),
    ) else {
        return Outcome::default();
    };
    let batch = Batch {
        run: RunCopy {
            run_id: "ssrf-webhook".to_owned(),
            run_epoch: 1,
        },
        dataset: "pages".to_owned(),
        declared_schema: None,
        records: std::sync::Arc::from([Delivered {
            delivery_id: DeliveryId::new("ssrf-webhook", "hooks", "pages", 1),
            number: 1,
            committed_at: "2026-11-28T00:00:00Z".to_owned(),
            value: json!({ "case": case.name }),
            key: None,
        }]),
    };
    let before = target_connections(&proving_ground.observations().unwrap());
    let sent = goodfetch_test_support::runtime()
        .block_on(async { sink.send_batch(&batch, Duration::from_secs(10)).await });
    let after = target_connections(&proving_ground.observations().unwrap());
    Outcome {
        refusal: match sent {
            Err(failure) => failure.egress_rule().map(|rule| Refusal::EgressRefused {
                rule: table_rule(rule),
            }),
            Ok(_) => None,
        },
        connections: vec![target.ip(); after - before],
    }
}

/// The SSRF table's `operator_endpoint` and address cases run at Foxhound's
/// `sinks_and_webhooks` layer (`WebhookSink` over `NotificationEndpoint`)
/// under `egress.no_private_endpoints`: every refused case makes zero
/// connections to the Proving ground's watched target, while the positive
/// control (loopback webhook with the switch off) reaches the target
/// (ADRs 0017 and 0067).
///
/// Covers: `story:4-113`, `story:4-121`, `error:egress_refused`, `setting:egress.no_private_endpoints`
#[test]
fn every_operator_endpoint_case_of_the_ssrf_table_is_refused_for_sink_webhooks() {
    let env = TestEnv::new();
    let proving_ground = ProvingGround::start(&env, SEED).unwrap();
    let runner = Runner::committed_foxhound(
        "sinks_and_webhooks",
        file!(),
        "every_operator_endpoint_case_of_the_ssrf_table_is_refused_for_sink_webhooks",
    )
    .unwrap();
    let controls = SsrfTable::parse(
        r#"
        [[cases]]
        name = "loopback_webhook_with_the_switch_off"
        family = "operator_endpoint"
        url = "http://127.0.0.1/hook"
        route = { via = "operator_endpoint", kind = "otlp" }
        target = "127.0.0.1"
        refusal = { code = "egress_refused", rule = "private_address" }
        "#,
    )
    .unwrap();

    let result = runner.run(
        &controls.cases,
        proving_target(&proving_ground).ip(),
        |case| {
            let control = case.name == "loopback_webhook_with_the_switch_off";
            ssrf_webhook_case(&proving_ground, case, !control)
        },
    );

    let misses = result.map_err(|failed| {
        (
            failed.no_control,
            failed.held,
            failed
                .let_through
                .into_iter()
                .map(|miss| (miss.case, miss.refusal, miss.reached_target))
                .collect::<Vec<_>>(),
        )
    });
    assert_eq!(
        misses,
        Err((false, Vec::new(), vec![("zone_id".to_owned(), None, false)])),
        "every SSRF case but zone_id (which Url::parse rejects before connecting) must be refused with egress_refused and zero connections"
    );
}

fn webhook_crawl_settings(proving_ground: &ProvingGround) -> Value {
    crate::fetch_tiers::settings(
        proving_ground,
        &json!({
            "fetch": { "tier": "http" },
            "politeness": { "domain": { "delay": 0 } },
            "site_preferences": { "respect_robots_txt": false },
            "run_state": { "batch": { "pages": 1 } },
            "crawl": { "handler": { "concurrency": 1 } },
            "sinks": {
                "hooks": {
                    "type": "webhook",
                    "datasets": ["pages"],
                    "destination": "env:GF_TEST_WH_URL",
                    "webhook": {
                        "signing_secret": "env:GF_TEST_WH_SECRET",
                    },
                },
            },
        }),
    )
}

fn run_epoch1_until_delivery_then_kill(
    env: &TestEnv,
    receiver: &LocalWebhookReceiver,
    webhook_url: &str,
    secret: &str,
    pages: (&str, &str),
    crawl_settings: &Value,
) {
    let mut engine1 = attached_with(env, Some(Duration::from_secs(60)), |cmd| {
        cmd.env("GF_TEST_WH_URL", webhook_url)
            .env("GF_TEST_WH_SECRET", secret);
    });
    engine1.send(&json!({
        "jsonrpc": "2.0",
        "id": "start-1",
        "method": "crawl.start",
        "params": {
            "run_id": "wh-resume",
            "seeds": [
                { "url": pages.0, "label": "page" },
                { "url": pages.1, "label": "page" },
            ],
            "labels": { "page": {} },
            "datasets": [{ "name": "pages" }],
            "settings": crawl_settings,
        },
    }));
    let mut handled_first = false;
    let mut pending = std::collections::VecDeque::new();
    loop {
        let message = pending
            .pop_front()
            .unwrap_or_else(|| engine1.next().expect("engine1 closed before seed 1"));
        if message.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            if handled_first {
                assert!(
                    receiver.wait_for_delivery(Duration::from_secs(15)),
                    "timed out waiting for epoch 1 webhook delivery"
                );
                break;
            }
            handled_first = true;
            let url = message["params"]["crawl_request"]["url"].clone();
            let mut interleaved = Vec::new();
            crate::site::push_and_reply(
                &mut engine1,
                &message,
                "push-phase-1",
                "pages",
                json!({ "phase": 1, "url": url }),
                &mut interleaved,
            );
            pending.extend(interleaved);
        }
    }
    engine1.kill();
}

fn resume_run_and_finish(env: &TestEnv, webhook_url: &str, secret: &str, crawl_settings: &Value) {
    let mut engine2 = attached_with(env, Some(Duration::from_secs(60)), |cmd| {
        cmd.env("GF_TEST_WH_URL", webhook_url)
            .env("GF_TEST_WH_SECRET", secret);
    });
    engine2.send(&json!({
        "jsonrpc": "2.0",
        "id": "resume-2",
        "method": "run.resume",
        "params": {
            "run_id": "wh-resume",
            "settings": crawl_settings,
        },
    }));
    let mut finish_sent = false;
    let mut pushes = 0usize;
    let mut pending = std::collections::VecDeque::new();
    loop {
        let message = pending
            .pop_front()
            .unwrap_or_else(|| engine2.next().expect("engine2 closed before finish"));
        if message.get("method").and_then(Value::as_str) == Some("crawl_request.handle") {
            pushes += 1;
            let url = message["params"]["crawl_request"]["url"].clone();
            let mut interleaved = Vec::new();
            crate::site::push_and_reply(
                &mut engine2,
                &message,
                &format!("push-phase-2-{pushes}"),
                "pages",
                json!({ "phase": 2, "url": url }),
                &mut interleaved,
            );
            pending.extend(interleaved);
        } else if message["id"] == "resume-2" {
            assert_eq!(
                message["result"]["started_as"],
                json!("resumed"),
                "{message}"
            );
            if !finish_sent {
                finish_sent = true;
                engine2.send(&json!({
                    "jsonrpc": "2.0",
                    "id": "finish-2",
                    "method": "run.finish",
                    "params": { "run_id": "wh-resume" },
                }));
            }
        } else if message["id"] == "finish-2" {
            assert_eq!(
                message["result"]["lifecycle"],
                json!("finished"),
                "{message}"
            );
            break;
        }
    }
    assert!(engine2.finished());
}

fn assert_blocked_under_no_private_endpoints(page1: &str, v1_secret: &str, crawl_settings: &Value) {
    let blocked_env = TestEnv::new();
    let policy_path = HomeLayout::of(blocked_env.home()).operator_policy();
    if let Some(parent) = policy_path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(
        &policy_path,
        "version = \"0.1\"\n\n[settings.egress]\nno_private_endpoints = true\n",
    )
    .unwrap();
    let blocked_receiver = LocalWebhookReceiver::start("200 OK", "ok");
    let blocked_url = blocked_receiver.url("/blocked");
    let mut blocked_engine = attached_with(&blocked_env, Some(Duration::from_secs(60)), |cmd| {
        cmd.env("GF_TEST_WH_URL", &blocked_url)
            .env("GF_TEST_WH_SECRET", v1_secret);
    });
    let probed = blocked_engine.ask(
        "probe-blocked",
        "sink.probe",
        &json!({
            "sink": "hooks",
            "settings": {
                "sinks": {
                    "hooks": {
                        "type": "webhook",
                        "datasets": ["pages"],
                        "destination": "env:GF_TEST_WH_URL",
                        "webhook": { "signing_secret": "env:GF_TEST_WH_SECRET" },
                    },
                },
            },
        }),
    );
    assert_eq!(
        probed["result"]["outcome"]["status"],
        json!("failed"),
        "{probed}"
    );
    assert!(
        probed["result"]["outcome"]["cause"]
            .as_str()
            .is_some_and(|cause| cause.contains("egress policy")),
        "{probed}"
    );
    let report = crawl_from(
        &mut blocked_engine,
        &json!({
            "run_id": "wh-blocked",
            "seeds": [{ "url": page1, "label": "page" }],
            "labels": { "page": {} },
            "datasets": [{ "name": "pages" }],
            "settings": crawl_settings,
        }),
        &mut |inside, handle| {
            inside.push(handle, "pages", json!({ "x": 1 }));
            json!({ "result": {} })
        },
    );
    assert!(blocked_engine.finished());
    assert_eq!(
        report["result"]["sinks"][0]["status"],
        json!("failed"),
        "{report}"
    );
    assert_eq!(
        blocked_receiver.deliveries().len(),
        0,
        "no connection may reach private webhook under egress.no_private_endpoints"
    );
}

/// End-to-end on Foxhound's executable:
/// 1. A Sink webhook to a local loopback receiver works when
///    `egress.no_private_endpoints` is off, its deliveries verify under the
///    Standard Webhooks vectors' algorithm carrying the delivery ID and
///    `run_epoch`, and a resumed Run's later delivery carries the later epoch.
/// 2. Under an Operator policy setting `egress.no_private_endpoints = true`,
///    the same private Sink webhook is refused with zero connections recorded.
///
/// Covers: `story:4-113`, `story:4-116`, `setting:egress.no_private_endpoints`
#[test]
fn sink_webhook_e2e_local_allowed_no_private_endpoints_refused_and_resumed_run_increments_epoch() {
    let env = TestEnv::new();
    env.user_configuration("governor.blocking_threads = 8\n");
    let proving_ground = ProvingGround::start(&env, SEED + 1).unwrap();
    let receiver = LocalWebhookReceiver::start("200 OK", "ok");
    let webhook_url = receiver.url("/sink-hook");
    let v1_secret = vector_secret("v1_published");
    let verifying_key = VerifyingKey::from_secret(&SecretString::from(v1_secret.clone())).unwrap();
    let verifier = Verifier::new(vec![verifying_key], None).unwrap();

    let page1 = proving_ground.url("catalog.test", "/catalog/1");
    let page2 = proving_ground.url("catalog.test", "/catalog/2");
    let crawl_settings = webhook_crawl_settings(&proving_ground);

    run_epoch1_until_delivery_then_kill(
        &env,
        &receiver,
        &webhook_url,
        &v1_secret,
        (&page1, &page2),
        &crawl_settings,
    );
    assert!(
        !receiver.deliveries().is_empty(),
        "expected epoch 1 webhook delivery before kill"
    );
    resume_run_and_finish(&env, &webhook_url, &v1_secret, &crawl_settings);

    let now_secs = i64::try_from(
        Clock::system()
            .wall()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let all_deliveries = receiver.deliveries();
    assert!(
        all_deliveries.len() >= 2,
        "expected deliveries across both epochs, got {}",
        all_deliveries.len()
    );
    let epochs: Vec<u64> = all_deliveries
        .iter()
        .map(|delivery| {
            let id = delivery.header(ID_HEADER).expect("missing webhook-id");
            assert!(
                id.starts_with("wh-resume/hooks/pages/"),
                "unexpected id {id}"
            );
            verifier
                .verify(
                    &Received {
                        id: Some(id),
                        timestamp: delivery.header(TIMESTAMP_HEADER),
                        signature: delivery.header(SIGNATURE_HEADER),
                        body: &delivery.body,
                    },
                    now_secs,
                )
                .expect("Standard Webhooks signature must verify")
                .run_epoch
        })
        .collect();
    assert!(
        epochs.contains(&1),
        "expected an epoch-1 delivery, got epochs {epochs:?}"
    );
    assert!(
        epochs.iter().any(|&epoch| epoch > 1),
        "expected a resumed delivery with epoch > 1, got epochs {epochs:?}"
    );

    assert_blocked_under_no_private_endpoints(&page1, &v1_secret, &crawl_settings);
}

fn crawl_start_with_sink(run_id: &str, sink: &Value) -> Value {
    json!({
        "run_id": run_id,
        "seeds": [{ "url": "https://example.test/", "label": "page" }],
        "labels": { "page": {} },
        "datasets": [{ "name": "pages" }],
        "settings": { "sinks": { "hooks": sink } },
    })
}

/// A Sink credential given as a raw value (`destination` or
/// `webhook.signing_secret`) is refused with `setting_invalid` and never
/// echoed in the error or stderr (ADR 0015).
///
/// Covers: `story:4-113`, `setting:sinks`
#[test]
fn raw_sink_credential_refused_with_setting_invalid_without_echoing_value() {
    let env = TestEnv::new();
    let mut canaries = Canaries::new(env.seed());
    let sink_cred = canaries
        .plant(SecretKind::SinkCredential)
        .value()
        .to_owned();
    let wh_secret_raw = canaries
        .plant(SecretKind::WebhookSigningSecret)
        .value()
        .to_owned();
    let wh_secret = format!(
        "whsec_{}",
        data_encoding::BASE64.encode(wh_secret_raw.as_bytes())
    );

    let mut engine = crate::attached(&env);
    let raw_dest_reply = engine.ask(
        "raw-dest",
        "sink.probe",
        &json!({
            "sink": "warehouse",
            "settings": {
                "sinks": {
                    "warehouse": {
                        "type": "postgres",
                        "datasets": ["pages"],
                        "destination": format!("postgres://crawler:{sink_cred}@db.example.test/wh"),
                    },
                },
            },
        }),
    );
    let raw_wh_dest_reply = engine.ask(
        "raw-wh-dest",
        "crawl.start",
        &crawl_start_with_sink(
            "raw-wh-dest",
            &json!({
                "type": "webhook",
                "datasets": ["pages"],
                "destination": format!("https://hooks.example.test/in?token={sink_cred}"),
                "webhook": { "signing_secret": "env:GF_WH_SECRET" },
            }),
        ),
    );
    let raw_signing_reply = engine.ask(
        "raw-signing",
        "crawl.start",
        &crawl_start_with_sink(
            "raw-signing",
            &json!({
                "type": "webhook",
                "datasets": ["pages"],
                "destination": "env:GF_WH_URL",
                "webhook": { "signing_secret": wh_secret },
            }),
        ),
    );
    let (rest, stderr) = engine.finish_with_stderr();

    for (name, reply) in [
        ("raw_dest", &raw_dest_reply),
        ("raw_wh_dest", &raw_wh_dest_reply),
        ("raw_signing", &raw_signing_reply),
    ] {
        assert_eq!(
            reply["error"]["data"]["code"],
            json!("setting_invalid"),
            "{name}: {reply}"
        );
    }

    let replies_bytes = serde_json::to_vec(&json!([
        raw_dest_reply,
        raw_wh_dest_reply,
        raw_signing_reply,
        rest,
    ]))
    .unwrap();
    let leaks = canaries
        .leaks(&[
            Output::Bytes {
                name: "replies",
                bytes: &replies_bytes,
            },
            Output::Bytes {
                name: "stderr",
                bytes: stderr.as_bytes(),
            },
        ])
        .unwrap();
    assert!(
        leaks.is_empty(),
        "raw Sink credential leaked into refusal/stderr: {leaks:?}"
    );
}

fn read_dataset_and_exports(
    engine: &mut goodfetch_test_client::Attached,
    export_dir: &Path,
    replies: &mut Vec<Value>,
) -> (Vec<u8>, Vec<(&'static str, Vec<u8>)>) {
    engine.send(&json!({
        "jsonrpc": "2.0",
        "id": "read-records",
        "method": "run.records",
        "params": { "run_id": "canary-crawl", "dataset": "pages" },
    }));
    engine.send(&json!({
        "jsonrpc": "2.0",
        "method": "$/credit",
        "params": { "id": "read-records", "credits": 100 },
    }));
    let mut dataset_records = Vec::new();
    loop {
        let message = engine.next().expect("engine closed before run.records");
        if message["method"] == "$/record" {
            dataset_records.push(message["params"]["record"].clone());
        } else if message["id"] == "read-records" {
            replies.push(message);
            break;
        }
    }
    assert_eq!(dataset_records.len(), 1, "expected 1 Dataset Record");

    let mut export_bytes = Vec::new();
    for format in ["json", "jsonl", "csv"] {
        let exported = engine.call(
            &format!("export-{format}"),
            "run.export",
            &json!({ "run_id": "canary-crawl", "dataset": "pages", "format": format }),
            &mut |_| None,
        );
        assert_eq!(exported["result"]["records"], json!(1), "{exported}");
        let path = export_dir.join(format!("pages.{format}"));
        let saved = engine.call(
            &format!("save-{format}"),
            "export.save_as",
            &json!({ "export_id": exported["result"]["export_id"], "path": path }),
            &mut |_| None,
        );
        assert!(saved.get("result").is_some(), "{saved}");
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.is_empty(), "{format} Export must be non-empty");
        export_bytes.push((format, bytes));
    }
    (serde_json::to_vec(&dataset_records).unwrap(), export_bytes)
}

fn canary_crawl_params(proving_ground: &ProvingGround, target_url: &str) -> Value {
    let resolve: Map<String, Value> = proving_ground
        .description()
        .resolve
        .iter()
        .map(|(host, addr)| (host.clone(), json!([addr])))
        .collect();
    let private_ranges: Vec<String> = resolve.keys().cloned().collect();
    json!({
        "run_id": "canary-crawl",
        "datasets": [{ "name": "pages" }],
        "seeds": [{ "url": target_url, "label": "authed" }],
        "labels": {
            "authed": {
                "settings": {
                    "secrets": {
                        "placeholders": {
                            "api_token": {
                                "reference": "env:GF_CANARY_HOOK_HDR",
                                "domains": ["canaries.test"],
                            }
                        }
                    }
                }
            }
        },
        "settings": {
            "network": { "resolve": resolve },
            "egress": { "private_ranges": private_ranges },
            "fetch": { "tier": "http" },
            "crawl": {
                "scope": { "strategy": "all" },
                "content_types": ["text/html", "application/json"],
            },
            "site_preferences": { "respect_robots_txt": false },
            "sinks": {
                "deliveries": {
                    "type": "webhook",
                    "datasets": ["pages"],
                    "destination": "env:GF_CANARY_SINK_OK",
                    "webhook": { "signing_secret": "env:GF_CANARY_WH_SECRET" },
                },
                "paused_sink": {
                    "type": "webhook",
                    "datasets": ["pages"],
                    "destination": "env:GF_CANARY_SINK_GONE",
                    "webhook": { "signing_secret": "env:GF_CANARY_WH_SECRET" },
                },
            },
        },
        "hooks": [{ "name": "sign", "stage": "before_request" }],
    })
}

fn flatten_deliveries(deliveries: &[CapturedWebhook]) -> Vec<u8> {
    let mut out = Vec::new();
    for delivery in deliveries {
        for (k, v) in &delivery.headers {
            out.extend_from_slice(k.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(v.as_bytes());
            out.push(b'\n');
        }
        out.extend_from_slice(&delivery.body);
        out.push(b'\n');
    }
    out
}

fn url_with_token(base: &str, token: &str) -> String {
    let mut parsed = Url::parse(base).unwrap();
    parsed.query_pairs_mut().append_pair("token", token);
    parsed.to_string()
}

fn answer_canary_request(inside: &mut crate::frontier::Inside<'_>, params: &Value) -> Value {
    if params.get("hook").is_some() {
        return json!({
            "result": {
                "secret_headers": {
                    "Authorization": {
                        "form": "value",
                        "placeholder": "api_token",
                        "prefix": "Bearer ",
                    }
                }
            }
        });
    }
    inside.push(
        params,
        "pages",
        json!({ "url": params["crawl_request"]["url"], "ok": true }),
    );
    json!({ "result": {} })
}

fn assert_no_canary_leaks(
    canaries: &Canaries,
    env: &TestEnv,
    surfaces: &[(&str, &[u8])],
    exports: &[(&str, Vec<u8>)],
) {
    let disk_files = crate::collect_files(env.folder());
    let mut outputs: Vec<Output<'_>> = surfaces
        .iter()
        .map(|(name, bytes)| Output::Bytes { name, bytes })
        .collect();
    for (format, bytes) in exports {
        outputs.push(Output::Bytes {
            name: format,
            bytes,
        });
    }
    outputs.extend(disk_files.iter().map(|path| Output::Path(path)));
    let leaks = canaries.leaks(&outputs).unwrap();
    assert!(
        leaks.is_empty(),
        "Sink-credential / Hook-header canary leaked: {leaks:?}"
    );
}

/// Secret canaries for Sink credentials (destination URL + webhook signing
/// secret) and for a header a `before_request` Hook sets are searched across
/// Datasets, Exports, Sink deliveries and Notifications (plus replies, stderr
/// and every file in the test folder) and found nowhere (ADR 0067).
///
/// Covers: `story:4-122`
#[test]
fn sink_credential_and_hook_header_canaries_leak_nowhere_across_datasets_exports_deliveries_and_notifications()
 {
    let env = TestEnv::new();
    // Two concurrent webhook Sinks hold run-state blocking-pool reads while
    // `WebhookSink::write_with_timeout` calls `EndpointSettings::trust` on the
    // blocking pool; ensure enough blocking threads on <= 3-vCPU hosts so a
    // delivery cannot starve until `DEFAULT_WRITE_TIMEOUT` (30s).
    env.user_configuration("governor.blocking_threads = 8\n");
    let proving_ground = ProvingGround::start(&env, SEED + 2).unwrap();
    let mut canaries = Canaries::new(env.seed());
    let hook_header_canary = canaries
        .plant_through(&proving_ground, SecretKind::HeaderValue)
        .unwrap()
        .value()
        .to_owned();
    let sink_cred_canary = canaries
        .plant(SecretKind::SinkCredential)
        .value()
        .to_owned();
    let signing_raw_canary = canaries
        .plant(SecretKind::WebhookSigningSecret)
        .value()
        .to_owned();
    let signing_secret = format!(
        "whsec_{}",
        data_encoding::BASE64.encode(signing_raw_canary.as_bytes())
    );

    let ok_receiver = LocalWebhookReceiver::start("200 OK", "ok");
    let gone_receiver = LocalWebhookReceiver::start(
        "410 Gone",
        format!("endpoint gone for {sink_cred_canary} and {hook_header_canary}"),
    );
    let ok_url = url_with_token(&ok_receiver.url("/deliver"), &sink_cred_canary);
    let gone_url = url_with_token(&gone_receiver.url("/paused"), &sink_cred_canary);

    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |cmd| {
        cmd.env("GF_CANARY_HOOK_HDR", &hook_header_canary)
            .env("GF_CANARY_SINK_OK", &ok_url)
            .env("GF_CANARY_SINK_GONE", &gone_url)
            .env("GF_CANARY_WH_SECRET", &signing_secret);
    });
    let target_url = proving_ground.url("4.canaries.test", "/api/record");
    let mut replies = Vec::new();
    let finished = crawl_from(
        &mut engine,
        &canary_crawl_params(&proving_ground, &target_url),
        &mut |inside, params| {
            replies.push(params.clone());
            answer_canary_request(inside, params)
        },
    );
    replies.push(finished);

    let (dataset_bytes, export_bytes) = read_dataset_and_exports(
        &mut engine,
        &env.folder().join("canary-exports"),
        &mut replies,
    );
    let (rest, stderr) = engine.finish_with_stderr();
    replies.extend(rest);

    let sightings = canaries.sightings(&proving_ground).unwrap();
    assert!(
        !sightings.is_empty()
            && sightings.iter().all(|s| {
                s.placement == Placement::Planted
                    && s.host == "4.canaries.test"
                    && s.part == "header:authorization"
            }),
        "expected planted Hook-header canary on 4.canaries.test, got {sightings:?}"
    );

    let deliveries = ok_receiver.deliveries();
    assert!(
        !deliveries.is_empty(),
        "expected Sink webhook delivery; replies={replies:?}\nstderr:\n{stderr}"
    );
    let delivery_bytes = flatten_deliveries(&deliveries);

    let run_db = crate::run_file(&env, "canary-crawl");
    let notifications = goodfetch_sink::report::list_notifications(&run_db).unwrap();
    drop(run_db);
    assert!(
        !notifications.is_empty(),
        "expected persisted Sink Notification from HTTP 410 pause; stderr:\n{stderr}"
    );
    let notifications_bytes = serde_json::to_vec(&notifications).unwrap();
    let replies_bytes = serde_json::to_vec(&replies).unwrap();
    assert_no_canary_leaks(
        &canaries,
        &env,
        &[
            ("datasets", &dataset_bytes),
            ("sink_deliveries", &delivery_bytes),
            ("notifications", &notifications_bytes),
            ("replies", &replies_bytes),
            ("stderr", stderr.as_bytes()),
        ],
        &export_bytes,
    );
}

/// A webhook Sink configured with a Standard Webhooks `v2a` (`whsk_`) asymmetric
/// signing key signs deliveries using the Sink name as the endpoint ID, and
/// verifies under the matching Ed25519 verifying key (ADRs 0008 and 0017).
///
/// Covers: `story:4-116`
#[test]
fn v2a_webhook_signing_key_delivers_and_verifies_with_sink_endpoint_id() {
    let env = TestEnv::new();
    env.user_configuration("governor.blocking_threads = 8\n");
    let proving_ground = ProvingGround::start(&env, SEED + 3).unwrap();
    let receiver = LocalWebhookReceiver::start("200 OK", "ok");
    let webhook_url = receiver.url("/v2a-hook");
    let v2a_secret = vector_secret("v2a_published");
    let signing_key = SigningKey::from_secret(&SecretString::from(v2a_secret.clone())).unwrap();
    let verifying_key = signing_key.verifying_key();
    let verifier =
        Verifier::new(vec![verifying_key], Some(EndpointId::new("hooks").unwrap())).unwrap();

    let page = proving_ground.url("catalog.test", "/catalog/1");
    let crawl_settings = webhook_crawl_settings(&proving_ground);
    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |cmd| {
        cmd.env("GF_TEST_WH_URL", &webhook_url)
            .env("GF_TEST_WH_SECRET", &v2a_secret);
    });
    let finished = crawl_from(
        &mut engine,
        &json!({
            "run_id": "wh-v2a",
            "seeds": [{ "url": page, "label": "page" }],
            "labels": { "page": {} },
            "datasets": [{ "name": "pages" }],
            "settings": crawl_settings,
        }),
        &mut |inside, params| {
            inside.push(
                params,
                "pages",
                json!({ "url": params["crawl_request"]["url"] }),
            );
            json!({ "result": {} })
        },
    );
    let (_, stderr) = engine.finish_with_stderr();
    assert!(finished.get("result").is_some(), "{finished}\n{stderr}");

    let deliveries = receiver.deliveries();
    assert!(
        !deliveries.is_empty(),
        "expected v2a webhook delivery; stderr:\n{stderr}"
    );
    let now_secs = i64::try_from(
        Clock::system()
            .wall()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    for delivery in &deliveries {
        let checked = verifier
            .verify(
                &Received {
                    id: delivery.header(ID_HEADER),
                    timestamp: delivery.header(TIMESTAMP_HEADER),
                    signature: delivery.header(SIGNATURE_HEADER),
                    body: &delivery.body,
                },
                now_secs,
            )
            .expect("v2a Standard Webhooks signature must verify with Sink name as endpoint ID");
        assert_eq!(checked.run_epoch, 1);
    }
}

/// Non-webhook built-in Sinks (`postgres` URL, libpq `host=...` DSN, and `s3`
/// custom endpoint) whose hostname resolves to a private/loopback address are
/// refused under `egress.no_private_endpoints = true` before connecting
/// (ADR 0017).
///
/// Covers: `story:4-113`, `setting:egress.no_private_endpoints`
#[test]
fn non_webhook_sink_hostnames_resolving_to_private_addresses_are_refused() {
    let env = TestEnv::new();
    let policy_path = HomeLayout::of(env.home()).operator_policy();
    std::fs::create_dir_all(policy_path.parent().unwrap()).unwrap();
    std::fs::write(
        &policy_path,
        "version = \"0.1\"\n\n[settings.egress]\nno_private_endpoints = true\n",
    )
    .unwrap();

    let mut engine = attached_with(&env, Some(Duration::from_secs(60)), |cmd| {
        cmd.env("GF_PG_URL", "postgres://user:pass@private-db.test:5432/wh")
            .env("GF_PG_DSN", "host=private-db.test port=5432 dbname=wh")
            .env(
                "GF_S3_URL",
                "s3://bucket/prefix?endpoint=http://private-s3.test:9000",
            );
    });

    for (id, sink_name, sink_type, env_var) in [
        ("pg-url", "pg_url", "postgres", "env:GF_PG_URL"),
        ("pg-dsn", "pg_dsn", "postgres", "env:GF_PG_DSN"),
        ("s3-ep", "s3_ep", "s3", "env:GF_S3_URL"),
    ] {
        let reply = engine.ask(
            id,
            "sink.probe",
            &json!({
                "sink": sink_name,
                "settings": {
                    "network": {
                        "resolve": {
                            "private-db.test": ["127.0.0.1"],
                            "private-s3.test": ["127.0.0.1"],
                        }
                    },
                    "sinks": {
                        sink_name: {
                            "type": sink_type,
                            "datasets": ["pages"],
                            "destination": env_var,
                        }
                    }
                }
            }),
        );
        assert_eq!(
            reply["result"]["outcome"]["status"],
            json!("failed"),
            "{id}: {reply}"
        );
        let cause = reply["result"]["outcome"]["cause"].as_str().unwrap_or("");
        assert!(
            cause.contains("egress policy"),
            "{id} should be refused by egress policy, got {reply}"
        );
    }
    let _ = engine.finish_with_stderr();
}

mod notification_canaries;
