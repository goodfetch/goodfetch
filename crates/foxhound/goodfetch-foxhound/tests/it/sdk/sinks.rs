//! Sinks as typed settings (spec #611's #1490; ADRs 0026 and 0103):
//! `sinks.<name>.*` on a connection or a crawl's Run, typed `SinkSettings` and
//! `DatasetSettings` (`datasets.<name>.retention`), `crawl.on_sink_failure` and
//! `crawl.min_sink_guarantee`, start-time refusals, and inherited Sinks shown
//! `inactive` in `explain_settings()` and the Run report.
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests bind a local HTTP receiver and inspect a SQLite Sink file"
)]
#![expect(
    clippy::disallowed_types,
    reason = "local loopback webhook receiver records deliveries in std::sync::Mutex"
)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_foxhound::settings::{self, Settings, crawl, politeness};
use goodfetch_foxhound::{
    Connection, Crawl, CrawlContext, DatasetDeclaration, DatasetSettings, ErrorCode, Foxhound,
    GuaranteeClass, LabelDeclaration, Schema, Seed, SinkSettings, SinkStatus, SinkType,
    SinkWebhook, WebhookPayload, WriteMode,
};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::SettingInvalidDetails;
use goodfetch_test_support::{ProvingGround, TestEnv, real_time_runtime};
use rusqlite::Connection as SqliteConnection;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::sync::{Notify, oneshot};

use super::crawl::site_settings;
use super::{collie_options, options};

const SEED: u64 = 1490;
const SIGNING_SECRET: &str = "whsec_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct Product {
    sku: String,
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

fn base_sink(sink_type: SinkType, datasets: Vec<String>, destination: &str) -> SinkSettings {
    SinkSettings {
        sink_type: Some(sink_type),
        datasets,
        mode: None,
        key: None,
        deliver: None,
        destination: Some(destination.to_owned()),
        target: None,
        files: None,
        schema: None,
        rate: None,
        batch: None,
        webhook: None,
        embedding: None,
        image: None,
    }
}

async fn start_webhook_receiver() -> (SocketAddr, Arc<Mutex<Vec<Value>>>, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let received: Arc<Mutex<Vec<Value>>> = Arc::default();
    let captured = Arc::clone(&received);
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let captured = Arc::clone(&captured);
                    tokio::spawn(async move {
                        let mut buf = Vec::new();
                        let mut tmp = [0u8; 4096];
                        let header_end = loop {
                            let Ok(n) = stream.read(&mut tmp).await else { return };
                            if n == 0 {
                                return;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&buf[..header_end]);
                        let content_length = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while buf.len() < header_end + content_length {
                            let Ok(n) = stream.read(&mut tmp).await else { break };
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let body = &buf[header_end..buf.len().min(header_end + content_length)];
                        if let Ok(value) = serde_json::from_slice::<Value>(body) {
                            captured.lock().unwrap().push(value);
                        }
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                            .await;
                    });
                }
            }
        }
    });
    (addr, received, stop_tx)
}

fn delivery_sinks_settings() -> Settings {
    let mut sinks = BTreeMap::new();
    sinks.insert(
        "local_db".to_owned(),
        base_sink(
            SinkType::Sqlite,
            vec!["products".to_owned()],
            "env:SINK_DB_PATH",
        ),
    );
    let mut webhook = base_sink(
        SinkType::Webhook,
        vec!["products".to_owned()],
        "env:SINK_HOOK_URL",
    );
    webhook.webhook = Some(SinkWebhook {
        payload: Some(WebhookPayload::Batch),
        max_batch_bytes: None,
        signing_secret: Some("env:SINK_HOOK_SECRET".to_owned()),
    });
    sinks.insert("hook".to_owned(), webhook);

    let mut datasets = BTreeMap::new();
    datasets.insert(
        "products".to_owned(),
        DatasetSettings {
            retention: Some(86_400_000),
        },
    );

    Settings::new()
        .set(settings::SINKS, sinks)
        .set(settings::DATASETS, datasets)
        .set(crawl::ON_SINK_FAILURE, crawl::OnSinkFailure::Continue)
        .set(
            crawl::MIN_SINK_GUARANTEE,
            Some(crawl::MinSinkGuarantee::AtLeastOnce),
        )
}

