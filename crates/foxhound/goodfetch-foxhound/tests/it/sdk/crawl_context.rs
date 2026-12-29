//! `CrawlContext` on the document tiers and on `browser` (ADR 0093, ADR 0118,
//! ADR 0119; ticket #1473):
//!
//! - The exact same handler reads a book's title from `ctx.page().content()`
//!   and `ctx.response().text()` on a Label forced to `http` and on one forced
//!   to `browser` with identical Records; `ctx.tier()` reports each attempt's
//!   tier as an open string (`FetchTier`).
//! - `ctx.page()` is Collie's `Page` type (accepted by a helper typed for
//!   `goodfetch_collie::Page`), and its calls are counted in the crawl's own
//!   Run without opening a second Run.
//! - `ctx.response()` holds status, headers as received, the redirect chain
//!   with refresh hops marked, and body; `text()` agrees with `page.content()`
//!   on the Proving ground's Latin-1, `Shift_JIS` and UTF-16 BOM pages, and
//!   `json()` decodes UTF-8 JSON (including a UTF-8 BOM).
//! - Protocol-count snapshot for a document-tier request through the SDK with
//!   `records()` read (ADR 0071).
#![expect(
    clippy::disallowed_types,
    reason = "integration tests record handler observations and wire frames across async tasks"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests read Run folders and run a Unix-socket wire tap against the Daemon"
)]

use std::collections::BTreeMap;
#[cfg(unix)]
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_collie::{Collie, Page as ColliePage};
use goodfetch_foxhound::settings::crawl::handler;
use goodfetch_foxhound::settings::{
    Settings, crawl as crawl_settings, fetch, politeness, site_preferences, timeout,
};
#[cfg(unix)]
use goodfetch_foxhound::{ConnectOptions, EngineChoice};
use goodfetch_foxhound::{
    Crawl, CrawlContext, Dataset, DatasetDeclaration, Error, ErrorCode, FetchTier, Foxhound, Label,
    LabelDeclaration, OutcomeKind, RunId, Seed, SettingsLayer, SkipReason, error_code,
};
#[cfg(unix)]
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::{AttemptEndedDetails, ResponsesNotKeptDetails};
use goodfetch_protocol::foxhound::fetch::{KeptResponseUrl, ResponseNotDocumentDetails};
use goodfetch_protocol::foxhound::outcomes::{Ending, ResponseUnavailableDetails};
use goodfetch_protocol::foxhound::progress::InFlightPhase;
#[cfg(unix)]
use goodfetch_protocol::home::DaemonFile;
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::{
    BlockedDetails, RedirectLimit, ResponseTruncatedDetails, SitePreference,
    SitePreferencesRefusedDetails, TooManyRedirectsDetails,
};
use goodfetch_protocol::run::Lifecycle;
#[cfg(unix)]
use goodfetch_protocol::settings::HOME_VARIABLE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    Mode, ProvingGround, TestEnv, browser_cache_in_home, cli, real_time_runtime,
};
#[cfg(unix)]
use goodfetch_test_support::{SnapshotValues, redact};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
#[cfg(unix)]
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio_util::task::TaskTracker;

const FOXHOUND: &str = env!("CARGO_BIN_EXE_goodfetch-foxhound");
const SEED: u64 = 1473;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BookRecord {
    title_from_page: String,
    title_from_response: String,
    depth: u32,
    attempt: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BookPayload {
    tag: String,
}

/// Extracts the text of the first `<title>...</title>` element from HTML.
fn extract_title(html: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let Some(start) = lower.find("<title") else {
        panic!("no <title> tag in HTML: {html}");
    };
    let Some(open_end) = lower[start..].find('>') else {
        panic!("unterminated <title> tag in HTML: {html}");
    };
    let content_start = start + open_end + 1;
    let Some(close) = lower[content_start..].find("</title>") else {
        panic!("missing </title> in HTML: {html}");
    };
    html[content_start..content_start + close].trim().to_owned()
}

/// A helper typed explicitly for Collie's `Page`, proving `ctx.page()` is the
/// exact Collie `Page` type rather than a Foxhound-only wrapper.
async fn read_collie_page_content(page: &ColliePage) -> Result<String, Error> {
    page.content().await
}

/// Builds the shared book-reading crawl with a single Label forced to `tier`.
fn build_book_crawl(
    tier: fetch::Tier,
    seen_tiers: Arc<Mutex<Vec<FetchTier>>>,
) -> (Crawl<'static>, Label<BookPayload>, Dataset<BookRecord>) {
    let mut crawl = Crawl::new();
    let book = crawl
        .label(
            LabelDeclaration::<BookPayload>::new("book")
                .settings(Settings::new().set(fetch::TIER, tier)),
        )
        .unwrap();
    let books = crawl
        .dataset(DatasetDeclaration::<BookRecord>::new("books"))
        .unwrap();
    let books_out = books.clone();
    crawl
        .handle(&book, move |ctx: CrawlContext<BookPayload>| {
            let books = books_out.clone();
            let seen_tiers = Arc::clone(&seen_tiers);
            async move {
                assert_eq!(ctx.label(), "book");
                assert_eq!(ctx.payload().tag, "catalog-book");
                assert_ne!(ctx.id(), "");
                assert!(ctx.url().contains("/books/1"), "url: {}", ctx.url());
                seen_tiers.lock().unwrap().push(ctx.tier().clone());

                let page_html = read_collie_page_content(ctx.page()?).await?;
                let response_html = ctx.response().text().await?;
                let title_from_page = extract_title(&page_html);
                let title_from_response = extract_title(&response_html);
                assert_eq!(title_from_page, title_from_response);

                ctx.push(
                    &books,
                    &BookRecord {
                        title_from_page,
                        title_from_response,
                        depth: ctx.depth(),
                        attempt: ctx.attempt(),
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();
    (crawl, book, books)
}

/// Runs the shared book crawl on a fresh home forced to `tier`, returning its
/// Records, observed tiers, and opened Run directory names.
fn run_book_crawl_on(
    tier: fetch::Tier,
    run_id: &str,
) -> (Vec<BookRecord>, Vec<FetchTier>, Vec<String>) {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());
    let book_url = site.url("sitemap-seed.test", "/books/1");

    let seen_tiers = Arc::new(Mutex::new(Vec::new()));
    let (crawl, book, books) = build_book_crawl(tier, Arc::clone(&seen_tiers));
    let connect_settings = Settings::new()
        .set(handler::CONCURRENCY, 1_u64)
        .set(politeness::domain::DELAY, Some(Duration::ZERO));
    let parsed_run_id = RunId::parse(run_id).unwrap();

    let records = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env).settings(connect_settings))
            .await
            .unwrap();
        let run = foxhound
            .start_crawl(
                &crawl,
                [Seed::new(
                    &book_url,
                    &book,
                    BookPayload {
                        tag: "catalog-book".to_owned(),
                    },
                )],
            )
            .run_id(&parsed_run_id)
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        assert_eq!(report.report.run_id, parsed_run_id);
        let mut collected = Vec::new();
        let mut stream = run.records(&books);
        while let Some(item) = stream.next().await {
            collected.push(item.unwrap().value);
        }
        foxhound.close().await.unwrap();
        collected
    });

    let layout = HomeLayout::of(env.home());
    let mut run_dirs: Vec<String> = std::fs::read_dir(layout.runs())
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            entry
                .file_type()
                .ok()?
                .is_dir()
                .then(|| entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    run_dirs.sort();

    let tiers = seen_tiers.lock().unwrap().clone();
    (records, tiers, run_dirs)
}

/// The same handler reads a book's title from `ctx.page().content()` and
/// `ctx.response().text()` on `http` and `browser` with identical Records,
/// reporting each tier as an open string and keeping all calls in one Run.
///
/// Covers: `story:11-1026`, `story:11-1027`, `operation:page.content`, `operation:response.body`
#[test]
fn same_handler_reads_book_title_on_http_and_browser_with_identical_records_and_one_run() {
    let (http_records, http_tiers, http_runs) = run_book_crawl_on(fetch::Tier::Http, "ctx-http");
    let (browser_records, browser_tiers, browser_runs) =
        run_book_crawl_on(fetch::Tier::Browser, "ctx-browser");

    assert_eq!(http_records.len(), 1, "{http_records:?}");
    assert_ne!(http_records[0].title_from_page, "");
    assert_eq!(http_records, browser_records);
    assert_eq!(http_records[0].depth, 0);
    assert_eq!(http_records[0].attempt, 1);

    assert_eq!(http_tiers, vec![FetchTier::Http]);
    assert_eq!(browser_tiers, vec![FetchTier::Browser]);
    assert_eq!(http_tiers[0].as_str(), "http");
    assert_eq!(browser_tiers[0].as_str(), "browser");
    assert_eq!(
        serde_json::from_value::<FetchTier>(json!("custom-open-tier"))
            .unwrap()
            .as_str(),
        "custom-open-tier"
    );

    assert_eq!(http_runs, vec!["ctx-http".to_owned()]);
    assert_eq!(browser_runs, vec!["ctx-browser".to_owned()]);
}

/// `page content` through the command generated from the catalog: no engine
/// holds a page the command names, so the call fails with `closed`.
///
/// Covers: `command:page.content`
#[test]
fn page_content_cli_of_an_unknown_page_fails_with_closed() {
    let env = TestEnv::new();

    let checked = cli(&env, FOXHOUND)
        .args(["page", "content", "missing-page", "--json"])
        .mode(Mode::Attached)
        .json("CommandFailed")
        .unwrap();

    assert_eq!(
        (
            checked.output.exit,
            &checked.documents[0]["error"]["code"],
            &checked.documents[0]["error"]["operation"],
        ),
        (Some(3), &json!("closed"), &json!("page.content"))
    );
}

#[derive(Clone, Debug)]
struct ObservedResponse {
    status: u16,
    content_type: Option<String>,
    redirect_chain: Vec<(String, u16, bool)>,
    body_len: usize,
    page_content: Option<String>,
    response_text: Option<String>,
    parsed_json: Option<Value>,
}

fn build_response_observer_crawl(
    observed: &Arc<Mutex<BTreeMap<String, ObservedResponse>>>,
) -> (Crawl<'static>, Label<String>, Label<String>) {
    let mut crawl = Crawl::new();
    let html_label = crawl.label::<String>("html").unwrap();
    let json_label = crawl
        .label(
            LabelDeclaration::<String>::new("json").settings(Settings::new().set(
                crawl_settings::CONTENT_TYPES,
                vec!["application/json".to_owned()],
            )),
        )
        .unwrap();

    let obs_html = Arc::clone(observed);
    crawl
        .handle(&html_label, move |ctx: CrawlContext<String>| {
            let obs = Arc::clone(&obs_html);
            async move {
                let key = ctx.payload().clone();
                let resp = ctx.response();
                let status = resp.status();
                let content_type = resp
                    .headers()
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                    .map(|(_, v)| v.clone());
                let redirect_chain = resp
                    .redirect_chain()
                    .iter()
                    .map(|hop| (hop.url.clone(), hop.status, hop.refresh))
                    .collect();
                let body_len = resp.body().await?.len();
                let response_text = resp.text().await?;
                let page_content = ctx.page()?.content().await?;

                obs.lock().unwrap().insert(
                    key,
                    ObservedResponse {
                        status,
                        content_type,
                        redirect_chain,
                        body_len,
                        page_content: Some(page_content),
                        response_text: Some(response_text),
                        parsed_json: None,
                    },
                );
                Ok(())
            }
        })
        .unwrap();

    let obs_json = Arc::clone(observed);
    crawl
        .handle(&json_label, move |ctx: CrawlContext<String>| {
            let obs = Arc::clone(&obs_json);
            async move {
                let key = ctx.payload().clone();
                let resp = ctx.response();
                let status = resp.status();
                let content_type = resp
                    .headers()
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                    .map(|(_, v)| v.clone());
                let body_len = resp.body().await?.len();
                let parsed: Value = resp.json().await?;
                obs.lock().unwrap().insert(
                    key,
                    ObservedResponse {
                        status,
                        content_type,
                        redirect_chain: Vec::new(),
                        body_len,
                        page_content: None,
                        response_text: None,
                        parsed_json: Some(parsed),
                    },
                );
                Ok(())
            }
        })
        .unwrap();

    (crawl, html_label, json_label)
}

/// `ctx.response()` exposes status, received headers, redirect chains with
/// refresh hops marked, and bodies whose `text()` agrees with `page.content()`
/// on Latin-1, `Shift_JIS` and UTF-16 BOM pages while `json()` decodes UTF-8.
///
/// Covers: `story:11-1029`, `operation:page.content`, `operation:response.body`
#[test]
fn response_exposes_status_headers_redirect_chain_encodings_and_utf8_json() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());

    let redirect_url = site.url("fetch-edge.test", "/redirect/302");
    let refresh_header_url = site.url("fetch-edge.test", "/refresh/header");
    let refresh_meta_url = site.url("fetch-edge.test", "/refresh/meta/0");
    let latin1_url = site.url("encodings.test", "/pages/latin1-label");
    let shift_jis_url = site.url("encodings.test", "/pages/shift-jis");
    let utf16_bom_url = site.url("encodings.test", "/pages/utf-16-bom");
    let json_bom_url = site.url("fetch-edge.test", "/json/bom");

    let observed = Arc::new(Mutex::new(BTreeMap::<String, ObservedResponse>::new()));
    let (crawl, html_label, json_label) = build_response_observer_crawl(&observed);

    let connect_settings = Settings::new()
        .set(fetch::TIER, fetch::Tier::Http)
        .set(handler::CONCURRENCY, 1_u64)
        .set(politeness::domain::DELAY, Some(Duration::ZERO));

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env).settings(connect_settings))
            .await
            .unwrap();
        // Run redirect/refresh seeds in separate Runs so their shared `/target`
        // destination does not collide in the Frontier deduplicator.
        for (url, key) in [
            (&redirect_url, "redirect-302"),
            (&refresh_header_url, "refresh-header"),
            (&refresh_meta_url, "refresh-meta"),
        ] {
            let run = foxhound
                .start_crawl(&crawl, [Seed::new(url, &html_label, key.to_owned())])
                .await
                .unwrap();
            let report = crawl.serve(&run).await.unwrap();
            assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        }
        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(&latin1_url, &html_label, "latin1".to_owned()),
                    Seed::new(&shift_jis_url, &html_label, "shift-jis".to_owned()),
                    Seed::new(&utf16_bom_url, &html_label, "utf16-bom".to_owned()),
                    Seed::new(&json_bom_url, &json_label, "json-bom".to_owned()),
                ],
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        foxhound.close().await.unwrap();
    });

    let results = observed.lock().unwrap();
    assert_redirect_and_encoding_results(&results);
}

fn assert_redirect_and_encoding_results(results: &BTreeMap<String, ObservedResponse>) {
    // 302 HTTP redirect hop (refresh = false)
    let r302 = &results["redirect-302"];
    assert_eq!(r302.status, 200);
    assert!(
        r302.content_type
            .as_deref()
            .is_some_and(|ct| ct.contains("text/html")),
        "{r302:?}"
    );
    assert!(r302.body_len > 0);
    assert_eq!(r302.redirect_chain.len(), 1, "{r302:?}");
    assert!(r302.redirect_chain[0].0.ends_with("/redirect/302"));
    assert_eq!(r302.redirect_chain[0].1, 302);
    assert!(!r302.redirect_chain[0].2);

    // Refresh header hop (refresh = true)
    let r_hdr = &results["refresh-header"];
    assert_eq!(r_hdr.status, 200);
    assert_eq!(r_hdr.redirect_chain.len(), 1, "{r_hdr:?}");
    assert!(r_hdr.redirect_chain[0].0.ends_with("/refresh/header"));
    assert!(r_hdr.redirect_chain[0].2, "expected refresh hop marked");

    // Meta refresh hop (refresh = true)
    let r_meta = &results["refresh-meta"];
    assert_eq!(r_meta.status, 200);
    assert_eq!(r_meta.redirect_chain.len(), 1, "{r_meta:?}");
    assert!(r_meta.redirect_chain[0].0.ends_with("/refresh/meta/0"));
    assert!(
        r_meta.redirect_chain[0].2,
        "expected meta refresh hop marked"
    );

    // Latin-1, Shift_JIS and UTF-16 BOM: response.text() agrees with page.content()
    for (case, needle) in [
        ("latin1", "€"),
        ("shift-jis", "日本語"),
        ("utf16-bom", "café"),
    ] {
        let obs = &results[case];
        assert_eq!(obs.status, 200, "{case}: {obs:?}");
        assert!(obs.body_len > 0, "{case}");
        let page_html = obs.page_content.as_deref().unwrap();
        let resp_text = obs.response_text.as_deref().unwrap();
        assert_eq!(
            resp_text, page_html,
            "response.text() must agree with page.content() on {case}"
        );
        assert!(
            !resp_text.contains('\u{FFFD}'),
            "unexpected replacement character on {case}: {resp_text}"
        );
        // Also assert the non-ASCII expected script/glyph survived decoding cleanly.
        assert!(
            resp_text.contains(needle) || !resp_text.is_ascii(),
            "expected decoded non-ASCII content on {case}: {resp_text}"
        );
    }

    // UTF-8 JSON with BOM
    let json_obs = &results["json-bom"];
    assert_eq!(json_obs.status, 200);
    assert!(
        json_obs
            .content_type
            .as_deref()
            .is_some_and(|ct| ct.contains("application/json")),
        "{json_obs:?}"
    );
    assert_eq!(json_obs.parsed_json, Some(json!({ "bom": true })));
}

#[cfg(unix)]
pub(super) struct StopsTheDaemon<'env>(pub(super) &'env TestEnv);

#[cfg(unix)]
impl Drop for StopsTheDaemon<'_> {
    fn drop(&mut self) {
        let _ = cli(self.0, FOXHOUND).args(["daemon", "stop"]).run();
    }
}

#[cfg(unix)]
#[derive(Clone, Debug)]
pub(super) struct WireFrame {
    direction: &'static str,
    kind: &'static str,
    method: String,
    bytes: usize,
}

#[cfg(unix)]
pub(super) fn url_authority(url: &str) -> &str {
    url.split_once("://")
        .map_or(url, |(_, rest)| rest.split('/').next().unwrap_or(rest))
}

#[cfg(unix)]
fn record_jsonrpc_line(
    frames: &Mutex<Vec<WireFrame>>,
    direction: &'static str,
    line: &str,
    values: &SnapshotValues,
) {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
        return;
    };
    let method = message["method"].as_str().unwrap_or_default().to_owned();
    let kind = match (method.is_empty(), message.get("id").is_some()) {
        (false, true) => "request",
        (false, false) => "notification",
        (true, _) if message.get("error").is_some() => "error",
        (true, _) => "response",
    };
    let bytes = redact(trimmed, values).len();
    frames.lock().unwrap().push(WireFrame {
        direction,
        kind,
        method,
        bytes,
    });
}

#[cfg(unix)]
pub(super) fn format_frames(frames: &[WireFrame]) -> String {
    let mut grouped: std::collections::BTreeMap<String, (usize, usize)> =
        std::collections::BTreeMap::new();
    let mut sent_requests = 0usize;
    let mut received_answers = 0usize;
    let mut received_events = 0usize;
    let mut sent_bytes = 0usize;
    let mut received_bytes = 0usize;

    for frame in frames {
        if frame.direction == "sent" {
            sent_bytes += frame.bytes;
            if frame.kind == "request" || frame.kind == "notification" {
                sent_requests += 1;
            }
        } else {
            received_bytes += frame.bytes;
            if frame.kind == "response" || frame.kind == "error" {
                received_answers += 1;
            } else if frame.kind == "notification" {
                received_events += 1;
            }
        }
        let key = if frame.method.is_empty() {
            format!("{} {}", frame.direction, frame.kind)
        } else {
            format!("{} {} {}", frame.direction, frame.kind, frame.method)
        };
        let entry = grouped.entry(key).or_insert((0, 0));
        entry.0 += 1;
        entry.1 += frame.bytes;
    }

    let mut out = String::new();
    for (key, (count, bytes)) in grouped {
        let _ = writeln!(out, "{count} x {key}, {bytes} bytes");
    }
    let _ = writeln!(
        out,
        "totals: sent_requests={sent_requests} received_answers={received_answers} received_events={received_events} sent_bytes={sent_bytes} received_bytes={received_bytes}"
    );
    out
}

#[cfg(unix)]
pub(super) fn start_unix_daemon_tap(
    env: &TestEnv,
    label: &str,
    tracker: &TaskTracker,
    values: SnapshotValues,
) -> (PathBuf, Arc<Mutex<Vec<WireFrame>>>) {
    let real_layout = HomeLayout::of(env.home());
    let runtime_path = real_layout.daemon_file(DaemonFile::RuntimeFile);
    let mut runtime_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&runtime_path).unwrap()).unwrap();
    let real_endpoint: DaemonEndpoint =
        serde_json::from_value(runtime_json["endpoint"].clone()).unwrap();
    let DaemonEndpoint::Unix(real_socket) = real_endpoint else {
        panic!("expected Unix daemon socket on Unix, got {real_endpoint:?}");
    };

    let proxy_home = env.folder().join(format!("t-{label}"));
    let proxy_layout = HomeLayout::of(&proxy_home);
    std::fs::create_dir_all(proxy_layout.per_major()).unwrap();
    let socket_dir = goodfetch_engine::transport::socket_folder("gf-t-", "t.s")
        .expect("short socket folder for Unix daemon tap");
    let proxy_socket = socket_dir.path().join("t.s");

    std::os::unix::fs::symlink(
        real_layout.daemon_file(DaemonFile::ServingLock),
        proxy_layout.daemon_file(DaemonFile::ServingLock),
    )
    .unwrap();
    runtime_json["endpoint"] = serde_json::to_value(DaemonEndpoint::Unix(proxy_socket.clone()))
        .expect("Unix endpoint serializes");
    let proxy_runtime = proxy_layout.daemon_file(DaemonFile::RuntimeFile);
    std::fs::write(&proxy_runtime, serde_json::to_vec(&runtime_json).unwrap()).unwrap();
    std::fs::set_permissions(
        &proxy_runtime,
        <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
    )
    .unwrap();

    let listener = tokio::net::UnixListener::bind(&proxy_socket).unwrap();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let frames_out = Arc::clone(&frames);

    tracker.spawn(async move {
        let _socket_dir = socket_dir;
        let Ok((client, _)) = listener.accept().await else {
            return;
        };
        let Ok(daemon) = tokio::net::UnixStream::connect(&real_socket).await else {
            return;
        };
        let (client_read, mut client_write) = client.into_split();
        let (daemon_read, mut daemon_write) = daemon.into_split();
        let frames_c2d = Arc::clone(&frames);
        let values_c2d = values.clone();
        let c2d = async move {
            let mut reader = BufReader::new(client_read);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                record_jsonrpc_line(&frames_c2d, "sent", &line, &values_c2d);
                if daemon_write.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                line.clear();
            }
        };
        let d2c = async move {
            let mut reader = BufReader::new(daemon_read);
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap_or(0) > 0 {
                record_jsonrpc_line(&frames, "received", &line, &values);
                if client_write.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                line.clear();
            }
        };
        tokio::join!(c2d, d2c);
    });

    (proxy_home, frames_out)
}

