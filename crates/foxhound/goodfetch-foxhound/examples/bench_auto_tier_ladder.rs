//! On-demand 500+-page mixed-rung automatic fetch-tier ladder benchmark
//! exercising `fetch.tier = "auto"` with `fetch.http_from = "learned"` end to
//! end (Spec #4663 / Ticket #4707).
//!
//! Serves a mixed site with two Labels:
//! - `static_article`: full HTML over HTTP matching the browser DOM -> `auto`
//!   samples, compares, learns HTTP suffices, and takes the learned HTTP
//!   fast-path (avoiding browser rendering for >95% of pages).
//! - `js_app`: empty SPA shell (`<div id="app"></div>`) over HTTP, while the
//!   browser renders `<h1>Rendered App {n}</h1>` -> `auto` samples, compares,
//!   detects missing required extraction over HTTP, and stays on the browser
//!   rung with 100% extraction accuracy.
//!
//! Run smoke check (48 pages: 24 static + 24 JS):
//!   `cargo run -p goodfetch-foxhound --example bench_auto_tier_ladder -- --smoke`
//! Run full 520-page workload (260 static + 260 JS):
//!   `cargo run --release -p goodfetch-foxhound --example bench_auto_tier_ladder`

#![expect(
    clippy::disallowed_methods,
    reason = "on-demand benchmark harness measures wall-clock Instant and reads provenance.jsonl after the crawl (ADR 0071)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "on-demand benchmark harness counts HTTP vs browser opens via atomics outside loom scope (ADR 0060)"
)]
#![expect(
    clippy::print_stdout,
    reason = "on-demand benchmark prints one JSON result object to stdout"
)]

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime};

use bytes::Bytes;
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::secrets::Keychain;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::tls::ExceptionUsed;
use goodfetch_engine::transport::{self, Network};
use goodfetch_engine::{CallContext, CallError, Channel, Dependencies, Engine, Identity};
use goodfetch_fetch_tier::{
    Body, BuiltIn, FetchTiers, Headers, Hop, PooledSession, Reuse, Sending, Sent, Transport,
};
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::document_request::{DocumentRequest, Unread};
use goodfetch_page::page_value::{
    BrowserPages, CosmeticSelectors, EngineFetch, EngineFetched, FetchedBody, HandlerPages as _,
    Opening, OwnFetch, PageValue, ServedFormatsAhead,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{
    FormatsRequest, Navigated, PageFormats, PageId, PageResponse, SessionId,
};
use goodfetch_protocol::run::RunId;
use goodfetch_test_client::Hello;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

const HOST: &str = "auto-ladder.test";

struct FixedBody(Option<Bytes>);

impl Body for FixedBody {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        Box::pin(std::future::ready(Ok(self.0.take())))
    }
}

struct MixedSite {
    http_static_hits: Arc<AtomicU64>,
    http_js_hits: Arc<AtomicU64>,
}

impl MixedSite {
    fn html_for_http(path: &str) -> (u16, String) {
        if let Some(rest) = path.strip_prefix("/static/") {
            (
                200,
                format!(
                    "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head>\
                     <body><main><h1>Static Article {rest}</h1><p>Body {rest}</p></main></body></html>"
                ),
            )
        } else if path.starts_with("/js/") {
            // Empty SPA shell over HTTP: no <h1> until JS executes in browser.
            (
                200,
                "<!DOCTYPE html><html><head><meta charset=\"utf-8\"></head>\
                 <body><div id=\"app\"></div><script>window.__BOOT__=true;</script></body></html>"
                    .to_owned(),
            )
        } else {
            (404, "not found".to_owned())
        }
    }
}