/// A crawl with a SQLite Sink and a webhook Sink delivers its Dataset to both
/// destinations, accepts `datasets.<name>.retention`, `crawl.on_sink_failure`
/// and `crawl.min_sink_guarantee`, and reports each Sink's status, Guarantee
/// class and dead-letter count in the Run report.
///
/// Covers: story:11-1065, setting:sinks, setting:datasets, setting:crawl.on_sink_failure, setting:crawl.min_sink_guarantee
#[test]
fn a_crawl_delivers_to_sqlite_and_webhook_sinks_and_reports_status_class_and_dead_letters() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let db_path = env.folder().join("products.sqlite");

    real_time_runtime().block_on(async {
        let (addr, payloads, stop_tx) = start_webhook_receiver().await;
        let hook_url = format!("http://{addr}/hook");

        let mut env_map: BTreeMap<OsString, OsString> = BTreeMap::new();
        env_map.insert(
            OsString::from("GOODFETCH_HOME"),
            env.home().as_os_str().to_owned(),
        );
        env_map.insert(
            OsString::from("SINK_DB_PATH"),
            db_path.as_os_str().to_owned(),
        );
        env_map.insert(OsString::from("SINK_HOOK_URL"), OsString::from(hook_url));
        env_map.insert(
            OsString::from("SINK_HOOK_SECRET"),
            OsString::from(SIGNING_SECRET),
        );

        let foxhound = Foxhound::connect(
            options(&env).environment(env_map).settings(
                site_settings(&site)
                    .set(politeness::domain::CONCURRENCY, 4)
                    .set(politeness::domain::DELAY, Duration::ZERO),
            ),
        )
        .await
        .unwrap();

        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        let products = crawl
            .dataset(DatasetDeclaration::<Product>::new("products").key(&["sku"]))
            .unwrap();
        let products_h = products.clone();
        crawl
            .handle(&page, move |ctx: CrawlContext<()>| {
                let products = products_h.clone();
                async move {
                    ctx.push(
                        &products,
                        &Product {
                            sku: "SKU-1".to_owned(),
                            title: "Widget".to_owned(),
                            note: None,
                        },
                    )
                    .await?;
                    Ok(())
                }
            })
            .unwrap();

        let run = foxhound
            .start_crawl(&crawl, [Seed::new(site.url("shop.test", "/"), &page, ())])
            .settings(delivery_sinks_settings())
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);

        // Oracle check: SQLite Sink received the Record.
        let conn = SqliteConnection::open(&db_path).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM records WHERE sku = 'SKU-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);

        // Oracle check: webhook Sink received the batch carrying SKU-1.
        let delivered = payloads.lock().unwrap().clone();
        assert!(
            delivered
                .iter()
                .any(|body| body.to_string().contains("SKU-1")),
            "webhook receiver missed SKU-1: {delivered:?}"
        );

        // Run report states each Sink's status, Guarantee class and dead letters.
        let by_name: BTreeMap<&str, _> = report
            .sinks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|entry| (entry.name.as_str(), entry))
            .collect();
        let db_report = by_name.get("local_db").expect("local_db in report.sinks");
        assert_eq!(db_report.status, SinkStatus::Complete);
        assert_eq!(db_report.guarantee_class, GuaranteeClass::Fenced);
        assert_eq!(db_report.dead_letters, 0);

        let hook_report = by_name.get("hook").expect("hook in report.sinks");
        assert_eq!(hook_report.status, SinkStatus::Complete);
        assert_eq!(hook_report.guarantee_class, GuaranteeClass::AtLeastOnce);
        assert_eq!(hook_report.dead_letters, 0);

        let _ = stop_tx.send(());
        Connection::close(&foxhound).await.unwrap();
    });
}