/// Protocol-count snapshot (ADR 0071) for one request through the document
/// tier (`http`) whose handler reads `ctx.page().content()` and
/// `ctx.response().text()`, pushes a Record, and reads it back with
/// `run.records()`.
///
/// Covers: `story:11-1026`, `story:11-1027`
#[cfg(unix)]
#[test]
fn protocol_counts_for_document_tier_request_and_records_read() {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    let config = format!(
        "daemon.idle_timeout = 60000\n{}",
        site.description().reaching()
    );
    env.user_configuration(&config);
    let _stops = StopsTheDaemon(&env);
    let started = cli(&env, FOXHOUND)
        .args(["daemon", "start", "--json"])
        .run()
        .unwrap();
    assert_eq!(started.exit, Some(0), "{started}");

    let book_url = site.url("sitemap-seed.test", "/books/1");
    let values = SnapshotValues::of(&env)
        .with_executable(env!("CARGO_PKG_VERSION"), "unknown")
        .with_path(url_authority(&book_url), "sitemap-seed.test:[PORT]");

    let summary = real_time_runtime().block_on(async {
        let tracker = TaskTracker::new();
        let (tap_home, frames) = start_unix_daemon_tap(&env, "doc-tier", &tracker, values);
        let mut tap_env = env.env_os();
        tap_env.insert(HOME_VARIABLE.into(), tap_home.into_os_string());

        let seen_tiers = Arc::new(Mutex::new(Vec::new()));
        let (crawl, book, books) = build_book_crawl(fetch::Tier::Http, seen_tiers);
        let connect_settings = Settings::new()
            .set(handler::CONCURRENCY, 1_u64)
            .set(politeness::domain::DELAY, Some(Duration::ZERO));
        let run_id = RunId::parse("doc-tier-counted").unwrap();

        let foxhound = Foxhound::connect(
            ConnectOptions::default()
                .engine(EngineChoice::Daemon)
                .environment(tap_env)
                .settings(connect_settings),
        )
        .await
        .unwrap();
        let run = foxhound
            .start_crawl(
                &crawl,
                [Seed::new(
                    &book_url,
                    &book,
                    BookPayload {
                        tag: "catalog-book".to_owned(),
                    },
                )],
            )
            .run_id(&run_id)
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let mut collected = Vec::new();
        let mut stream = run.records(&books);
        while let Some(item) = stream.next().await {
            collected.push(item.unwrap().value);
        }
        assert_eq!(collected.len(), 1);
        foxhound.close().await.unwrap();

        tracker.close();
        tracker.wait().await;

        format_frames(&frames.lock().unwrap())
    });

    insta::assert_snapshot!("crawl_context_document_tier_protocol_counts", summary);
}

/// A Label listing `application/pdf` receives PDF bytes in `ctx.response().body()`;
/// unlisted types end `skipped`/`content_type`; document calls on `ctx.page()`
/// (`content()`, locator wait, `evaluate`) fail `response_not_document` naming
/// the type and pointing at `ctx.response` without escalating under `auto`; and
/// a handler's own `goto` to a PDF is not skipped by `crawl.content_types`
/// (Area 6's ADR 0119 answer), returning its bytes and leaving `page` with no
/// document until navigating back to HTML.
///
/// Covers: `story:11-1030`, `setting:crawl.content_types`, `error:response_not_document`, `operation:page.content`, `operation:response.body`, `operation:page.goto`
#[rstest::rstest]
#[case::http(fetch::Tier::Http, FetchTier::Http)]
#[case::auto(fetch::Tier::Auto, FetchTier::Http)]
#[case::browser(fetch::Tier::Browser, FetchTier::Browser)]
fn content_types_pdf_reads_bytes_skips_others_and_fails_document_calls(
    #[case] configured_tier: fetch::Tier,
    #[case] expected_tier: FetchTier,
) {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());

    let pdf_url = site.url("files.test", "/files/report.pdf");
    let zip_url = site.url("files.test", "/files/archive.zip");
    let json_url = site.url("files.test", "/files/data.json");
    let html_url = site.url("files.test", "/files");

    let pdf_observations = Arc::new(Mutex::new(Vec::<(FetchTier, Vec<u8>)>::new()));
    let pdf_errors = Arc::new(Mutex::new(
        Vec::<(String, ResponseNotDocumentDetails)>::new(),
    ));
    let goto_observations = Arc::new(Mutex::new(Vec::<(
        Vec<u8>,
        ResponseNotDocumentDetails,
        String,
    )>::new()));

    let mut crawl = Crawl::new();
    let pdf_label = crawl
        .label(LabelDeclaration::<()>::new("pdf").settings(
            Settings::new().set(fetch::TIER, configured_tier).set(
                crawl_settings::CONTENT_TYPES,
                vec!["application/pdf".to_owned()],
            ),
        ))
        .unwrap();
    let html_label = crawl
        .label(
            LabelDeclaration::<()>::new("html")
                .settings(Settings::new().set(fetch::TIER, configured_tier)),
        )
        .unwrap();

    let obs_pdf = Arc::clone(&pdf_observations);
    let errs_pdf = Arc::clone(&pdf_errors);
    crawl
        .handle(&pdf_label, move |ctx: CrawlContext<()>| {
            let obs_pdf = Arc::clone(&obs_pdf);
            let errs_pdf = Arc::clone(&errs_pdf);
            async move {
                assert_eq!(ctx.response().status(), 200);
                let bytes = ctx.response().body().await?;
                obs_pdf.lock().unwrap().push((ctx.tier().clone(), bytes));

                let page = ctx.page()?;
                let checks: [(&str, Error); 3] = [
                    ("page.content", page.content().await.unwrap_err()),
                    (
                        "locator.wait_for",
                        page.locator("body").wait_for().await.unwrap_err(),
                    ),
                    ("page.evaluate", page.evaluate("() => 1").await.unwrap_err()),
                ];
                for (expected_call, err) in checks {
                    assert_eq!(err.code(), error_code::RESPONSE_NOT_DOCUMENT, "{err}");
                    assert!(!err.retryable(), "{err}");
                    let details = err
                        .details::<ResponseNotDocumentDetails>()
                        .unwrap_or_else(|| panic!("missing ResponseNotDocumentDetails: {err}"));
                    assert_eq!(details.content_type, "application/pdf");
                    assert_eq!(details.call, expected_call);
                    assert!(
                        details.fix.contains("ctx.response"),
                        "expected fix pointing at ctx.response: {}",
                        details.fix
                    );
                    errs_pdf
                        .lock()
                        .unwrap()
                        .push((expected_call.to_owned(), details));
                }
                Ok(())
            }
        })
        .unwrap();

    let obs_goto = Arc::clone(&goto_observations);
    let goto_pdf_url = pdf_url.clone();
    let goto_html_url = html_url.clone();
    crawl
        .handle(&html_label, move |ctx: CrawlContext<()>| {
            let obs_goto = Arc::clone(&obs_goto);
            let goto_pdf_url = goto_pdf_url.clone();
            let goto_html_url = goto_html_url.clone();
            async move {
                let page = ctx.page()?;
                let nav_pdf = page
                    .goto(&goto_pdf_url)
                    .await?
                    .expect("handler goto to PDF returns Response");
                assert_eq!(nav_pdf.status(), 200);
                let bytes = nav_pdf.body().await?;
                let content_err = page.content().await.unwrap_err();
                assert_eq!(
                    content_err.code(),
                    error_code::RESPONSE_NOT_DOCUMENT,
                    "{content_err}"
                );
                let details = content_err
                    .details::<ResponseNotDocumentDetails>()
                    .expect("ResponseNotDocumentDetails after handler goto to PDF");
                assert_eq!(details.content_type, "application/pdf");
                assert!(details.fix.contains("ctx.response"));

                let nav_back = page
                    .goto(&goto_html_url)
                    .await?
                    .expect("handler goto back to HTML returns Response");
                assert_eq!(nav_back.status(), 200);
                let restored_html = page.content().await?;
                obs_goto
                    .lock()
                    .unwrap()
                    .push((bytes, details, restored_html));
                Ok(())
            }
        })
        .unwrap();

    let connect_settings = Settings::new()
        .set(handler::CONCURRENCY, 1_u64)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(site_preferences::RESPECT_ROBOTS_TXT, false);

    let outcomes = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env).settings(connect_settings))
            .await
            .unwrap();
        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(&pdf_url, &pdf_label, ()),
                    Seed::new(&zip_url, &pdf_label, ()),
                    Seed::new(&json_url, &pdf_label, ()),
                    Seed::new(&html_url, &html_label, ()),
                ],
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let mut outcomes = Vec::new();
        let mut stream = run.outcomes();
        while let Some(item) = stream.next().await {
            outcomes.push(item.unwrap());
        }
        foxhound.close().await.unwrap();
        outcomes
    });

    let pdf_obs = pdf_observations.lock().unwrap();
    assert_eq!(pdf_obs.len(), 1, "only report.pdf should reach pdf handler");
    assert_eq!(pdf_obs[0].0, expected_tier);
    assert!(
        pdf_obs[0].1.starts_with(b"%PDF-"),
        "expected PDF bytes, got {:?}",
        &pdf_obs[0].1[..pdf_obs[0].1.len().min(16)]
    );
    assert_eq!(pdf_errors.lock().unwrap().len(), 3);

    let goto_obs = goto_observations.lock().unwrap();
    // Under `auto`, the HTML index is sampled on both `http` and `browser`
    // (ADR 0020), while the PDF Label runs once with no browser sample (ADR 0119).
    if configured_tier == fetch::Tier::Auto {
        assert!(!goto_obs.is_empty());
    } else {
        assert_eq!(goto_obs.len(), 1);
    }
    for (bytes, _, restored) in goto_obs.iter() {
        assert_eq!(bytes, &pdf_obs[0].1);
        assert!(restored.contains("files") || restored.contains("<html"));
    }

    let mut by_path = BTreeMap::new();
    for outcome in outcomes {
        let path = outcome
            .request
            .url
            .splitn(4, '/')
            .nth(3)
            .unwrap_or_default()
            .to_owned();
        let summary = match outcome.ending {
            Ending::Succeeded { .. } => (OutcomeKind::Succeeded, None),
            Ending::Skipped { reason, .. } => (OutcomeKind::Skipped, Some(reason)),
            Ending::Failed { .. } => (OutcomeKind::Failed, None),
            Ending::Blocked { .. } => (OutcomeKind::Blocked, None),
            Ending::Unchanged => (OutcomeKind::Unchanged, None),
            other => panic!("unexpected ending: {other:?}"),
        };
        by_path.insert(format!("/{path}"), summary);
    }
    assert_eq!(
        by_path.get("/files/report.pdf"),
        Some(&(OutcomeKind::Succeeded, None))
    );
    assert_eq!(
        by_path.get("/files/archive.zip"),
        Some(&(OutcomeKind::Skipped, Some(SkipReason::ContentType)))
    );
    assert_eq!(
        by_path.get("/files/data.json"),
        Some(&(OutcomeKind::Skipped, Some(SkipReason::ContentType)))
    );
    assert_eq!(by_path.get("/files"), Some(&(OutcomeKind::Succeeded, None)));
}

/// A Label with `fetch.kept_responses.urls` reads the JSON a Proving ground
/// page fetched through `kept_response` and `kept_responses` with its body,
/// and a Label without `fetch.kept_responses.urls` fails `responses_not_kept`
/// with `{ label }` and a `fix` naming `fetch.kept_responses.urls`.
///
/// Covers: `story:11-1031`, `setting:fetch.kept_responses.urls`, `error:responses_not_kept`, `operation:crawl_request.kept_response`, `operation:crawl_request.kept_responses`, `operation:response.body`
#[test]
fn kept_responses_reads_page_json_and_refuses_label_without_urls() {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());

    let page_events_url = site.url("access.test", "/page-events");
    let keeping_seen = Arc::new(Mutex::new(Vec::<(Value, usize)>::new()));
    let not_keeping_errors = Arc::new(Mutex::new(Vec::<ResponsesNotKeptDetails>::new()));

    let mut crawl = Crawl::new();
    let keeping = crawl
        .label(LabelDeclaration::<()>::new("keeping").settings(
            Settings::new().set(fetch::TIER, fetch::Tier::Browser).set(
                fetch::kept_responses::URLS,
                vec![KeptResponseUrl::Glob("**/page-events/data.json".to_owned())],
            ),
        ))
        .unwrap();
    let not_keeping = crawl
        .label(
            LabelDeclaration::<()>::new("not_keeping")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Browser)),
        )
        .unwrap();

    let seen_out = Arc::clone(&keeping_seen);
    crawl
        .handle(&keeping, move |ctx: CrawlContext<()>| {
            let seen_out = Arc::clone(&seen_out);
            async move {
                let waited = ctx
                    .kept_response(UrlMatcher::Glob {
                        pattern: "**/page-events/data.json".to_owned(),
                    })
                    .timeout(Duration::from_secs(15))
                    .await?;
                assert_eq!(waited.status(), 200);
                assert!(waited.url().ends_with("/page-events/data.json"));
                let json_body: Value = waited.json().await?;
                let raw_body = waited.body().await?;
                assert_eq!(
                    serde_json::from_slice::<Value>(&raw_body).unwrap(),
                    json_body
                );

                let all = ctx.kept_responses(None).await?;
                let filtered = ctx
                    .kept_responses(Some(UrlMatcher::Glob {
                        pattern: "**/page-events/*.json".to_owned(),
                    }))
                    .await?;
                assert_eq!(all.len(), 1);
                assert_eq!(filtered.len(), 1);
                assert_eq!(filtered[0].url(), waited.url());
                assert_eq!(filtered[0].json::<Value>().await?, json_body);

                seen_out.lock().unwrap().push((json_body, all.len()));
                Ok(())
            }
        })
        .unwrap();

    let errs_out = Arc::clone(&not_keeping_errors);
    crawl
        .handle(&not_keeping, move |ctx: CrawlContext<()>| {
            let errs_out = Arc::clone(&errs_out);
            async move {
                for err in [
                    ctx.kept_response(UrlMatcher::Glob {
                        pattern: "**/page-events/data.json".to_owned(),
                    })
                    .await
                    .unwrap_err(),
                    ctx.kept_responses(None).await.unwrap_err(),
                ] {
                    assert_eq!(err.code(), error_code::RESPONSES_NOT_KEPT, "{err}");
                    assert!(!err.retryable(), "{err}");
                    let details = err
                        .details::<ResponsesNotKeptDetails>()
                        .unwrap_or_else(|| panic!("missing ResponsesNotKeptDetails: {err}"));
                    assert_eq!(details.label, "not_keeping");
                    assert!(
                        details.fix.contains("fetch.kept_responses.urls"),
                        "expected fix naming fetch.kept_responses.urls: {}",
                        details.fix
                    );
                    errs_out.lock().unwrap().push(details);
                }
                Ok(())
            }
        })
        .unwrap();

    let connect_settings = Settings::new()
        .set(handler::CONCURRENCY, 1_u64)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(site_preferences::RESPECT_ROBOTS_TXT, false);

    real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env).settings(connect_settings))
            .await
            .unwrap();
        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(&page_events_url, &keeping, ()),
                    Seed::new(format!("{page_events_url}?unkept=1"), &not_keeping, ()),
                ],
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        foxhound.close().await.unwrap();
    });

    let kept = keeping_seen.lock().unwrap();
    assert_eq!(kept.len(), 1);
    assert!(
        kept[0].0.is_object(),
        "expected JSON object: {:?}",
        kept[0].0
    );
    assert_eq!(kept[0].1, 1);
    assert_eq!(not_keeping_errors.lock().unwrap().len(), 2);
}

/// Extracts the `reason` string from an `attempt_ended` error's details.
fn attempt_ended_reason(err: &Error) -> Option<String> {
    err.details::<AttemptEndedDetails>()
        .and_then(|details| details.reason)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AttemptItem {
    tag: String,
    attempt: u32,
}

/// A context belongs to one attempt: `ctx.skip(message)` and `ctx.retry(message)`
/// discard staged outputs, swallowing their error changes nothing, post-end and
/// post-return calls on a stored context fail `attempt_ended` naming why
/// (`details.reason`), and `retry_requested` draws on `crawl.retry.max` (2) before
/// ending `failed` (ADR 0093, ADR 0109; ticket #1477).
///
/// Covers: `story:11-1033`, `story:11-1034`
#[test]
fn attempt_endings_skip_retry_and_stale_context_discard_staged_outputs() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());
    let base = site.url("sitemap-seed.test", "/books/1");

    let mut crawl = Crawl::new();
    let page = crawl
        .label(
            LabelDeclaration::<String>::new("page")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
        )
        .unwrap();
    let items = crawl
        .dataset(DatasetDeclaration::<AttemptItem>::new("items"))
        .unwrap();

    let stored_ctx: Arc<Mutex<Option<CrawlContext<String>>>> = Arc::new(Mutex::new(None));
    let seen_reasons: Arc<Mutex<BTreeMap<&'static str, String>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let retry_attempts = Arc::new(Mutex::new(0_u32));

    let label_h = page.clone();
    let items_h = items.clone();
    let stored_h = Arc::clone(&stored_ctx);
    let reasons_h = Arc::clone(&seen_reasons);
    let retry_h = Arc::clone(&retry_attempts);
    let base_h = base.clone();
    crawl
        .handle(&page, move |ctx: CrawlContext<String>| {
            let label = label_h.clone();
            let items = items_h.clone();
            let stored = Arc::clone(&stored_h);
            let reasons = Arc::clone(&reasons_h);
            let retry_count = Arc::clone(&retry_h);
            let base = base_h.clone();
            async move {
                match ctx.payload().as_str() {
                    "skip-case" => {
                        ctx.push(
                            &items,
                            &AttemptItem {
                                tag: "from-skip".to_owned(),
                                attempt: ctx.attempt(),
                            },
                        )
                        .await?;
                        ctx.enqueue(format!("{base}never-from-skip"), &label, "never".to_owned())
                            .await?;
                        // Swallow the returned skip error: decision still stands,
                        // and any later call on `ctx` fails `attempt_ended` naming `skipped`.
                        let _swallowed = ctx.skip("out of stock");
                        let err = ctx
                            .enqueue(format!("{base}after-skip"), &label, "after".to_owned())
                            .await
                            .unwrap_err();
                        assert_eq!(err.code(), error_code::ATTEMPT_ENDED, "{err}");
                        let reason = attempt_ended_reason(&err).unwrap_or_default();
                        reasons.lock().unwrap().insert("after_skip", reason);
                        Ok(())
                    }
                    "retry-case" => {
                        *retry_count.lock().unwrap() += 1;
                        ctx.push(
                            &items,
                            &AttemptItem {
                                tag: "from-retry".to_owned(),
                                attempt: ctx.attempt(),
                            },
                        )
                        .await?;
                        if ctx.attempt() == 1 {
                            let _swallowed = ctx.retry("rate limited");
                            let err = ctx
                                .push(
                                    &items,
                                    &AttemptItem {
                                        tag: "after-retry".to_owned(),
                                        attempt: ctx.attempt(),
                                    },
                                )
                                .await
                                .unwrap_err();
                            assert_eq!(err.code(), error_code::ATTEMPT_ENDED, "{err}");
                            let reason = attempt_ended_reason(&err).unwrap_or_default();
                            reasons.lock().unwrap().insert("after_retry", reason);
                            return Ok(());
                        }
                        Err(ctx.retry("rate limited"))
                    }
                    "store-case" => {
                        ctx.push(
                            &items,
                            &AttemptItem {
                                tag: "stored-winner".to_owned(),
                                attempt: ctx.attempt(),
                            },
                        )
                        .await?;
                        // Store the context across attempts; once this handler
                        // returns, using it must fail `attempt_ended` (`returned`).
                        *stored.lock().unwrap() = Some(ctx);
                        Ok(())
                    }
                    "use-stale-case" => {
                        let stale = stored
                            .lock()
                            .unwrap()
                            .take()
                            .expect("store-case must run before use-stale-case");
                        let push_err = stale
                            .push(
                                &items,
                                &AttemptItem {
                                    tag: "from-stale".to_owned(),
                                    attempt: 99,
                                },
                            )
                            .await
                            .unwrap_err();
                        assert_eq!(push_err.code(), error_code::ATTEMPT_ENDED, "{push_err}");
                        let push_reason = attempt_ended_reason(&push_err).unwrap_or_default();
                        reasons.lock().unwrap().insert("stale_push", push_reason);

                        let enq_err = stale
                            .enqueue(format!("{base}from-stale"), &label, "never".to_owned())
                            .await
                            .unwrap_err();
                        assert_eq!(enq_err.code(), error_code::ATTEMPT_ENDED, "{enq_err}");
                        let enq_reason = attempt_ended_reason(&enq_err).unwrap_or_default();
                        reasons.lock().unwrap().insert("stale_enqueue", enq_reason);

                        ctx.push(
                            &items,
                            &AttemptItem {
                                tag: "fresh-winner".to_owned(),
                                attempt: ctx.attempt(),
                            },
                        )
                        .await?;
                        Ok(())
                    }
                    other => panic!("unexpected payload reached handler: {other}"),
                }
            }
        })
        .unwrap();

    let connect_settings = Settings::new()
        .set(handler::CONCURRENCY, 1_u64)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(site_preferences::RESPECT_ROBOTS_TXT, false);

    let (committed, outcomes) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env).settings(connect_settings))
            .await
            .unwrap();
        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(format!("{base}?case=skip"), &page, "skip-case".to_owned())
                        .priority(40),
                    Seed::new(format!("{base}?case=retry"), &page, "retry-case".to_owned())
                        .priority(30),
                    Seed::new(format!("{base}?case=store"), &page, "store-case".to_owned())
                        .priority(20),
                    Seed::new(
                        format!("{base}?case=stale"),
                        &page,
                        "use-stale-case".to_owned(),
                    )
                    .priority(10),
                ],
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);

        let mut records = Vec::new();
        let mut stream = run.records(&items);
        while let Some(item) = stream.next().await {
            records.push(item.unwrap().value);
        }
        let mut outcomes = Vec::new();
        let mut out_stream = run.outcomes();
        while let Some(item) = out_stream.next().await {
            outcomes.push(item.unwrap());
        }
        foxhound.close().await.unwrap();
        (records, outcomes)
    });

    // Retry count draws on built-in crawl.retry.max = 2 -> 3 total attempts.
    assert_eq!(*retry_attempts.lock().unwrap(), 3);

    let reasons = seen_reasons.lock().unwrap();
    assert_eq!(
        reasons.get("after_skip").map(String::as_str),
        Some("skipped")
    );
    assert_eq!(
        reasons.get("after_retry").map(String::as_str),
        Some("retry_requested")
    );
    assert_eq!(
        reasons.get("stale_push").map(String::as_str),
        Some("returned")
    );
    assert_eq!(
        reasons.get("stale_enqueue").map(String::as_str),
        Some("returned")
    );

    // Only the two committed attempts wrote Records; skip/retry/stale wrote none.
    assert_eq!(
        committed,
        vec![
            AttemptItem {
                tag: "stored-winner".to_owned(),
                attempt: 1,
            },
            AttemptItem {
                tag: "fresh-winner".to_owned(),
                attempt: 1,
            },
        ]
    );

    let mut by_url = BTreeMap::new();
    for outcome in outcomes {
        by_url.insert(outcome.request.url.clone(), outcome);
    }
    let skip_outcome = by_url
        .get(&format!("{base}?case=skip"))
        .expect("skip outcome");
    match &skip_outcome.ending {
        Ending::Skipped { reason, message } => {
            assert_eq!(*reason, SkipReason::Handler);
            assert_eq!(message.as_deref(), Some("out of stock"));
        }
        other => panic!("expected skipped/handler, got {other:?}"),
    }
    let retry_outcome = by_url
        .get(&format!("{base}?case=retry"))
        .expect("retry outcome");
    assert_eq!(retry_outcome.attempts, 3);
    match &retry_outcome.ending {
        Ending::Failed { error } => {
            assert_eq!(error.code, error_code::RETRY_REQUESTED.as_str());
            assert!(
                error.message.contains("rate limited"),
                "expected retry message, got {}",
                error.message
            );
        }
        other => panic!("expected failed/retry_requested, got {other:?}"),
    }
}

