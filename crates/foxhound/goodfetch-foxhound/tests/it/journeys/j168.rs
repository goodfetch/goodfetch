//! J-168, "Run a crawl inside a web service" (golden scenario 12), on the
//! `sdk-rust` surface (ADRs 0063, 0078, 0079, 0081, 0093, 0103 and 0112;
//! spec #610, ticket #1507).
#![expect(
    clippy::disallowed_types,
    reason = "Journey test runs a real local HTTP TCP server and shares hook state across handlers"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::stream::{FuturesUnordered, StreamExt as _};
use goodfetch_foxhound::schemars::{self, JsonSchema};
use goodfetch_foxhound::settings::{
    Settings, consent, crawl as crawl_settings, egress, fetch, network, politeness,
};
use goodfetch_foxhound::{
    BoxError, ConnectOptions, Crawl, CrawlContext, Dataset, DatasetDeclaration, EngineChoice,
    Foxhound, Label, PageField, RunId, Schema, Seed, ValueField, error_code,
};
use goodfetch_protocol::foxhound::outcomes::Ending;
use goodfetch_protocol::result_document::ResultDocument;
use goodfetch_protocol::run::{
    Completeness, Lifecycle, RUN_LIST, RunList, RunListParams, StopReason,
};
use goodfetch_test_support::{
    DAEMON_DEADLINE, Daemon, JourneyRun, ProvingGround, StrictStdout, browser_cache_in_home,
    capturing, real_time_runtime, run_host_test,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tracing::Level;
use tracing::subscriber::set_default;

use crate::sdk::catalog::{ProductPage, css, listing_fields, product_fields};
#[cfg(unix)]
use crate::sdk::service_crawl::browser_processes;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const SLOW_RUN_ID: &str = "rs-j168-slow-disconnect";

const HOST_RESOLVE: &str = "GF_TEST_J168_RESOLVE";
const HOST_FEATURED_URL: &str = "GF_TEST_J168_FEATURED_URL";
const HOST_OUT: &str = "GF_TEST_J168_OUT";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(transparent)]
struct Price(String);

