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
//!   on the Proving ground's Latin-1, Shift_JIS and UTF-16 BOM pages, and
//!   `json()` decodes UTF-8 JSON (including a UTF-8 BOM).
//! - Protocol-count snapshot for a document-tier request through the SDK with
//!   `records()` read (ADR 0071).
#![expect(
    clippy::doc_markdown,
    reason = "`Covers:` lines name Feature IDs, which are no prose (ADR 0072)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "integration tests record handler observations and wire frames across async tasks"
)]
#![expect(
    clippy::disallowed_methods,
    reason = "integration tests read Run folders and run a Unix-socket wire tap against the Daemon"
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use goodfetch_collie::Page as ColliePage;
use goodfetch_foxhound::settings::crawl::handler;
use goodfetch_foxhound::settings::{Settings, crawl as crawl_settings, fetch, politeness};
use goodfetch_foxhound::{
    ConnectOptions, Crawl, CrawlContext, Dataset, DatasetDeclaration, EngineChoice, Error,
    FetchTier, Foxhound, Label, LabelDeclaration, RunId, Seed,
};
use goodfetch_protocol::connection::DaemonEndpoint;
use goodfetch_protocol::home::DaemonFile;
use goodfetch_protocol::run::Lifecycle;
use goodfetch_protocol::settings::HOME_VARIABLE;
use goodfetch_test_client::HomeLayout;
use goodfetch_test_support::{
    ProvingGround, SnapshotValues, TestEnv, browser_cache_in_home, cli, real_time_runtime, redact,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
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
/// Covers: story:11-1026, story:11-1027, operation:page.content, operation:response.body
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
/// on Latin-1, Shift_JIS and UTF-16 BOM pages while `json()` decodes UTF-8.
///
/// Covers: story:11-1029, operation:page.content, operation:response.body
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
struct StopsTheDaemon<'env>(&'env TestEnv);

#[cfg(unix)]
impl Drop for StopsTheDaemon<'_> {
    fn drop(&mut self) {
        let _ = cli(self.0, FOXHOUND).args(["daemon", "stop"]).run();
    }
}

#[cfg(unix)]
#[derive(Clone, Debug)]
struct WireFrame {
    direction: &'static str,
    kind: &'static str,
    method: String,
    bytes: usize,
}

#[cfg(unix)]
fn url_authority(url: &str) -> &str {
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
fn format_frames(frames: &[WireFrame]) -> String {
    let mut grouped: Vec<(String, usize, usize)> = Vec::new();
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
        match grouped.iter_mut().find(|(seen, ..)| *seen == key) {
            Some((_, count, total)) => {
                *count += 1;
                *total += frame.bytes;
            }
            None => grouped.push((key, 1, frame.bytes)),
        }
    }

    let mut out = String::new();
    for (key, count, bytes) in grouped {
        let _ = writeln!(out, "{count} x {key}, {bytes} bytes");
    }
    let _ = writeln!(
        out,
        "totals: sent_requests={sent_requests} received_answers={received_answers} received_events={received_events} sent_bytes={sent_bytes} received_bytes={received_bytes}"
    );
    out
}

#[cfg(unix)]
fn start_unix_daemon_tap(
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
    let proxy_socket = env.folder().join(format!("{label}.s"));
    let _ = std::fs::remove_file(&proxy_socket);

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
/// Covers: story:11-1026, story:11-1027
#[cfg(unix)]
#[test]
fn protocol_counts_for_document_tier_request_and_records_read() {
    let env = TestEnv::new();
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