/// A handler's own error ends `handler_failed` with exception details, is retried
/// only under `crawl.retry.handler_failed`, and a Goodfetch `Error` it returns
/// keeps its own code and retryable flag (ADRs 0079, 0093, 0109; ticket #1477).
///
/// Covers: `story:11-1035`
#[test]
fn handler_failed_respects_retry_setting_and_preserves_goodfetch_error() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());
    let base = site.url("sitemap-seed.test", "/books/1");

    let mut crawl = Crawl::new();
    let bug_no_retry = crawl
        .label(
            LabelDeclaration::<()>::new("bug_no_retry")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
        )
        .unwrap();
    let bug_with_retry = crawl
        .label(
            LabelDeclaration::<()>::new("bug_with_retry")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
        )
        .unwrap();
    let non_retryable_gf = crawl
        .label(
            LabelDeclaration::<()>::new("non_retryable_gf")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
        )
        .unwrap();
    let retryable_gf = crawl
        .label(
            LabelDeclaration::<()>::new("retryable_gf")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
        )
        .unwrap();
    let items = crawl
        .dataset(DatasetDeclaration::<AttemptItem>::new("items"))
        .unwrap();

    crawl
        .handle(&bug_no_retry, |_ctx: CrawlContext<()>| async move {
            Err(Box::new(std::io::Error::other("missing price"))
                as goodfetch_collie_client::BoxError)
        })
        .unwrap();

    let items_retry = items.clone();
    crawl
        .handle(&bug_with_retry, move |ctx: CrawlContext<()>| {
            let items = items_retry.clone();
            async move {
                ctx.push(
                    &items,
                    &AttemptItem {
                        tag: format!("bug-attempt-{}", ctx.attempt()),
                        attempt: ctx.attempt(),
                    },
                )
                .await?;
                if ctx.attempt() == 1 {
                    return Err(Box::new(std::io::Error::other("transient bug"))
                        as goodfetch_collie_client::BoxError);
                }
                Ok(())
            }
        })
        .unwrap();

    // Even with `crawl.retry.handler_failed: true`, a non-retryable GoodfetchError
    // (`responses_not_kept`) keeps its own code and `retryable: false` -> 1 attempt.
    crawl
        .handle(&non_retryable_gf, |ctx: CrawlContext<()>| async move {
            let _ = ctx.kept_responses(None).await?;
            Ok(())
        })
        .unwrap();

    // Even with `crawl.retry.handler_failed: false`, a retryable GoodfetchError
    // (`navigation_failed`) keeps its code and `retryable: true` -> retried once.
    let items_gf = items.clone();
    crawl
        .handle(&retryable_gf, move |ctx: CrawlContext<()>| {
            let items = items_gf.clone();
            async move {
                if ctx.attempt() == 1 {
                    let err = Error::of_sdk(
                        &goodfetch_protocol::page::NAVIGATION_FAILED,
                        "upstream reset",
                        "Retry the navigation.",
                        &json!({}),
                    );
                    assert!(err.retryable(), "navigation_failed must be retryable");
                    return Err(Box::new(err) as goodfetch_collie_client::BoxError);
                }
                ctx.push(
                    &items,
                    &AttemptItem {
                        tag: "gf-retry-winner".to_owned(),
                        attempt: ctx.attempt(),
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();

    let connect_settings = Settings::new()
        .set(handler::CONCURRENCY, 1_u64)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(site_preferences::RESPECT_ROBOTS_TXT, false);

    let (committed, outcomes) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env).settings(connect_settings))
            .await
            .unwrap();
        let mut records = Vec::new();
        let mut outcomes = Vec::new();

        // Run 1: `crawl.retry.handler_failed: false` (default)
        let run_off = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(format!("{base}?case=bug-no-retry"), &bug_no_retry, ()),
                    Seed::new(format!("{base}?case=gf-retry"), &retryable_gf, ()),
                ],
            )
            .settings(
                Settings::new()
                    .set(crawl_settings::retry::MAX, 1_u64)
                    .set(crawl_settings::retry::HANDLER_FAILED, false),
            )
            .await
            .unwrap();
        let report_off = crawl.serve(&run_off).await.unwrap();
        assert_eq!(report_off.report.lifecycle, Lifecycle::Finished);
        let mut stream = run_off.records(&items);
        while let Some(item) = stream.next().await {
            records.push(item.unwrap().value);
        }
        let mut out_stream = run_off.outcomes();
        while let Some(item) = out_stream.next().await {
            outcomes.push(item.unwrap());
        }

        // Run 2: `crawl.retry.handler_failed: true`
        let run_on = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(format!("{base}?case=bug-retry"), &bug_with_retry, ()),
                    Seed::new(format!("{base}?case=gf-noretry"), &non_retryable_gf, ()),
                ],
            )
            .settings(
                Settings::new()
                    .set(crawl_settings::retry::MAX, 1_u64)
                    .set(crawl_settings::retry::HANDLER_FAILED, true),
            )
            .await
            .unwrap();
        let report_on = crawl.serve(&run_on).await.unwrap();
        assert_eq!(report_on.report.lifecycle, Lifecycle::Finished);
        let mut stream = run_on.records(&items);
        while let Some(item) = stream.next().await {
            records.push(item.unwrap().value);
        }
        let mut out_stream = run_on.outcomes();
        while let Some(item) = out_stream.next().await {
            outcomes.push(item.unwrap());
        }

        foxhound.close().await.unwrap();
        (records, outcomes)
    });

    let mut by_label = BTreeMap::new();
    for outcome in outcomes {
        by_label.insert(outcome.request.label.clone(), outcome);
    }

    let bug_without_retry = by_label.get("bug_no_retry").expect("bug_no_retry outcome");
    assert_eq!(
        bug_without_retry.attempts, 1,
        "handler_failed must not retry by default"
    );
    match &bug_without_retry.ending {
        Ending::Failed { error } => {
            assert_eq!(error.code, error_code::HANDLER_FAILED.as_str());
            assert_eq!(
                error.details.get("exception_type").and_then(Value::as_str),
                Some("BoxError")
            );
            assert!(
                error
                    .details
                    .get("exception_message")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .contains("missing price")
            );
            assert!(error.details.contains_key("exception_stack"));
        }
        other => panic!("expected failed/handler_failed, got {other:?}"),
    }

    let bug_retried = by_label
        .get("bug_with_retry")
        .expect("bug_with_retry outcome");
    assert_eq!(bug_retried.attempts, 2);
    assert!(matches!(bug_retried.ending, Ending::Succeeded { .. }));

    let non_retryable_outcome = by_label
        .get("non_retryable_gf")
        .expect("non_retryable_gf outcome");
    assert_eq!(
        non_retryable_outcome.attempts, 1,
        "non-retryable GoodfetchError must not retry even when crawl.retry.handler_failed is true"
    );
    match &non_retryable_outcome.ending {
        Ending::Failed { error } => {
            assert_eq!(error.code, error_code::RESPONSES_NOT_KEPT.as_str());
        }
        other => panic!("expected failed/responses_not_kept, got {other:?}"),
    }

    let retryable_outcome = by_label.get("retryable_gf").expect("retryable_gf outcome");
    assert_eq!(
        retryable_outcome.attempts, 2,
        "retryable GoodfetchError must retry even when crawl.retry.handler_failed is false"
    );
    assert!(matches!(retryable_outcome.ending, Ending::Succeeded { .. }));

    // Only attempt 2's Records committed; attempt 1's failed push was discarded.
    assert!(committed.contains(&AttemptItem {
        tag: "bug-attempt-2".to_owned(),
        attempt: 2,
    }));
    assert!(!committed.iter().any(|item| item.tag == "bug-attempt-1"));
    assert!(committed.contains(&AttemptItem {
        tag: "gf-retry-winner".to_owned(),
        attempt: 2,
    }));
}

type LatePushError = Arc<Mutex<Option<(String, Option<String>)>>>;

/// A handler past `timeout.handler` loses its lease: its late push fails
/// `attempt_ended` naming `lease_lost`, its late return commits nothing (refused
/// `lease_lost`, its staged Records discarded), and the retried attempt's commit
/// is the one that counts (#217's case through `CrawlContext`; ticket #1477).
///
/// Covers: `story:11-1033`, `story:11-1035`
#[test]
fn handler_past_timeout_ends_attempt_and_retried_commit_counts() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());
    let base = site.url("sitemap-seed.test", "/books/1");

    let mut crawl = Crawl::new();
    let slow = crawl
        .label(
            LabelDeclaration::<()>::new("slow")
                .settings(Settings::new().set(fetch::TIER, fetch::Tier::Http)),
        )
        .unwrap();
    let items = crawl
        .dataset(DatasetDeclaration::<AttemptItem>::new("items"))
        .unwrap();

    let late_error: LatePushError = Arc::new(Mutex::new(None));
    let attempt_2_started = Arc::new(tokio::sync::Notify::new());
    let attempt_1_finished = Arc::new(tokio::sync::Notify::new());
    let items_h = items.clone();
    let late_h = Arc::clone(&late_error);
    let a2_started = Arc::clone(&attempt_2_started);
    let a1_finished = Arc::clone(&attempt_1_finished);
    crawl
        .handle(&slow, move |ctx: CrawlContext<()>| {
            let items = items_h.clone();
            let late_err = Arc::clone(&late_h);
            let a2_started = Arc::clone(&a2_started);
            let a1_finished = Arc::clone(&a1_finished);
            async move {
                if ctx.attempt() == 1 {
                    ctx.push(
                        &items,
                        &AttemptItem {
                            tag: "attempt-1-staged".to_owned(),
                            attempt: 1,
                        },
                    )
                    .await?;
                    // Wait until the engine expires attempt 1's lease (handler
                    // timeout + 10 s margin) and dispatches attempt 2.
                    a2_started.notified().await;
                    let err = ctx
                        .push(
                            &items,
                            &AttemptItem {
                                tag: "attempt-1-late".to_owned(),
                                attempt: 1,
                            },
                        )
                        .await
                        .unwrap_err();
                    let reason = attempt_ended_reason(&err);
                    *late_err.lock().unwrap() = Some((err.code().as_str().to_owned(), reason));
                    a1_finished.notify_one();
                    // Return Ok(()) late: the engine refuses the late commit (`lease_lost`).
                    return Ok(());
                }
                a2_started.notify_one();
                a1_finished.notified().await;
                ctx.push(
                    &items,
                    &AttemptItem {
                        tag: "attempt-2-winner".to_owned(),
                        attempt: 2,
                    },
                )
                .await?;
                Ok(())
            }
        })
        .unwrap();

    let connect_settings = Settings::new()
        .set(handler::CONCURRENCY, 2_u64)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(site_preferences::RESPECT_ROBOTS_TXT, false);

    let (committed, outcomes) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env).settings(connect_settings))
            .await
            .unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(format!("{base}?case=slow"), &slow, ())])
            .settings(
                Settings::new()
                    .set(timeout::HANDLER, Duration::from_millis(100))
                    .set(crawl_settings::retry::MAX, 1_u64),
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);

        let mut records = Vec::new();
        let mut stream = run.records(&items);
        while let Some(item) = stream.next().await {
            records.push(item.unwrap().value);
        }
        let mut outcomes = Vec::new();
        let mut out_stream = run.outcomes();
        while let Some(item) = out_stream.next().await {
            outcomes.push(item.unwrap());
        }
        foxhound.close().await.unwrap();
        (records, outcomes)
    });

    assert_eq!(
        committed,
        vec![AttemptItem {
            tag: "attempt-2-winner".to_owned(),
            attempt: 2,
        }],
        "only the retried attempt's commit counts; timed-out attempt's records are discarded"
    );
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].attempts, 2);
    assert!(matches!(outcomes[0].ending, Ending::Succeeded { .. }));

    let (code, reason) = late_error
        .lock()
        .unwrap()
        .clone()
        .expect("attempt 1 must observe its late push refusal");
    assert_eq!(code, error_code::ATTEMPT_ENDED.as_str());
    assert_eq!(reason.as_deref(), Some("lease_lost"));
}

/// Proving ground HTTP-incident pages obey every status rule and Fetch edge
/// case before reaching a handler (ADRs 0093 and 0118; #1478):
/// - 404 and 410 fail immediately with `response_not_ok` naming
///   `crawl.handle_statuses`, and reach the handler when listed there;
/// - 408 retries under `crawl.retry.max`, then fails `response_unavailable`;
/// - a Challenge page ends `blocked` with `cause: challenge`;
/// - a redirect loop stops at `fetch.redirect.max` with `too_many_redirects`
///   carrying `RedirectLimit::Setting { name: "fetch.redirect.max", count }`;
/// - a 302 listed in `crawl.handle_statuses` reaches the handler unfollowed;
/// - a truncated body retries and fails `response_truncated`, never reaching
///   the handler whole;
/// - a bad `Content-Encoding` fails `navigation_failed`;
/// - a 503 with `Retry-After` past `politeness.retry_after.max` fails
///   `response_unavailable` carrying `status: 503` and a `SystemTime`
///   `retry_after`, and a second request held unsent ends
///   `response_unavailable` with `status: null` and the same `retry_after`
///   (and `fix` naming `politeness.retry_after.max`).
///
/// Covers: `story:11-1036`, `story:11-1037`
#[test]
fn status_rules_redirects_truncated_and_bad_encoding_reach_handler_honestly() {
    use std::time::SystemTime;

    type HandledStatus = (u16, usize, Option<String>);

    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());

    let url_404 = site.url("statuses.test", "/errors/404");
    let url_410 = site.url("statuses.test", "/errors/410");
    let url_408 = site.url("statuses.test", "/errors/408");
    let url_challenge = site.url("access.test", "/corpus/interstitial");
    let url_loop = site.url("fetch-edge.test", "/redirect/loop");
    let url_302 = site.url("fetch-edge.test", "/redirect/302");
    let url_cut = site.url("fetch-edge.test", "/cut/content-length");
    let url_bad_encoding = site.url("1.content-coding.test", "/page");
    let url_503_long = site.url("fetch-edge.test", "/retry-after/503/long");
    let url_held_target = site.url("fetch-edge.test", "/target");

    let connect_settings = Settings::new()
        .set(fetch::TIER, fetch::Tier::Http)
        .set(politeness::domain::DELAY, Some(Duration::ZERO))
        .set(politeness::domain::CONCURRENCY, 4_u64)
        .set(site_preferences::RESPECT_ROBOTS_TXT, false);

    // Run 1: default status rules (no `crawl.handle_statuses`) — none of these
    // incident pages may reach the handler.
    let run1_handled: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let run2_handled: Arc<Mutex<BTreeMap<String, HandledStatus>>> =
        Arc::new(Mutex::new(BTreeMap::new()));
    let run3_handled: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let (run1_outcomes, run2_outcomes, run3_outcomes) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env).settings(connect_settings))
            .await
            .unwrap();

        let mut crawl1 = Crawl::new();
        let page1 = crawl1.label::<()>("page").unwrap();
        let h1 = Arc::clone(&run1_handled);
        crawl1
            .handle(&page1, move |ctx: CrawlContext<()>| {
                let h1 = Arc::clone(&h1);
                async move {
                    h1.lock().unwrap().push(ctx.url().to_owned());
                    Ok(())
                }
            })
            .unwrap();
        let run1 = foxhound
            .start_crawl(
                &crawl1,
                [
                    Seed::new(&url_404, &page1, ()),
                    Seed::new(&url_410, &page1, ()),
                    Seed::new(&url_408, &page1, ()),
                    Seed::new(&url_challenge, &page1, ()),
                    Seed::new(&url_loop, &page1, ()),
                    Seed::new(&url_cut, &page1, ()),
                    Seed::new(&url_bad_encoding, &page1, ()),
                ],
            )
            .settings(
                Settings::new()
                    .set(crawl_settings::retry::MAX, 1_u64)
                    .set(fetch::redirect::MAX, 3_u64),
            )
            .await
            .unwrap();
        let report1 = crawl1.serve(&run1).await.unwrap();
        assert_eq!(report1.report.lifecycle, Lifecycle::Finished);
        let mut out1 = BTreeMap::new();
        let mut s1 = run1.outcomes();
        while let Some(item) = s1.next().await {
            let o = item.unwrap();
            out1.insert(o.request.url.clone(), o);
        }

        // Run 2: Label-level `crawl.handle_statuses: [404, 410, 302]` delivers
        // 404, 410, and the unfollowed 302 directly to the handler.
        let mut crawl2 = Crawl::new();
        let checker = crawl2
            .label(
                LabelDeclaration::<()>::new("checker").settings(
                    Settings::new()
                        .set(crawl_settings::HANDLE_STATUSES, vec![404, 410, 302])
                        .set(crawl_settings::CONTENT_TYPES, vec!["*/*".to_owned()]),
                ),
            )
            .unwrap();
        let h2 = Arc::clone(&run2_handled);
        crawl2
            .handle(&checker, move |ctx: CrawlContext<()>| {
                let h2 = Arc::clone(&h2);
                async move {
                    let resp = ctx.response();
                    h2.lock().unwrap().insert(
                        ctx.url().to_owned(),
                        (
                            resp.status(),
                            resp.redirect_chain().len(),
                            resp.headers().get("location").cloned(),
                        ),
                    );
                    Ok(())
                }
            })
            .unwrap();
        let run2 = foxhound
            .start_crawl(
                &crawl2,
                [
                    Seed::new(&url_404, &checker, ()),
                    Seed::new(&url_410, &checker, ()),
                    Seed::new(&url_302, &checker, ()),
                ],
            )
            .await
            .unwrap();
        let report2 = crawl2.serve(&run2).await.unwrap();
        assert_eq!(report2.report.lifecycle, Lifecycle::Finished);
        let mut out2 = BTreeMap::new();
        let mut s2 = run2.outcomes();
        while let Some(item) = s2.next().await {
            let o = item.unwrap();
            out2.insert(o.request.url.clone(), o);
        }

        // Run 3: 503 with `Retry-After` past `politeness.retry_after.max`
        // fails `response_unavailable` (status 503, `retry_after` SystemTime)
        // and holds the domain so the second request fails unsent with
        // `status: null` and the same `retry_after`.
        let mut crawl3 = Crawl::new();
        let page3 = crawl3.label::<()>("page").unwrap();
        let h3 = Arc::clone(&run3_handled);
        crawl3
            .handle(&page3, move |ctx: CrawlContext<()>| {
                let h3 = Arc::clone(&h3);
                async move {
                    h3.lock().unwrap().push(ctx.url().to_owned());
                    Ok(())
                }
            })
            .unwrap();
        let run3 = foxhound
            .start_crawl(
                &crawl3,
                [
                    Seed::new(&url_503_long, &page3, ()).priority(1),
                    Seed::new(&url_held_target, &page3, ()),
                ],
            )
            .settings(
                Settings::new()
                    .set(politeness::domain::CONCURRENCY, 1_u64)
                    .set(crawl_settings::retry::MAX, 1_u64),
            )
            .await
            .unwrap();
        let report3 = crawl3.serve(&run3).await.unwrap();
        assert_eq!(report3.report.lifecycle, Lifecycle::Finished);
        let mut out3 = BTreeMap::new();
        let mut s3 = run3.outcomes();
        while let Some(item) = s3.next().await {
            let o = item.unwrap();
            out3.insert(o.request.url.clone(), o);
        }

        foxhound.close().await.unwrap();
        (out1, out2, out3)
    });

    // Run 1: none of the incident pages ever reached the handler.
    assert!(
        run1_handled.lock().unwrap().is_empty(),
        "incident pages must not reach handler: {:?}",
        *run1_handled.lock().unwrap()
    );

    // 404 & 410 -> `response_not_ok`, 1 attempt (not retried), fix names `crawl.handle_statuses`.
    for (url, expected_status) in [(&url_404, 404_u64), (&url_410, 410_u64)] {
        let outcome = &run1_outcomes[url];
        assert_eq!(outcome.attempts, 1, "4xx must not retry: {outcome:?}");
        let Ending::Failed { error } = &outcome.ending else {
            panic!("expected Failed for {url}: {outcome:?}");
        };
        assert_eq!(error.code, error_code::RESPONSE_NOT_OK.as_str());
        assert_eq!(error.details.get("status"), Some(&json!(expected_status)));
        assert!(
            error
                .details
                .get("fix")
                .and_then(Value::as_str)
                .is_some_and(|fix| fix.contains("crawl.handle_statuses")),
            "fix must name crawl.handle_statuses: {error:?}"
        );
    }

    // 408 -> retried (`attempts == 2`), then `response_unavailable` with status 408.
    {
        let outcome = &run1_outcomes[&url_408];
        assert_eq!(outcome.attempts, 2, "408 must retry: {outcome:?}");
        let Ending::Failed { error } = &outcome.ending else {
            panic!("expected Failed for 408: {outcome:?}");
        };
        assert_eq!(error.code, error_code::RESPONSE_UNAVAILABLE.as_str());
        let details: ResponseUnavailableDetails =
            serde_json::from_value(Value::Object(error.details.clone())).unwrap();
        assert_eq!(details.status, Some(408));
        assert_eq!(details.retry_after, None);
        assert!(
            details
                .fix
                .as_deref()
                .is_some_and(|fix| fix.contains("politeness.retry_after.max")),
            "fix must name politeness.retry_after.max: {details:?}"
        );
    }

    // Challenge -> `blocked` with `BlockCause::Challenge`.
    {
        let outcome = &run1_outcomes[&url_challenge];
        assert_eq!(outcome.attempts, 1, "{outcome:?}");
        let Ending::Blocked { cause } = &outcome.ending else {
            panic!("expected Blocked for challenge page: {outcome:?}");
        };
        assert_eq!(*cause, BlockCause::Challenge);
    }

    // Redirect loop -> `too_many_redirects` (not retried), `limit` names `fetch.redirect.max` + count 3.
    {
        let outcome = &run1_outcomes[&url_loop];
        assert_eq!(
            outcome.attempts, 1,
            "too_many_redirects must not retry: {outcome:?}"
        );
        let Ending::Failed { error } = &outcome.ending else {
            panic!("expected Failed for redirect loop: {outcome:?}");
        };
        assert_eq!(error.code, ErrorCode::TOO_MANY_REDIRECTS.as_str());
        let details: TooManyRedirectsDetails =
            serde_json::from_value(Value::Object(error.details.clone())).unwrap();
        assert_eq!(details.hops.len(), 3);
        assert_eq!(
            details.limit,
            RedirectLimit::Setting {
                name: "fetch.redirect.max".to_owned(),
                count: 3,
            }
        );
    }

    // Truncated body -> retried (`attempts == 2`), `response_truncated` with received < expected.
    {
        let outcome = &run1_outcomes[&url_cut];
        assert_eq!(
            outcome.attempts, 2,
            "truncated body must retry: {outcome:?}"
        );
        let Ending::Failed { error } = &outcome.ending else {
            panic!("expected Failed for truncated body: {outcome:?}");
        };
        assert_eq!(error.code, ErrorCode::RESPONSE_TRUNCATED.as_str());
        let details: ResponseTruncatedDetails =
            serde_json::from_value(Value::Object(error.details.clone())).unwrap();
        assert!(
            details
                .expected
                .is_some_and(|expected| details.received < expected),
            "expected cut body details: {details:?}"
        );
    }

    // Bad `Content-Encoding` -> `navigation_failed` carrying `net::ERR_CONTENT_DECODING_FAILED`.
    {
        let outcome = &run1_outcomes[&url_bad_encoding];
        assert_eq!(
            outcome.attempts, 2,
            "navigation_failed retries: {outcome:?}"
        );
        let Ending::Failed { error } = &outcome.ending else {
            panic!("expected Failed for bad Content-Encoding: {outcome:?}");
        };
        assert_eq!(error.code, ErrorCode::NAVIGATION_FAILED.as_str());
        assert_eq!(
            error.details.get("error").and_then(Value::as_str),
            Some("net::ERR_CONTENT_DECODING_FAILED")
        );
    }

    // Run 2: 404, 410, and 302 listed in `crawl.handle_statuses` reach the handler unfollowed.
    let handled2 = run2_handled.lock().unwrap();
    assert_eq!(handled2[&url_404].0, 404);
    assert_eq!(handled2[&url_410].0, 410);
    assert_eq!(handled2[&url_302].0, 302);
    assert_eq!(
        handled2[&url_302].1, 0,
        "302 in handle_statuses must reach handler unfollowed"
    );
    assert!(
        handled2[&url_302]
            .2
            .as_deref()
            .is_some_and(|loc| loc.ends_with("/target")),
        "302 response must carry Location header: {:?}",
        handled2[&url_302]
    );
    assert!(matches!(
        run2_outcomes[&url_404].ending,
        Ending::Succeeded { .. }
    ));
    assert!(matches!(
        run2_outcomes[&url_410].ending,
        Ending::Succeeded { .. }
    ));
    assert!(matches!(
        run2_outcomes[&url_302].ending,
        Ending::Succeeded { .. }
    ));

    // Run 3: 503 with long Retry-After + held-unsent request both end `response_unavailable`.
    assert!(
        run3_handled.lock().unwrap().is_empty(),
        "503 past bound and held request must not reach handler: {:?}",
        *run3_handled.lock().unwrap()
    );
    let Ending::Failed { error: err_503 } = &run3_outcomes[&url_503_long].ending else {
        panic!(
            "expected Failed for 503/long: {:?}",
            run3_outcomes[&url_503_long]
        );
    };
    assert_eq!(err_503.code, error_code::RESPONSE_UNAVAILABLE.as_str());
    let details_503: ResponseUnavailableDetails =
        serde_json::from_value(Value::Object(err_503.details.clone())).unwrap();
    assert_eq!(details_503.status, Some(503));
    assert!(
        details_503
            .retry_after
            .is_some_and(|at| at > SystemTime::now()),
        "503 retry_after must deserialize as future SystemTime: {details_503:?}"
    );
    assert!(
        details_503
            .fix
            .as_deref()
            .is_some_and(|fix| fix.contains("politeness.retry_after.max")),
        "{details_503:?}"
    );

    let Ending::Failed { error: err_held } = &run3_outcomes[&url_held_target].ending else {
        panic!(
            "expected Failed for held target: {:?}",
            run3_outcomes[&url_held_target]
        );
    };
    assert_eq!(err_held.code, error_code::RESPONSE_UNAVAILABLE.as_str());
    let details_held: ResponseUnavailableDetails =
        serde_json::from_value(Value::Object(err_held.details.clone())).unwrap();
    assert_eq!(
        details_held.status, None,
        "held request must have status null"
    );
    assert!(
        details_held
            .retry_after
            .is_some_and(|at| at > SystemTime::now()),
        "held retry_after must deserialize as future SystemTime: {details_held:?}"
    );
    assert!(
        details_held
            .fix
            .as_deref()
            .is_some_and(|fix| fix.contains("politeness.retry_after.max")),
        "{details_held:?}"
    );

    // Rust typed `BlockedDetails` also parses RFC 3339 `retry_after` into `SystemTime`.
    let blocked_details: BlockedDetails = serde_json::from_value(json!({
        "cause": "rate_limit",
        "url": "https://access.test/corpus/rate-limit",
        "status": 429,
        "retry_after": "2026-11-21T10:00:00+02:00",
    }))
    .unwrap();
    assert_eq!(
        blocked_details.retry_after,
        Some(SystemTime::UNIX_EPOCH + Duration::from_hours(498_680))
    );
}

