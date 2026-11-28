//! J-054, "Be told when a Sink falls behind", on the `sdk-rust` surface
//! (ADRs 0027, 0063, 0075, 0095 and 0129; spec #611, issue 1527):
//! - A Sink made to fall behind (HTTP 503) raises `sink_behind` then
//!   `sink_recovered` (on HTTP 200) through a `webhook` Notification channel.
//! - An expired destination token (HTTP 401) raises `sink_auth_expired`
//!   through the default attention set.
//! - The default attention set includes `sink_failed`, `sink_behind` and
//!   `sink_auth_expired`.
//! - `records_changed` carries counts and links and never Records, and is
//!   sent once per run (ledger deduplication).
//! - A Foxhound event in a Collie engine's channel list loads in configuration
//!   and fails `not_in_product` when used.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "the Journey test binds local loopback HTTP receivers and uses real-time Tokio"
)]
#![expect(
    clippy::disallowed_types,
    reason = "loopback HTTP receivers record deliveries in std::sync::Mutex"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use goodfetch_collie::{Collie, ConnectOptions as CollieConnectOptions};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::notification_endpoint::NotificationEndpoint;
use goodfetch_engine::run_state::{RunState, RunStateOptions};
use goodfetch_engine::settings::{Layers, Values, resolve};
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::webhook_signing::{Signer, SigningKey};
use goodfetch_foxhound::settings::{self, Settings, crawl, egress, fetch, network};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, DatasetDeclaration, ErrorCode, Foxhound, NotificationData,
    NotificationEvent, Seed, SinkSettings, SinkType, SinkWebhook, WebhookPayload, verify_webhook,
};
use goodfetch_notification::dispatch::{DatasetChangeCounts, RecordsChanged};
use goodfetch_notification::driver::Driver as NotificationDriver;
use goodfetch_notification::ledger::{self, Ledger};
use goodfetch_notification::rate_limit::RateLimit;
use goodfetch_notification::webhook::{Payload as NotifyPayload, Webhook as NotifyWebhook};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::notifications::{
    ChannelSettings, NOTIFICATION_SUBSCRIBE, NotificationSubscribeParams,
};
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::schedule::ScheduleId;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_test_support::{JourneyRun, real_time_runtime};
use schemars::JsonSchema;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};
use url::Url;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const SINK_SECRET: &str = "whsec_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
const NOTIFY_SECRET: &str = "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw";

type CapturedEvent = (NotificationEvent, String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct Item {
    sku: String,
    title: String,
}

#[derive(Clone, Debug)]
struct CapturedHttp {
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

async fn start_scripted_receiver(
    statuses: Vec<u16>,
) -> (
    SocketAddr,
    Arc<Mutex<Vec<CapturedHttp>>>,
    Arc<Notify>,
    oneshot::Sender<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received: Arc<Mutex<Vec<CapturedHttp>>> = Arc::default();
    let captured = Arc::clone(&received);
    let hit_notify = Arc::new(Notify::new());
    let notify = Arc::clone(&hit_notify);
    let call_index = Arc::new(AtomicUsize::new(0));
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let captured = Arc::clone(&captured);
                    let notify = Arc::clone(&notify);
                    let statuses = statuses.clone();
                    let call_index = Arc::clone(&call_index);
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

                        let idx = call_index.fetch_add(1, Ordering::Relaxed);
                        let status = statuses
                            .get(idx)
                            .or_else(|| statuses.last())
                            .copied()
                            .unwrap_or(200);
                        let reason = match status {
                            200 => "OK",
                            401 => "Unauthorized",
                            503 => "Service Unavailable",
                            _ => "Error",
                        };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                        notify.notify_waiters();
                    });
                }
            }
        }
    });
    (addr, received, hit_notify, stop_tx)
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
                        let mut buf = [0u8; 1024];
                        let _ = stream.read(&mut buf).await;
                        let body = "<html><body>ok</body></html>";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    });
                }
            }
        }
    });
    (addr, stop_tx)
}

fn verify_captured(captured: &[CapturedHttp]) -> Vec<CapturedEvent> {
    captured
        .iter()
        .map(|req| {
            let header_pairs: Vec<(&str, &str)> = req
                .headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let verified = verify_webhook(&req.body, header_pairs, &[NOTIFY_SECRET])
                .expect("webhook Notification must verify under Standard Webhooks");
            match verified.data {
                NotificationData::Full(full) => (full.event, full.text),
                NotificationData::Thin(_) => panic!("expected full Notification payload"),
            }
        })
        .collect()
}