impl Transport for MixedSite {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let path = hop.url.path().to_owned();
        if path.starts_with("/static/") {
            self.http_static_hits.fetch_add(1, Ordering::Relaxed);
        } else if path.starts_with("/js/") {
            self.http_js_hits.fetch_add(1, Ordering::Relaxed);
        }
        let (status, body) = Self::html_for_http(&path);
        let headers: Headers = [("content-type", "text/html; charset=utf-8".to_owned())]
            .into_iter()
            .collect();
        Box::pin(std::future::ready(Ok(Sent {
            status,
            headers,
            body: Box::new(FixedBody(Some(Bytes::from(body)))),
            reused: true,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        })))
    }
}

struct RenderedPage {
    url: String,
    title: String,
}

struct MixedBrowser {
    tiers: FetchTiers,
    next: AtomicU64,
    browser_static_opens: Arc<AtomicU64>,
    browser_js_opens: Arc<AtomicU64>,
    pages: Mutex<HashMap<PageId, RenderedPage>>,
}

impl MixedBrowser {
    fn new(
        tiers: FetchTiers,
        browser_static_opens: Arc<AtomicU64>,
        browser_js_opens: Arc<AtomicU64>,
    ) -> Self {
        Self {
            tiers,
            next: AtomicU64::new(1),
            browser_static_opens,
            browser_js_opens,
            pages: Mutex::new(HashMap::new()),
        }
    }

    fn rendered_title(url: &str) -> Option<(bool, String)> {
        let path = goodfetch_frontier::Url::parse(url).ok()?.path().to_owned();
        if let Some(rest) = path.strip_prefix("/static/") {
            Some((true, format!("Static Article {rest}")))
        } else {
            path.strip_prefix("/js/")
                .map(|rest| (false, format!("Rendered App {rest}")))
        }
    }
}