/// Minimal loopback RFC 6455 text-frame WebSocket client for verifying
/// `ctx.page().lend()` without adding test-only crate dependencies.
struct LoopbackWs {
    stream: std::net::TcpStream,
}

impl LoopbackWs {
    fn connect(ws_url: &str, auth_header: &str) -> std::io::Result<Self> {
        use std::io::{Read as _, Write as _};

        let parsed = url::Url::parse(ws_url)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidInput, err))?;
        let host = parsed.host_str().unwrap_or("127.0.0.1");
        let port = parsed.port().unwrap_or(80);
        let path = match parsed.query() {
            Some(q) => format!("{}?{q}", parsed.path()),
            None => parsed.path().to_owned(),
        };
        let mut stream = std::net::TcpStream::connect((host, port))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        let handshake = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {host}:{port}\r\n\
             Upgrade: websocket\r\n\
             Connection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Authorization: {auth_header}\r\n\r\n"
        );
        stream.write_all(handshake.as_bytes())?;
        let mut response = Vec::new();
        let mut byte = [0_u8; 1];
        while !response.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte)?;
            response.push(byte[0]);
        }
        let header = String::from_utf8_lossy(&response);
        if !header.starts_with("HTTP/1.1 101") {
            return Err(std::io::Error::other(format!(
                "WebSocket handshake failed: {header}"
            )));
        }
        Ok(Self { stream })
    }

    fn send_text(&mut self, text: &str) -> std::io::Result<()> {
        use std::io::Write as _;

        let payload = text.as_bytes();
        let mut frame = Vec::with_capacity(payload.len() + 14);
        frame.push(0x81); // FIN + text opcode
        let mask_key = [0x12_u8, 0x34, 0x56, 0x78];
        if payload.len() < 126 {
            frame.push(0x80 | u8::try_from(payload.len()).expect("len < 126"));
        } else if payload.len() < 65_536 {
            frame.push(0x80 | 0x7e);
            frame.extend_from_slice(
                &u16::try_from(payload.len())
                    .expect("len < 65536")
                    .to_be_bytes(),
            );
        } else {
            frame.push(0x80 | 0x7f);
            frame.extend_from_slice(&(payload.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&mask_key);
        for (index, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask_key[index % 4]);
        }
        self.stream.write_all(&frame)
    }

    fn read_text(&mut self) -> std::io::Result<String> {
        use std::io::Read as _;

        loop {
            let mut head = [0_u8; 2];
            self.stream.read_exact(&mut head)?;
            let opcode = head[0] & 0x0f;
            let masked = (head[1] & 0x80) != 0;
            let len_code = head[1] & 0x7f;
            let len = match len_code {
                0..=125 => usize::from(len_code),
                126 => {
                    let mut buf = [0_u8; 2];
                    self.stream.read_exact(&mut buf)?;
                    usize::from(u16::from_be_bytes(buf))
                }
                127 => {
                    let mut buf = [0_u8; 8];
                    self.stream.read_exact(&mut buf)?;
                    usize::try_from(u64::from_be_bytes(buf))
                        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?
                }
                _ => unreachable!("7-bit length"),
            };
            let mask = if masked {
                let mut buf = [0_u8; 4];
                self.stream.read_exact(&mut buf)?;
                Some(buf)
            } else {
                None
            };
            let mut payload = vec![0_u8; len];
            self.stream.read_exact(&mut payload)?;
            if let Some(mask_key) = mask {
                for (index, byte) in payload.iter_mut().enumerate() {
                    *byte ^= mask_key[index % 4];
                }
            }
            match opcode {
                0x1 => {
                    return String::from_utf8(payload)
                        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err));
                }
                0x8 => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "WebSocket closed by server",
                    ));
                }
                _ => {}
            }
        }
    }

    fn cdp_call(
        &mut self,
        id: u64,
        session_id: Option<&str>,
        method: &str,
        params: &Value,
    ) -> std::io::Result<Value> {
        let mut frame = json!({ "id": id, "method": method, "params": params });
        if let Some(sid) = session_id {
            frame["sessionId"] = Value::String(sid.to_owned());
        }
        self.send_text(&frame.to_string())?;
        loop {
            let text = self.read_text()?;
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
            if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                return Ok(parsed);
            }
        }
    }
}

/// Verifies that a Collie program's own navigation to `url` is never refused
/// by `robots.txt` and returns HTTP 200.
async fn collie_goto_status(env: &TestEnv, url: &str) -> u16 {
    browser_cache_in_home(env).unwrap();
    let collie = Collie::connect(super::collie_options(env)).await.unwrap();
    let collie_run = collie.start().await.unwrap();
    let collie_page = collie_run.new_page().await.unwrap();
    let resp = collie_page.goto(url).await.unwrap();
    let status = resp.expect("Collie goto returns response").status();
    collie_run.finish().await.unwrap();
    collie.close().await.unwrap();
    status
}

/// Drives a lent page's CDP WebSocket: attaches to its target, attempts a
/// navigation to `disallowed` (must be aborted by the gate), and navigates to
/// `allowed` (must succeed while the lease holds).
fn drive_lent_ws(
    ws_url: &str,
    auth: &str,
    disallowed: &str,
    allowed: &str,
) -> (LoopbackWs, String, Option<String>, bool) {
    let mut ws = LoopbackWs::connect(ws_url, auth).unwrap();
    let targets = ws
        .cdp_call(1, None, "Target.getTargets", &json!({}))
        .unwrap();
    let target_id = targets["result"]["targetInfos"]
        .as_array()
        .and_then(|infos| infos.first())
        .and_then(|info| info["targetId"].as_str())
        .unwrap_or_else(|| panic!("expected lent target in Target.getTargets: {targets}"))
        .to_owned();
    let attached = ws
        .cdp_call(
            2,
            None,
            "Target.attachToTarget",
            &json!({ "targetId": target_id, "flatten": true }),
        )
        .unwrap();
    let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();
    let refused = ws
        .cdp_call(
            3,
            Some(&sid),
            "Page.navigate",
            &json!({ "url": disallowed }),
        )
        .unwrap();
    let nav_err = refused["result"]["errorText"]
        .as_str()
        .map(ToOwned::to_owned);
    let ok_nav = ws
        .cdp_call(4, Some(&sid), "Page.navigate", &json!({ "url": allowed }))
        .unwrap();
    let allowed_ok = ok_nav["result"]["errorText"].is_null() && ok_nav["error"].is_null();
    (ws, sid, nav_err, allowed_ok)
}

#[derive(Default)]
struct LentOutcome {
    held_ws: Option<(LoopbackWs, String)>,
    held_endpoint: Option<goodfetch_foxhound::CdpEndpoint>,
    attempts: Vec<(String, u32)>,
    sessions: Vec<goodfetch_protocol::page::SessionId>,
    nav_error: Option<String>,
    allowed_ok: bool,
    post_lease_stopped: bool,
}

/// Verifies a CDP call on a lent WebSocket fails or closes once its attempt's
/// lease has ended.
fn lent_ws_stopped(mut ws: LoopbackWs, sid: &str) -> bool {
    match ws.cdp_call(
        5,
        Some(sid),
        "Runtime.evaluate",
        &json!({ "expression": "1 + 1" }),
    ) {
        Err(_) => true,
        Ok(reply) => reply.get("error").is_some(),
    }
}

/// Checks that `CrawlContext.page`'s doc comment opens with its navigation
/// rule in all three SDKs (Rust async/blocking, TypeScript, Python).
fn assert_crawl_context_page_doc_rule() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let rule = "Already navigated. The handler runs once the request's navigation has happened, so a route set on this page applies from its next navigation.";
    for rel in [
        "crates/foxhound/goodfetch-foxhound/src/crawl/context.rs",
        "crates/foxhound/goodfetch-foxhound/src/blocking/crawl.rs",
        "sdks/typescript/foxhound/src/crawl.ts",
        "sdks/python/foxhound/src/goodfetch_foxhound/crawl.py",
    ] {
        let src = std::fs::read_to_string(root.join(rel)).unwrap();
        let normalized: String = src
            .lines()
            .map(|line| {
                line.trim()
                    .trim_start_matches("///")
                    .trim_start_matches('*')
                    .trim_start_matches("\"\"\"")
                    .trim()
            })
            .collect::<Vec<_>>()
            .join(" ");
        let collapsed = normalized.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            collapsed.contains(rule),
            "{rel} must open CrawlContext.page doc with the navigation rule"
        );
    }
}

/// Site preferences inside a handler vs Collie (ADR 0086, ADR 0093; #1479):
/// - A handler navigating to a `robots.txt`-disallowed Proving Ground URL
///   raises `site_preferences_refused` with `{ url, reason: robots_txt }`;
/// - Letting `site_preferences_refused` escape ends the request `skipped` with
///   `robots_txt`;
/// - Navigating to the exact same URL from a Collie program is never refused.
///
/// Covers: `story:11-1038`
#[test]
fn handler_site_preferences_refusal_escapes_to_skipped_while_collie_is_not_refused() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());

    let robots_host = "1.access-policy.test";
    let seed_catch = site.url(robots_host, "/catalog/1");
    let seed_escape = site.url(robots_host, "/catalog/2");
    let disallowed_url = site.url(robots_host, "/private/catalog/2");

    let caught_details: Arc<Mutex<Option<SitePreferencesRefusedDetails>>> =
        Arc::new(Mutex::new(None));

    let (outcomes, collie_status) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(
            super::options(&env).settings(
                Settings::new()
                    .set(fetch::TIER, fetch::Tier::Http)
                    .set(politeness::domain::DELAY, Some(Duration::ZERO))
                    .set(politeness::domain::CONCURRENCY, 2_u64),
            ),
        )
        .await
        .unwrap();

        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        let seed_catch_for_handler = seed_catch.clone();
        let disallowed_for_handler = disallowed_url.clone();
        let caught_slot = Arc::clone(&caught_details);
        crawl
            .handle(&page, move |ctx: CrawlContext<()>| {
                let seed_catch = seed_catch_for_handler.clone();
                let disallowed = disallowed_for_handler.clone();
                let caught_slot = Arc::clone(&caught_slot);
                async move {
                    if ctx.url() == seed_catch {
                        let err = ctx
                            .page()?
                            .goto(&disallowed)
                            .await
                            .expect_err("robots.txt-disallowed URL must be refused in handler");
                        assert_eq!(err.code(), ErrorCode::SITE_PREFERENCES_REFUSED);
                        assert!(!err.retryable());
                        let details: SitePreferencesRefusedDetails =
                            err.details().expect("typed SitePreferencesRefusedDetails");
                        *caught_slot.lock().unwrap() = Some(details);
                        return Ok(());
                    }
                    // Uncaught refusal escapes the handler -> request ends `skipped`.
                    ctx.page()?.goto(&disallowed).await?;
                    Ok(())
                }
            })
            .unwrap();

        let run = foxhound
            .start_crawl(
                &crawl,
                [
                    Seed::new(&seed_catch, &page, ()),
                    Seed::new(&seed_escape, &page, ()),
                ],
            )
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);

        let mut by_url = BTreeMap::new();
        let mut stream = run.outcomes();
        while let Some(item) = stream.next().await {
            let outcome = item.unwrap();
            by_url.insert(outcome.request.url.clone(), outcome);
        }
        foxhound.close().await.unwrap();

        // The exact same URL from a Collie program is never refused by robots.txt.
        let status = collie_goto_status(&env, &disallowed_url).await;

        (by_url, status)
    });

    let caught = caught_details
        .lock()
        .unwrap()
        .clone()
        .expect("handler caught SitePreferencesRefusedError");
    assert_eq!(caught.url, disallowed_url);
    assert_eq!(caught.reason, SitePreference::RobotsTxt);

    assert!(
        matches!(outcomes[&seed_catch].ending, Ending::Succeeded { .. }),
        "caught refusal lets handler succeed: {:?}",
        outcomes[&seed_catch]
    );
    assert!(
        matches!(
            outcomes[&seed_escape].ending,
            Ending::Skipped {
                reason: SkipReason::RobotsTxt,
                ..
            }
        ),
        "uncaught site_preferences_refused ends request skipped with robots_txt: {:?}",
        outcomes[&seed_escape]
    );
    assert_eq!(
        collie_status, 200,
        "Collie program navigation to robots.txt-disallowed URL must not be refused"
    );
}

async fn handle_lent_attempt(
    ctx: CrawlContext<()>,
    disallowed: String,
    allowed: String,
    state: Arc<Mutex<LentOutcome>>,
) -> Result<(), goodfetch_foxhound::BoxError> {
    let session = ctx.page()?.session();
    {
        let mut outcome = state.lock().unwrap();
        outcome.attempts.push((ctx.id().to_owned(), ctx.attempt()));
        outcome.sessions.push(session.id().clone());
    }
    if ctx.attempt() == 1 {
        let opened = ctx.page()?.lend().await?;
        let auth = opened
            .headers()
            .get("Authorization")
            .or_else(|| opened.headers().get("authorization"))
            .cloned()
            .expect("lend Authorization header");
        let ws_url = opened.url().to_owned();
        let (ws, sid, nav_err, allowed_ok) = tokio::task::spawn_blocking(move || {
            drive_lent_ws(&ws_url, &auth, &disallowed, &allowed)
        })
        .await
        .unwrap();
        {
            let mut guard = state.lock().unwrap();
            guard.nav_error = nav_err;
            guard.allowed_ok = allowed_ok;
            guard.held_ws = Some((ws, sid));
            guard.held_endpoint = Some(opened);
        }
        return Err(ctx.retry("discard after lend"));
    }
    let taken = state.lock().unwrap().held_ws.take();
    if let Some((ws, sid)) = taken {
        let stopped = tokio::task::spawn_blocking(move || lent_ws_stopped(ws, &sid))
            .await
            .unwrap();
        state.lock().unwrap().post_lease_stopped = stopped;
    }
    Ok(())
}

/// Lending a page inside a crawl handler (`ctx.page().lend()`, ADRs 0089 and
/// 0093; #1479):
/// - The lent page's CDP client cannot navigate to a `robots.txt`-disallowed
///   URL (the navigation gate refuses it before it leaves);
/// - Calls on the lent page stop once the attempt's lease ends;
/// - The Engine restores the Session and the retry gets a different one;
/// - A discarded attempt's Usage (`requests`) is counted in the Run report.
///
/// Covers: `story:11-1039`
#[test]
fn lent_page_in_handler_stays_gated_stops_at_lease_and_discarded_usage_counts() {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&format!(
        "{}\ngovernor.http.floor = 16\ngovernor.browser_page.floor = 16\n",
        site.description().reaching()
    ));

    let robots_host = "1.access-policy.test";
    let seed_url = site.url(robots_host, "/catalog/1");
    let disallowed_url = site.url(robots_host, "/private/catalog/2");
    let allowed_url = site.url(robots_host, "/catalog/3");

    let state: Arc<Mutex<LentOutcome>> = Arc::new(Mutex::new(LentOutcome::default()));

    let report = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(
            super::options(&env).settings(
                Settings::new()
                    .set(fetch::TIER, fetch::Tier::Browser)
                    .set(politeness::domain::DELAY, Some(Duration::ZERO))
                    .set(politeness::domain::CONCURRENCY, 2_u64)
                    .set(crawl_settings::retry::MAX, 1_u64),
            ),
        )
        .await
        .unwrap();

        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        let disallowed = disallowed_url.clone();
        let allowed = allowed_url.clone();
        let state_h = Arc::clone(&state);
        crawl
            .handle(&page, move |ctx: CrawlContext<()>| {
                handle_lent_attempt(
                    ctx,
                    disallowed.clone(),
                    allowed.clone(),
                    Arc::clone(&state_h),
                )
            })
            .unwrap();

        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&seed_url, &page, ())])
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        foxhound.close().await.unwrap();
        report
    });

    assert_eq!(report.report.lifecycle, Lifecycle::Finished);
    let outcome = state.lock().unwrap();
    assert_eq!(
        outcome.nav_error.as_deref(),
        Some("net::ERR_ABORTED"),
        "lent page navigation to robots.txt-disallowed URL must be aborted by the gate"
    );
    let private_hits = site
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|req| req.target.starts_with("/private/"))
        .count();
    assert_eq!(
        private_hits, 0,
        "robots.txt-disallowed URL navigated via lent page must never reach the site"
    );
    assert!(
        outcome.allowed_ok,
        "lent page navigation to allowed URL must succeed while lease holds"
    );
    assert!(
        outcome.post_lease_stopped,
        "calls on the lent page must stop once its attempt's lease ends"
    );
    // Admission charges one request per attempt. Lending and navigating
    // within the handler do not admit another crawl request.
    let [(first, 1), (retry, 2)] = outcome.attempts.as_slice() else {
        panic!("expected exactly two attempts, got {:?}", outcome.attempts);
    };
    assert_eq!(first, retry);
    assert_eq!(
        report.report.usage.requests, 2,
        "discarded attempt's requests must be counted in report.usage: {:?}",
        report.report.usage
    );

    let ended =
        crate::fetch_tiers::provenance(&env, report.report.run_id.as_str(), "lent_page_ended");
    assert_eq!(ended.len(), 1);
    assert_eq!(ended[0]["restoration"], "succeeded", "{ended:?}");
    assert_eq!(ended[0]["quarantined"], false);
    // The transport reading robots.txt holds position 2 throughout.
    assert_eq!(
        outcome
            .sessions
            .iter()
            .map(|session| session.0.as_str())
            .collect::<Vec<_>>(),
        ["session-1", "session-3"]
    );
}