fn sink_settings(url_env: &str, secret_env: &str) -> Settings {
    let mut sinks = BTreeMap::new();
    sinks.insert(
        "hook".to_owned(),
        SinkSettings {
            sink_type: Some(SinkType::Webhook),
            datasets: vec!["items".to_owned()],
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
                payload: Some(WebhookPayload::Batch),
                max_batch_bytes: None,
            }),
            embedding: None,
            image: None,
        },
    );
    Settings::new()
        .set(
            network::RESOLVE,
            BTreeMap::from([("site.test".to_owned(), vec!["127.0.0.1".to_owned()])]),
        )
        .set(egress::PRIVATE_RANGES, vec!["site.test".to_owned()])
        .set(fetch::TIER, fetch::Tier::Http)
        .set(crawl::MAX_REQUESTS, 4u64)
        .set(settings::SINKS, sinks)
}

fn foxhound_options(
    home: &Path,
    extra_env: &[(&str, String)],
    settings: Settings,
) -> ConnectOptions {
    let mut environment: BTreeMap<OsString, OsString> = BTreeMap::new();
    environment.insert(
        OsString::from("GOODFETCH_HOME"),
        home.as_os_str().to_owned(),
    );
    for (k, v) in extra_env {
        environment.insert(OsString::from(*k), OsString::from(v));
    }
    ConnectOptions::default()
        .no_project()
        .environment(environment)
        .settings(settings)
}

async fn step_sink_behind_and_recovered(home: &Path) -> (Vec<CapturedEvent>, Vec<CapturedEvent>) {
    let (sink_addr, _sink_hits, _sink_notify, stop_sink) =
        start_scripted_receiver(vec![503, 200]).await;
    let (attn_addr, attn_hits, _attn_notify, stop_attn) = start_scripted_receiver(vec![200]).await;
    let (expl_addr, expl_hits, expl_notify, stop_expl) = start_scripted_receiver(vec![200]).await;
    let (page_addr, stop_page) = start_page_server().await;

    let extra_env = vec![
        ("J054_SINK_URL", format!("http://{sink_addr}/sink")),
        ("J054_SINK_SECRET", SINK_SECRET.to_owned()),
        ("J054_ATTN_URL", format!("http://{attn_addr}/notify")),
        ("J054_EXPL_URL", format!("http://{expl_addr}/notify")),
        ("J054_NOTIFY_SECRET", NOTIFY_SECRET.to_owned()),
    ];
    let opts = foxhound_options(
        home,
        &extra_env,
        sink_settings("J054_SINK_URL", "J054_SINK_SECRET"),
    );

    Foxhound::scope(opts, async |foxhound| {
        let mut crawl_def = Crawl::new();
        let first = crawl_def.label::<()>("first").unwrap();
        let wait = crawl_def.label::<()>("wait").unwrap();
        let items = crawl_def
            .dataset(DatasetDeclaration::<Item>::new("items"))
            .unwrap();
        let items_h = items.clone();
        crawl_def
            .handle(&first, move |ctx: CrawlContext<()>| {
                let items = items_h.clone();
                async move {
                    ctx.push(
                        &items,
                        &Item {
                            sku: "SKU-1".to_owned(),
                            title: "Widget".to_owned(),
                        },
                    )
                    .await?;
                    Ok(())
                }
            })
            .unwrap();
        let wait_hits = Arc::clone(&expl_hits);
        let wait_notify = Arc::clone(&expl_notify);
        crawl_def
            .handle(&wait, move |_ctx: CrawlContext<()>| {
                let wait_hits = Arc::clone(&wait_hits);
                let wait_notify = Arc::clone(&wait_notify);
                async move {
                    // Keep the Run open until the behind Sink retries, succeeds,
                    // and the explicit channel receives `sink_recovered`.
                    let recovered = async {
                        loop {
                            let notified = wait_notify.notified();
                            if verify_captured(&wait_hits.lock().unwrap()).iter().any(
                                |(event, _)| {
                                    *event == goodfetch_foxhound::notification_event::SINK_RECOVERED
                                },
                            ) {
                                break;
                            }
                            notified.await;
                        }
                    };
                    tokio::time::timeout(Duration::from_secs(30), recovered)
                        .await
                        .expect("timed out waiting for sink_recovered notification");
                    Ok(())
                }
            })
            .unwrap();

        let crawl_run = foxhound
            .start_crawl(
                &crawl_def,
                [
                    Seed::new(
                        format!("http://site.test:{}/p1", page_addr.port()),
                        &first,
                        (),
                    ),
                    Seed::new(
                        format!("http://site.test:{}/p2", page_addr.port()),
                        &wait,
                        (),
                    ),
                ],
            )
            .await?;
        let _report = crawl_def.serve(&crawl_run).await?;
        Ok(())
    })
    .await
    .unwrap();

    drop(stop_page);
    drop(stop_sink);
    drop(stop_attn);
    drop(stop_expl);

    (
        verify_captured(&attn_hits.lock().unwrap()),
        verify_captured(&expl_hits.lock().unwrap()),
    )
}

