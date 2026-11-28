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
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_foxhound::settings::{self, Settings, crawl, politeness};
use goodfetch_foxhound::{
    Connection, Crawl, CrawlContext, DatasetDeclaration, DatasetSettings, DeliveredAs, ErrorCode,
    ExportCompression, ExportFormat, Foxhound, GuaranteeClass, LabelDeclaration, Schema, Seed,
    SinkFiles, SinkSettings, SinkStatus, SinkType, SinkWebhook, WebhookPayload, WriteMode,
};
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::SettingInvalidDetails;
use goodfetch_test_support::{ProvingGround, TestEnv, real_time_runtime};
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

type S3Store = Arc<Mutex<BTreeMap<String, (Vec<u8>, String)>>>;

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

async fn start_s3_server() -> (SocketAddr, S3Store, oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let objects: S3Store = Arc::default();
    let store = Arc::clone(&objects);
    let etag_seq = Arc::new(AtomicU64::new(1));
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                accepted = listener.accept() => {
                    let Ok((mut stream, _)) = accepted else { break };
                    let store = Arc::clone(&store);
                    let etag_seq = Arc::clone(&etag_seq);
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
                        let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
                        let mut lines = head.lines();
                        let Some(req_line) = lines.next() else { return };
                        let mut parts = req_line.split_whitespace();
                        let method = parts.next().unwrap_or("");
                        let target = parts.next().unwrap_or("/");
                        let mut headers = BTreeMap::new();
                        let mut content_length = 0usize;
                        for line in lines {
                            if let Some((k, v)) = line.split_once(':') {
                                let key = k.trim().to_ascii_lowercase();
                                let val = v.trim().to_owned();
                                if key == "content-length" {
                                    content_length = val.parse().unwrap_or(0);
                                }
                                headers.insert(key, val);
                            }
                        }
                        while buf.len() < header_end + content_length {
                            let Ok(n) = stream.read(&mut tmp).await else { break };
                            if n == 0 {
                                break;
                            }
                            buf.extend_from_slice(&tmp[..n]);
                        }
                        let body = buf[header_end..buf.len().min(header_end + content_length)].to_vec();
                        let (raw_path, query) = target.split_once('?').unwrap_or((target, ""));
                        let path = raw_path.trim_start_matches('/');
                        let (bucket, key) = path.split_once('/').unwrap_or((path, ""));

                        let response = if method == "GET" && key.is_empty() {
                            let prefix = url::form_urlencoded::parse(query.as_bytes())
                                .find(|(k, _)| k == "prefix")
                                .map(|(_, v)| v.into_owned())
                                .unwrap_or_default();
                            let mut xml = format!(
                                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
                                 <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
                                 <Name>{}</Name><IsTruncated>false</IsTruncated>",
                                xml_escape(bucket)
                            );
                            let guard = store.lock().unwrap();
                            for (obj_key, (bytes, etag)) in guard.iter() {
                                if obj_key.starts_with(&prefix) {
                                    let _ = write!(
                                        xml,
                                        "<Contents><Key>{}</Key><LastModified>2026-01-01T00:00:00.000Z</LastModified><ETag>&quot;{etag}&quot;</ETag><Size>{}</Size></Contents>",
                                        xml_escape(obj_key),
                                        bytes.len()
                                    );
                                }
                            }
                            xml.push_str("</ListBucketResult>");
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                                xml.len()
                            )
                            .into_bytes()
                        } else if method == "GET" || method == "HEAD" {
                            let found = store.lock().unwrap().get(key).cloned();
                            match found {
                                Some((bytes, etag)) => {
                                    let mut out = format!(
                                        "HTTP/1.1 200 OK\r\nETag: \"{etag}\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                        bytes.len()
                                    )
                                    .into_bytes();
                                    if method == "GET" {
                                        out.extend_from_slice(&bytes);
                                    }
                                    out
                                }
                                None => {
                                    let err = "<Error><Code>NoSuchKey</Code></Error>";
                                    format!(
                                        "HTTP/1.1 404 Not Found\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err}",
                                        err.len()
                                    )
                                    .into_bytes()
                                }
                            }
                        } else if method == "PUT" {
                            let if_none_match = headers.get("if-none-match").map(String::as_str);
                            let if_match = headers
                                .get("if-match")
                                .map(|v| v.trim().trim_matches('"'));
                            let mut guard = store.lock().unwrap();
                            let conflict = (if_none_match == Some("*") && guard.contains_key(key))
                                || if_match.is_some_and(|expected| {
                                    guard.get(key).map(|(_, etag)| etag.as_str()) != Some(expected)
                                });
                            if conflict {
                                let err = "<Error><Code>PreconditionFailed</Code></Error>";
                                format!(
                                    "HTTP/1.1 412 Precondition Failed\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{err}",
                                    err.len()
                                )
                                .into_bytes()
                            } else {
                                let etag = format!("etag-{}", etag_seq.fetch_add(1, Ordering::Relaxed));
                                guard.insert(key.to_owned(), (body, etag.clone()));
                                format!(
                                    "HTTP/1.1 200 OK\r\nETag: \"{etag}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                )
                                .into_bytes()
                            }
                        } else {
                            b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec()
                        };
                        let _ = stream.write_all(&response).await;
                    });
                }
            }
        }
    });
    (addr, objects, stop_tx)
}