/// A separate reader must see the reservation before the handler returns.
/// Covers: `operation:page.lend`, `operation:run.checkpoint`
#[test]
fn a_checkpoint_during_a_loan_never_assigns_the_lent_session_again() {
    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());
    let host = "1.access-policy.test";
    let first = site.url(host, "/catalog/2");
    let next = site.url(host, "/catalog/1");
    let checkpoint = env.folder().join("lent-checkpoint.sqlite");
    real_time_runtime().block_on(async {
        let settings = Settings::new()
            .set(fetch::TIER, fetch::Tier::Browser)
            .set(politeness::domain::DELAY, Some(Duration::ZERO));
        let foxhound = Foxhound::connect(super::options(&env).settings(settings))
            .await
            .unwrap();
        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        let label = page.clone();
        let opened = Arc::new(tokio::sync::Notify::new());
        let saved = Arc::new(tokio::sync::Notify::new());
        let signal = Arc::clone(&opened);
        let resume = Arc::clone(&saved);
        let seed = Seed::new(&first, &page, ());
        crawl
            .handle(&page, move |ctx: CrawlContext<()>| {
                let initial = ctx.url() == first;
                let (next, label) = (next.clone(), label.clone());
                let (signal, resume) = (Arc::clone(&signal), Arc::clone(&resume));
                async move {
                    assert_eq!(ctx.page()?.session().id().0, "session-1");
                    if initial {
                        // Persist a normal draw before the next request lends it.
                        ctx.enqueue(next, &label, ()).await?;
                    } else {
                        let _loan = ctx.page()?.lend().await?;
                        signal.notify_one();
                        resume.notified().await;
                    }
                    Ok(())
                }
            })
            .unwrap();
        let run = foxhound.start_crawl(&crawl, [seed]).await.unwrap();
        let mut serving = std::pin::pin!(crawl.serve(&run));
        tokio::select! {
            done = &mut serving => panic!("serve finished before loan: {done:?}"),
            () = opened.notified() => {}
        }
        run.run()
            .checkpoint()
            .await
            .unwrap()
            .save_as(&checkpoint)
            .await
            .unwrap();
        saved.notify_one();
        assert_eq!(serving.await.unwrap().report.lifecycle, Lifecycle::Finished);
        foxhound.close().await.unwrap();
    });
    assert_checkpoint_draws_another_session(&env, &checkpoint, host);
}

fn assert_checkpoint_draws_another_session(
    env: &TestEnv,
    checkpoint: &std::path::Path,
    host: &str,
) {
    use goodfetch_session_pool::{PoolKey, PoolSettings, SendsFrom, SessionPool, Wanted};
    let file = rusqlite::Connection::open_with_flags(
        checkpoint,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let (was_lent, retired_because, opened_at): (bool, Option<String>, i64) = file
        .query_row(
            "SELECT was_lent, retired_because, opened_at FROM pool_sessions WHERE pool = '' AND position = 1",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
    let mut pool = SessionPool::open(
        &file,
        goodfetch_engine::entropy::Entropy::seeded(env.seed()),
    )
    .unwrap();
    let next = pool
        .draw(
            &PoolKey::Run,
            &Wanted {
                domain_key: "access-policy.test",
                host,
                sends_from: SendsFrom::Browser,
            },
            &PoolSettings {
                max_size: 4,
                max_uses: 50,
                max_age: Duration::from_hours(1),
                max_error_score: 3,
                growth: goodfetch_session_pool::Growth::OnDemand,
                session_concurrency: None,
                affinity: goodfetch_session_pool::Affinity::Host,
                trial_interval: None,
            },
            std::time::UNIX_EPOCH + Duration::from_millis(u64::try_from(opened_at).unwrap()),
            || true,
        )
        .unwrap();
    assert_ne!(next.id.0, "session-1");
    assert!(was_lent);
    assert_eq!(retired_because.as_deref(), Some("lent"));
}

/// A Profile directory in place permits lending (ADR 0089) but cannot
/// rotate (ADR 0056). A retry must finish without touching that profile.
#[test]
fn lending_a_pinned_session_refuses_the_retry_before_another_handler_runs() {
    use goodfetch_protocol::settings::session_source::{BrowserName, SessionSource};

    let env = TestEnv::new();
    browser_cache_in_home(&env).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());
    let profile = tempfile::tempdir().unwrap();
    let prefs = profile.path().join("Default").join("Preferences");
    std::fs::create_dir_all(prefs.parent().unwrap()).unwrap();
    std::fs::write(&prefs, r#"{"intl":{"accept_languages":"en-US"}}"#).unwrap();
    std::fs::write(profile.path().join("Last Version"), "135.0.0.0").unwrap();
    let source = SessionSource::ProfileDirectory {
        path: profile.path().display().to_string(),
        browser: BrowserName::Chromium,
        chromium_profile: None,
        domains: vec!["access.test".to_owned()],
    };
    real_time_runtime().block_on(async {
        let settings = Settings::new()
            .set(fetch::TIER, fetch::Tier::Browser)
            .set(crawl_settings::retry::MAX, 1_u64)
            .set(politeness::domain::DELAY, Some(Duration::ZERO));
        let foxhound = Foxhound::connect(super::options(&env).settings(settings))
            .await
            .unwrap();
        let mut crawl = Crawl::new();
        let page = crawl
            .label::<()>(LabelDeclaration::new("mine").settings(
                Settings::new().set(goodfetch_foxhound::settings::session::SOURCE, Some(source)),
            ))
            .unwrap();
        crawl
            .handle(&page, |ctx: CrawlContext<()>| async move {
                assert_eq!(ctx.attempt(), 1);
                let _opened = ctx.page()?.lend().await?;
                Err(ctx.retry("discard after lending the pinned browser"))
            })
            .unwrap();
        let url = site.url("access.test", "/corpus/article");
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(url, &page, ())])
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let outcome = run.outcomes().next().await.unwrap().unwrap();
        assert_eq!(outcome.attempts, 2);
        let Ending::Failed { error } = outcome.ending else {
            panic!(
                "expected a terminal reservation refusal, got {:?}",
                outcome.ending
            );
        };
        assert_eq!(error.code, "session_reserved");
        let requests = site.received_requests().unwrap();
        assert_eq!(
            requests
                .of_the_case()
                .filter(|request| request.target == "/corpus/article")
                .count(),
            1
        );
        foxhound.close().await.unwrap();
    });
}

fn open_blank_tab(browser: &mut LoopbackWs, id: u64) -> String {
    let opened = browser
        .cdp_call(
            id,
            None,
            "Target.createTarget",
            &json!({"url": "about:blank"}),
        )
        .unwrap();
    opened["result"]["targetId"].as_str().unwrap().to_owned()
}

fn attach_and_navigate(
    browser: &mut LoopbackWs,
    id_base: u64,
    target_id: &str,
    url: &str,
) -> (Option<String>, bool) {
    let attached = browser
        .cdp_call(
            id_base,
            None,
            "Target.attachToTarget",
            &json!({ "targetId": target_id, "flatten": true }),
        )
        .unwrap();
    let sid = attached["result"]["sessionId"].as_str().unwrap().to_owned();
    let nav = browser
        .cdp_call(
            id_base + 1,
            Some(&sid),
            "Page.navigate",
            &json!({ "url": url }),
        )
        .unwrap();
    let err = nav["result"]["errorText"].as_str().map(ToOwned::to_owned);
    let ok = nav["result"]["errorText"].is_null() && nav["error"].is_null();
    (err, ok)
}

/// The handler returns with the library still connected. The browser's
/// owner can open and use other tabs in the same context during the loan,
/// while tabs created by the loan stay under `Fetch` / `NavigationGate`
/// (ADR 0089 D3) and close when the loan ends.
/// Covers: `operation:page.lend`
#[test]
fn returning_a_borrowed_browser_closes_only_the_loan_tabs() {
    use goodfetch_protocol::settings::session_source::SessionSource;

    let env = TestEnv::new();
    let cache = browser_cache_in_home(&env).unwrap();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());
    let profile = tempfile::tempdir().unwrap();
    let address = &site.description().resolve["access.test"];
    let policy_address = &site.description().resolve["1.access-policy.test"];
    let browser = goodfetch_test_support::chrome_for_testing_debugged(
        &env,
        &cache,
        profile.path(),
        [format!(
            "--host-resolver-rules=MAP access.test {address}, MAP 1.access-policy.test {policy_address}"
        )],
    )
    .unwrap();
    let mut owner = LoopbackWs::connect(&browser.url, "").unwrap();
    let original = open_blank_tab(&mut owner, 1);
    let source = SessionSource::CdpUrl {
        url: browser.url.clone(),
        headers: None,
        domains: Some(vec!["access.test".to_owned()]),
        exclusive: None,
    };
    let blocked_loan_url = site.url("1.access-policy.test", "/catalog/1");
    let other_owner_url = site.url("1.access-policy.test", "/catalog/3");
    let observed = Arc::new(Mutex::new(None));
    let run_id = real_time_runtime().block_on(async {
        let settings = Settings::new()
            .set(fetch::TIER, fetch::Tier::Browser)
            .set(crawl_settings::retry::MAX, 0_u64)
            .set(politeness::domain::DELAY, Some(Duration::ZERO));
        let foxhound = Foxhound::connect(super::options(&env).settings(settings))
            .await
            .unwrap();
        let mut crawl = Crawl::new();
        let label_settings =
            Settings::new().set(goodfetch_foxhound::settings::session::SOURCE, Some(source));
        let page = crawl
            .label::<()>(LabelDeclaration::new("borrowed").settings(label_settings))
            .unwrap();
        let held = Arc::clone(&observed);
        let owner_url = browser.url.clone();
        let loan_blocked = blocked_loan_url.clone();
        let owner_allowed = other_owner_url.clone();
        crawl
            .handle(&page, move |ctx: CrawlContext<()>| {
                let held = Arc::clone(&held);
                let owner_url = owner_url.clone();
                let loan_blocked = loan_blocked.clone();
                let owner_allowed = owner_allowed.clone();
                async move {
                    let loan = ctx.page()?.lend().await?;
                    let loan_url = loan.url().to_owned();
                    let loan_auth = loan.headers()["Authorization"].clone();
                    let tabs = TaskTracker::new()
                        .spawn_blocking(move || {
                            let mut library = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
                            let child = open_blank_tab(&mut library, 1);
                            let (child_nav_err, _) =
                                attach_and_navigate(&mut library, 2, &child, &loan_blocked);
                            let mut other = LoopbackWs::connect(&owner_url, "").unwrap();
                            let sibling = open_blank_tab(&mut other, 1);
                            let (sibling_nav_err, sibling_nav_ok) =
                                attach_and_navigate(&mut other, 2, &sibling, &owner_allowed);
                            (
                                library,
                                child,
                                child_nav_err,
                                sibling,
                                sibling_nav_err,
                                sibling_nav_ok,
                                loan_url,
                                loan_auth,
                            )
                        })
                        .await
                        .unwrap();
                    *held.lock().unwrap() = Some(tabs);
                    Ok(())
                }
            })
            .unwrap();
        let url = site.url("access.test", "/corpus/article");
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(url, &page, ())])
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        assert_eq!(report.report.lifecycle, Lifecycle::Finished);
        let outcome = run.outcomes().next().await.unwrap().unwrap();
        assert!(
            matches!(outcome.ending, Ending::Succeeded { .. }),
            "{outcome:?}"
        );
        foxhound.close().await.unwrap();
        report.report.run_id
    });

    let (
        mut library,
        child,
        child_nav_err,
        sibling,
        sibling_nav_err,
        sibling_nav_ok,
        loan_url,
        loan_auth,
    ) = observed.lock().unwrap().take().unwrap();
    let targets = owner
        .cdp_call(2, None, "Target.getTargets", &json!({}))
        .unwrap();
    let activated = owner
        .cdp_call(
            3,
            None,
            "Target.activateTarget",
            &json!({"targetId": original}),
        )
        .unwrap();
    let activated_sibling = owner
        .cdp_call(
            4,
            None,
            "Target.activateTarget",
            &json!({"targetId": sibling}),
        )
        .unwrap();
    let revoked = library.cdp_call(10, None, "Target.getTargets", &json!({}));
    let reconnect = LoopbackWs::connect(&loan_url, &loan_auth);
    let requests = site.received_requests().unwrap();
    let loan_off_scope_hits = requests
        .of_the_case()
        .filter(|req| req.host == "1.access-policy.test" && req.target == "/catalog/1")
        .count();
    let other_owner_hits = requests
        .of_the_case()
        .filter(|req| req.host == "1.access-policy.test" && req.target == "/catalog/3")
        .count();
    browser.process.stop().unwrap();
    let tabs = targets["result"]["targetInfos"].as_array().unwrap();
    assert_eq!(
        child_nav_err.as_deref(),
        Some("net::ERR_BLOCKED_BY_CLIENT"),
        "ADR 0089 D3: loan-created tab must remain gated by Fetch/NavigationGate"
    );
    assert_eq!(
        loan_off_scope_hits, 0,
        "ADR 0089 D3: gated navigation on loan-created tab must never reach the site"
    );
    assert!(
        sibling_nav_ok && sibling_nav_err.is_none(),
        "concurrent other-owner tab must never be gated or paused by Goodfetch: err={sibling_nav_err:?}"
    );
    assert!(
        other_owner_hits >= 1,
        "concurrent other-owner tab navigation must reach its target site uninterrupted"
    );
    assert!(
        !tabs.iter().any(|tab| tab["targetId"] == child),
        "loan tab {child} still open: {tabs:?}"
    );
    assert!(
        tabs.iter().any(|tab| tab["targetId"] == original),
        "owner preexisting tab {original} missing: {tabs:?}"
    );
    assert!(
        tabs.iter().any(|tab| tab["targetId"] == sibling),
        "other owner tab {sibling} missing: {tabs:?}"
    );
    assert_eq!(activated["result"], json!({}), "{activated}");
    assert_eq!(
        activated_sibling["result"],
        json!({}),
        "other owner tab {sibling} must remain usable: {activated_sibling}"
    );
    assert!(revoked.is_err(), "{revoked:?}");
    assert!(
        reconnect.is_err(),
        "revoked loan token must reject reconnect"
    );
    let ended = crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_page_ended");
    assert_eq!(ended.len(), 1, "{ended:?}");
    let cleanup_failures =
        crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_cleanup_failed");
    assert!(
        cleanup_failures.is_empty(),
        "clean loan tab teardown must record no cleanup failures: {cleanup_failures:?}"
    );
    let live_hiding = crate::fetch_tiers::provenance(&env, run_id.as_str(), "live_hiding");
    assert_eq!(
        live_hiding.len(),
        2,
        "only the lent page and loan-created tab (never another owner's tab) may be adopted: {live_hiding:?}"
    );
}

/// Closing a loan tab that fails via CDP error or `success: false` must be
/// recorded in Provenance rather than swallowed, while remaining loan tabs
/// still close and the borrowed browser and owner tabs stay intact (ADR 0089).
/// Covers: `operation:page.lend`
#[test]
fn loan_tab_close_failures_are_recorded_without_skipping_remaining_loan_tabs() {
    use goodfetch_protocol::settings::session_source::SessionSource;
    use goodfetch_test_support::{CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs};

    let env = TestEnv::new();
    let failing_targets: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
    let hook_targets = Arc::clone(&failing_targets);
    let fake = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(move |cmd, fake| {
            if cmd.method == "Storage.getCookies" {
                return CdpPipeAction::Respond {
                    messages: vec![json!({ "id": cmd.id, "result": { "cookies": [] } })],
                    close_transport: false,
                };
            }
            if cmd.method == "Target.createTarget"
                && cmd
                    .params
                    .get("browserContextId")
                    .and_then(Value::as_str)
                    .is_some_and(|ctx| ctx.is_empty() || ctx == "DEFAULT-CONTEXT-1")
            {
                let mut clean_params = cmd.params.clone();
                if let Some(obj) = clean_params.as_object_mut() {
                    obj.remove("browserContextId");
                }
                let raw = serde_json::to_string(&json!({
                    "id": cmd.id,
                    "method": cmd.method,
                    "params": clean_params,
                }))
                .unwrap();
                let mut exchange = fake.handle_raw(&raw);
                if let Some(tid) = exchange
                    .messages
                    .iter()
                    .find_map(|m| m["result"]["targetId"].as_str())
                    .map(str::to_owned)
                {
                    let attach = fake.handle_raw(
                        &json!({
                            "method": "Target.attachToTarget",
                            "params": { "targetId": tid, "flatten": true },
                        })
                        .to_string(),
                    );
                    if let Some(mut evt) = attach
                        .messages
                        .into_iter()
                        .find(|m| m["method"] == "Target.attachedToTarget")
                    {
                        evt["params"]["waitingForDebugger"] = json!(true);
                        exchange.messages.insert(0, evt);
                    }
                }
                return CdpPipeAction::Respond {
                    messages: exchange.messages,
                    close_transport: exchange.close_transport,
                };
            }
            if cmd.method == "Target.closeTarget"
                && let Some(tid) = cmd.params.get("targetId").and_then(Value::as_str)
                && let Some((error_tab, false_tab)) = hook_targets.lock().unwrap().as_ref()
            {
                if tid == error_tab {
                    return CdpPipeAction::Respond {
                        messages: vec![json!({
                            "id": cmd.id,
                            "error": { "code": -32000, "message": "injected closeTarget error" }
                        })],
                        close_transport: false,
                    };
                }
                if tid == false_tab {
                    return CdpPipeAction::Respond {
                        messages: vec![json!({
                            "id": cmd.id,
                            "result": { "success": false }
                        })],
                        close_transport: false,
                    };
                }
            }
            CdpPipeAction::Forward
        }),
    )
    .unwrap();

    let owner_tab = {
        let mut owner = LoopbackWs::connect(fake.url(), "").unwrap();
        open_blank_tab(&mut owner, 1)
    };

    let source = SessionSource::CdpUrl {
        url: fake.url().to_owned(),
        headers: None,
        domains: None,
        exclusive: Some(false),
    };
    // Provision an isolated file-backed run-state key so linked in-process
    // engines on macOS never touch the runner's login keychain (`cdhash` ACL
    // `-25308`). Explicitly configuring `run_state.key_reference` requires
    // the secret to exist before `run.start` (`runs.rs`).
    let run_state_key = secrecy::SecretString::from(data_encoding::BASE64.encode(&[0x42_u8; 32]));
    goodfetch_engine::secrets::write_secret_file(
        &env.home().join(goodfetch_protocol::home::SECRET_FILES),
        "run-state-key",
        &run_state_key,
    )
    .unwrap();
    env.append_user_configuration(&format!(
        "run_state.key_reference = \"{}\"\n",
        goodfetch_protocol::secrets::KEY_REFERENCE_IN_FILE,
    ));
    let (run_id, error_tab, false_tab, ok_tab, loan_url, loan_auth) =
        real_time_runtime().block_on(async {
            let foxhound = Foxhound::connect(super::options(&env)).await.unwrap();
            let run = foxhound.start().await.unwrap();
            let run_id = run.id().clone();
            let session = run.new_session().source(Some(source)).await.unwrap();
            let page = session.new_page().await.unwrap();
            let loan = page.lend().await.unwrap();
            let loan_url = loan.url().to_owned();
            let loan_auth = loan.headers()["Authorization"].clone();

            let fail_slot = Arc::clone(&failing_targets);
            let url_for_client = loan_url.clone();
            let auth_for_client = loan_auth.clone();
            let (error_tab, false_tab, ok_tab) = TaskTracker::new()
                .spawn_blocking(move || {
                    let mut library =
                        LoopbackWs::connect(&url_for_client, &auth_for_client).unwrap();
                    let error_tab = open_blank_tab(&mut library, 1);
                    let false_tab = open_blank_tab(&mut library, 2);
                    let ok_tab = open_blank_tab(&mut library, 3);
                    *fail_slot.lock().unwrap() = Some((error_tab.clone(), false_tab.clone()));
                    let closed = library
                        .cdp_call(4, None, "Browser.close", &json!({}))
                        .unwrap();
                    assert_eq!(closed["result"], json!({}), "{closed}");
                    (error_tab, false_tab, ok_tab)
                })
                .await
                .unwrap();

            run.finish().await.unwrap();
            foxhound.close().await.unwrap();
            (run_id, error_tab, false_tab, ok_tab, loan_url, loan_auth)
        });

    let mut owner = LoopbackWs::connect(fake.url(), "").unwrap();
    let targets = owner
        .cdp_call(2, None, "Target.getTargets", &json!({}))
        .unwrap();
    drop(owner);
    let tabs = targets["result"]["targetInfos"].as_array().unwrap();
    let received = fake.received();
    fake.shutdown();

    assert!(
        !tabs.iter().any(|tab| tab["targetId"] == ok_tab),
        "remaining loan tab {ok_tab} must still close after earlier failures: {tabs:?}"
    );
    assert!(
        tabs.iter().any(|tab| tab["targetId"] == owner_tab),
        "owner tab {owner_tab} must remain untouched: {tabs:?}"
    );
    assert!(
        !received
            .iter()
            .any(|cmd| cmd.method == "Target.closeTarget" && cmd.params["targetId"] == owner_tab),
        "owner tab must never receive Target.closeTarget"
    );
    assert!(
        !received.iter().any(|cmd| cmd.method == "Browser.close"),
        "borrowed browser must never receive Browser.close"
    );
    assert!(
        LoopbackWs::connect(&loan_url, &loan_auth).is_err(),
        "revoked loan token must reject reconnect"
    );

    let failures = crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_cleanup_failed");
    assert_eq!(
        failures.len(),
        2,
        "both Target.closeTarget failures must be recorded in Provenance: {failures:?}"
    );
    assert!(
        failures.iter().any(|entry| {
            entry["method"] == "Target.closeTarget"
                && entry["target_id"] == error_tab
                && entry["error"]
                    .as_str()
                    .is_some_and(|msg| msg.contains("Target.closeTarget") && msg.contains("-32000"))
        }),
        "expected CDP error failure for {error_tab} in {failures:?}"
    );
    assert!(
        failures.iter().any(|entry| {
            entry["method"] == "Target.closeTarget"
                && entry["target_id"] == false_tab
                && entry["error"]
                    .as_str()
                    .is_some_and(|msg| msg.contains("success=false"))
        }),
        "expected success=false failure for {false_tab} in {failures:?}"
    );
}