impl BrowserPages for MixedBrowser {
    fn open<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        let url = own.url.to_owned();
        Box::pin(async move {
            let number = self.next.fetch_add(1, Ordering::Relaxed);
            let page_id = PageId(format!("mixed-browser-{number}"));
            let status = match Self::rendered_title(&url) {
                Some((is_static, title)) => {
                    if is_static {
                        self.browser_static_opens.fetch_add(1, Ordering::Relaxed);
                    } else {
                        self.browser_js_opens.fetch_add(1, Ordering::Relaxed);
                    }
                    self.pages.lock().expect("invariant: browser lock").insert(
                        page_id.clone(),
                        RenderedPage {
                            url: url.clone(),
                            title,
                        },
                    );
                    200
                }
                None => 404,
            };
            Ok((
                page_id,
                Navigated {
                    response: Some(PageResponse {
                        url,
                        status,
                        status_text: if status == 200 { "OK" } else { "Not Found" }.to_owned(),
                        headers: BTreeMap::from([(
                            "content-type".to_owned(),
                            "text/html; charset=utf-8".to_owned(),
                        )]),
                        encoding: Some("UTF-8".to_owned()),
                        request_id: format!("mixed-req-{number}"),
                        from_service_worker: false,
                        redirect_chain: Vec::new(),
                    }),
                },
            ))
        })
    }

    fn close<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, ()> {
        let page_id = page_id.clone();
        Box::pin(async move {
            self.pages
                .lock()
                .expect("invariant: browser lock")
                .remove(&page_id);
        })
    }

    fn document_request<'a>(
        &'a self,
        _run: &'a RunIdentity,
    ) -> Opening<'a, Result<Option<DocumentRequest>, Unread>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    fn certificate_exception<'a>(
        &'a self,
        _page_id: &'a PageId,
        _host: &'a str,
    ) -> Opening<'a, Option<ExceptionUsed>> {
        Box::pin(std::future::ready(None))
    }

    fn retire<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a SessionId,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    fn fetch<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
        _value: PageValue,
        request: &'a EngineFetch,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<EngineFetched, CallError>> {
        let url = request.url.clone();
        Box::pin(async move {
            let path = goodfetch_frontier::Url::parse(&url)
                .map(|u| u.path().to_owned())
                .unwrap_or_default();
            let (status, body) = MixedSite::html_for_http(&path);
            Ok(EngineFetched {
                url,
                status,
                headers: vec![(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )],
                body: FetchedBody::Whole(body.into_bytes()),
                forwarded: false,
            })
        })
    }

    fn read<'a>(
        &'a self,
        page_id: &'a PageId,
        function: &'static str,
        argument: Value,
        _cosmetic: CosmeticSelectors,
        _operation: &'static str,
    ) -> Opening<'a, Result<Option<Value>, CallError>> {
        let page_id = page_id.clone();
        Box::pin(async move {
            let guard = self.pages.lock().expect("invariant: browser lock");
            let Some(page) = guard.get(&page_id) else {
                return Ok(None);
            };
            if function == goodfetch_page::fields::READ {
                let found: Vec<Value> = argument["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|field| {
                        let sel = field["locator"]["selector"].as_str();
                        if field["locator"]["kind"] == "css" && sel == Some("h1") {
                            json!({ "tag": "h1", "text": page.title, "attributes": [] })
                        } else {
                            Value::Null
                        }
                    })
                    .collect();
                return Ok(Some(json!({ "baseUrl": page.url, "found": found })));
            }
            if function.contains(goodfetch_frontier::trap_links::READ) {
                return Ok(Some(json!({
                    "url": page.url,
                    "baseUrl": page.url,
                    "encoding": "UTF-8",
                    "elements": [],
                })));
            }
            Ok(None)
        })
    }

    fn formats<'a>(
        &'a self,
        page_id: &'a PageId,
        _request: FormatsRequest,
    ) -> Opening<'a, Result<PageFormats, CallError>> {
        let page_id = page_id.clone();
        Box::pin(async move {
            let urls = self
                .pages
                .lock()
                .expect("invariant: browser lock")
                .get(&page_id)
                .map(|p| (p.url.clone(), p.url.clone()))
                .or_else(|| {
                    self.tiers
                        .document(&page_id)
                        .map(|d| (d.url.clone(), d.base_url.clone()))
                });
            let Some((url, base_url)) = urls else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "page closed",
                ));
            };
            Ok(PageFormats {
                url,
                base_url,
                main_content: None,
                markdown: None,
                html: None,
                text: None,
                links: None,
                images: None,
                media: None,
                tables: None,
                metadata: None,
                contacts: None,
            })
        })
    }

    fn served_formats<'a>(
        &'a self,
        _run: &'a BrowserRun,
        _request: FormatsRequest,
        _label: Option<BuiltIn>,
    ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>> {
        Box::pin(std::future::ready(None))
    }

    fn prepare_served_formats(&self, _run: &BrowserRun) {}

    fn classify(&self, _response: &PageResponse, _markup: &str) -> Option<Block> {
        None
    }
}

fn provenance_counts(home: &Path) -> BTreeMap<String, u64> {
    let mut counts: BTreeMap<String, u64> = BTreeMap::new();
    let mut dirs = vec![home.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.file_name().and_then(|n| n.to_str()) == Some("provenance.jsonl") {
                let text = std::fs::read_to_string(&path).expect("invariant: provenance reads");
                for line in text.lines() {
                    let Ok(val) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    if val["action"] == "fetch_tier" {
                        let key = format!(
                            "{}:{}",
                            val["tier"].as_str().unwrap_or("unknown"),
                            val["chosen"].as_str().unwrap_or("unknown")
                        );
                        *counts.entry(key).or_insert(0) += 1;
                    }
                }
            }
        }
    }
    counts
}

async fn send_line(writer: &mut transport::ConnectionWriter, msg: &str) {
    writer
        .write_all(msg.as_bytes())
        .await
        .expect("invariant: write line");
    writer.write_all(b"\n").await.expect("invariant: newline");
    writer.flush().await.expect("invariant: flush");
}