/// Start-time refusals: undeclared Dataset (naming the closest), keyed mode
/// without a key, key on a non-required field, literal `destination`, Sink on
/// a Label, and Sink on a Collie Run (Foxhound engine vs Collie engine).
///
/// Covers: story:11-1065, story:11-1066, error:setting_invalid, error:setting_not_applicable, error:not_in_product
#[test]
fn start_refuses_undeclared_dataset_missing_key_unrequired_key_literal_destination_label_and_collie_run()
 {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(options(&env).settings(site_settings(&site)))
            .await
            .unwrap();

        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        let _products = crawl
            .dataset(DatasetDeclaration::<Product>::new("products").schema(&Schema::derived()))
            .unwrap();
        crawl
            .handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();

        let seed = || [Seed::new(site.url("shop.test", "/"), &page, ())];

        // 1. Undeclared Dataset on Run's own Sink names the closest Dataset.
        let mut undeclared = BTreeMap::new();
        undeclared.insert(
            "bad_ds".to_owned(),
            base_sink(SinkType::Sqlite, vec!["productz".to_owned()], "env:SINK_DB"),
        );
        let err = foxhound
            .start_crawl(&crawl, seed())
            .settings(Settings::new().set(settings::SINKS, undeclared))
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::SETTING_INVALID);
        assert!(
            err.message().contains("products"),
            "expected closest dataset name `products` in: {}",
            err.message()
        );

        // 2. Keyed mode without a key on a Dataset that has none names `sinks.<name>.key`.
        let mut no_key_sink =
            base_sink(SinkType::Sqlite, vec!["products".to_owned()], "env:SINK_DB");
        no_key_sink.mode = Some(WriteMode::Upsert);
        let mut no_key = BTreeMap::new();
        no_key.insert("no_key".to_owned(), no_key_sink);
        let err = foxhound
            .start_crawl(&crawl, seed())
            .settings(Settings::new().set(settings::SINKS, no_key))
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::SETTING_INVALID);
        assert_eq!(
            err.details::<SettingInvalidDetails>()
                .map(|details| details.key),
            Some("sinks.no_key.key".to_owned()),
            "expected `sinks.no_key.key` in details: {:?}",
            err.details::<SettingInvalidDetails>()
        );

        // 3. Key naming a field the Dataset's schema does not require (`note`).
        let mut opt_key_sink =
            base_sink(SinkType::Sqlite, vec!["products".to_owned()], "env:SINK_DB");
        opt_key_sink.mode = Some(WriteMode::Upsert);
        opt_key_sink.key = Some(vec!["note".to_owned()]);
        let mut opt_key = BTreeMap::new();
        opt_key.insert("opt_key".to_owned(), opt_key_sink);
        let err = foxhound
            .start_crawl(&crawl, seed())
            .settings(Settings::new().set(settings::SINKS, opt_key))
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::SETTING_INVALID);
        assert_eq!(
            err.details::<SettingInvalidDetails>()
                .map(|details| details.key),
            Some("sinks.opt_key.key".to_owned()),
            "expected `sinks.opt_key.key` in details: {:?}",
            err.details::<SettingInvalidDetails>()
        );

        // 4. Literal `destination` (not a Secret reference) fails with `setting_invalid`.
        let mut literal_dest = BTreeMap::new();
        literal_dest.insert(
            "lit".to_owned(),
            base_sink(
                SinkType::Sqlite,
                vec!["products".to_owned()],
                "/tmp/literal.sqlite",
            ),
        );
        let err = foxhound
            .start_crawl(&crawl, seed())
            .settings(Settings::new().set(settings::SINKS, literal_dest))
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::SETTING_INVALID);

        assert_label_and_collie_sink_refusals(&env, &foxhound).await;
        Connection::close(&foxhound).await.unwrap();
    });
}

async fn assert_label_and_collie_sink_refusals(env: &TestEnv, foxhound: &Foxhound) {
    // 5. Sink on a Label is refused with `setting_not_applicable`.
    let mut label_crawl = Crawl::new();
    let mut label_sinks = BTreeMap::new();
    label_sinks.insert(
        "mine".to_owned(),
        base_sink(SinkType::Sqlite, vec!["products".to_owned()], "env:SINK_DB"),
    );
    let label_err = label_crawl
        .label(
            LabelDeclaration::<()>::new("bad_label")
                .settings(Settings::new().set(settings::SINKS, label_sinks.clone())),
        )
        .unwrap_err();
    assert_eq!(label_err.code(), ErrorCode::SETTING_NOT_APPLICABLE);

    // 6. Sink set on a Collie Run on a Foxhound engine -> `setting_not_applicable`.
    let collie_on_fox = foxhound
        .start()
        .settings(Settings::new().set(settings::SINKS, label_sinks.clone()))
        .await
        .unwrap_err();
    assert_eq!(collie_on_fox.code(), ErrorCode::SETTING_NOT_APPLICABLE);

    // 7. Sink on a Collie engine -> `not_in_product`.
    let collie = goodfetch_collie::Collie::connect(collie_options(env))
        .await
        .unwrap();
    let on_collie = collie
        .start()
        .settings(Settings::new().set(settings::SINKS, label_sinks))
        .await
        .unwrap_err();
    assert_eq!(on_collie.code(), ErrorCode::NOT_IN_PRODUCT);
    Connection::close(&collie).await.unwrap();
}