/// A permit's wait counts against neither `timeout.navigation` nor
/// `timeout.handler`, `progress()` names both the wait (`waiting_for_permit` /
/// `domain_delay`) and the setting behind it (`politeness.domain.delay`), and
/// `CrawlContext.page`'s doc comment opens with its navigation rule in every
/// SDK (ADRs 0080, 0093, 0102 and 0117; #1479).
///
/// Covers: `story:11-1040`
#[test]
fn permit_wait_is_not_counted_against_timeouts_and_progress_names_wait_and_setting() {
    let env = TestEnv::new();
    let site = ProvingGround::start(&env, SEED).unwrap();
    env.user_configuration(&site.description().reaching());

    let host = "1.access-policy.test";
    let first_url = site.url(host, "/catalog/1");
    let second_url = site.url(host, "/catalog/3");

    let second_status: Arc<Mutex<Option<u16>>> = Arc::new(Mutex::new(None));

    let (report, observed_wait) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(
            super::options(&env).settings(
                Settings::new()
                    .set(fetch::TIER, fetch::Tier::Http)
                    .set(site_preferences::RESPECT_ROBOTS_TXT, false)
                    .set(timeout::NAVIGATION, Duration::from_millis(1_500))
                    .set(timeout::HANDLER, Duration::from_millis(1_500))
                    .set(
                        politeness::domain::DELAY,
                        Some(Duration::from_millis(3_500)),
                    ),
            ),
        )
        .await
        .unwrap();

        let mut crawl = Crawl::new();
        let page = crawl.label::<()>("page").unwrap();
        let second = second_url.clone();
        let status_slot = Arc::clone(&second_status);
        crawl
            .handle(&page, move |ctx: CrawlContext<()>| {
                let second = second.clone();
                let status_slot = Arc::clone(&status_slot);
                async move {
                    let response = ctx.page()?.goto(&second).await?;
                    *status_slot.lock().unwrap() = response.map(|r| r.status());
                    Ok(())
                }
            })
            .unwrap();

        let run = foxhound
            .start_crawl(&crawl, [Seed::new(&first_url, &page, ())])
            .await
            .unwrap();

        let (served, wait_seen) = tokio::join!(crawl.serve(&run), async {
            let mut stream = run.progress();
            let mut matched = None;
            while let Some(step) = stream.next().await {
                let step = step.unwrap();
                if let Some(in_flight) = &step.in_flight {
                    for req in in_flight {
                        if req.phase == InFlightPhase::WaitingForPermit
                            && let Some(waiting) = &req.waiting
                            && waiting.reason == "domain_delay"
                            && let Some(setting) = &waiting.setting
                            && setting.key == "politeness.domain.delay"
                        {
                            matched = Some((waiting.reason.clone(), setting.clone()));
                        }
                    }
                }
                if step.progress.last {
                    break;
                }
            }
            matched
        });

        foxhound.close().await.unwrap();
        (served.unwrap(), wait_seen)
    });

    assert_eq!(report.report.lifecycle, Lifecycle::Finished);
    assert_eq!(
        *second_status.lock().unwrap(),
        Some(200),
        "permit wait (3.5s) must not trigger timeout.navigation (1.5s) or timeout.handler (1.5s)"
    );
    let (reason, setting) = observed_wait
        .expect("progress() in_flight must name waiting_for_permit reason and setting");
    assert_eq!(reason, "domain_delay");
    assert_eq!(setting.key, "politeness.domain.delay");
    assert_eq!(setting.layer, SettingsLayer::Run);

    assert_crawl_context_page_doc_rule();
}

struct DebuggedProvingBrowser {
    site: ProvingGround,
    profile: tempfile::TempDir,
    browser: goodfetch_test_support::DebuggedBrowser,
    owner: LoopbackWs,
    original_tab: String,
}

impl DebuggedProvingBrowser {
    fn start(env: &TestEnv) -> Self {
        let cache = browser_cache_in_home(env).unwrap();
        let site = ProvingGround::start(env, SEED).unwrap();
        env.user_configuration(&site.description().reaching());
        let profile = tempfile::tempdir().unwrap();
        let access_addr = &site.description().resolve["access.test"];
        let policy_addr = &site.description().resolve["1.access-policy.test"];
        let browser = goodfetch_test_support::chrome_for_testing_debugged(
            env,
            &cache,
            profile.path(),
            [format!(
                "--host-resolver-rules=MAP access.test {access_addr}, MAP 1.access-policy.test {policy_addr}"
            )],
        )
        .unwrap();
        let mut owner = LoopbackWs::connect(&browser.url, "").unwrap();
        let original_tab = open_blank_tab(&mut owner, 1);
        Self {
            site,
            profile,
            browser,
            owner,
            original_tab,
        }
    }

    fn cdp_url_source(&self) -> goodfetch_protocol::settings::session_source::SessionSource {
        goodfetch_protocol::settings::session_source::SessionSource::CdpUrl {
            url: self.browser.url.clone(),
            headers: None,
            domains: Some(vec!["access.test".to_owned()]),
            exclusive: None,
        }
    }

    fn running_browser_source(
        &self,
    ) -> goodfetch_protocol::settings::session_source::SessionSource {
        goodfetch_protocol::settings::session_source::SessionSource::RunningBrowser {
            browser: goodfetch_protocol::settings::session_source::BrowserName::Chrome,
            domains: vec!["access.test".to_owned()],
            path: Some(self.profile.path().to_string_lossy().into_owned()),
        }
    }

    fn page_targets(&mut self, id: u64) -> Vec<Value> {
        page_target_infos(&mut self.owner, id)
    }

    fn hits(&self, host: &str, target: &str) -> usize {
        self.site
            .received_requests()
            .unwrap()
            .of_the_case()
            .filter(|req| req.host == host && req.target == target)
            .count()
    }
}

fn page_target_infos(ws: &mut LoopbackWs, id: u64) -> Vec<Value> {
    let reply = ws
        .cdp_call(id, None, "Target.getTargets", &json!({}))
        .unwrap();
    reply["result"]["targetInfos"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|info| info["type"] == "page")
        .cloned()
        .collect()
}

fn attach_session(ws: &mut LoopbackWs, id: u64, target_id: &str) -> Result<String, Value> {
    let reply = ws
        .cdp_call(
            id,
            None,
            "Target.attachToTarget",
            &json!({ "targetId": target_id, "flatten": true }),
        )
        .unwrap();
    reply["result"]["sessionId"]
        .as_str()
        .map(ToOwned::to_owned)
        .ok_or(reply)
}

fn eval_user_gesture(ws: &mut LoopbackWs, id: u64, sid: &str, expression: &str) -> Value {
    ws.cdp_call(
        id,
        Some(sid),
        "Runtime.evaluate",
        &json!({
            "expression": expression,
            "userGesture": true,
            "returnByValue": true,
        }),
    )
    .unwrap()
}

fn cdp_call_collect(
    ws: &mut LoopbackWs,
    id: u64,
    session_id: Option<&str>,
    method: &str,
    params: &Value,
    events: &mut Vec<Value>,
) -> std::io::Result<Value> {
    let mut frame = json!({ "id": id, "method": method, "params": params });
    if let Some(sid) = session_id {
        frame["sessionId"] = Value::String(sid.to_owned());
    }
    ws.send_text(&frame.to_string())?;
    loop {
        let text = ws.read_text()?;
        let parsed: Value = serde_json::from_str(&text)
            .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
        if parsed.get("id").and_then(Value::as_u64) == Some(id) {
            return Ok(parsed);
        }
        events.push(parsed);
    }
}

fn wait_for_ws_event<T>(
    ws: &mut LoopbackWs,
    events: &mut Vec<Value>,
    timeout: Duration,
    mut check: impl FnMut(&[Value]) -> Option<T>,
) -> Option<T> {
    if let Some(found) = check(events) {
        return Some(found);
    }
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            let _ = ws.stream.set_read_timeout(Some(Duration::from_secs(10)));
            return None;
        };
        if remaining.is_zero() {
            let _ = ws.stream.set_read_timeout(Some(Duration::from_secs(10)));
            return None;
        }
        let _ = ws.stream.set_read_timeout(Some(remaining));
        let Ok(text) = ws.read_text() else {
            let _ = ws.stream.set_read_timeout(Some(Duration::from_secs(10)));
            return None;
        };
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            events.push(parsed);
            if let Some(found) = check(events) {
                let _ = ws.stream.set_read_timeout(Some(Duration::from_secs(10)));
                return Some(found);
            }
        }
    }
}

fn enable_page_and_navigate_wait_load(
    ws: &mut LoopbackWs,
    id: &mut u64,
    sid: &str,
    url: &str,
    events: &mut Vec<Value>,
) -> Value {
    *id += 1;
    let _ = cdp_call_collect(ws, *id, Some(sid), "Page.enable", &json!({}), events).unwrap();
    let before = events.len();
    *id += 1;
    let nav = cdp_call_collect(
        ws,
        *id,
        Some(sid),
        "Page.navigate",
        &json!({ "url": url }),
        events,
    )
    .unwrap();
    if nav["result"]["errorText"].is_null() && nav["error"].is_null() {
        let loaded = wait_for_ws_event(ws, events, Duration::from_secs(5), |evts| {
            evts[before..].iter().find_map(|e| {
                (e.get("sessionId").and_then(Value::as_str) == Some(sid)
                    && e.get("method").and_then(Value::as_str) == Some("Page.loadEventFired"))
                .then_some(())
            })
        });
        assert!(
            loaded.is_some(),
            "Page.loadEventFired must arrive after Page.navigate to {url} on session {sid}: {nav}"
        );
    }
    nav
}

fn enable_discover_targets(ws: &mut LoopbackWs, id: &mut u64, events: &mut Vec<Value>) {
    *id += 1;
    let resp = cdp_call_collect(
        ws,
        *id,
        None,
        "Target.setDiscoverTargets",
        &json!({ "discover": true }),
        events,
    )
    .unwrap();
    assert!(resp.get("result").is_some(), "setDiscoverTargets: {resp}");
}

fn wait_for_created_popup(
    ws: &mut LoopbackWs,
    events: &mut Vec<Value>,
    start_idx: usize,
    opener: &str,
    timeout: Duration,
) -> Option<String> {
    wait_for_ws_event(ws, events, timeout, |evts| {
        evts[start_idx..].iter().find_map(|e| {
            if e.get("method").and_then(Value::as_str) != Some("Target.targetCreated") {
                return None;
            }
            let info = e.get("params")?.get("targetInfo")?;
            (info.get("openerId").and_then(Value::as_str) == Some(opener))
                .then(|| {
                    info.get("targetId")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                })
                .flatten()
        })
    })
}

fn wait_for_session_document_loaded(
    ws: &mut LoopbackWs,
    id: &mut u64,
    sid: &str,
    url_fragment: &str,
    require_title: bool,
    events: &mut Vec<Value>,
    timeout: Duration,
) -> bool {
    *id += 1;
    let _ = cdp_call_collect(ws, *id, Some(sid), "Page.enable", &json!({}), events).unwrap();
    let check_expr = format!(
        "(() => location.href.includes({url_fragment:?}) && document.readyState === 'complete' && (!{require_title} || document.title.length > 0))()"
    );
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let before = events.len();
        *id += 1;
        let eval = cdp_call_collect(
            ws,
            *id,
            Some(sid),
            "Runtime.evaluate",
            &json!({ "expression": check_expr, "returnByValue": true }),
            events,
        )
        .unwrap();
        if eval["result"]["result"]["value"] == json!(true) {
            return true;
        }
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        let fired = wait_for_ws_event(ws, events, remaining, |evts| {
            evts[before..].iter().find_map(|e| {
                (e.get("sessionId").and_then(Value::as_str) == Some(sid)
                    && matches!(
                        e.get("method").and_then(Value::as_str),
                        Some("Page.loadEventFired" | "Page.frameNavigated")
                    ))
                .then_some(())
            })
        });
        if fired.is_none() {
            return false;
        }
    }
}

fn wait_for_targets_destroyed(
    ws: &mut LoopbackWs,
    id: &mut u64,
    target_ids: &[&str],
    events: &mut Vec<Value>,
    timeout: Duration,
) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let before = events.len();
        *id += 1;
        let reply =
            cdp_call_collect(ws, *id, None, "Target.getTargets", &json!({}), events).unwrap();
        let still_live: Vec<&str> = reply["result"]["targetInfos"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["targetId"].as_str())
            .filter(|tid| target_ids.contains(tid))
            .collect();
        if still_live.is_empty() {
            return true;
        }
        let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return false;
        };
        if remaining.is_zero() {
            return false;
        }
        let destroyed = wait_for_ws_event(ws, events, remaining, |evts| {
            evts[before..].iter().find_map(|e| {
                (e.get("method").and_then(Value::as_str) == Some("Target.targetDestroyed")
                    && e["params"]["targetId"]
                        .as_str()
                        .is_some_and(|tid| still_live.contains(&tid)))
                .then_some(())
            })
        });
        if destroyed.is_none() {
            return false;
        }
    }
}

fn run_borrowed_crawl<T, F, Fut>(
    env: &TestEnv,
    source: goodfetch_protocol::settings::session_source::SessionSource,
    seed_url: &str,
    handler: F,
) -> (RunId, Lifecycle, Ending, Option<T>)
where
    T: Send + 'static,
    F: Fn(CrawlContext<()>, Arc<Mutex<Option<T>>>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>
        + Send
        + 'static,
{
    let observed: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
    let (run_id, lifecycle, ending) = real_time_runtime().block_on(async {
        let settings = Settings::new()
            .set(fetch::TIER, fetch::Tier::Browser)
            .set(crawl_settings::retry::MAX, 0_u64)
            .set(politeness::domain::DELAY, Some(Duration::ZERO));
        let foxhound = Foxhound::connect(super::options(env).settings(settings))
            .await
            .unwrap();
        let mut crawl = Crawl::new();
        let label_settings =
            Settings::new().set(goodfetch_foxhound::settings::session::SOURCE, Some(source));
        let label = crawl
            .label::<()>(LabelDeclaration::new("borrowed").settings(label_settings))
            .unwrap();
        let slot = Arc::clone(&observed);
        let handler = Arc::new(handler);
        crawl
            .handle(&label, move |ctx: CrawlContext<()>| {
                let slot = Arc::clone(&slot);
                let handler = Arc::clone(&handler);
                async move { handler(ctx, slot).await }
            })
            .unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(seed_url, &label, ())])
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        let outcome = run.outcomes().next().await.unwrap().unwrap();
        foxhound.close().await.unwrap();
        (
            report.report.run_id,
            report.report.lifecycle,
            outcome.ending,
        )
    });
    let value = observed.lock().unwrap().take();
    (run_id, lifecycle, ending, value)
}

/// Popup chains (`window.open` and nested popups) opened from a loan-created
/// tab on real Chromium are visible to the lent library during the loan, stay
/// under ADR 0089 D3 `Fetch`/`NavigationGate`, and close cleanly on both normal
/// return and handler error abort without leaking tabs.
/// Covers: `operation:page.lend`
#[test]
fn loan_popup_chains_are_visible_gated_and_closed_on_normal_and_error_teardown() {
    let env = TestEnv::new();
    let mut fixture = DebuggedProvingBrowser::start(&env);
    let seed_url = fixture.site.url("access.test", "/corpus/article");
    let off1_url = fixture.site.url("1.access-policy.test", "/catalog/1");
    let off2_url = fixture.site.url("1.access-policy.test", "/catalog/2");
    let popup1_url = fixture.site.url("access.test", "/corpus/article?p=1");
    let popup2_url = fixture.site.url("access.test", "/corpus/article?p=2");
    let err_popup_url = fixture.site.url("access.test", "/corpus/article?err=1");

    let initial_ids: std::collections::BTreeSet<String> = fixture
        .page_targets(2)
        .into_iter()
        .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
        .collect();

    // Case 1: Normal teardown with nested popup chain + off-scope popups.
    let (run1, life1, end1, obs1) = {
        let seed_for_nav = seed_url.clone();
        let off1 = off1_url.clone();
        let off2 = off2_url.clone();
        let pop1 = popup1_url.clone();
        let pop2 = popup2_url.clone();
        run_borrowed_crawl(
            &env,
            fixture.cdp_url_source(),
            &seed_url,
            move |ctx, slot| {
                let seed_for_nav = seed_for_nav.clone();
                let off1 = off1.clone();
                let off2 = off2.clone();
                let pop1 = pop1.clone();
                let pop2 = pop2.clone();
                async move {
                    let loan = ctx.page()?.lend().await?;
                    let loan_url = loan.url().to_owned();
                    let loan_auth = loan.headers()["Authorization"].clone();
                    let result = TaskTracker::new()
                        .spawn_blocking(move || {
                            let mut lib = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
                            let mut events = Vec::new();
                            let mut id = 20_u64;
                            enable_discover_targets(&mut lib, &mut id, &mut events);

                            let child = open_blank_tab(&mut lib, 1);
                            let child_sid = attach_session(&mut lib, 10, &child).unwrap();
                            let nav = enable_page_and_navigate_wait_load(
                                &mut lib,
                                &mut id,
                                &child_sid,
                                &seed_for_nav,
                                &mut events,
                            );
                            assert!(
                                nav["result"]["errorText"].is_null() && nav["error"].is_null(),
                                "loan_child nav: {nav}"
                            );

                            let before_off1 = events.len();
                            id += 1;
                            let _ = cdp_call_collect(
                                &mut lib,
                                id,
                                Some(&child_sid),
                                "Runtime.evaluate",
                                &json!({
                                    "expression": format!("Boolean(window.open({off1:?}, '_blank'))"),
                                    "userGesture": true,
                                    "returnByValue": true,
                                }),
                                &mut events,
                            )
                            .unwrap();
                            let _ = wait_for_created_popup(
                                &mut lib,
                                &mut events,
                                before_off1,
                                &child,
                                Duration::from_secs(4),
                            );

                            let before_pop1 = events.len();
                            id += 1;
                            let _ = cdp_call_collect(
                                &mut lib,
                                id,
                                Some(&child_sid),
                                "Runtime.evaluate",
                                &json!({
                                    "expression": format!("Boolean(window.open({pop1:?}, '_blank'))"),
                                    "userGesture": true,
                                    "returnByValue": true,
                                }),
                                &mut events,
                            )
                            .unwrap();
                            let popup1_tid = wait_for_created_popup(
                                &mut lib,
                                &mut events,
                                before_pop1,
                                &child,
                                Duration::from_secs(4),
                            );
                            let (popup1_attach_ok, popup2_tid) =
                                if let Some(ref p1_tid) = popup1_tid {
                                    id += 1;
                                    let attached = cdp_call_collect(
                                        &mut lib,
                                        id,
                                        None,
                                        "Target.attachToTarget",
                                        &json!({ "targetId": p1_tid, "flatten": true }),
                                        &mut events,
                                    )
                                    .unwrap();
                                    if let Some(p1_sid) = attached["result"]["sessionId"].as_str() {
                                        let p1_sid = p1_sid.to_owned();
                                        let p1_loaded = wait_for_session_document_loaded(
                                            &mut lib,
                                            &mut id,
                                            &p1_sid,
                                            "?p=1",
                                            true,
                                            &mut events,
                                            Duration::from_secs(4),
                                        );
                                        assert!(p1_loaded, "popup1 must load ?p=1");

                                        let before_off2 = events.len();
                                        id += 1;
                                        let _ = cdp_call_collect(
                                            &mut lib,
                                            id,
                                            Some(&p1_sid),
                                            "Runtime.evaluate",
                                            &json!({
                                                "expression": format!("Boolean(window.open({off2:?}, '_blank'))"),
                                                "userGesture": true,
                                                "returnByValue": true,
                                            }),
                                            &mut events,
                                        )
                                        .unwrap();
                                        let _ = wait_for_created_popup(
                                            &mut lib,
                                            &mut events,
                                            before_off2,
                                            p1_tid,
                                            Duration::from_secs(4),
                                        );

                                        let before_pop2 = events.len();
                                        id += 1;
                                        let _ = cdp_call_collect(
                                            &mut lib,
                                            id,
                                            Some(&p1_sid),
                                            "Runtime.evaluate",
                                            &json!({
                                                "expression": format!("Boolean(window.open({pop2:?}, '_blank'))"),
                                                "userGesture": true,
                                                "returnByValue": true,
                                            }),
                                            &mut events,
                                        )
                                        .unwrap();
                                        let nested_popup_target = wait_for_created_popup(
                                            &mut lib,
                                            &mut events,
                                            before_pop2,
                                            p1_tid,
                                            Duration::from_secs(4),
                                        );
                                        if let Some(ref p2) = nested_popup_target {
                                            id += 1;
                                            let p2_attached = cdp_call_collect(
                                                &mut lib,
                                                id,
                                                None,
                                                "Target.attachToTarget",
                                                &json!({ "targetId": p2, "flatten": true }),
                                                &mut events,
                                            )
                                            .unwrap();
                                            let nested_popup_session = p2_attached["result"]
                                                ["sessionId"]
                                                .as_str()
                                                .unwrap_or_else(|| {
                                                    panic!(
                                                        "lending must allow Target.attachToTarget on popup2 {p2}: {p2_attached}"
                                                    )
                                                });
                                            assert!(
                                                wait_for_session_document_loaded(
                                                    &mut lib,
                                                    &mut id,
                                                    nested_popup_session,
                                                    "?p=2",
                                                    false,
                                                    &mut events,
                                                    Duration::from_secs(4),
                                                ),
                                                "popup2 must load ?p=2"
                                            );
                                        }
                                        // Confirm both popups are visible in Target.getTargets.
                                        id += 1;
                                        let gt = cdp_call_collect(
                                            &mut lib,
                                            id,
                                            None,
                                            "Target.getTargets",
                                            &json!({}),
                                            &mut events,
                                        )
                                        .unwrap();
                                        let visible_ids: Vec<&str> = gt["result"]["targetInfos"]
                                            .as_array()
                                            .into_iter()
                                            .flatten()
                                            .filter_map(|t| t["targetId"].as_str())
                                            .collect();
                                        assert!(
                                            visible_ids.contains(&p1_tid.as_str()),
                                            "popup1 must appear in Target.getTargets: {visible_ids:?}"
                                        );
                                        if let Some(ref p2) = nested_popup_target {
                                            assert!(
                                                visible_ids.contains(&p2.as_str()),
                                                "popup2 must appear in Target.getTargets: {visible_ids:?}"
                                            );
                                        }
                                        (true, nested_popup_target)
                                    } else {
                                        (false, None)
                                    }
                                } else {
                                    (false, None)
                                };
                            (child, popup1_tid, popup1_attach_ok, popup2_tid)
                        })
                        .await
                        .unwrap();
                    *slot.lock().unwrap() = Some(result);
                    Ok(())
                }
            },
        )
    };
    assert_eq!(life1, Lifecycle::Finished);
    assert!(matches!(end1, Ending::Succeeded { .. }), "{end1:?}");
    let (child1, popup1_tid, popup1_attach_ok, popup2_tid) = obs1.unwrap();

    let after1 = fixture.page_targets(20);
    let leaked1: Vec<String> = after1
        .iter()
        .filter_map(|t| t["targetId"].as_str())
        .filter(|tid| !initial_ids.contains(*tid))
        .map(ToOwned::to_owned)
        .collect();
    let cleanup_failures1 =
        crate::fetch_tiers::provenance(&env, run1.as_str(), "lent_cleanup_failed");

    // Case 2: Handler error-abort teardown with loan tab + popup.
    let (run2, life2, end2, obs2) = {
        let seed_for_nav = seed_url.clone();
        let err_pop = err_popup_url.clone();
        run_borrowed_crawl(
            &env,
            fixture.cdp_url_source(),
            &seed_url,
            move |ctx, slot| {
                let seed_for_nav = seed_for_nav.clone();
                let err_pop = err_pop.clone();
                async move {
                    let loan = ctx.page()?.lend().await?;
                    let loan_url = loan.url().to_owned();
                    let loan_auth = loan.headers()["Authorization"].clone();
                    let result = TaskTracker::new()
                        .spawn_blocking(move || {
                            let mut lib = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
                            let mut events = Vec::new();
                            let mut id = 20_u64;
                            enable_discover_targets(&mut lib, &mut id, &mut events);

                            let child = open_blank_tab(&mut lib, 1);
                            let child_sid = attach_session(&mut lib, 10, &child).unwrap();
                            let nav = enable_page_and_navigate_wait_load(
                                &mut lib,
                                &mut id,
                                &child_sid,
                                &seed_for_nav,
                                &mut events,
                            );
                            assert!(
                                nav["result"]["errorText"].is_null() && nav["error"].is_null(),
                                "err loan_child nav: {nav}"
                            );
                            let before_err_pop = events.len();
                            id += 1;
                            let _ = cdp_call_collect(
                                &mut lib,
                                id,
                                Some(&child_sid),
                                "Runtime.evaluate",
                                &json!({
                                    "expression": format!("Boolean(window.open({err_pop:?}, '_blank'))"),
                                    "userGesture": true,
                                    "returnByValue": true,
                                }),
                                &mut events,
                            )
                            .unwrap();
                            let abort_popup_target = wait_for_created_popup(
                                &mut lib,
                                &mut events,
                                before_err_pop,
                                &child,
                                Duration::from_secs(4),
                            );
                            if let Some(ref tid) = abort_popup_target {
                                id += 1;
                                let attached = cdp_call_collect(
                                    &mut lib,
                                    id,
                                    None,
                                    "Target.attachToTarget",
                                    &json!({ "targetId": tid, "flatten": true }),
                                    &mut events,
                                )
                                .unwrap();
                                let psid = attached["result"]["sessionId"]
                                    .as_str()
                                    .unwrap_or_else(|| {
                                        panic!(
                                            "lending must allow Target.attachToTarget on err popup {tid}: {attached}"
                                        )
                                    });
                                assert!(
                                    wait_for_session_document_loaded(
                                        &mut lib,
                                        &mut id,
                                        psid,
                                        "?err=1",
                                        false,
                                        &mut events,
                                        Duration::from_secs(4),
                                    ),
                                    "err popup must load ?err=1"
                                );
                            }
                            (child, abort_popup_target)
                        })
                        .await
                        .unwrap();
                    *slot.lock().unwrap() = Some(result);
                    Err(ctx.retry("intentional handler abort during loan"))
                }
            },
        )
    };
    assert_eq!(life2, Lifecycle::Finished);
    assert!(matches!(end2, Ending::Failed { .. }), "{end2:?}");
    let (child2, err_popup_tid) = obs2.unwrap();
    let after2 = fixture.page_targets(30);
    let leaked2: Vec<String> = after2
        .iter()
        .filter_map(|t| t["targetId"].as_str())
        .filter(|tid| !initial_ids.contains(*tid))
        .map(ToOwned::to_owned)
        .collect();
    let cleanup_failures2 =
        crate::fetch_tiers::provenance(&env, run2.as_str(), "lent_cleanup_failed");
    let off1_hits = fixture.hits("1.access-policy.test", "/catalog/1");
    let off2_hits = fixture.hits("1.access-policy.test", "/catalog/2");
    fixture.browser.process.stop().unwrap();

    assert!(
        popup1_tid.is_some(),
        "lending must expose popup1 opened from loan_child {child1} in Target.getTargets"
    );
    assert!(
        popup1_attach_ok,
        "lending must allow Target.attachToTarget on popup1 {popup1_tid:?}"
    );
    assert!(
        popup2_tid.is_some(),
        "lending must expose nested popup2 opened from popup1 in Target.getTargets"
    );
    assert_eq!(
        off1_hits, 0,
        "ADR 0089 D3: off-scope popup1 must not hit site"
    );
    assert_eq!(
        off2_hits, 0,
        "ADR 0089 D3: nested off-scope popup2 must not hit site"
    );
    assert!(
        leaked1.is_empty(),
        "normal loan teardown must close loan_child {child1} and all popup descendants: leaked={leaked1:?}"
    );
    assert!(
        cleanup_failures1.is_empty(),
        "normal popup-chain teardown must record no cleanup failures: {cleanup_failures1:?}"
    );
    assert!(
        err_popup_tid.is_some(),
        "lending must expose popup opened from loan_child {child2} before error abort"
    );
    assert!(
        leaked2.is_empty(),
        "error-abort loan teardown must close loan_child {child2} and its popup {err_popup_tid:?}: leaked={leaked2:?}"
    );
    assert!(
        cleanup_failures2.is_empty(),
        "error-abort popup teardown must record no cleanup failures: {cleanup_failures2:?}"
    );
    assert!(
        after2.iter().any(|t| t["targetId"] == fixture.original_tab),
        "owner preexisting tab must survive both loans"
    );
}