impl<'de> Deserialize<'de> for Price {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let price = String::deserialize(deserializer)?;
        let (whole, cents) = price.split_once('.').unwrap_or((&price, ""));
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        if digits(whole) && cents.len() == 2 && digits(cents) {
            Ok(Self(price))
        } else {
            Err(serde::de::Error::custom("the price has no two decimals"))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
struct Book {
    id: String,
    name: String,
    price: Price,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HomePayload {
    category: String,
}

#[derive(Debug, Deserialize)]
struct ListingPage {
    ids: Vec<Option<String>>,
    names: Vec<Option<String>>,
    prices: Vec<Option<String>>,
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct NextOnlyPage {
    next: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CookieEcho {
    text: Option<String>,
}

fn cookie_fields() -> BTreeMap<String, PageField> {
    BTreeMap::from([("text".to_owned(), PageField::Value(css("main")))])
}

fn settings_from_resolve(raw_resolve: &BTreeMap<String, String>, tier: fetch::Tier) -> Settings {
    let resolve: BTreeMap<String, Vec<String>> = raw_resolve
        .iter()
        .map(|(host, address)| (host.clone(), vec![address.clone()]))
        .collect();
    let hosts: Vec<String> = resolve.keys().cloned().collect();
    let concurrency = if matches!(tier, fetch::Tier::Http) {
        2
    } else {
        1
    };
    Settings::new()
        .set(network::RESOLVE, resolve)
        .set(egress::PRIVATE_RANGES, hosts)
        .set(fetch::TIER, tier)
        .set(consent::HANDLING, consent::Handling::Off)
        .set(politeness::domain::CONCURRENCY, concurrency)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::backoff::ENABLED, false)
        .set(crawl_settings::handler::CONCURRENCY, concurrency)
        .set(crawl_settings::retry::MAX, 0)
}

fn site_settings(proving_ground: &ProvingGround, tier: fetch::Tier) -> Settings {
    settings_from_resolve(&proving_ground.description().resolve, tier)
}

fn assert_strict_stdout_empty(stdout: &str, stderr: &str) {
    let mut strict = StrictStdout::new(
        Cursor::new(stdout.as_bytes().to_vec()),
        Cursor::new(stderr.as_bytes().to_vec()),
    );
    let first = strict
        .try_next()
        .expect("child process stdout must never carry non-JSON-RPC log lines");
    assert_eq!(
        first, None,
        "child process stdout must stay completely empty"
    );
}

#[derive(Clone)]
struct ServiceUrls {
    listing: String,
    featured: String,
    error: String,
    set_cookie: String,
    check_cookie_two: String,
    check_cookie_three: String,
}

#[derive(Clone)]
struct ServiceHooks {
    cookie_text_by_run: Arc<Mutex<BTreeMap<String, Vec<String>>>>,
    cookie_set: Arc<Notify>,
    second_done: Arc<Notify>,
    hold_listing_url: Arc<Mutex<Option<String>>>,
    slow_page_two: Arc<Notify>,
    slow_settled: Arc<Notify>,
}

impl ServiceHooks {
    fn new() -> Self {
        Self {
            cookie_text_by_run: Arc::new(Mutex::new(BTreeMap::new())),
            cookie_set: Arc::new(Notify::new()),
            second_done: Arc::new(Notify::new()),
            hold_listing_url: Arc::new(Mutex::new(None)),
            slow_page_two: Arc::new(Notify::new()),
            slow_settled: Arc::new(Notify::new()),
        }
    }
}

struct SlowGuard {
    hooks: ServiceHooks,
    active: bool,
}

impl Drop for SlowGuard {
    fn drop(&mut self) {
        if self.active {
            self.hooks.slow_page_two.notify_one();
            self.hooks.slow_settled.notify_one();
        }
    }
}

async fn crawl_listing_page<P>(
    ctx: &CrawlContext<P>,
    listing_label: &Label<()>,
    books: &Dataset<Book>,
    hooks: &ServiceHooks,
) -> Result<(), BoxError> {
    let should_hold = hooks
        .hold_listing_url
        .lock()
        .unwrap()
        .as_deref()
        .is_some_and(|held| held == ctx.url());
    if should_hold {
        hooks.second_done.notified().await;
    }
    let read = ctx
        .page()?
        .read(listing_fields())
        .typed::<ListingPage>()
        .await?;
    let ids: Vec<String> = read
        .values
        .ids
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or("missing product ids")?;
    let names: Vec<String> = read
        .values
        .names
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or("missing product names")?;
    let prices: Vec<String> = read
        .values
        .prices
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or("missing product prices")?;
    for ((id, name), price) in ids.into_iter().zip(names).zip(prices) {
        ctx.push(
            books,
            &Book {
                id,
                name,
                price: Price(price),
            },
        )
        .await?;
    }
    if let Some(next_url) = read.values.next {
        ctx.enqueue(&next_url, listing_label, ()).await?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "declares the Journey's single web-service Crawl with every category branch"
)]
fn build_books_crawl(
    hooks: ServiceHooks,
) -> (Crawl<'static>, Label<HomePayload>, Label<()>, Dataset<Book>) {
    let mut crawl = Crawl::new();
    let home = crawl.label::<HomePayload>("home").unwrap();
    let listing = crawl.label::<()>("listing").unwrap();
    let cookie = crawl.label::<()>("cookie").unwrap();
    let schema = Schema::<Book>::derived();
    let books = crawl
        .dataset(
            DatasetDeclaration::<Book>::new("books")
                .key(&["id"])
                .schema(&schema),
        )
        .unwrap();

    let listing_for_listing = listing.clone();
    let books_for_listing = books.clone();
    let hooks_for_listing = hooks.clone();
    crawl
        .handle(&listing, move |ctx: CrawlContext<()>| {
            let listing = listing_for_listing.clone();
            let books = books_for_listing.clone();
            let hooks = hooks_for_listing.clone();
            async move { crawl_listing_page(&ctx, &listing, &books, &hooks).await }
        })
        .unwrap();

    let hooks_for_cookie = hooks.clone();
    crawl
        .handle(&cookie, move |ctx: CrawlContext<()>| {
            let hooks = hooks_for_cookie.clone();
            async move {
                let read = ctx
                    .page()?
                    .read(cookie_fields())
                    .typed::<CookieEcho>()
                    .await?;
                let text = read.values.text.unwrap_or_default();
                let run_id = ctx.run_id().to_string();
                let observed_set = text.contains("Cookie: visitor=j168-call-one.");
                hooks
                    .cookie_text_by_run
                    .lock()
                    .unwrap()
                    .entry(run_id)
                    .or_default()
                    .push(text);
                if observed_set {
                    hooks.cookie_set.notify_one();
                }
                Ok(())
            }
        })
        .unwrap();

    let home_for_slow = home.clone();
    let listing_for_home = listing.clone();
    let books_for_home = books.clone();
    crawl
        .handle(&home, move |ctx: CrawlContext<HomePayload>| {
            let home_label = home_for_slow.clone();
            let listing_label = listing_for_home.clone();
            let books = books_for_home.clone();
            let hooks = hooks.clone();
            async move {
                match ctx.payload().category.as_str() {
                    "missing" => Err(ctx.skip("unknown category")),
                    "bad-schema" => {
                        let broken = Book {
                            id: "B-bad".to_owned(),
                            name: "Broken Book".to_owned(),
                            price: Price("not-a-price".to_owned()),
                        };
                        ctx.push(&books, &broken).await?;
                        Ok(())
                    }
                    "featured" => {
                        let read = ctx
                            .page()?
                            .read(product_fields())
                            .typed::<ProductPage>()
                            .await?;
                        ctx.push(
                            &books,
                            &Book {
                                id: read.values.id.ok_or("missing product id")?,
                                name: read.values.name.ok_or("missing product name")?,
                                price: Price(read.values.price.ok_or("missing product price")?),
                            },
                        )
                        .await?;
                        Ok(())
                    }
                    "slow" => {
                        if ctx.url().ends_with("/catalog/2") {
                            hooks.slow_page_two.notify_one();
                            let _ = ctx.page()?.wait_for_function("() => false").await?;
                            return Ok(());
                        }
                        let next_fields = BTreeMap::from([(
                            "next".to_owned(),
                            PageField::Value(ValueField {
                                attribute: Some("href".to_owned()),
                                ..css("a[rel=next]")
                            }),
                        )]);
                        let read = ctx
                            .page()?
                            .read(next_fields)
                            .typed::<NextOnlyPage>()
                            .await?;
                        if let Some(next_url) = read.values.next {
                            ctx.enqueue(
                                &next_url,
                                &home_label,
                                HomePayload {
                                    category: "slow".to_owned(),
                                },
                            )
                            .await?;
                        }
                        Ok(())
                    }
                    _ => crawl_listing_page(&ctx, &listing_label, &books, &hooks).await,
                }
            }
        })
        .unwrap();

    (crawl, home, cookie, books)
}

async fn write_json_response(stream: &mut TcpStream, status: u16, body: &Value) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        422 => "Unprocessable Entity",
        502 => "Bad Gateway",
        _ => "Internal Server Error",
    };
    let payload = body.to_string();
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(header.as_bytes()).await;
    let _ = stream.write_all(payload.as_bytes()).await;
    let _ = stream.shutdown().await;
}

fn parse_query(raw_target: &str) -> (&str, BTreeMap<String, String>) {
    let (path, query) = raw_target.split_once('?').unwrap_or((raw_target, ""));
    let params = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect();
    (path, params)
}

async fn wait_for_client_disconnect(reader: &mut tokio::net::tcp::ReadHalf<'_>) {
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "handles each /books?category=<name> route and maps typed crawl outcomes to HTTP status codes"
)]
async fn handle_http_connection(
    mut stream: TcpStream,
    foxhound: Arc<Foxhound>,
    urls: ServiceUrls,
    hooks: ServiceHooks,
    http_settings: Settings,
    browser_settings: Settings,
) {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
        }
    }
    let header_text = String::from_utf8_lossy(&buf);
    let Some(request_line) = header_text.lines().next() else {
        return;
    };
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    let Some(raw_target) = parts.get(1).copied() else {
        return;
    };
    let (path, params) = parse_query(raw_target);
    if path != "/books" {
        write_json_response(&mut stream, 404, &json!({ "error": "not_found" })).await;
        return;
    }
    let category = params.get("category").cloned().unwrap_or_default();
    let cookie_tag = params.get("cookie").cloned();
    let _slow_guard = SlowGuard {
        hooks: hooks.clone(),
        active: category == "slow",
    };

    let (crawl, home, cookie, books_dataset) = build_books_crawl(hooks.clone());
    let (seeds, run_id, settings) = match category.as_str() {
        "listing" => {
            let mut seeds = vec![Seed::new(
                &urls.listing,
                &home,
                HomePayload {
                    category: "listing".to_owned(),
                },
            )];
            if cookie_tag.as_deref() == Some("set") {
                seeds.push(Seed::new(&urls.set_cookie, &cookie, ()));
            } else if cookie_tag.as_deref() == Some("three") {
                seeds.push(Seed::new(&urls.check_cookie_three, &cookie, ()));
            }
            (seeds, None, http_settings)
        }
        "featured" => {
            let mut seeds = vec![Seed::new(
                &urls.featured,
                &home,
                HomePayload {
                    category: "featured".to_owned(),
                },
            )];
            if cookie_tag.as_deref() == Some("two") {
                seeds.push(Seed::new(&urls.check_cookie_two, &cookie, ()));
            }
            (seeds, None, http_settings)
        }
        "slow" => (
            vec![Seed::new(
                &urls.listing,
                &home,
                HomePayload {
                    category: "slow".to_owned(),
                },
            )],
            Some(RunId::parse(SLOW_RUN_ID).unwrap()),
            browser_settings,
        ),
        "missing" => (
            vec![Seed::new(
                &urls.featured,
                &home,
                HomePayload {
                    category: "missing".to_owned(),
                },
            )],
            None,
            http_settings,
        ),
        "upstream-error" => (
            vec![Seed::new(
                &urls.error,
                &home,
                HomePayload {
                    category: "upstream-error".to_owned(),
                },
            )],
            None,
            http_settings,
        ),
        "bad-schema" => (
            vec![Seed::new(
                &urls.featured,
                &home,
                HomePayload {
                    category: "bad-schema".to_owned(),
                },
            )],
            None,
            http_settings,
        ),
        _ => {
            write_json_response(&mut stream, 400, &json!({ "error": "invalid_category" })).await;
            return;
        }
    };

    let mut start = foxhound.start_crawl(&crawl, seeds).settings(settings);
    if let Some(id) = run_id.as_ref() {
        start = start.run_id(id);
    }
    let crawl_run = match start.await {
        Ok(run) => run,
        Err(error) => {
            write_json_response(&mut stream, 500, &json!({ "error": error.to_string() })).await;
            return;
        }
    };

    let served = {
        let (mut reader, _writer) = stream.split();
        let serve = crawl.serve(&crawl_run);
        tokio::pin!(serve);
        tokio::select! {
            biased;
            () = wait_for_client_disconnect(&mut reader) => None,
            report = &mut serve => Some(report),
        }
    };

    let Some(report_result) = served else {
        crawl_run.run().close().await.unwrap();
        return;
    };

    let report = match report_result {
        Ok(report) => report,
        Err(error) => {
            let _ = crawl_run.run().close().await;
            write_json_response(&mut stream, 500, &json!({ "error": error.to_string() })).await;
            return;
        }
    };

    let run_id_str = crawl_run.id().to_string();
    let reqs = report.requests.as_ref();
    let handler_skipped = reqs.is_some_and(|r| {
        r.by_skip_reason
            .iter()
            .any(|entry| entry.name == "handler" && entry.count > 0)
    });
    if handler_skipped {
        let _ = crawl_run.run().close().await;
        write_json_response(
            &mut stream,
            404,
            &json!({
                "error": "category_not_found",
                "skipReason": "handler",
                "runId": run_id_str,
            }),
        )
        .await;
        return;
    }

    if reqs.is_some_and(|r| r.failed > 0) {
        let failed = match crawl_run.failed_requests().await {
            Ok(failed) => failed,
            Err(error) => {
                let _ = crawl_run.run().close().await;
                write_json_response(&mut stream, 500, &json!({ "error": error.to_string() })).await;
                return;
            }
        };
        let failed_codes: Vec<String> = failed
            .iter()
            .filter_map(|item| match &item.ending {
                Ending::Failed { error } => Some(error.code.clone()),
                _ => None,
            })
            .collect();
        let is_record_invalid = failed_codes
            .iter()
            .any(|code| code == error_code::RECORD_INVALID.as_str())
            || reqs.is_some_and(|r| {
                r.by_error_code.iter().any(|entry| {
                    entry.name == error_code::RECORD_INVALID.as_str() && entry.count > 0
                })
            });
        let _ = crawl_run.run().close().await;
        if is_record_invalid {
            write_json_response(
                &mut stream,
                422,
                &json!({
                    "error": "record_invalid",
                    "code": "record_invalid",
                    "runId": run_id_str,
                }),
            )
            .await;
            return;
        }
        let first_code = failed_codes
            .first()
            .cloned()
            .or_else(|| reqs.and_then(|r| r.by_error_code.first().map(|entry| entry.name.clone())))
            .expect("failed request must carry a typed error code");
        write_json_response(
            &mut stream,
            502,
            &json!({
                "error": "upstream_failed",
                "code": first_code,
                "runId": run_id_str,
            }),
        )
        .await;
        return;
    }

    let mut books = Vec::new();
    let mut records = crawl_run.records(&books_dataset);
    while let Some(record) = records.next().await {
        books.push(record.unwrap().value);
    }
    let _ = crawl_run.run().close().await;
    write_json_response(
        &mut stream,
        200,
        &json!({
            "category": category,
            "runId": run_id_str,
            "books": books,
        }),
    )
    .await;
}