fn parse_pages_per_rung() -> usize {
    let mut args = std::env::args().skip(1);
    let mut per_rung = 260_usize; // 520 total pages default (500+-page mixed route)
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--smoke" => per_rung = 24,
            "--per-rung" => {
                per_rung = args
                    .next()
                    .expect("invariant: --per-rung requires value")
                    .parse()
                    .expect("invariant: usize");
            }
            other => {
                panic!("usage: bench_auto_tier_ladder [--smoke] [--per-rung <n>], got {other}");
            }
        }
    }
    per_rung
}

fn build_start_request(per_rung: usize) -> Value {
    let mut seeds = Vec::with_capacity(per_rung * 2);
    for i in 0..per_rung {
        seeds.push(json!({
            "url": format!("http://{HOST}/static/{i}"),
            "label": "static_article",
        }));
        seeds.push(json!({
            "url": format!("http://{HOST}/js/{i}"),
            "label": "js_app",
        }));
    }
    json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": "auto-ladder",
            "seeds": seeds,
            "labels": {
                "static_article": {},
                "js_app": {},
            },
            "datasets": [],
            "extraction": {
                "formats": {},
                "follow": "none",
                "fields": {
                    "title": { "locator": { "kind": "css", "selector": "h1" } }
                },
            },
            "settings": {
                "fetch": { "tier": "auto", "http_from": "learned" },
                "politeness": { "domain": { "concurrency": 8, "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
                "network": { "resolve": { HOST: ["127.0.0.1"] } },
                "egress": { "private_ranges": [HOST] },
            },
        },
    })
}

async fn drive_auto_ladder_client(
    dialer: transport::InMemoryDialer,
    start_req: Value,
    total_pages: usize,
) -> Vec<Value> {
    let (reader, mut writer) = dialer.connect().await.expect("invariant: connect").split();
    let mut lines = BufReader::new(reader).lines();
    let hello = Hello::needing(Product::Foxhound)
        .id("hello")
        .surface(Surface::Rust)
        .with(|params| {
            params.product_version = ProductVersion::parse("1.4.0").expect("invariant: 1.4.0");
        })
        .message()
        .to_string();
    send_line(&mut writer, &hello).await;
    let _ = lines.next_line().await.expect("invariant: hello reply");
    send_line(&mut writer, &start_req.to_string()).await;

    let mut records = Vec::with_capacity(total_pages);
    while let Some(line) = lines.next_line().await.expect("invariant: line") {
        let msg: Value = serde_json::from_str(&line).expect("invariant: json");
        if msg["id"] == "start" {
            assert!(msg.get("result").is_some(), "crawl.start failed: {msg}");
            let finish = json!({
                "jsonrpc": "2.0", "id": "finish", "method": "run.finish",
                "params": { "run_id": "auto-ladder" },
            })
            .to_string();
            send_line(&mut writer, &finish).await;
        } else if msg["id"] == "finish" {
            assert!(msg.get("result").is_some(), "run.finish failed: {msg}");
            let req = json!({
                "jsonrpc": "2.0", "id": "records", "method": "run.records",
                "params": { "run_id": "auto-ladder", "dataset": "pages" },
            })
            .to_string();
            let credit = json!({
                "jsonrpc": "2.0", "method": "$/credit",
                "params": { "id": "records", "credits": total_pages + 64 },
            })
            .to_string();
            send_line(&mut writer, &req).await;
            send_line(&mut writer, &credit).await;
        } else if msg["method"] == "$/record" {
            records.push(msg["params"]["record"]["value"].clone());
        } else if msg["id"] == "records" {
            assert!(msg.get("result").is_some(), "run.records failed: {msg}");
            break;
        }
    }
    writer.shutdown().await.expect("invariant: shutdown");
    while let Ok(Some(_)) = lines.next_line().await {}
    records
}