fn delivery_sinks_settings() -> Settings {
    let mut sinks = BTreeMap::new();
    let mut files_sink = base_sink(
        SinkType::S3,
        vec!["products".to_owned()],
        "env:SINK_FILES_URL",
    );
    files_sink.deliver = Some(DeliveredAs::Files);
    files_sink.files = Some(SinkFiles {
        format: Some(ExportFormat::Jsonl),
        compression: Some(ExportCompression::None),
        part: None,
    });
    sinks.insert("files_out".to_owned(), files_sink);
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

/// A crawl with a `files`-mode Sink (S3 JSONL) and a webhook Sink delivers its
/// Dataset to both destinations, accepts `datasets.<name>.retention`,
/// `crawl.on_sink_failure` and `crawl.min_sink_guarantee`, and reports each
/// Sink's status, Guarantee class and dead-letter count in the Run report.
///
/// Covers: story:11-1065, setting:sinks, setting:datasets, setting:crawl.on_sink_failure, setting:crawl.min_sink_guarantee
#[test]
fn a_crawl_delivers_to_files_and_webhook_sinks_and_reports_status_class_and_dead_letters() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();

    real_time_runtime().block_on(async {
        let (s3_addr, s3_objects, stop_s3) = start_s3_server().await;
        let (addr, payloads, stop_tx) = start_webhook_receiver().await;
        let files_url = format!(
            "s3://goodfetch-test/exports?endpoint=http://{s3_addr}&region=us-east-1&allow_http=true&skip_signature=true"
        );
        let hook_url = format!("http://{addr}/hook");

        let mut env_map: BTreeMap<OsString, OsString> = BTreeMap::new();
        env_map.insert(
            OsString::from("GOODFETCH_HOME"),
            env.home().as_os_str().to_owned(),
        );
        env_map.insert(
            OsString::from("SINK_FILES_URL"),
            OsString::from(files_url),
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

        // Oracle check: `files`-mode S3 Sink wrote the JSONL part carrying SKU-1.
        let uploaded_records: Vec<Product> = s3_objects
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.ends_with(".jsonl"))
            .flat_map(|(_, (bytes, _))| {
                String::from_utf8_lossy(bytes)
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .map(|line| serde_json::from_str::<Product>(line).unwrap())
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(
            uploaded_records,
            vec![Product {
                sku: "SKU-1".to_owned(),
                title: "Widget".to_owned(),
                note: None,
            }]
        );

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
        let files_report = by_name.get("files_out").expect("files_out in report.sinks");
        assert_eq!(files_report.status, SinkStatus::Complete);
        assert_eq!(files_report.guarantee_class, GuaranteeClass::Fenced);
        assert_eq!(files_report.dead_letters, 0);

        let hook_report = by_name.get("hook").expect("hook in report.sinks");
        assert_eq!(hook_report.status, SinkStatus::Complete);
        assert_eq!(hook_report.guarantee_class, GuaranteeClass::AtLeastOnce);
        assert_eq!(hook_report.dead_letters, 0);

        let _ = stop_s3.send(());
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