async fn http_get_json(port: u16, path: &str) -> (u16, Value) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let req = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8(raw).unwrap();
    let (head, body) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    (status, serde_json::from_str(body).unwrap())
}

async fn live_runs_on(foxhound: &Foxhound) -> usize {
    let listed: RunList = foxhound
        .as_ref()
        .call(RUN_LIST.name, &RunListParams::default())
        .await
        .unwrap();
    listed
        .runs
        .into_iter()
        .filter(|row| row.lifecycle == Lifecycle::Running)
        .count()
}

/// Child host body for J-168 Step 4 (invoked by
/// `journeys::j168_host::plain_script_crawl_host`): runs J-168's `books` crawl
/// outside the web service against the running Daemon with a capturing
/// `goodfetch` `tracing` subscriber attached.
#[expect(
    clippy::disallowed_methods,
    reason = "host test reads its parent-provided environment and writes its JSON result file"
)]
pub(super) fn run_plain_script_crawl_host() {
    let environment: BTreeMap<OsString, OsString> = std::env::vars_os().collect();
    let resolve: BTreeMap<String, String> =
        serde_json::from_str(&std::env::var(HOST_RESOLVE).unwrap()).unwrap();
    let featured_url = std::env::var(HOST_FEATURED_URL).unwrap();
    let out_file = PathBuf::from(std::env::var(HOST_OUT).unwrap());

    let (sub, log) = capturing(&[("goodfetch", Level::INFO)]);
    let _log_guard = set_default(sub);

    let settings = settings_from_resolve(&resolve, fetch::Tier::Http);
    let hooks = ServiceHooks::new();
    let (crawl, home, _cookie, books_dataset) = build_books_crawl(hooks);

    let (lifecycle, books) = real_time_runtime().block_on(async {
        let options = ConnectOptions::default()
            .engine(EngineChoice::Daemon)
            .environment(environment);
        let foxhound = Foxhound::connect(options).await.unwrap();
        let crawl_run = foxhound
            .start_crawl(
                &crawl,
                [Seed::new(
                    &featured_url,
                    &home,
                    HomePayload {
                        category: "featured".to_owned(),
                    },
                )],
            )
            .settings(settings)
            .await
            .unwrap();
        let report = crawl.serve(&crawl_run).await.unwrap();
        let mut books = Vec::new();
        let mut records = crawl_run.records(&books_dataset);
        while let Some(record) = records.next().await {
            books.push(record.unwrap().value);
        }
        crawl_run.run().close().await.unwrap();
        foxhound.close().await.unwrap();
        (report.report.lifecycle, books)
    });

    let captured_logs = String::from_utf8(log.written()).unwrap();
    std::fs::write(
        &out_file,
        serde_json::to_vec(&json!({
            "lifecycle": lifecycle,
            "books": books,
            "captured_logs": captured_logs,
        }))
        .unwrap(),
    )
    .unwrap();
}