async fn step_sink_auth_expired(home: &Path) -> Vec<CapturedEvent> {
    let (sink_addr, _sink_hits, _sink_notify, stop_sink) = start_scripted_receiver(vec![401]).await;
    let (attn_addr, attn_hits, _attn_notify, stop_attn) = start_scripted_receiver(vec![200]).await;
    let (expl_addr, _expl_hits, _expl_notify, stop_expl) = start_scripted_receiver(vec![200]).await;
    let (page_addr, stop_page) = start_page_server().await;

    let extra_env = vec![
        ("J054_SINK_URL", format!("http://{sink_addr}/sink")),
        ("J054_SINK_SECRET", SINK_SECRET.to_owned()),
        ("J054_ATTN_URL", format!("http://{attn_addr}/notify")),
        ("J054_EXPL_URL", format!("http://{expl_addr}/notify")),
        ("J054_NOTIFY_SECRET", NOTIFY_SECRET.to_owned()),
    ];
    let opts = foxhound_options(
        home,
        &extra_env,
        sink_settings("J054_SINK_URL", "J054_SINK_SECRET"),
    );

    Foxhound::scope(opts, async |foxhound| {
        let mut crawl_def = Crawl::new();
        let page = crawl_def.label::<()>("page").unwrap();
        let items = crawl_def
            .dataset(DatasetDeclaration::<Item>::new("items"))
            .unwrap();
        let items_h = items.clone();
        crawl_def
            .handle(&page, move |ctx: CrawlContext<()>| {
                let items = items_h.clone();
                async move {
                    ctx.push(
                        &items,
                        &Item {
                            sku: "SKU-2".to_owned(),
                            title: "Expired".to_owned(),
                        },
                    )
                    .await?;
                    Ok(())
                }
            })
            .unwrap();

        let crawl_run = foxhound
            .start_crawl(
                &crawl_def,
                [Seed::new(
                    format!("http://site.test:{}/p1", page_addr.port()),
                    &page,
                    (),
                )],
            )
            .await?;
        let _report = crawl_def.serve(&crawl_run).await?;
        Ok(())
    })
    .await
    .unwrap();

    drop(stop_page);
    drop(stop_sink);
    drop(stop_attn);
    drop(stop_expl);

    verify_captured(&attn_hits.lock().unwrap())
}