/// An inherited Sink naming none of a crawl's Datasets (or inherited onto a
/// Collie Run on a Foxhound engine) is never refused; it shows `inactive` in
/// `explain_settings()` and in the crawl Run's report.
///
/// Covers: story:11-1066, operation:config.explain
#[test]
fn inherited_sink_with_no_matching_dataset_is_inactive_in_explain_settings_and_report() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();

    real_time_runtime().block_on(async {
        let mut conn_sinks = BTreeMap::new();
        conn_sinks.insert(
            "other_crawl".to_owned(),
            base_sink(
                SinkType::Sqlite,
                vec!["unrelated".to_owned()],
                "env:OTHER_DB",
            ),
        );
        let foxhound = Foxhound::connect(
            options(&env).settings(
                site_settings(&site)
                    .set(politeness::domain::CONCURRENCY, 4)
                    .set(politeness::domain::DELAY, Duration::ZERO)
                    .set(settings::SINKS, conn_sinks),
            ),
        )
        .await
        .unwrap();

        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let entered_h = Arc::clone(&entered);
        let release_h = Arc::clone(&release);

        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        let _products = crawl
            .dataset(DatasetDeclaration::<Product>::new("products").schema(&Schema::derived()))
            .unwrap();
        crawl
            .handle(&page, move |_ctx: CrawlContext<()>| {
                let entered = Arc::clone(&entered_h);
                let release = Arc::clone(&release_h);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(())
                }
            })
            .unwrap();

        let run = foxhound
            .start_crawl(&crawl, [Seed::new(site.url("shop.test", "/"), &page, ())])
            .await
            .unwrap();
        let run_handle = run.run().clone();
        let serve = tokio::spawn(async move { crawl.serve(&run).await });

        entered.notified().await;
        let explained = run_handle.explain_settings().await.unwrap();
        let sinks_entry = explained
            .settings
            .iter()
            .find(|entry| entry.key == "sinks")
            .expect("sinks in explain_settings");
        assert_eq!(sinks_entry.inactive, vec!["other_crawl".to_owned()]);

        release.notify_one();
        let report = serve.await.unwrap().unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let inactive_report = report
            .sinks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|entry| entry.name == "other_crawl")
            .expect("other_crawl in report.sinks");
        assert_eq!(inactive_report.status, SinkStatus::Inactive);
        assert_eq!(
            inactive_report.undeclared_datasets,
            vec!["unrelated".to_owned()]
        );

        // Inherited Sink on a Collie Run on the same Foxhound Connection:
        // starts cleanly and shows inactive / unapplied in `explain_settings()`.
        let collie_run = foxhound.start().await.unwrap();
        let collie_explained = collie_run.explain_settings().await.unwrap();
        let collie_sinks = collie_explained
            .settings
            .iter()
            .find(|entry| entry.key == "sinks")
            .expect("sinks in Collie Run explain_settings");
        assert!(!collie_sinks.applied);
        assert_eq!(collie_sinks.inactive, vec!["other_crawl".to_owned()]);
        collie_run.finish().await.unwrap();

        Connection::close(&foxhound).await.unwrap();
    });
}