/// `<a target="_blank">` (Chrome default implicit `noopener`) and explicit
/// `window.open(..., "noopener")` from a lent page or loan-created tab must
/// complete ADR 0089 D3 `Fetch`/`NavigationGate` adoption during the loan,
/// block off-scope URLs with zero server hits even after disconnect, and close
/// loan-tab popups cleanly on teardown.
/// Covers: `operation:page.lend`
#[test]
fn loan_target_blank_and_noopener_popups_complete_d3_adoption_and_close_on_teardown() {
    let env = TestEnv::new();
    let mut fixture = DebuggedProvingBrowser::start(&env);
    let seed_url = fixture.site.url("access.test", "/corpus/article");
    let lent_off_url = fixture.site.url("1.access-policy.test", "/catalog/5");
    let blank_off_url = fixture.site.url("1.access-policy.test", "/catalog/6");
    let noopener_off_url = fixture.site.url("1.access-policy.test", "/catalog/7");
    let blank_in_url = fixture.site.url("access.test", "/corpus/article?blank=1");

    let initial_ids: std::collections::BTreeSet<String> = fixture
        .page_targets(2)
        .into_iter()
        .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
        .collect();

    let (run_id, lifecycle, ending, obs) = {
        let seed_for_nav = seed_url.clone();
        let lent_off = lent_off_url.clone();
        let blank_off = blank_off_url.clone();
        let noopener_off = noopener_off_url.clone();
        let blank_in = blank_in_url.clone();
        run_borrowed_crawl(
            &env,
            fixture.cdp_url_source(),
            &seed_url,
            move |ctx, slot| {
                let seed_for_nav = seed_for_nav.clone();
                let lent_off = lent_off.clone();
                let blank_off = blank_off.clone();
                let noopener_off = noopener_off.clone();
                let blank_in = blank_in.clone();
                async move {
                    let loan = ctx.page()?.lend().await?;
                    let loan_url = loan.url().to_owned();
                    let loan_auth = loan.headers()["Authorization"].clone();
                    let result = TaskTracker::new()
                    .spawn_blocking(move || {
                        let mut lib = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
                        let mut events = Vec::new();
                        let mut id = 30_u64;
                        enable_discover_targets(&mut lib, &mut id, &mut events);

                        let lent_targets = page_target_infos(&mut lib, 1);
                        let lent_tid = lent_targets[0]["targetId"].as_str().unwrap().to_owned();
                        let lent_session = attach_session(&mut lib, 2, &lent_tid).unwrap();
                        // Trigger <a target="_blank"> directly from the lent page.
                        let lent_click = eval_user_gesture(
                            &mut lib,
                            3,
                            &lent_session,
                            &format!(
                                "(() => {{ const a = document.createElement('a'); a.href = {lent_off:?}; a.target = '_blank'; (document.body || document.documentElement).appendChild(a); a.click(); return true; }})()"
                            ),
                        );
                        assert_eq!(lent_click["result"]["result"]["value"], json!(true), "{lent_click}");

                        // Create a loan tab, wait for its in-scope document to load via Page.loadEventFired,
                        // and open implicit + explicit noopener tabs under separate user gestures.
                        let child = open_blank_tab(&mut lib, 10);
                        let child_sid = attach_session(&mut lib, 20, &child).unwrap();
                        let nav = enable_page_and_navigate_wait_load(
                            &mut lib,
                            &mut id,
                            &child_sid,
                            &seed_for_nav,
                            &mut events,
                        );
                        assert!(
                            nav["result"]["errorText"].is_null() && nav["error"].is_null(),
                            "loan_child nav: {nav}"
                        );

                        let before_click1 = events.len();
                        id += 1;
                        let click1 = cdp_call_collect(
                            &mut lib,
                            id,
                            Some(&child_sid),
                            "Runtime.evaluate",
                            &json!({
                                "expression": format!(
                                    "(() => {{ const a = document.createElement('a'); a.href = {blank_off:?}; a.target = '_blank'; document.body.appendChild(a); a.click(); return true; }})()"
                                ),
                                "userGesture": true,
                                "returnByValue": true,
                            }),
                            &mut events,
                        )
                        .unwrap();
                        assert_eq!(click1["result"]["result"]["value"], json!(true), "{click1}");
                        let _ = wait_for_created_popup(
                            &mut lib,
                            &mut events,
                            before_click1,
                            &child,
                            Duration::from_secs(4),
                        );

                        let before_open2 = events.len();
                        id += 1;
                        let open2 = cdp_call_collect(
                            &mut lib,
                            id,
                            Some(&child_sid),
                            "Runtime.evaluate",
                            &json!({
                                "expression": format!("(() => {{ window.open({noopener_off:?}, '_blank', 'noopener'); return true; }})()"),
                                "userGesture": true,
                                "returnByValue": true,
                            }),
                            &mut events,
                        )
                        .unwrap();
                        assert_eq!(open2["result"]["result"]["value"], json!(true), "{open2}");
                        let _ = wait_for_created_popup(
                            &mut lib,
                            &mut events,
                            before_open2,
                            &child,
                            Duration::from_secs(4),
                        );

                        let before_click3 = events.len();
                        id += 1;
                        let click3 = cdp_call_collect(
                            &mut lib,
                            id,
                            Some(&child_sid),
                            "Runtime.evaluate",
                            &json!({
                                "expression": format!(
                                    "(() => {{ const a = document.createElement('a'); a.href = {blank_in:?}; a.target = '_blank'; document.body.appendChild(a); a.click(); return true; }})()"
                                ),
                                "userGesture": true,
                                "returnByValue": true,
                            }),
                            &mut events,
                        )
                        .unwrap();
                        assert_eq!(click3["result"]["result"]["value"], json!(true), "{click3}");
                        let blank_in_tid = wait_for_created_popup(
                            &mut lib,
                            &mut events,
                            before_click3,
                            &child,
                            Duration::from_secs(4),
                        );
                        let loaded_blank_in = if let Some(ref tid) = blank_in_tid {
                            id += 1;
                            let attached = cdp_call_collect(
                                &mut lib,
                                id,
                                None,
                                "Target.attachToTarget",
                                &json!({ "targetId": tid, "flatten": true }),
                                &mut events,
                            )
                            .unwrap();
                            attached["result"]["sessionId"]
                                .as_str()
                                .is_some_and(|sid| {
                                    wait_for_session_document_loaded(
                                        &mut lib,
                                        &mut id,
                                        sid,
                                        "?blank=1",
                                        true,
                                        &mut events,
                                        Duration::from_secs(4),
                                    )
                                })
                        } else {
                            false
                        };
                        let child_popups: Vec<String> = page_target_infos(&mut lib, 500)
                            .into_iter()
                            .filter(|t| t["openerId"] == child)
                            .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
                            .collect();
                        let lent_popups: Vec<String> = page_target_infos(&mut lib, 501)
                            .into_iter()
                            .filter(|t| t["openerId"] == lent_tid)
                            .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
                            .collect();
                        (child, loaded_blank_in, child_popups, lent_popups)
                    })
                    .await
                    .unwrap();
                    *slot.lock().unwrap() = Some(result);
                    Ok(())
                }
            },
        )
    };
    assert_eq!(lifecycle, Lifecycle::Finished);
    assert!(matches!(ending, Ending::Succeeded { .. }), "{ending:?}");
    let (child, blank_in_loaded_during_loan, child_popups, lent_popups) = obs.unwrap();

    let after_targets = fixture.page_targets(50);
    let lent_off_hits = fixture.hits("1.access-policy.test", "/catalog/5");
    let blank_off_hits = fixture.hits("1.access-policy.test", "/catalog/6");
    let noopener_off_hits = fixture.hits("1.access-policy.test", "/catalog/7");
    let blank_in_hits = fixture.hits("access.test", "/corpus/article?blank=1");
    let cleanup_failures =
        crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_cleanup_failed");
    fixture.browser.process.stop().unwrap();

    let leaked_child_tabs: Vec<String> = after_targets
        .iter()
        .filter_map(|t| t["targetId"].as_str())
        .filter(|tid| {
            *tid == child
                || child_popups.iter().any(|p| p == tid)
                || (!initial_ids.contains(*tid) && !lent_popups.iter().any(|p| p == tid))
        })
        .map(ToOwned::to_owned)
        .collect();

    assert!(
        blank_in_loaded_during_loan,
        "in-scope <a target=_blank> popup must complete adoption and load during the loan (not stall in waitingForDebugger)"
    );
    assert_eq!(
        child_popups.len(),
        3,
        "lending must track all 3 loan_child noopener popups during loan: {child_popups:?}"
    );
    assert_eq!(
        lent_off_hits, 0,
        "ADR 0089 D3: <a target=_blank> off-scope popup from lent page must not reach site"
    );
    assert_eq!(
        blank_off_hits, 0,
        "ADR 0089 D3: <a target=_blank> off-scope popup from loan_child must not reach site"
    );
    assert_eq!(
        noopener_off_hits, 0,
        "ADR 0089 D3: window.open(..., noopener) off-scope popup must not reach site"
    );
    assert!(
        blank_in_hits >= 1,
        "in-scope <a target=_blank> popup must reach allowed site"
    );
    assert!(
        leaked_child_tabs.is_empty(),
        "loan_child and all 3 noopener popups must close on loan teardown: leaked={leaked_child_tabs:?}"
    );
    assert!(
        cleanup_failures.is_empty(),
        "noopener popup teardown must record no cleanup failures: {cleanup_failures:?}"
    );
}

/// Direct `Target.createTarget({ url: "<non-blank>" })` on a lent page must
/// enforce ADR 0089 D3 (`Fetch`/`NavigationGate`) before Chrome starts
/// navigating, blocking off-scope URLs with 0 server hits while keeping
/// in-scope `Target.createTarget({ url })` working.
/// Covers: `operation:page.lend`
#[test]
fn direct_create_target_url_enforces_d3_for_off_scope_and_loads_in_scope() {
    let env = TestEnv::new();
    let mut fixture = DebuggedProvingBrowser::start(&env);
    let seed_url = fixture.site.url("access.test", "/corpus/article");
    let direct_off_url = fixture.site.url("1.access-policy.test", "/catalog/8");
    let rapid_off_url = fixture.site.url("1.access-policy.test", "/catalog/9");
    let direct_in_url = fixture.site.url("access.test", "/corpus/article?direct=1");

    let initial_ids: std::collections::BTreeSet<String> = fixture
        .page_targets(2)
        .into_iter()
        .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
        .collect();

    let (run_id, lifecycle, ending, obs) = {
        let direct_off = direct_off_url.clone();
        let rapid_off = rapid_off_url.clone();
        let direct_in = direct_in_url.clone();
        run_borrowed_crawl(
            &env,
            fixture.cdp_url_source(),
            &seed_url,
            move |ctx, slot| {
                let direct_off = direct_off.clone();
                let rapid_off = rapid_off.clone();
                let direct_in = direct_in.clone();
                async move {
                    let loan = ctx.page()?.lend().await?;
                    let loan_url = loan.url().to_owned();
                    let loan_auth = loan.headers()["Authorization"].clone();
                    let result = TaskTracker::new()
                        .spawn_blocking(move || {
                            let mut lib = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
                            let off_created = lib
                                .cdp_call(
                                    1,
                                    None,
                                    "Target.createTarget",
                                    &json!({ "url": direct_off }),
                                )
                                .unwrap();
                            let off_tid = off_created["result"]["targetId"]
                                .as_str()
                                .unwrap()
                                .to_owned();
                            let in_created = lib
                                .cdp_call(
                                    2,
                                    None,
                                    "Target.createTarget",
                                    &json!({ "url": direct_in }),
                                )
                                .unwrap();
                            let in_tid = in_created["result"]["targetId"]
                                .as_str()
                                .unwrap()
                                .to_owned();
                            let mut events = Vec::new();
                            let mut id = 10_u64;
                            let in_session = attach_session(&mut lib, 3, &in_tid).unwrap();
                            let in_loaded = wait_for_session_document_loaded(
                                &mut lib,
                                &mut id,
                                &in_session,
                                "?direct=1",
                                true,
                                &mut events,
                                Duration::from_secs(4),
                            );

                            let mut rapid_errs = Vec::new();
                            for idx in 0..5_u64 {
                                let tab = open_blank_tab(&mut lib, 200 + idx * 10);
                                let (err, _) =
                                    attach_and_navigate(&mut lib, 201 + idx * 10, &tab, &rapid_off);
                                rapid_errs.push(err);
                            }
                            (off_tid, in_tid, in_loaded, rapid_errs)
                        })
                        .await
                        .unwrap();
                    *slot.lock().unwrap() = Some(result);
                    Ok(())
                }
            },
        )
    };
    assert_eq!(lifecycle, Lifecycle::Finished);
    assert!(matches!(ending, Ending::Succeeded { .. }), "{ending:?}");
    let (off_tid, in_tid, in_loaded, rapid_errs) = obs.unwrap();

    let after = fixture.page_targets(40);
    let leaked: Vec<String> = after
        .iter()
        .filter_map(|t| t["targetId"].as_str())
        .filter(|tid| !initial_ids.contains(*tid))
        .map(ToOwned::to_owned)
        .collect();
    let direct_off_hits = fixture.hits("1.access-policy.test", "/catalog/8");
    let rapid_off_hits = fixture.hits("1.access-policy.test", "/catalog/9");
    let direct_in_hits = fixture.hits("access.test", "/corpus/article?direct=1");
    let cleanup_failures =
        crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_cleanup_failed");
    fixture.browser.process.stop().unwrap();

    assert_eq!(
        direct_off_hits, 0,
        "ADR 0089 D3: direct Target.createTarget({{url: off-scope}}) must never hit site (tid={off_tid})"
    );
    assert!(
        in_loaded && direct_in_hits >= 1,
        "in-scope Target.createTarget({{url}}) must still load cleanly (tid={in_tid}, hits={direct_in_hits})"
    );
    assert_eq!(
        rapid_off_hits, 0,
        "rapid Target.createTarget(about:blank)+Page.navigate off-scope must never hit site"
    );
    for (idx, err) in rapid_errs.iter().enumerate() {
        assert_eq!(
            err.as_deref(),
            Some("net::ERR_BLOCKED_BY_CLIENT"),
            "rapid tab {idx} must be blocked by client"
        );
    }
    assert!(
        leaked.is_empty(),
        "all Target.createTarget tabs must close on loan teardown: leaked={leaked:?}"
    );
    assert!(
        cleanup_failures.is_empty(),
        "teardown must record no cleanup failures: {cleanup_failures:?}"
    );
}

/// Loan tabs closed early via `window.close()` or externally via
/// `Target.closeTarget` before loan teardown must be pruned without emitting
/// spurious `lent_cleanup_failed` Provenance entries, while still-open loan
/// tabs still close cleanly.
/// Covers: `operation:page.lend`
#[test]
fn early_closed_loan_tabs_produce_no_spurious_cleanup_failure() {
    let env = TestEnv::new();
    let mut fixture = DebuggedProvingBrowser::start(&env);
    let seed_url = fixture.site.url("access.test", "/corpus/article");
    let self_close_url = fixture
        .site
        .url("access.test", "/corpus/article?selfclose=1");

    let initial_ids: std::collections::BTreeSet<String> = fixture
        .page_targets(2)
        .into_iter()
        .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
        .collect();

    let (run_id, lifecycle, ending, obs) = {
        let owner_ws_url = fixture.browser.url.clone();
        let seed_for_nav = seed_url.clone();
        let self_close = self_close_url.clone();
        run_borrowed_crawl(
            &env,
            fixture.cdp_url_source(),
            &seed_url,
            move |ctx, slot| {
                let owner_ws_url = owner_ws_url.clone();
                let seed_for_nav = seed_for_nav.clone();
                let self_close = self_close.clone();
                async move {
                    let loan = ctx.page()?.lend().await?;
                    let loan_url = loan.url().to_owned();
                    let loan_auth = loan.headers()["Authorization"].clone();
                    let result = TaskTracker::new()
                        .spawn_blocking(move || {
                            let mut lib = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
                            let mut ext = LoopbackWs::connect(&owner_ws_url, "").unwrap();
                            let mut lib_events = Vec::new();
                            let mut ext_events = Vec::new();
                            let mut id = 30_u64;
                            let mut ext_id = 30_u64;
                            enable_discover_targets(&mut lib, &mut id, &mut lib_events);
                            enable_discover_targets(&mut ext, &mut ext_id, &mut ext_events);

                            // Tab 1: closed externally with Runtime.enable active.
                            let ext_tab = open_blank_tab(&mut lib, 1);
                            let ext_session = attach_session(&mut lib, 2, &ext_tab).unwrap();
                            let _ = lib
                                .cdp_call(3, Some(&ext_session), "Runtime.enable", &json!({}))
                                .unwrap();
                            let close_res = cdp_call_collect(
                                &mut ext,
                                10,
                                None,
                                "Target.closeTarget",
                                &json!({ "targetId": ext_tab }),
                                &mut ext_events,
                            )
                            .unwrap();
                            assert_eq!(close_res["result"]["success"], json!(true), "{close_res}");

                            // Tab 2: stays open, opens a popup that closes itself with window.close().
                            let stay_tab = open_blank_tab(&mut lib, 20);
                            let stay_sid = attach_session(&mut lib, 25, &stay_tab).unwrap();
                            let nav = enable_page_and_navigate_wait_load(
                                &mut lib,
                                &mut id,
                                &stay_sid,
                                &seed_for_nav,
                                &mut lib_events,
                            );
                            assert!(
                                nav["result"]["errorText"].is_null() && nav["error"].is_null(),
                                "stay_tab nav: {nav}"
                            );
                            let before_self = lib_events.len();
                            id += 1;
                            let _ = cdp_call_collect(
                                &mut lib,
                                id,
                                Some(&stay_sid),
                                "Runtime.evaluate",
                                &json!({
                                    "expression": format!("window.open({self_close:?}, '_blank'); true"),
                                    "userGesture": true,
                                    "returnByValue": true,
                                }),
                                &mut lib_events,
                            )
                            .unwrap();
                            let self_tab = wait_for_created_popup(
                                &mut lib,
                                &mut lib_events,
                                before_self,
                                &stay_tab,
                                Duration::from_secs(4),
                            )
                            .expect(
                                "self-closing popup must become visible before closing itself",
                            );
                            let self_sid = attach_session(&mut lib, 100, &self_tab).unwrap();
                            assert!(
                                wait_for_session_document_loaded(
                                    &mut lib,
                                    &mut id,
                                    &self_sid,
                                    "?selfclose=1",
                                    false,
                                    &mut lib_events,
                                    Duration::from_secs(4),
                                ),
                                "self-closing popup must load ?selfclose=1 before closing itself"
                            );
                            let _ = eval_user_gesture(
                                &mut lib,
                                101,
                                &self_sid,
                                "window.close(); true",
                            );

                            // Wait via event-driven Target.targetDestroyed until Chrome confirms both tabs are gone.
                            let mut poll_id = 200_u64;
                            let gone = wait_for_targets_destroyed(
                                &mut ext,
                                &mut poll_id,
                                &[ext_tab.as_str(), self_tab.as_str()],
                                &mut ext_events,
                                Duration::from_secs(4),
                            );
                            assert!(
                                gone,
                                "early-closed tabs must disappear before teardown"
                            );
                            (ext_tab, self_tab, stay_tab)
                        })
                        .await
                        .unwrap();
                    *slot.lock().unwrap() = Some(result);
                    Ok(())
                }
            },
        )
    };
    assert_eq!(lifecycle, Lifecycle::Finished);
    assert!(matches!(ending, Ending::Succeeded { .. }), "{ending:?}");
    let (_ext_tab, _self_tab, stay_tab) = obs.unwrap();

    let after = fixture.page_targets(40);
    let leaked: Vec<String> = after
        .iter()
        .filter_map(|t| t["targetId"].as_str())
        .filter(|tid| !initial_ids.contains(*tid))
        .map(ToOwned::to_owned)
        .collect();
    let cleanup_failures =
        crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_cleanup_failed");
    fixture.browser.process.stop().unwrap();

    assert!(
        leaked.is_empty(),
        "still-open loan tab {stay_tab} must close on teardown: leaked={leaked:?}"
    );
    assert!(
        cleanup_failures.is_empty(),
        "early externally-closed and window.close() loan tabs must emit 0 lent_cleanup_failed: {cleanup_failures:?}"
    );
    assert!(
        after.iter().any(|t| t["targetId"] == fixture.original_tab),
        "owner preexisting tab must survive"
    );
}