async fn step_records_changed(folder: &Path) -> Vec<CapturedEvent> {
    let (rc_addr, rc_hits, _rc_notify, stop_rc) = start_scripted_receiver(vec![200]).await;
    let owner = TaskOwner::root(BlockingPolicy::Inline);
    let clock = Clock::system();
    let run_file = folder.join("records-changed.db");
    let run_state = RunState::open(
        run_file,
        &RunStateOptions::default(),
        vec![ledger::TABLES],
        1,
        &owner,
    )
    .await
    .unwrap();

    let resolved = resolve(&Layers::default(), Product::Foxhound, Product::Foxhound).unwrap();
    let endpoint = NotificationEndpoint::of(&resolved, clock, owner.blocking_threads());
    let rate_limit = Arc::new(RateLimit::new(clock));
    let key = SigningKey::from_secret(&SecretString::from(NOTIFY_SECRET.to_owned())).unwrap();
    let signer = Signer::new(vec![key], None).unwrap();
    let channel = NotifyWebhook::new(
        "changes",
        Url::parse(&format!("http://{rc_addr}/rc")).unwrap(),
        signer,
        NotifyPayload::Full,
        endpoint,
        clock,
    )
    .unwrap();
    let driver = NotificationDriver::new(Ledger::new(run_state), rate_limit, clock);

    let msg = RecordsChanged {
        run_id: RunId::parse("run-daily-2").unwrap(),
        ending: "finished".to_owned(),
        baseline_run_id: RunId::parse("run-daily-1").unwrap(),
        schedule_id: Some(ScheduleId::parse("sched-nightly").unwrap()),
        occurrence: Some("2026-11-28T00:00:00Z".to_owned()),
        link: Some(Url::parse("https://console.example.test/runs/run-daily-2").unwrap()),
        datasets: vec![
            DatasetChangeCounts {
                dataset: "products".to_owned(),
                new: 3,
                changed_by_site: 2,
                missing: 1,
            },
            DatasetChangeCounts {
                dataset: "unchanged".to_owned(),
                new: 0,
                changed_by_site: 0,
                missing: 0,
            },
        ],
        occurred_at: SystemTime::now(),
    }
    .into_message()
    .expect("non-zero Baseline diff produces a records_changed message");

    // Deliver twice against the same run ledger: second call must not resend.
    driver.deliver(&channel, &msg).await.unwrap();
    driver.deliver(&channel, &msg).await.unwrap();

    owner.stop().await;
    drop(stop_rc);

    verify_captured(&rc_hits.lock().unwrap())
}

async fn step_collie_not_in_product(home: &Path) -> (bool, ErrorCode) {
    let cfg = Values::read(
        SettingsLayer::UserConfiguration,
        json!({
            "notifications": {
                "channels": {
                    "ops": {
                        "type": "webhook",
                        "url": "env:HOOK_URL",
                        "events": ["run_failed", "sink_behind", "sink_auth_expired"],
                        "webhook": { "secret": "env:HOOK_SECRET" }
                    }
                }
            }
        })
        .as_object()
        .unwrap(),
        Product::Collie,
    )
    .expect("Collie configuration loads Foxhound events");
    let explained = resolve(
        &Layers {
            user_configuration: cfg,
            ..Layers::default()
        },
        Product::Collie,
        Product::Collie,
    )
    .unwrap()
    .explain(&["notifications".to_owned()], Vec::new());
    let loaded = explained.settings.iter().any(|entry| {
        entry.key == "notifications.channels"
            && !entry.applied
            && entry.products == vec![Product::Foxhound]
    });

    let mut env_map = BTreeMap::new();
    env_map.insert(
        OsString::from("GOODFETCH_HOME"),
        home.as_os_str().to_owned(),
    );
    let collie_opts = CollieConnectOptions::default()
        .no_project()
        .environment(env_map);
    let err = Collie::scope(collie_opts, async |collie| {
        let res = collie
            .call(NOTIFICATION_SUBSCRIBE.name)
            .params(
                serde_json::to_value(NotificationSubscribeParams {
                    channel: "ops-sub".to_owned(),
                    url: "https://hooks.example.com/notify".to_owned(),
                    events: Some(vec![goodfetch_foxhound::notification_event::SINK_BEHIND]),
                })
                .unwrap(),
            )
            .await;
        Ok(res.unwrap_err())
    })
    .await
    .unwrap();
    (loaded, err.code())
}