/// Resuming a Crawl Run keeps inherited Sinks that named only undeclared
/// Datasets `inactive`: the resumed start does not probe them, preserves
/// `explain_settings().inactive`, and reports `SinkStatus::Inactive` at end
/// (ADR 0103).
///
/// Covers: story:11-1065, setting:sinks
#[test]
fn resumed_crawl_keeps_inherited_inactive_sink_inactive() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let first_url = site.url("shop.test", "/book");
    let second_url = site.url("shop.test", "/empty");
    let run_id = goodfetch_protocol::run::RunId::parse("sink-inactive-resume").unwrap();

    let mut inherited_sinks = BTreeMap::new();
    inherited_sinks.insert(
        "other_crawl".to_owned(),
        base_sink(
            SinkType::Sqlite,
            vec!["unrelated".to_owned()],
            "env:OTHER_CRAWL_DB",
        ),
    );
    let make_opts = || {
        options(&env).settings(
            site_settings(&site)
                .set(politeness::domain::CONCURRENCY, 4)
                .set(politeness::domain::DELAY, Duration::ZERO)
                .set(settings::SINKS, inherited_sinks.clone())
                .set(
                    crawl::MIN_SINK_GUARANTEE,
                    Some(crawl::MinSinkGuarantee::Fenced),
                ),
        )
    };

    real_time_runtime().block_on(async {
        // 1. Start fresh with inherited inactive Sink (pointing to an unset env
        //    var — probing it would fail `crawl.min_sink_guarantee`!). Stop
        //    cleanly after page 1 enqueues page 2.
        let foxhound = Foxhound::connect(make_opts()).await.unwrap();
        let in_flight = Arc::new(Notify::new());
        let in_flight_tx = Arc::clone(&in_flight);
        let second_for_first = second_url.clone();

        let mut crawl = Crawl::new();
        let first = crawl.label::<()>("first").unwrap();
        let second = crawl.label::<()>("second").unwrap();
        let second_handle = second.clone();
        let products = crawl
            .dataset(DatasetDeclaration::<Product>::new("products"))
            .unwrap();
        let products_h = products.clone();
        crawl
            .handle(&first, move |ctx: CrawlContext<()>| {
                let products = products_h.clone();
                let second_label = second_handle.clone();
                let next_url = second_for_first.clone();
                async move {
                    ctx.push(
                        &products,
                        &Product {
                            sku: "R-1".to_owned(),
                            title: "Before Stop".to_owned(),
                            note: None,
                        },
                    )
                    .await?;
                    ctx.enqueue(next_url, &second_label, ()).await?;
                    Ok(())
                }
            })
            .unwrap();
        crawl
            .handle(&second, move |_ctx: CrawlContext<()>| {
                let notify = Arc::clone(&in_flight_tx);
                async move {
                    notify.notify_one();
                    std::future::pending::<()>().await;
                    Ok(())
                }
            })
            .unwrap();

        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&first_url, &first, ())])
            .run_id(&run_id)
            .await
            .unwrap();
        tokio::select! {
            served = crawl.serve(&run) => panic!("crawl ended unexpectedly: {served:?}"),
            () = in_flight.notified() => {}
        }
        let stopped = run.stop().await.unwrap().into_inner();
        assert_eq!(stopped.report.lifecycle, Lifecycle::Stopped);
        Connection::close(&foxhound).await.unwrap();

        // 2. Resume under the same Run ID with the same inherited Sink:
        //    must stay inactive (not probed against `min_sink_guarantee`),
        //    show in `explain_settings().inactive`, and end `SinkStatus::Inactive`.
        let foxhound = Foxhound::connect(make_opts()).await.unwrap();
        let entered = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let entered_tx = Arc::clone(&entered);
        let release_rx = Arc::clone(&release);

        let mut crawl2 = Crawl::new();
        let first2 = crawl2.label::<()>("first").unwrap();
        let second2 = crawl2.label::<()>("second").unwrap();
        let _products2 = crawl2
            .dataset(DatasetDeclaration::<Product>::new("products"))
            .unwrap();
        crawl2
            .handle(&first2, |_ctx: CrawlContext<()>| async { Ok(()) })
            .unwrap();
        crawl2
            .handle(&second2, move |_ctx: CrawlContext<()>| {
                let entered = Arc::clone(&entered_tx);
                let release = Arc::clone(&release_rx);
                async move {
                    entered.notify_one();
                    release.notified().await;
                    Ok(())
                }
            })
            .unwrap();

        let resumed = foxhound
            .start_crawl(&crawl2, [Seed::new(&first_url, &first2, ())])
            .run_id(&run_id)
            .await
            .unwrap();
        assert_eq!(
            resumed.started_as(),
            goodfetch_protocol::run::StartedAs::Resumed
        );
        let resumed_handle = resumed.run().clone();
        let serve = tokio::spawn(async move { crawl2.serve(&resumed).await });

        entered.notified().await;
        let explained = resumed_handle.explain_settings().await.unwrap();
        let sinks_entry = explained
            .settings
            .iter()
            .find(|entry| entry.key == "sinks")
            .expect("sinks in resumed explain_settings");
        assert_eq!(sinks_entry.inactive, vec!["other_crawl".to_owned()]);

        release.notify_one();
        let report = serve.await.unwrap().unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let inactive_report = report
            .sinks
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|entry| entry.name == "other_crawl")
            .expect("other_crawl in resumed report.sinks");
        assert_eq!(inactive_report.status, SinkStatus::Inactive);
        assert_eq!(
            inactive_report.undeclared_datasets,
            vec!["unrelated".to_owned()]
        );

        Connection::close(&foxhound).await.unwrap();
    });
}