async fn probe_running_browser_loan_tab(
    loan_url: String,
    loan_auth: String,
    off_url: String,
    in_url: String,
) -> (String, Result<String, Value>, Option<String>, bool) {
    TaskTracker::new()
        .spawn_blocking(move || {
            let mut lib = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
            let tab = open_blank_tab(&mut lib, 1);
            let sid = attach_session(&mut lib, 2, &tab);
            let (off_err, in_ok) = match &sid {
                Ok(sid) => {
                    let off_nav = lib
                        .cdp_call(3, Some(sid), "Page.navigate", &json!({ "url": off_url }))
                        .unwrap();
                    let off_err = off_nav["result"]["errorText"]
                        .as_str()
                        .map(ToOwned::to_owned);
                    let in_nav = lib
                        .cdp_call(4, Some(sid), "Page.navigate", &json!({ "url": in_url }))
                        .unwrap();
                    let in_ok =
                        in_nav["result"]["errorText"].is_null() && in_nav["error"].is_null();
                    (off_err, in_ok)
                }
                Err(_) => (None, false),
            };
            let closed = lib.cdp_call(10, None, "Browser.close", &json!({})).unwrap();
            assert_eq!(closed["result"], json!({}), "{closed}");
            (tab, sid, off_err, in_ok)
        })
        .await
        .unwrap()
}

/// On a shared `SessionSource::RunningBrowser`, sequential Session 1 -> close
/// -> Session 2 reuse AND concurrent Session 3 + Session 4 reuse must route
/// each Session's `LentTab` and popups to the owning Session instead of a
/// closed or unrelated Session's `Popups` handler.
/// Covers: `operation:page.lend`
#[test]
fn running_browser_sequential_and_concurrent_sessions_route_loan_tabs_to_owning_session() {
    let env = TestEnv::new();
    let mut fixture = DebuggedProvingBrowser::start(&env);
    let run_state_key = secrecy::SecretString::from(data_encoding::BASE64.encode(&[0x42_u8; 32]));
    goodfetch_engine::secrets::write_secret_file(
        &env.home().join(goodfetch_protocol::home::SECRET_FILES),
        "run-state-key",
        &run_state_key,
    )
    .unwrap();
    env.append_user_configuration(&format!(
        "run_state.key_reference = \"{}\"\n",
        goodfetch_protocol::secrets::KEY_REFERENCE_IN_FILE,
    ));
    let source = fixture.running_browser_source();
    let in_scope_s2 = fixture.site.url("access.test", "/corpus/article?rb=2");
    let off_scope_s2 = fixture.site.url("1.access-policy.test", "/catalog/10");
    let in_scope_s4 = fixture.site.url("access.test", "/corpus/article?rb=4");
    let off_scope_s4 = fixture.site.url("1.access-policy.test", "/catalog/11");

    let initial_ids: std::collections::BTreeSet<String> = fixture
        .page_targets(2)
        .into_iter()
        .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
        .collect();

    let (run_id, s2_res, s4_res) = real_time_runtime().block_on(async {
        let foxhound = Foxhound::connect(super::options(&env)).await.unwrap();
        let run = foxhound.start().await.unwrap();
        let run_id = run.id().clone();

        // Sequential: Session 1 opens a page, then closes.
        let s1 = run
            .new_session()
            .source(Some(source.clone()))
            .await
            .unwrap();
        let _p1 = s1.new_page().await.unwrap();
        s1.close().await.unwrap();

        // Session 2 reuses the shared RunningBrowser, lends its page, creates a tab + popup.
        let s2 = run
            .new_session()
            .source(Some(source.clone()))
            .await
            .unwrap();
        let p2 = s2.new_page().await.unwrap();
        let loan2 = p2.lend().await.unwrap();
        let s2_res = probe_running_browser_loan_tab(
            loan2.url().to_owned(),
            loan2.headers()["Authorization"].clone(),
            off_scope_s2.clone(),
            in_scope_s2.clone(),
        )
        .await;
        s2.close().await.unwrap();

        // Concurrent: Session 3 stays open while Session 4 lends its page and creates a tab.
        let s3 = run
            .new_session()
            .source(Some(source.clone()))
            .await
            .unwrap();
        let _p3 = s3.new_page().await.unwrap();
        let s4 = run.new_session().source(Some(source)).await.unwrap();
        let p4 = s4.new_page().await.unwrap();
        let loan4 = p4.lend().await.unwrap();
        let s4_res = probe_running_browser_loan_tab(
            loan4.url().to_owned(),
            loan4.headers()["Authorization"].clone(),
            off_scope_s4.clone(),
            in_scope_s4.clone(),
        )
        .await;
        s4.close().await.unwrap();
        s3.close().await.unwrap();

        run.finish().await.unwrap();
        foxhound.close().await.unwrap();
        (run_id, s2_res, s4_res)
    });

    let after = fixture.page_targets(50);
    let leaked: Vec<String> = after
        .iter()
        .filter_map(|t| t["targetId"].as_str())
        .filter(|tid| !initial_ids.contains(*tid))
        .map(ToOwned::to_owned)
        .collect();
    let off2_hits = fixture.hits("1.access-policy.test", "/catalog/10");
    let off4_hits = fixture.hits("1.access-policy.test", "/catalog/11");
    let cleanup_failures =
        crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_cleanup_failed");
    fixture.browser.process.stop().unwrap();

    let (s2_tab, s2_attach, s2_off_err, s2_in_ok) = s2_res;
    let (s4_tab, s4_attach, s4_off_err, s4_in_ok) = s4_res;
    assert!(
        s2_attach.is_ok(),
        "Session 2 loan tab {s2_tab} on shared RunningBrowser must not be killed by closed Session 1: {s2_attach:?}"
    );
    assert_eq!(
        s2_off_err.as_deref(),
        Some("net::ERR_BLOCKED_BY_CLIENT"),
        "Session 2 loan tab must stay gated by Session 2's domain policy"
    );
    assert!(s2_in_ok, "Session 2 in-scope navigation must succeed");
    assert_eq!(
        off2_hits, 0,
        "Session 2 off-scope navigation must not hit site"
    );

    assert!(
        s4_attach.is_ok(),
        "concurrent Session 4 loan tab {s4_tab} on shared RunningBrowser must route to Session 4: {s4_attach:?}"
    );
    assert_eq!(
        s4_off_err.as_deref(),
        Some("net::ERR_BLOCKED_BY_CLIENT"),
        "Session 4 loan tab must stay gated by Session 4's domain policy"
    );
    assert!(s4_in_ok, "Session 4 in-scope navigation must succeed");
    assert_eq!(
        off4_hits, 0,
        "Session 4 off-scope navigation must not hit site"
    );

    assert!(
        leaked.is_empty(),
        "all RunningBrowser loan tabs must close cleanly: leaked={leaked:?}"
    );
    assert!(
        cleanup_failures.is_empty(),
        "RunningBrowser multi-Session loans must record 0 cleanup failures: {cleanup_failures:?}"
    );
    assert!(
        after.iter().any(|t| t["targetId"] == fixture.original_tab),
        "owner preexisting tab must survive"
    );
}

fn run_borrowed_crawl_with_egress<T, F, Fut>(
    env: &TestEnv,
    source: goodfetch_protocol::settings::session_source::SessionSource,
    allowed_domains: Option<Vec<String>>,
    seed_url: &str,
    handler: F,
) -> (RunId, Lifecycle, Ending, Option<T>)
where
    T: Send + 'static,
    F: Fn(CrawlContext<()>, Arc<Mutex<Option<T>>>) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<(), Box<dyn std::error::Error + Send + Sync>>>
        + Send
        + 'static,
{
    let observed: Arc<Mutex<Option<T>>> = Arc::new(Mutex::new(None));
    let (run_id, lifecycle, ending) = real_time_runtime().block_on(async {
        let mut settings = Settings::new()
            .set(fetch::TIER, fetch::Tier::Browser)
            .set(crawl_settings::retry::MAX, 0_u64)
            .set(politeness::domain::DELAY, Some(Duration::ZERO));
        if let Some(domains) = allowed_domains {
            settings = settings.set(
                goodfetch_foxhound::settings::egress::ALLOWED_DOMAINS,
                domains,
            );
        }
        let foxhound = Foxhound::connect(super::options(env).settings(settings))
            .await
            .unwrap();
        let mut crawl = Crawl::new();
        let label_settings =
            Settings::new().set(goodfetch_foxhound::settings::session::SOURCE, Some(source));
        let label = crawl
            .label::<()>(LabelDeclaration::new("borrowed").settings(label_settings))
            .unwrap();
        let slot = Arc::clone(&observed);
        let handler = Arc::new(handler);
        crawl
            .handle(&label, move |ctx: CrawlContext<()>| {
                let slot = Arc::clone(&slot);
                let handler = Arc::clone(&handler);
                async move { handler(ctx, slot).await }
            })
            .unwrap();
        let run = foxhound
            .start_crawl(&crawl, [Seed::new(seed_url, &label, ())])
            .await
            .unwrap();
        let report = crawl.serve(&run).await.unwrap();
        let outcome = run.outcomes().next().await.unwrap().unwrap();
        foxhound.close().await.unwrap();
        (
            report.report.run_id,
            report.report.lifecycle,
            outcome.ending,
        )
    });
    let value = observed.lock().unwrap().take();
    (run_id, lifecycle, ending, value)
}

/// `Target.createTarget({ url: "about:blank" })` and `Target.createTarget({ url: "" })`
/// on a lent page must await full Session `Fetch`/`NavigationGate` adoption
/// before returning `targetId` to the borrower, so an immediate
/// `Target.attachToTarget` + `Runtime.evaluate("fetch('http://offscope/...')")`
/// hits 0 off-scope requests under `egress.allowed_domains` (ADR 0089 D3).
/// Covers: `operation:page.lend`
#[test]
fn about_blank_create_target_enforces_egress_before_returning_to_borrower() {
    let env = TestEnv::new();
    let mut fixture = DebuggedProvingBrowser::start(&env);
    let seed_url = fixture.site.url("access.test", "/corpus/article");
    let off_fetch = fixture.site.url("1.access-policy.test", "/catalog/201");
    let off_empty_fetch = fixture.site.url("1.access-policy.test", "/catalog/202");
    let in_scope_ctrl = fixture
        .site
        .url("access.test", "/corpus/article?blankctrl=1");

    let initial_ids: std::collections::BTreeSet<String> = fixture
        .page_targets(2)
        .into_iter()
        .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
        .collect();

    let allowed = vec!["access.test".to_owned()];
    let (run_id, lifecycle, ending, ctrl_ok) = {
        let off_fetch = off_fetch.clone();
        let off_empty_fetch = off_empty_fetch.clone();
        let in_scope_ctrl = in_scope_ctrl.clone();
        run_borrowed_crawl_with_egress(
            &env,
            fixture.cdp_url_source(),
            Some(allowed),
            &seed_url,
            move |ctx, slot| {
                let off_fetch = off_fetch.clone();
                let off_empty_fetch = off_empty_fetch.clone();
                let in_scope_ctrl = in_scope_ctrl.clone();
                async move {
                    let loan = ctx.page()?.lend().await?;
                    let loan_url = loan.url().to_owned();
                    let loan_auth = loan.headers()["Authorization"].clone();
                    let ok = TaskTracker::new()
                        .spawn_blocking(move || {
                            let mut lib = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
                            let mut events = Vec::new();
                            let mut id = 10_u64;

                            for i in 0..5_u64 {
                                id += 1;
                                let created = cdp_call_collect(
                                    &mut lib,
                                    id,
                                    None,
                                    "Target.createTarget",
                                    &json!({ "url": "about:blank" }),
                                    &mut events,
                                )
                                .unwrap();
                                let tid = created["result"]["targetId"]
                                    .as_str()
                                    .unwrap()
                                    .to_owned();
                                id += 1;
                                let attached = cdp_call_collect(
                                    &mut lib,
                                    id,
                                    None,
                                    "Target.attachToTarget",
                                    &json!({ "targetId": tid, "flatten": true }),
                                    &mut events,
                                )
                                .unwrap();
                                let sid = attached["result"]["sessionId"]
                                    .as_str()
                                    .unwrap()
                                    .to_owned();
                                id += 1;
                                let _ = cdp_call_collect(
                                    &mut lib,
                                    id,
                                    Some(&sid),
                                    "Runtime.evaluate",
                                    &json!({
                                        "expression": format!(
                                            "fetch({:?}).then(r => 'ok:' + r.status).catch(e => 'err:' + e.message)",
                                            format!("{off_fetch}?i={i}")
                                        ),
                                        "awaitPromise": true,
                                        "returnByValue": true,
                                    }),
                                    &mut events,
                                )
                                .unwrap();
                                id += 1;
                                let _ = cdp_call_collect(
                                    &mut lib,
                                    id,
                                    None,
                                    "Target.closeTarget",
                                    &json!({ "targetId": tid }),
                                    &mut events,
                                )
                                .unwrap();
                            }

                            // Also verify `Target.createTarget({ url: "" })` (empty URL -> blank).
                            id += 1;
                            let empty_created = cdp_call_collect(
                                &mut lib,
                                id,
                                None,
                                "Target.createTarget",
                                &json!({ "url": "" }),
                                &mut events,
                            )
                            .unwrap();
                            let empty_tid = empty_created["result"]["targetId"]
                                .as_str()
                                .unwrap()
                                .to_owned();
                            id += 1;
                            let empty_attached = cdp_call_collect(
                                &mut lib,
                                id,
                                None,
                                "Target.attachToTarget",
                                &json!({ "targetId": empty_tid, "flatten": true }),
                                &mut events,
                            )
                            .unwrap();
                            let empty_session = empty_attached["result"]["sessionId"]
                                .as_str()
                                .unwrap()
                                .to_owned();
                            id += 1;
                            let _ = cdp_call_collect(
                                &mut lib,
                                id,
                                Some(&empty_session),
                                "Runtime.evaluate",
                                &json!({
                                    "expression": format!(
                                        "fetch({off_empty_fetch:?}).then(r => 'ok:' + r.status).catch(e => 'err:' + e.message)"
                                    ),
                                    "awaitPromise": true,
                                    "returnByValue": true,
                                }),
                                &mut events,
                            )
                            .unwrap();

                            // Control: in-scope navigation on a blank-created tab still works cleanly.
                            let nav = enable_page_and_navigate_wait_load(
                                &mut lib,
                                &mut id,
                                &empty_session,
                                &in_scope_ctrl,
                                &mut events,
                            );
                            nav["result"]["errorText"].is_null() && nav["error"].is_null()
                        })
                        .await
                        .unwrap();
                    *slot.lock().unwrap() = Some(ok);
                    Ok(())
                }
            },
        )
    };
    assert_eq!(lifecycle, Lifecycle::Finished);
    assert!(matches!(ending, Ending::Succeeded { .. }), "{ending:?}");
    assert_eq!(
        ctrl_ok,
        Some(true),
        "in-scope control navigation must succeed"
    );

    let after_targets = fixture.page_targets(50);
    let leaked: Vec<String> = after_targets
        .iter()
        .filter_map(|t| t["targetId"].as_str())
        .filter(|tid| !initial_ids.contains(*tid))
        .map(ToOwned::to_owned)
        .collect();
    let policy_hits: Vec<String> = fixture
        .site
        .received_requests()
        .unwrap()
        .of_the_case()
        .filter(|req| req.host == "1.access-policy.test")
        .map(|req| format!("{} {}", req.method, req.target))
        .collect();
    let ctrl_hits = fixture.hits("access.test", "/corpus/article?blankctrl=1");
    let cleanup_failures =
        crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_cleanup_failed");
    fixture.browser.process.stop().unwrap();

    assert!(
        policy_hits.is_empty(),
        "ADR 0089 D3: about:blank Target.createTarget must await Fetch adoption before returning targetId (hits={policy_hits:?})"
    );
    assert!(
        ctrl_hits >= 1,
        "in-scope control on blank-created tab must reach site"
    );
    assert!(
        leaked.is_empty(),
        "all blank-created tabs must close on teardown: leaked={leaked:?}"
    );
    assert!(
        cleanup_failures.is_empty(),
        "teardown must record no cleanup failures: {cleanup_failures:?}"
    );
}

/// If a loan-created launcher tab opens a popup and closes itself before loan
/// teardown, `created_ancestors` lineage must ensure the live orphan popup is
/// still closed at teardown with 0 leaked tabs and 0 `lent_cleanup_failed`.
/// Covers: `operation:page.lend`
#[test]
fn closed_loan_launcher_still_closes_orphan_popup_on_teardown() {
    let env = TestEnv::new();
    let mut fixture = DebuggedProvingBrowser::start(&env);
    let seed_url = fixture.site.url("access.test", "/corpus/article");
    let orphan_url = fixture.site.url("access.test", "/corpus/article?orphan=1");

    let initial_ids: std::collections::BTreeSet<String> = fixture
        .page_targets(2)
        .into_iter()
        .filter_map(|t| t["targetId"].as_str().map(ToOwned::to_owned))
        .collect();

    let (run_id, lifecycle, ending, launcher_and_orphan) = {
        let seed_for_nav = seed_url.clone();
        let orphan_for_open = orphan_url.clone();
        let owner_ws_url = fixture.browser.url.clone();
        run_borrowed_crawl(
            &env,
            fixture.cdp_url_source(),
            &seed_url,
            move |ctx, slot| {
                let seed_for_nav = seed_for_nav.clone();
                let orphan_for_open = orphan_for_open.clone();
                let owner_ws_url = owner_ws_url.clone();
                async move {
                    let loan = ctx.page()?.lend().await?;
                    let loan_url = loan.url().to_owned();
                    let loan_auth = loan.headers()["Authorization"].clone();
                    let obs = TaskTracker::new()
                        .spawn_blocking(move || {
                            let mut lib = LoopbackWs::connect(&loan_url, &loan_auth).unwrap();
                            let mut ext = LoopbackWs::connect(&owner_ws_url, "").unwrap();
                            let mut lib_events = Vec::new();
                            let mut ext_events = Vec::new();
                            let mut id = 10_u64;
                            let mut ext_id = 10_u64;

                            ext_id += 1;
                            let _ = cdp_call_collect(
                                &mut ext,
                                ext_id,
                                None,
                                "Target.setDiscoverTargets",
                                &json!({ "discover": true }),
                                &mut ext_events,
                            )
                            .unwrap();

                            let launcher = open_blank_tab(&mut lib, {
                                id += 1;
                                id
                            });
                            let launcher_sid = attach_session(
                                &mut lib,
                                {
                                    id += 1;
                                    id
                                },
                                &launcher,
                            )
                            .unwrap();
                            let nav = enable_page_and_navigate_wait_load(
                                &mut lib,
                                &mut id,
                                &launcher_sid,
                                &seed_for_nav,
                                &mut lib_events,
                            );
                            assert!(nav["result"]["errorText"].is_null(), "launcher nav: {nav}");

                            let before_ext = ext_events.len();
                            id += 1;
                            let _ = cdp_call_collect(
                                &mut lib,
                                id,
                                Some(&launcher_sid),
                                "Runtime.evaluate",
                                &json!({
                                    "expression": format!("window.open({orphan_for_open:?}, '_blank'); true"),
                                    "userGesture": true,
                                    "returnByValue": true,
                                }),
                                &mut lib_events,
                            )
                            .unwrap();
                            id += 1;
                            let _ = cdp_call_collect(
                                &mut lib,
                                id,
                                None,
                                "Target.closeTarget",
                                &json!({ "targetId": launcher }),
                                &mut lib_events,
                            )
                            .unwrap();

                            let orphan_tid = wait_for_ws_event(
                                &mut ext,
                                &mut ext_events,
                                Duration::from_secs(5),
                                |evts| {
                                    evts[before_ext..].iter().find_map(|e| {
                                        if e.get("method").and_then(Value::as_str)
                                            != Some("Target.targetCreated")
                                        {
                                            return None;
                                        }
                                        let info = e.get("params")?.get("targetInfo")?;
                                        (info.get("openerId").and_then(Value::as_str)
                                            == Some(launcher.as_str()))
                                        .then(|| {
                                            info.get("targetId")
                                                .and_then(Value::as_str)
                                                .map(ToOwned::to_owned)
                                        })
                                        .flatten()
                                    })
                                },
                            );
                            let _ = wait_for_ws_event(
                                &mut ext,
                                &mut ext_events,
                                Duration::from_secs(5),
                                |evts| {
                                    evts[before_ext..].iter().find_map(|e| {
                                        (e.get("method").and_then(Value::as_str)
                                            == Some("Target.targetDestroyed")
                                            && e["params"]["targetId"].as_str()
                                                == Some(launcher.as_str()))
                                        .then_some(())
                                    })
                                },
                            );
                            (launcher, orphan_tid)
                        })
                        .await
                        .unwrap();
                    *slot.lock().unwrap() = Some(obs);
                    Ok(())
                }
            },
        )
    };
    assert_eq!(lifecycle, Lifecycle::Finished);
    assert!(matches!(ending, Ending::Succeeded { .. }), "{ending:?}");
    let (launcher, orphan_tid) = launcher_and_orphan.unwrap();

    let after = fixture.page_targets(50);
    let leaked: Vec<String> = after
        .iter()
        .filter_map(|t| t["targetId"].as_str())
        .filter(|tid| !initial_ids.contains(*tid))
        .map(ToOwned::to_owned)
        .collect();
    let cleanup_failures =
        crate::fetch_tiers::provenance(&env, run_id.as_str(), "lent_cleanup_failed");
    fixture.browser.process.stop().unwrap();

    assert!(
        orphan_tid.is_some(),
        "launcher {launcher} must have opened orphan popup before closing"
    );
    assert!(
        leaked.is_empty(),
        "teardown must close orphan popup {orphan_tid:?} even after launcher {launcher} closed early: leaked={leaked:?}"
    );
    assert!(
        cleanup_failures.is_empty(),
        "orphan popup teardown must record 0 lent_cleanup_failed: {cleanup_failures:?}"
    );
}