/// J-054: Be told when a Sink falls behind (and recovers), when a destination
/// token expires (`sink_auth_expired`), when Records change against a Baseline
/// (`records_changed`), and when a Foxhound event is used on a Collie engine.
///
/// Covers: story:11-1142, setting:notifications.channels, error:not_in_product
#[test]
#[expect(
    clippy::too_many_lines,
    reason = "Journey J-054 drives all five sequential Journey steps in one run"
)]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-054",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-054's sdk-rust variant starts");

    let mut attention_events_behind = Vec::new();
    let mut explicit_events_behind = Vec::new();
    let mut attention_events_auth = Vec::new();
    let mut records_changed_deliveries = Vec::new();
    let mut collie_config_loaded = false;
    let mut collie_subscribe_code = None;
    let rt = real_time_runtime();

    run.step(
        "Configure a webhook Notification channel using the default attention set and one subscribed to `sink_behind` and `sink_recovered`, and run a Foxhound crawl whose webhook Sink fails transiently (503) before recovering (200)",
        |run| {
            run.env().user_configuration(
                r#"
[settings.notifications.channels.attention]
type = "webhook"
url = "env:J054_ATTN_URL"
webhook = { secret = "env:J054_NOTIFY_SECRET" }

[settings.notifications.channels.recovery]
type = "webhook"
url = "env:J054_EXPL_URL"
events = ["sink_behind", "sink_recovered"]
webhook = { secret = "env:J054_NOTIFY_SECRET" }
"#,
            );
            (attention_events_behind, explicit_events_behind) =
                rt.block_on(step_sink_behind_and_recovered(run.env().home()));
        },
    );
    run.step(
        "Run a Foxhound crawl whose webhook Sink destination returns HTTP 401 for an expired credential",
        |run| {
            attention_events_auth = rt.block_on(step_sink_auth_expired(run.env().home()));
        },
    );
    run.step(
        "Deliver a `records_changed` Notification for a Run with Baseline diffs and replay the delivery against the same ledger",
        |run| {
            records_changed_deliveries = rt.block_on(step_records_changed(run.env().folder()));
        },
    );
    run.step(
        "Load a Foxhound Notification event in a Collie engine's configuration and attempt to subscribe to it on a Collie engine",
        |run| {
            let (loaded, code) = rt.block_on(step_collie_not_in_product(run.env().home()));
            collie_config_loaded = loaded;
            collie_subscribe_code = Some(code);
        },
    );

    run.check(
        "The webhook channels receive signed `sink_behind` then `sink_recovered` deliveries (verified with `verify_webhook`), and the default attention set receives `sink_behind` and `sink_auth_expired` (and includes `sink_failed`)",
        |_| {
            let default_channel = ChannelSettings::default();
            assert!(goodfetch_foxhound::notification_event::channel_receives(
                &default_channel,
                goodfetch_foxhound::notification_event::SINK_FAILED,
            ));
            assert!(goodfetch_foxhound::notification_event::channel_receives(
                &default_channel,
                goodfetch_foxhound::notification_event::SINK_BEHIND,
            ));
            assert!(goodfetch_foxhound::notification_event::channel_receives(
                &default_channel,
                goodfetch_foxhound::notification_event::SINK_AUTH_EXPIRED,
            ));
            let attn_kinds: Vec<_> = attention_events_behind.iter().map(|(e, _)| *e).collect();
            assert!(attn_kinds.contains(&goodfetch_foxhound::notification_event::SINK_BEHIND), "{attn_kinds:?}");
            let expl_kinds: Vec<_> = explicit_events_behind.iter().map(|(e, _)| *e).collect();
            assert_eq!(expl_kinds, vec![goodfetch_foxhound::notification_event::SINK_BEHIND, goodfetch_foxhound::notification_event::SINK_RECOVERED]);
            let auth_kinds: Vec<_> = attention_events_auth.iter().map(|(e, _)| *e).collect();
            assert!(auth_kinds.contains(&goodfetch_foxhound::notification_event::SINK_AUTH_EXPIRED), "{auth_kinds:?}");
        },
    );
    run.check(
        "`records_changed` carries per-Dataset counts, Baseline, Schedule/occurrence and link, never Records, and is delivered once per run",
        |_| {
            assert_eq!(records_changed_deliveries.len(), 1);
            let (event, text) = &records_changed_deliveries[0];
            assert_eq!(*event, goodfetch_foxhound::notification_event::RECORDS_CHANGED);
            assert!(text.contains("products: 3 new, 2 changed by site, 1 missing"), "{text}");
            assert!(text.contains("run-daily-1"), "{text}");
            assert!(text.contains("sched-nightly"), "{text}");
            assert!(text.contains("2026-11-28T00:00:00Z"), "{text}");
            assert!(text.contains("https://console.example.test/runs/run-daily-2"), "{text}");
            assert!(!text.contains("unchanged"), "{text}");
        },
    );
    run.check(
        "The Collie engine loads the Foxhound event in configuration (marked Foxhound's) and refuses subscribing to it with `not_in_product`",
        |_| {
            assert!(collie_config_loaded);
            assert_eq!(collie_subscribe_code, Some(ErrorCode::NOT_IN_PRODUCT));
        },
    );

    run.finish()
        .expect("J-054's document is written")
        .assert_proved();
}