fn summarize_and_assert(
    per_rung: usize,
    total_pages: usize,
    elapsed_ms: f64,
    records: &[Value],
    home: &Path,
    counts: [u64; 4],
) {
    let [http_static, http_js, b_static, b_js] = counts;
    let static_extracted = records
        .iter()
        .filter(|r| {
            r["title"]
                .as_str()
                .is_some_and(|t| t.starts_with("Static Article "))
        })
        .count();
    let js_extracted = records
        .iter()
        .filter(|r| {
            r["title"]
                .as_str()
                .is_some_and(|t| t.starts_with("Rendered App "))
        })
        .count();
    let prov = provenance_counts(home);

    assert_eq!(
        static_extracted, per_rung,
        "every static_article page must extract cleanly"
    );
    assert_eq!(
        js_extracted, per_rung,
        "every js_app page must escalate to browser and extract cleanly"
    );
    assert!(
        usize::try_from(b_static).unwrap_or(usize::MAX) < per_rung / 2,
        "learned HTTP fast-path must avoid browser rendering for static_article (opened {b_static} / {per_rung})"
    );
    assert_eq!(
        usize::try_from(b_js).unwrap_or(0),
        per_rung,
        "js_app must render every page in browser (opened {b_js} / {per_rung})"
    );

    println!(
        "{}",
        json!({
            "suite": "goodfetch-auto-tier-ladder",
            "total_pages": total_pages,
            "per_rung": per_rung,
            "elapsed_ms": elapsed_ms,
            "static_extracted": static_extracted,
            "js_extracted": js_extracted,
            "http_static_hits": http_static,
            "http_js_hits": http_js,
            "browser_static_opens": b_static,
            "browser_js_opens": b_js,
            "static_browser_renders_avoided": per_rung.saturating_sub(usize::try_from(b_static).unwrap_or(0)),
            "provenance_tiers": prov,
        })
    );
}

fn main() {
    let per_rung = parse_pages_per_rung();
    let total_pages = per_rung * 2;
    let home = tempfile::tempdir().expect("invariant: tempdir");

    let http_static_hits = Arc::new(AtomicU64::new(0));
    let http_js_hits = Arc::new(AtomicU64::new(0));
    let browser_static_opens = Arc::new(AtomicU64::new(0));
    let browser_js_opens = Arc::new(AtomicU64::new(0));

    let site = Arc::new(MixedSite {
        http_static_hits: Arc::clone(&http_static_hits),
        http_js_hits: Arc::clone(&http_js_hits),
    });
    let tiers = FetchTiers::serving(site);
    tiers.opened(Arc::new(MixedBrowser::new(
        tiers.clone(),
        Arc::clone(&browser_static_opens),
        Arc::clone(&browser_js_opens),
    )) as Arc<dyn BrowserPages>);

    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").expect("invariant: version"),
        channel: Channel::CratesIo,
    };
    let engine = Engine::new(identity, &goodfetch_foxhound::composition_with(tiers))
        .expect("invariant: engine composes")
        .with_metrics(Metrics::default());

    let start_req = build_start_request(per_rung);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("invariant: tokio runtime");

    let started = Instant::now();
    let records = rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let deps = Dependencies {
            environment: BTreeMap::new(),
            keychain: Keychain::absent(),
            home: Home::new(home.path().to_owned()),
            clock: Clock::paused(SystemTime::UNIX_EPOCH),
            entropy: Entropy::seeded(13),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (served, records) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            drive_auto_ladder_client(dialer, start_req, total_pages)
        );
        served.expect("invariant: engine ran");
        records
    });
    let elapsed_ms = started.elapsed().as_secs_f64() * 1_000.0;
    summarize_and_assert(
        per_rung,
        total_pages,
        elapsed_ms,
        &records,
        home.path(),
        [
            http_static_hits.load(Ordering::Relaxed),
            http_js_hits.load(Ordering::Relaxed),
            browser_static_opens.load(Ordering::Relaxed),
            browser_js_opens.load(Ordering::Relaxed),
        ],
    );
}