/// Runs J-168 ("Run a crawl inside a web service") on `sdk-rust`.
/// Covers: story:11-1119, story:11-1123
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "reads the plain-script host test's JSON output file"
)]
#[expect(
    clippy::too_many_lines,
    reason = "Journey test drives all four declared steps and six checks in sequence"
)]
fn sdk_rust() {
    let mut run = JourneyRun::start(
        "J-168",
        "sdk-rust",
        Path::new(FOXHOUND),
        ResultDocument::journey,
    )
    .expect("J-168's sdk-rust variant starts");
    browser_cache_in_home(run.env()).expect("Playwright's Chrome for Testing is installed");
    run.surface_package("goodfetch-foxhound", env!("CARGO_PKG_VERSION"));
    let runtime = real_time_runtime();

    let (service_sub, service_log) = capturing(&[("goodfetch", Level::INFO)]);
    let _log_guard = set_default(service_sub);

    let proving_ground = run.proving_ground().expect("J-168 has a Proving ground");
    let urls = ServiceUrls {
        listing: proving_ground.start_url("catalog/1").unwrap(),
        featured: proving_ground.start_url("catalog/2").unwrap(),
        error: proving_ground.url("sitemap-seed.test", "/sitemaps/error.xml"),
        set_cookie: proving_ground.url("cache.test", "/cookie/j168-call-one"),
        check_cookie_two: proving_ground.url("cache.test", "/vary/j168-call-two"),
        check_cookie_three: proving_ground.url("cache.test", "/vary/j168-call-three"),
    };
    let http_settings = site_settings(proving_ground, fetch::Tier::Http);
    let browser_settings = site_settings(proving_ground, fetch::Tier::Browser);

    let hooks = ServiceHooks::new();

    let daemon = Daemon::start_program(run.env(), run.engine(), DAEMON_DEADLINE)
        .expect("J-168's Foxhound Daemon starts");

    let (foxhound, listener, port) = runtime.block_on(async {
        let options = ConnectOptions::default()
            .engine(EngineChoice::Daemon)
            .environment(run.env().env_os());
        let foxhound = Arc::new(Foxhound::connect(options).await.unwrap());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        (foxhound, listener, port)
    });

    let server_stop = Arc::new(Notify::new());

    let drive_with_server =
        |client_future: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + '_>>| {
            let fh = Arc::clone(&foxhound);
            let urls = urls.clone();
            let hooks = hooks.clone();
            let http_settings = http_settings.clone();
            let browser_settings = browser_settings.clone();
            let stop = Arc::clone(&server_stop);
            let listener_ref = &listener;
            runtime.block_on(async move {
                let mut active = FuturesUnordered::new();
                let server_loop = async {
                    loop {
                        tokio::select! {
                            () = stop.notified() => break,
                            accepted = listener_ref.accept() => {
                                if let Ok((stream, _)) = accepted {
                                    active.push(handle_http_connection(
                                        stream,
                                        Arc::clone(&fh),
                                        urls.clone(),
                                        hooks.clone(),
                                        http_settings.clone(),
                                        browser_settings.clone(),
                                    ));
                                }
                            }
                            Some(()) = active.next(), if !active.is_empty() => {}
                        }
                    }
                };
                let stop_client = Arc::clone(&stop);
                let client_then_stop = async move {
                    client_future.await;
                    stop_client.notify_one();
                };
                tokio::join!(server_loop, client_then_stop);
            });
        };

    let mut first_resp: Option<(u16, Value)> = None;
    let mut second_resp: Option<(u16, Value)> = None;
    let mut third_resp: Option<(u16, Value)> = None;
    let mut first_books: Vec<Value> = Vec::new();
    let mut second_books: Vec<Value> = Vec::new();
    let mut third_books: Vec<Value> = Vec::new();

    run.step(
        "Start a web service sharing one Foxhound connection and call `/books?category=listing` and `/books?category=featured` simultaneously, then call `/books?category=listing` again",
        |_| {
            *hooks.hold_listing_url.lock().unwrap() = Some(urls.listing.clone());
            drive_with_server(Box::pin(async {
                let (r1, r2) = tokio::join!(
                    async {
                        let resp = http_get_json(port, "/books?category=listing&cookie=set").await;
                        hooks.cookie_set.notify_one();
                        resp
                    },
                    async {
                        hooks.cookie_set.notified().await;
                        let resp = http_get_json(port, "/books?category=featured&cookie=two").await;
                        hooks.second_done.notify_one();
                        resp
                    }
                );
                *hooks.hold_listing_url.lock().unwrap() = None;
                let r3 = http_get_json(port, "/books?category=listing&cookie=three").await;
                first_books = r1.1["books"].as_array().unwrap().clone();
                second_books = r2.1["books"].as_array().unwrap().clone();
                third_books = r3.1["books"].as_array().unwrap().clone();
                first_resp = Some(r1);
                second_resp = Some(r2);
                third_resp = Some(r3);
            }));
        },
    );

    let mut saw_browser_during_slow = false;
    let mut stopped_lifecycle = Lifecycle::Running;
    let mut stopped_completeness = Completeness::Complete;
    let mut stopped_has_checkpoint = false;
    let mut stopped_is_abort = false;
    let mut live_after_disconnect = usize::MAX;
    #[cfg(unix)]
    let mut browsers_after_disconnect: Vec<(u32, String)> = Vec::new();
    #[cfg(not(unix))]
    let browsers_after_disconnect: Vec<(u32, String)> = Vec::new();

    run.step(
        "Call `/books?category=slow` on the browser tier, disconnect the caller mid-crawl, and inspect the stopped Run and lingering resources",
        |run| {
            #[cfg(unix)]
            let env = run.env();
            #[cfg(not(unix))]
            let _ = run;
            drive_with_server(Box::pin(async {
                let mut raw = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
                raw.write_all(b"GET /books?category=slow HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(30), hooks.slow_page_two.notified())
                    .await
                    .expect("slow crawl reaches /catalog/2 within 30s");
                #[cfg(unix)]
                {
                    saw_browser_during_slow = !browser_processes(env).is_empty();
                }
                #[cfg(not(unix))]
                {
                    saw_browser_during_slow = true;
                }
                drop(raw);
                tokio::time::timeout(Duration::from_secs(30), hooks.slow_settled.notified())
                    .await
                    .expect("slow handler settles after caller disconnect within 30s");

                let slow_id = RunId::parse(SLOW_RUN_ID).unwrap();
                let stopped = foxhound
                    .open_crawl_run(&slow_id)
                    .unwrap()
                    .report()
                    .await
                    .unwrap()
                    .into_inner();
                stopped_lifecycle = stopped.report.lifecycle;
                stopped_completeness = stopped.report.completeness;
                stopped_has_checkpoint = stopped.report.checkpoint.is_some();
                stopped_is_abort = matches!(stopped.report.stop_reason, Some(StopReason::Abort { .. }));
                live_after_disconnect = live_runs_on(&foxhound).await;
                #[cfg(unix)]
                {
                    browsers_after_disconnect = browser_processes(env);
                }
            }));
        },
    );

    let mut missing_resp: Option<(u16, Value)> = None;
    let mut upstream_resp: Option<(u16, Value)> = None;
    let mut bad_schema_resp: Option<(u16, Value)> = None;

    run.step(
        "Call `/books?category=missing`, `/books?category=upstream-error` and `/books?category=bad-schema` to map handler skip, failed request and `record_invalid` to typed HTTP responses",
        |_| {
            drive_with_server(Box::pin(async {
                missing_resp = Some(http_get_json(port, "/books?category=missing").await);
                upstream_resp = Some(http_get_json(port, "/books?category=upstream-error").await);
                bad_schema_resp = Some(http_get_json(port, "/books?category=bad-schema").await);
            }));
        },
    );

    let mut script_success = false;
    let mut script_stdout = String::new();
    let mut script_stderr = String::new();
    let mut script_lifecycle = String::new();
    let mut script_books: Vec<Value> = Vec::new();
    let mut script_captured_logs = String::new();

    run.step(
        "Run the same crawl outside the web service from a plain script (and in Python also from a Jupyter notebook cell) with a custom logger attached and inspect stdout and captured logs",
        |run| {
            let pg = run.proving_ground().expect("J-168 has a Proving ground");
            let resolve_json = serde_json::to_string(&pg.description().resolve).unwrap();
            let out_file = run.env().folder().join("rust-j168-plain-script.json");
            let host = run_host_test(
                run.env(),
                "journeys::j168_host::plain_script_crawl_host",
                &[
                    (HOST_RESOLVE, resolve_json.as_ref()),
                    (HOST_FEATURED_URL, urls.featured.as_ref()),
                    (HOST_OUT, out_file.as_os_str()),
                ],
            )
            .unwrap();
            script_success = host.status.success();
            script_stdout = host.stdout;
            script_stderr = host.stderr;
            if script_success {
                let parsed: Value =
                    serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
                script_lifecycle = parsed["lifecycle"].as_str().unwrap_or_default().to_owned();
                script_books = parsed["books"].as_array().cloned().unwrap_or_default();
                script_captured_logs = parsed["captured_logs"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
            }
        },
    );

    run.check(
        "Two simultaneous calls and the later call return HTTP 200 with distinct Run IDs, isolated sessions and the right books",
        |_| {
            let (s1, b1) = first_resp.as_ref().unwrap();
            let (s2, b2) = second_resp.as_ref().unwrap();
            let (s3, b3) = third_resp.as_ref().unwrap();
            assert_eq!((*s1, *s2, *s3), (200, 200, 200));
            let id1 = b1["runId"].as_str().unwrap();
            let id2 = b2["runId"].as_str().unwrap();
            let id3 = b3["runId"].as_str().unwrap();
            let ids: BTreeSet<&str> = [id1, id2, id3].into_iter().collect();
            assert_eq!(ids.len(), 3);
            assert_eq!((first_books.len(), second_books.len(), third_books.len()), (100, 1, 100));
            assert_eq!(third_books, first_books);
            let cookies = hooks.cookie_text_by_run.lock().unwrap();
            let c1 = cookies.get(id1).cloned().unwrap_or_default();
            let c2 = cookies.get(id2).cloned().unwrap_or_default();
            let c3 = cookies.get(id3).cloned().unwrap_or_default();
            assert!(
                c1.iter().any(|t| t.contains("Cookie: visitor=j168-call-one.")),
                "{c1:?}"
            );
            assert!(c2.iter().any(|t| t.contains("Cookie: none.")), "{c2:?}");
            assert!(c3.iter().any(|t| t.contains("Cookie: none.")), "{c3:?}");
        },
    );

    run.expect_task(
        "The oracle verifies the listing category's books",
        &json!({ "status": "success", "records": first_books }),
    );

    run.expect_task(
        "The oracle verifies the featured category's books",
        &json!({ "status": "success", "records": second_books }),
    );

    run.check(
        "The disconnected caller stops its crawl at a Checkpoint and leaves zero live Runs and zero browser processes",
        |_| {
            assert!(saw_browser_during_slow);
            assert_eq!(stopped_lifecycle, Lifecycle::Stopped);
            assert_eq!(stopped_completeness, Completeness::Incomplete);
            assert!(stopped_has_checkpoint);
            assert!(stopped_is_abort);
            assert_eq!(live_after_disconnect, 0);
            assert!(
                browsers_after_disconnect.is_empty(),
                "{browsers_after_disconnect:?}"
            );
        },
    );

    run.check(
        "A handler skip surfaces as `bySkipReason.handler` mapped to 404, a failed request surfaces as a typed error mapped to 502, and a Record failing its schema fails its request with `record_invalid` mapped to 422",
        |_| {
            let (s_miss, b_miss) = missing_resp.as_ref().unwrap();
            assert_eq!(*s_miss, 404);
            assert_eq!(b_miss["skipReason"], "handler");

            let (s_up, b_up) = upstream_resp.as_ref().unwrap();
            assert_eq!(*s_up, 502);
            assert_eq!(b_up["code"], "response_unavailable", "{b_up:?}");

            let (s_bad, b_bad) = bad_schema_resp.as_ref().unwrap();
            assert_eq!(*s_bad, 422);
            assert_eq!(b_bad["code"], "record_invalid");
        },
    );

    run.check(
        "The same crawl runs from a plain script (and a Python notebook cell) with library logs delivered to the service logger and standard output empty",
        |_| {
            assert!(
                script_success,
                "plain script failed: stdout={script_stdout:?} stderr={script_stderr:?}"
            );
            assert_strict_stdout_empty(&script_stdout, &script_stderr);
            assert!(
                script_stderr.is_empty(),
                "expected empty stderr from plain script: {script_stderr:?}"
            );
            assert_eq!(script_lifecycle, "finished");
            assert_eq!(script_books, second_books);
            assert!(
                script_captured_logs.contains("goodfetch::"),
                "expected goodfetch:: tracing logs in plain script logger: {script_captured_logs}"
            );
            let captured_service_logs = String::from_utf8(service_log.written()).unwrap();
            assert!(
                captured_service_logs.contains("goodfetch::"),
                "expected goodfetch:: tracing logs in service logger: {captured_service_logs}"
            );
        },
    );

    drop(listener);
    let foxhound = Arc::try_unwrap(foxhound)
        .expect("all service handler clones of Foxhound dropped before teardown");
    runtime.block_on(foxhound.close()).unwrap();
    drop(daemon);
    run.finish()
        .expect("J-168's document is written")
        .assert_proved();
}
