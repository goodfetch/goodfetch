//! Foxhound's crawl benchmark scenario (ADRs 0071 and 0134): a code-free
//! crawl of a site served from memory through the fetch tiers' test seam,
//! [`FetchTiers::serving`], with no network, no sleep and no work whose
//! amount depends on timing. The engine is composed as Foxhound's
//! executable composes it, less the operations no crawl calls, on the
//! tests' paused current-thread runtime with blocking work inline, and
//! driven over the in-memory network: `hello`, then `crawl.start` from the
//! site's index with `follow: scope`, `run.finish`, which answers once the
//! crawl's work items are done, and `run.records`. Each page goes through
//! admission, the fetch, parsing, link discovery and extraction to a
//! Record of `pages`, its `h1` read as the field `title`.
//!
//! The site is generated from the literal [`PAGES`]: an index linking
//! twelve pages of about 1 kB to 1 MB, two of each size, so a copy per
//! page shows as a step. Each page's body is its own head, as many
//! 128-byte paragraphs of `fixtures/paragraphs.html` as its size takes,
//! and a tail, sent in chunks of at most 16 KiB borrowed from the
//! fixture, so serving a page allocates only its head. `pages.source.toml`
//! records the bodies' total bytes, which `xtask perf` divides the crawl's
//! total bytes by (ADR 0134's 2× ceiling).
//!
//! [`Frontier`] adds the outcomes the Frontier's rows count beyond a links
//! batch, for the counts cell alone, so the heap benchmark's crawl stays as it
//! is: a seed that redirects, in two hops for the test that asks, a sitemap
//! seed and a seed with a Payload under its Label's schema, each reaching
//! one small page more; and, for the one cell that asks for them, pages
//! `/item?id=<n>` that differ by one parameter, which the Frontier's
//! learning reads its evidence for.
//!
//! [`start_with_seeds`] starts a crawl from a thousand seeds and aborts it
//! once its start answered: the seed admission of the crawl's Run state,
//! which the `admit_seeds` benchmarks bound their figures to (#2167).
#![expect(
    clippy::disallowed_types,
    reason = "the site's one counter of the bytes it sent, read once the crawl ended: no lock and no order to test under loom (ADR 0060)"
)]

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::pin::{Pin, pin};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::SystemTime;

use bytes::Bytes;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::ledger::Ledger;
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::tls::ExceptionUsed;
use goodfetch_engine::transport::{self, ConnectionReader, ConnectionWriter, Network};
use goodfetch_engine::{CallContext, CallError, Channel, Dependencies, Engine, Identity};
use goodfetch_fetch_tier::{
    Body, BuiltIn, FetchTiers, Hop, PooledSession, Reuse, Sending, Sent, Transport,
};
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::document_request::{DocumentRequest, Unread};
use goodfetch_page::page_value::{
    BrowserPages, CosmeticSelectors, EngineFetch, EngineFetched, FetchedBody, HandlerPages as _,
    Opening, OwnFetch, PageValue, ServedFormatsAhead,
};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::connection::Surface;
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{
    FormatsRequest, Navigated, PageFormats, PageId, PageResponse, SessionId,
};
use goodfetch_protocol::run::{LimitScope, LimitSetter, RunId};
use goodfetch_protocol::usage::{INSTALL, Limit, REQUESTS};
use goodfetch_test_client::Hello;
use jiff::Timestamp;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, Lines};

/// The paragraphs every page's body is made of, each 128 bytes.
const PARAGRAPHS: &[u8] = include_bytes!("fixtures/paragraphs.html");

/// The bytes of one paragraph of [`PARAGRAPHS`].
const PARAGRAPH: usize = 128;

/// How many paragraphs each page linked from the index holds: about 1 kB,
/// 4 kB, 16 kB, 64 kB, 256 kB and 1 MB, two of each. The index holds as
/// many as the first.
pub(crate) const PAGES: [usize; 12] =
    [8, 8, 31, 31, 125, 125, 500, 500, 2_000, 2_000, 7_812, 7_812];

/// The host the site is served on.
const HOST: &str = "pages.test";

/// The host of the site's second origin ([`Origins::Two`]): a
/// subdomain of [`HOST`], so one domain key, that serves the same pages
/// and robots.txt, its links staying on it.
const SECOND_ORIGIN_HOST: &str = "second.pages.test";

/// The host of another domain key, which a handler navigating beside its
/// page reaches ([`Options::beside`]): it answers every path with
/// [`BESIDE_PAGE`].
const BESIDE_HOST: &str = "beside.test";

/// The page [`BESIDE_HOST`] answers.
const BESIDE_PAGE: &str = "<!DOCTYPE html><html><body><h1>Beside</h1></body></html>";

/// The end of every page's body.
const TAIL: &[u8] = b"</main></body></html>\n";

/// The site's robots.txt, when it serves one: every page allowed, so the
/// crawl reads it, parses it and obeys it without skipping a page.
const ROBOTS_TXT: &str = "User-agent: *\nAllow: /\n";

/// One page of the site: its head and how many paragraphs follow it.
struct Page {
    head: String,
    paragraphs: usize,
}

/// The page at `path` of a site linking the first `linked` of [`PAGES`],
/// `None` for a path the site does not serve.
fn page(path: &str, linked: usize) -> Option<Page> {
    if path == "/" {
        let mut links = String::new();
        for number in 0..linked {
            let _ = write!(
                links,
                "<li><a href=\"/page-{number}\">Page {number}</a></li>"
            );
        }
        return Some(Page {
            head: head("Index", &links),
            paragraphs: PAGES[0],
        });
    }
    let number: usize = path.strip_prefix("/page-")?.parse().ok()?;
    let paragraphs = *PAGES[..linked].get(number)?;
    let next = (number + 1) % linked;
    let links = format!(
        "<li><a href=\"/\">Index</a></li><li><a href=\"/page-{next}\">Page {next}</a></li>"
    );
    Some(Page {
        head: head(&format!("Page {number}"), &links),
        paragraphs,
    })
}

/// A page's head: its title, its `h1` and its links.
fn head(title: &str, links: &str) -> String {
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>{title}</title></head>\n<body><h1>{title}</h1>\n<nav><ul>{links}</ul></nav>\n<main>\n"
    )
}

impl Page {
    fn len(&self) -> usize {
        self.head.len() + self.paragraphs * PARAGRAPH + TAIL.len()
    }
}

/// The total body bytes of every page of the site: the index and each
/// page it links.
pub(crate) fn body_bytes() -> u64 {
    std::iter::once("/".to_owned())
        .chain((0..PAGES.len()).map(|number| format!("/page-{number}")))
        .filter_map(|path| page(&path, PAGES.len()))
        .map(|page| u64::try_from(page.len()).unwrap_or(u64::MAX))
        .sum()
}

/// Body bytes of `/page-0`, which [`Escalation::FirstPage403`] answers with
/// HTTP 403 so that cell climbs proxy tiers without serving `/page-0`'s body.
pub(crate) fn page_zero_bytes() -> u64 {
    page("/page-0", PAGES.len()).map_or(0, |page| u64::try_from(page.len()).unwrap_or(u64::MAX))
}

/// The site, served from memory, counting the body bytes it sends.
struct Site {
    sent: Arc<AtomicU64>,
    /// The attempts it served a page to.
    attempts: Arc<AtomicU64>,
    /// Run once per page it serves: the benchmark's own extra unit of work.
    plant: Option<Plant>,
    /// Whether it also serves [`Frontier`]'s paths, and how many of its
    /// items with them.
    frontier: Option<usize>,
    /// Whether [`MOVED`] leads to [`MOVED_ON`] first, as
    /// [`Frontier::second_hop`] says.
    second_hop: bool,
    /// Whether each page has no paragraphs, as [`Options::small_pages`] says.
    small_pages: bool,
    hops: Arc<AtomicU64>,
    sitemaps: Arc<AtomicU64>,
    /// The most paragraphs it serves a page.
    largest: Option<usize>,
    /// Whether it serves [`ROBOTS_TXT`], else answers it 404.
    robots_txt: bool,
    /// Every request it was sent, each under a Politeness permit.
    requests: Arc<AtomicU64>,
    /// How many of [`PAGES`] it links and serves.
    linked: usize,
    /// The pages [`BESIDE_HOST`] answered.
    besides: Arc<AtomicU64>,
    /// When set, the first request for `/page-0` answers `403` without a
    /// challenge page so B1 exercises proxy-tier escalation (issue 1137).
    escalating_403: Option<Arc<AtomicBool>>,
}

/// The seed that redirects, to [`MOVED_TO`].
const MOVED: &str = "/moved";
/// Where [`MOVED`] leads first, and which leads to [`MOVED_TO`], on a site
/// whose chain takes a second hop.
const MOVED_ON: &str = "/moved-on";
/// Where [`MOVED`] leads: its own URL with a trailing slash, so its one
/// hop teaches the Frontier an equivalent form (ADR 0120), work every
/// redirect a crawl follows between two forms does.
const MOVED_TO: &str = "/moved/";
/// The sitemap seed, whose one entry is [`FROM_SITEMAP`].
const SITEMAP: &str = "/sitemap.xml";
/// The sitemap's entry.
const FROM_SITEMAP: &str = "/from-sitemap";
/// The syndication feed served by the B1 fixture, whose one entry is
/// [`FROM_FEED`] (ADR 0139, ADR 0140 F3).
const FEED: &str = "/feed.xml";
/// The syndication feed's entry.
const FROM_FEED: &str = "/from-feed";
/// The seed with a Payload.
const WITH_PAYLOAD: &str = "/with-payload";

/// The path of [`Frontier`]'s items, `/item?id=<n>`.
const ITEM: &str = "/item";

/// The item `/item?<query>` of a site serving `items` of them, each
/// linking the next: a page of its own title, so no two read alike.
fn item_page(query: Option<&str>, items: usize) -> Option<Page> {
    let number: usize = query?.strip_prefix("id=")?.parse().ok()?;
    let next = number + 1;
    let links = if next < items {
        format!("<li><a href=\"{ITEM}?id={next}\">Item {next}</a></li>")
    } else {
        String::new()
    };
    (number < items).then(|| Page {
        head: head(&format!("Item {number}"), &links),
        paragraphs: 0,
    })
}

/// The page at one of the paths only [`Frontier`] serves.
fn frontier_page(path: &str) -> Option<Page> {
    [MOVED_TO, FROM_SITEMAP, FROM_FEED, WITH_PAYLOAD]
        .contains(&path)
        .then(|| Page {
            head: head(path, ""),
            paragraphs: 0,
        })
}

/// The page [`BESIDE_HOST`] answers every path with.
fn beside_page() -> Sent {
    let headers: goodfetch_fetch_tier::Headers = [
        ("content-type", "text/html; charset=utf-8".to_owned()),
        ("content-length", BESIDE_PAGE.len().to_string()),
    ]
    .into_iter()
    .collect();
    plain(200, headers, BESIDE_PAGE.to_owned())
}

/// One answer of no paragraphs: a redirect, or a sitemap.
fn plain(status: u16, headers: goodfetch_fetch_tier::Headers, body: String) -> Sent {
    Sent {
        status,
        headers,
        body: Box::new(Chunks {
            head: Some(Bytes::from(body)),
            left: 0,
            tail: false,
            sent: Arc::new(AtomicU64::new(0)),
        }),
        reused: false,
        decoded: false,
        certificate_exception: None,
        custom_tls: false,
        origin: None,
        forwarded: false,
    }
}

impl Site {
    /// Where `path` redirects, on a site serving [`Frontier`]'s paths.
    fn moved(&self, path: &str) -> Option<&'static str> {
        self.frontier?;
        match path {
            MOVED if self.second_hop => Some(MOVED_ON),
            MOVED => Some(MOVED_TO),
            MOVED_ON if self.second_hop => Some(MOVED_TO),
            _ => None,
        }
    }

    fn source_response(&self, path: &str) -> Option<Sent> {
        self.frontier?;
        if path == SITEMAP {
            self.sitemaps.fetch_add(1, Ordering::Relaxed);
            let body = format!(
                "<?xml version=\"1.0\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\"><url><loc>http://{HOST}{FROM_SITEMAP}</loc></url></urlset>"
            );
            let headers: goodfetch_fetch_tier::Headers = [
                ("content-type", "application/xml".to_owned()),
                ("content-length", body.len().to_string()),
            ]
            .into_iter()
            .collect();
            return Some(plain(200, headers, body));
        }
        if path == FEED {
            let body = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><feed xmlns=\"http://www.w3.org/2005/Atom\"><title>B1</title><entry><link rel=\"alternate\" href=\"http://{HOST}{FROM_FEED}\"/></entry></feed>"
            );
            let headers: goodfetch_fetch_tier::Headers = [
                (
                    "content-type",
                    "application/atom+xml; charset=utf-8".to_owned(),
                ),
                ("content-length", body.len().to_string()),
            ]
            .into_iter()
            .collect();
            return Some(plain(200, headers, body));
        }
        None
    }
}

/// One extra unit of a row's Counted work, done once per page served with
/// that page's head, which `xtask counts` must fail on (ADR 0140).
pub(crate) type Plant = Arc<dyn Fn(&str) + Send + Sync>;

fn sent_page(page: Option<Page>, sent: Arc<AtomicU64>) -> Sent {
    match page {
        Some(page) => Sent {
            status: 200,
            headers: [
                ("content-type", "text/html; charset=utf-8".to_owned()),
                ("content-length", page.len().to_string()),
            ]
            .into_iter()
            .collect(),
            body: Box::new(Chunks {
                head: Some(Bytes::from(page.head)),
                left: page.paragraphs * PARAGRAPH,
                tail: true,
                sent,
            }),
            reused: false,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        },
        // robots.txt and anything else: no such page.
        None => Sent {
            status: 404,
            headers: [("content-length", "0")].into_iter().collect(),
            body: Box::new(Chunks {
                head: None,
                left: 0,
                tail: false,
                sent,
            }),
            reused: false,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        },
    }
}

impl Transport for Site {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let path = hop.url.path();
        self.requests.fetch_add(1, Ordering::Relaxed);
        if self.robots_txt && path == "/robots.txt" {
            let headers: goodfetch_fetch_tier::Headers = [
                ("content-type", "text/plain".to_owned()),
                ("content-length", ROBOTS_TXT.len().to_string()),
            ]
            .into_iter()
            .collect();
            return Box::pin(std::future::ready(Ok(plain(
                200,
                headers,
                ROBOTS_TXT.to_owned(),
            ))));
        }
        if hop.url.host_str() == Some(BESIDE_HOST) {
            self.besides.fetch_add(1, Ordering::Relaxed);
            return Box::pin(std::future::ready(Ok(beside_page())));
        }
        if let Some(to) = self.moved(path) {
            self.hops.fetch_add(1, Ordering::Relaxed);
            let headers: goodfetch_fetch_tier::Headers =
                [("location", to), ("content-length", "0")]
                    .into_iter()
                    .collect();
            return Box::pin(std::future::ready(Ok(plain(302, headers, String::new()))));
        }
        if let Some(sent) = self.source_response(path) {
            return Box::pin(std::future::ready(Ok(sent)));
        }
        if path == "/page-0"
            && self
                .escalating_403
                .as_ref()
                .is_some_and(|once| once.swap(false, Ordering::Relaxed))
        {
            self.attempts.fetch_add(1, Ordering::Relaxed);
            let body = "Forbidden".to_owned();
            let headers: goodfetch_fetch_tier::Headers = [
                ("content-type", "text/html; charset=utf-8".to_owned()),
                ("content-length", body.len().to_string()),
            ]
            .into_iter()
            .collect();
            return Box::pin(std::future::ready(Ok(plain(403, headers, body))));
        }
        // [`body_bytes`] holds the site's own pages, not [`Frontier`]'s.
        let page = page(path, self.linked);
        let sent = if page.is_some() {
            Arc::clone(&self.sent)
        } else {
            Arc::new(AtomicU64::new(0))
        };
        let page = page
            .or_else(|| self.frontier.and_then(|_| frontier_page(path)))
            .or_else(|| (path == ITEM).then(|| item_page(hop.url.query(), self.frontier?))?)
            .map(|page| Page {
                paragraphs: if self.small_pages { 0 } else { page.paragraphs },
                ..page
            })
            .map(|page| {
                self.attempts.fetch_add(1, Ordering::Relaxed);
                Page {
                    paragraphs: self
                        .largest
                        .map_or(page.paragraphs, |largest| page.paragraphs.min(largest)),
                    ..page
                }
            });
        if let (Some(plant), Some(page)) = (&self.plant, &page) {
            plant(&page.head);
        }
        Box::pin(async move { Ok(sent_page(page, sent)) })
    }
}

/// A page's body as it arrives: its head, then its paragraphs in chunks of
/// at most the fixture's 16 KiB, then the tail.
struct Chunks {
    head: Option<Bytes>,
    /// The paragraphs' bytes still to send.
    left: usize,
    /// Whether the tail is still to send.
    tail: bool,
    sent: Arc<AtomicU64>,
}

impl Body for Chunks {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        let chunk = if let Some(head) = self.head.take() {
            Some(head)
        } else if self.left > 0 {
            let length = self.left.min(PARAGRAPHS.len());
            self.left -= length;
            Some(Bytes::from_static(&PARAGRAPHS[..length]))
        } else if std::mem::take(&mut self.tail) {
            Some(Bytes::from_static(TAIL))
        } else {
            None
        };
        if let Some(chunk) = &chunk {
            self.sent.fetch_add(
                u64::try_from(chunk.len()).unwrap_or(u64::MAX),
                Ordering::Relaxed,
            );
        }
        Box::pin(std::future::ready(Ok(chunk)))
    }
}

/// The plant of a Page analysis row `row` other than its parses, its work
/// done through its one counted function, or counted at the seam a run of
/// it crosses; none for any other row.
pub(crate) fn page_analysis_plant(row: Row, work: &CountedWork) -> Option<Plant> {
    let work = work.clone();
    let plant: Plant = match row {
        // An `XPath` expression the engine's cache has not kept, a new one
        // each page, read as a field's locator is (issue 2713).
        Row::PageSelectorCompilations => {
            let planted = AtomicU64::new(0);
            Arc::new(move |_: &str| {
                let n = planted.fetch_add(1, Ordering::Relaxed) + 1;
                goodfetch_fetch_tier::check_xpath(&format!("//h1[{n}]"), &work)
                    .expect("invariant: the plant's expression is XPath 1.0");
            })
        }
        Row::PageFileOpens => Arc::new(move |_: &str| {
            let exe = std::env::current_exe().expect("invariant: a running executable has a path");
            work.open_file(row, OpenOptions::new().read(true), &exe)
                .expect("invariant: a running executable can be read");
        }),
        Row::PageReadabilityRuns
        | Row::PageLocaleFormBuilds
        | Row::PagePluginSerializations
        | Row::PagePluginAnswerParses
        | Row::PageTreeCopies
        | Row::PageShareReadabilityRuns
        | Row::PageBlockClassifications => Arc::new(move |_: &str| work.count(row)),
        _ => return None,
    };
    Some(plant)
}

/// The plant of a Run-trace row `row`: one extra folder or file opened
/// through its one counted function, or one task or formatting counted at
/// the seam it crosses; none for any other row.
pub(crate) fn run_trace_plant(row: Row, work: &CountedWork) -> Option<Plant> {
    let work = work.clone();
    let plant: Plant = match row {
        Row::RunTraceRunFileOpens | Row::RunTraceFileOpens => Arc::new(move |_: &str| {
            let exe = std::env::current_exe().expect("invariant: a running executable has a path");
            work.open_file(row, OpenOptions::new().read(true), &exe)
                .expect("invariant: a running executable can be read");
        }),
        Row::RunTraceRunSpawns | Row::RunTraceSpawns | Row::RunTraceFormattingOff => {
            Arc::new(move |_: &str| work.count(row))
        }
        _ => return None,
    };
    Some(plant)
}

/// What the crawl answered: each Record of `pages`, how many requests a
/// handler handled, the body bytes the site sent and the attempts it served
/// a page to.
pub(crate) struct Crawled {
    pub(crate) records: Vec<Value>,
    pub(crate) handled: u64,
    pub(crate) body_bytes: u64,
    /// The redirects the site answered.
    pub(crate) hops: u64,
    /// The sitemaps it sent.
    pub(crate) sitemaps: u64,
    pub(crate) attempts: u64,
    /// Every request the site was sent: its pages' and robots.txt's.
    pub(crate) requests: u64,
    /// The pages [`BESIDE_HOST`] answered: a handler's navigations beside
    /// its page, each a second copy of a request its Run admitted.
    pub(crate) besides: u64,
    /// Outcomes ending `unchanged` in a Continuous crawl (ADR 0139, ADR 0140).
    pub(crate) unchanged_outcomes: u64,
    /// Outcomes ending `succeeded` (changed or first visit) in the Run report.
    pub(crate) changed_outcomes: u64,
    /// Machine settings reads performed by engine startup before `crawl.start`
    /// (`F2.configuration_reads.engine`, Spec #4141 / #4159).
    pub(crate) engine_configuration_reads: u64,
}

/// The entries the Run traces under `home` hold once its crawl ended: one
/// line each of every `.jsonl` file of a `trace` folder, read from the files,
/// so the count is the files' and not the writer's. Apart from the crawl, so
/// the heap benchmark does not measure it.
#[expect(
    clippy::disallowed_methods,
    reason = "the benchmark reads its Run trace once its engine stopped, on no async worker"
)]
pub(crate) fn entries(home: &Path) -> u64 {
    let mut folders = vec![home.to_owned()];
    let mut entries = 0;
    while let Some(folder) = folders.pop() {
        let Ok(children) = std::fs::read_dir(&folder) else {
            continue;
        };
        for child in children.flatten() {
            let path = child.path();
            if path.is_dir() {
                folders.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "jsonl")
                && folder.file_name().is_some_and(|name| name == "trace")
            {
                let lines = std::fs::read_to_string(&path)
                    .expect("invariant: the Run trace's file is readable")
                    .lines()
                    .count();
                entries += u64::try_from(lines).expect("invariant: a few lines");
            }
        }
    }
    entries
}

/// Counts `(sampled, compared, forced)` `fetch_tier` Provenance entries in
/// `home`'s Run trace files (issue 2513).
#[expect(
    clippy::disallowed_methods,
    reason = "counts benchmark check reads Provenance logs once the Run ended, outside any async worker (ADR 0140)"
)]
pub(crate) fn tier_choices_chosen(home: &Path) -> (u64, u64, u64) {
    let mut folders = vec![home.to_owned()];
    let (mut sampled, mut compared, mut forced) = (0u64, 0u64, 0u64);
    while let Some(folder) = folders.pop() {
        let Ok(children) = std::fs::read_dir(&folder) else {
            continue;
        };
        for child in children.flatten() {
            let path = child.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.file_name().and_then(|name| name.to_str()) == Some("provenance.jsonl") {
                let text = std::fs::read_to_string(&path)
                    .expect("invariant: the Run trace's Provenance file is readable");
                for line in text.lines() {
                    let Ok(entry) = serde_json::from_str::<Value>(line) else {
                        continue;
                    };
                    if entry["action"] == "fetch_tier" {
                        match entry["chosen"].as_str() {
                            Some("sample") => sampled += 1,
                            Some("compared") => compared += 1,
                            Some("forced") => forced += 1,
                            _ => {}
                        }
                    }
                }
            }
        }
    }
    (sampled, compared, forced)
}

/// Counts committed rows in `pages`'s `key_values` table after the Run ends,
/// opened read-only without waking the writer (issue 2386, ADR 0140).
#[expect(
    clippy::disallowed_methods,
    reason = "counts benchmark check reads run.sqlite once the Run ended, outside any async worker (ADR 0140)"
)]
pub(crate) fn committed_key_values(home: &Path) -> usize {
    let version = ProductVersion::parse("1.4.0").expect("invariant: a literal version");
    let path = Home::new(home.to_owned())
        .runs(&version)
        .join("pages")
        .join(RUN_FILE);
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("invariant: the finished Run's run.sqlite is readable");
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM key_values", [], |row| row.get(0))
        .expect("invariant: key_values table exists");
    usize::try_from(count).expect("invariant: non-negative row count")
}

/// Summary of one persisted `revisits` row read from `run.sqlite` after a
/// Continuous crawl Run ends (Spec #5154, #5172; ADR 0139).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CommittedRevisit {
    pub(crate) last_tier: Option<String>,
    pub(crate) visits: i64,
    pub(crate) changes: i64,
    pub(crate) has_signature: bool,
}

/// Reads committed rows from `pages`'s `revisits` table after the Run ends,
/// opened read-only without waking the writer (Spec #5154, #5172; ADR 0139).
#[expect(
    clippy::disallowed_methods,
    reason = "counts benchmark check reads run.sqlite once the Run ended, outside any async worker (ADR 0140)"
)]
pub(crate) fn committed_revisits(home: &Path) -> Vec<CommittedRevisit> {
    let version = ProductVersion::parse("1.4.0").expect("invariant: a literal version");
    let path = Home::new(home.to_owned())
        .runs(&version)
        .join("pages")
        .join(RUN_FILE);
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .expect("invariant: the finished Run's run.sqlite is readable");
    let mut stmt = connection
        .prepare("SELECT last_tier, visits, changes, signature FROM revisits")
        .expect("invariant: revisits table exists");
    stmt.query_map([], |row| {
        let signature: Option<String> = row.get(3)?;
        Ok(CommittedRevisit {
            last_tier: row.get(0)?,
            visits: row.get(1)?,
            changes: row.get(2)?,
            has_signature: signature.as_deref().is_some_and(|s| !s.is_empty()),
        })
    })
    .expect("invariant: revisits rows are readable")
    .collect::<Result<Vec<_>, _>>()
    .expect("invariant: revisits rows decode")
}

/// One in-memory page held by [`ScriptedBrowser`] for B1's `auto_tier` and
/// `continuous_light_browser` cells (issues 2513 and 5172): no browser
/// process, no socket.
struct ScriptedPage {
    url: String,
    title: String,
    links: Vec<(String, String)>,
}

/// An in-memory [`BrowserPages`] stand-in serving B1's pages so `auto` and
/// `continuous_light_browser` exercise browser-backed pages without launching
/// a browser process or opening a socket (issues 2513 and 5172).
struct ScriptedBrowser {
    linked: usize,
    tiers: FetchTiers,
    next: AtomicU64,
    opens: Option<Arc<AtomicU64>>,
    plant: Option<Plant>,
    pages: Mutex<HashMap<PageId, ScriptedPage>>,
}

impl ScriptedBrowser {
    fn new(
        linked: usize,
        tiers: FetchTiers,
        opens: Option<Arc<AtomicU64>>,
        plant: Option<Plant>,
    ) -> Self {
        Self {
            linked,
            tiers,
            next: AtomicU64::new(1),
            opens,
            plant,
            pages: Mutex::new(HashMap::new()),
        }
    }

    fn page_for(&self, url: &str) -> Option<ScriptedPage> {
        let parsed = goodfetch_frontier::Url::parse(url).ok()?;
        let path = parsed.path();
        if path == "/" {
            let links = (0..self.linked)
                .map(|number| (format!("/page-{number}"), format!("Page {number}")))
                .collect();
            return Some(ScriptedPage {
                url: url.to_owned(),
                title: "Index".to_owned(),
                links,
            });
        }
        let number: usize = path.strip_prefix("/page-")?.parse().ok()?;
        if number >= self.linked {
            return None;
        }
        let next = (number + 1) % self.linked;
        Some(ScriptedPage {
            url: url.to_owned(),
            title: format!("Page {number}"),
            links: vec![
                ("/".to_owned(), "Index".to_owned()),
                (format!("/page-{next}"), format!("Page {next}")),
            ],
        })
    }
}

impl BrowserPages for ScriptedBrowser {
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
            let page_id = PageId(format!("scripted-browser-{number}"));
            let (status, status_text) = match self.page_for(&url) {
                Some(scripted) => {
                    if let Some(opens) = &self.opens {
                        opens.fetch_add(1, Ordering::Relaxed);
                    }
                    if let Some(plant) = &self.plant
                        && let Ok(parsed) = goodfetch_frontier::Url::parse(&url)
                        && let Some(doc) = self::page(parsed.path(), self.linked)
                    {
                        plant(&doc.head);
                    }
                    self.pages
                        .lock()
                        .expect("invariant: scripted browser lock is never poisoned")
                        .insert(page_id.clone(), scripted);
                    (200, "OK")
                }
                None => (404, "Not Found"),
            };
            let response = PageResponse {
                url,
                status,
                status_text: status_text.to_owned(),
                headers: BTreeMap::from([(
                    "content-type".to_owned(),
                    "text/html; charset=utf-8".to_owned(),
                )]),
                encoding: Some("UTF-8".to_owned()),
                request_id: format!("scripted-request-{number}"),
                from_service_worker: false,
                redirect_chain: Vec::new(),
            };
            Ok((
                page_id,
                Navigated {
                    response: Some(response),
                },
            ))
        })
    }

    fn close<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, ()> {
        let page_id = page_id.clone();
        Box::pin(async move {
            self.pages
                .lock()
                .expect("invariant: scripted browser lock is never poisoned")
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
        let linked = self.linked;
        Box::pin(async move {
            let path = goodfetch_frontier::Url::parse(&url)
                .map(|parsed| parsed.path().to_owned())
                .unwrap_or_default();
            match page(&path, linked) {
                Some(page) => {
                    let mut body = page.head.into_bytes();
                    body.extend_from_slice(TAIL);
                    Ok(EngineFetched {
                        url,
                        status: 200,
                        headers: vec![(
                            "content-type".to_owned(),
                            "text/html; charset=utf-8".to_owned(),
                        )],
                        body: FetchedBody::Whole(body),
                        forwarded: false,
                        observation: goodfetch_page::page_value::FetchObservation::Live,
                    })
                }
                None => Ok(EngineFetched {
                    url,
                    status: 404,
                    headers: Vec::new(),
                    body: FetchedBody::Whole(Vec::new()),
                    forwarded: false,
                    observation: goodfetch_page::page_value::FetchObservation::Live,
                }),
            }
        })
    }

    fn read<'a>(
        &'a self,
        page_id: &'a PageId,
        function: &'static str,
        argument: Value,
        _cosmetic: CosmeticSelectors,
        operation: &'static str,
    ) -> Opening<'a, Result<Option<Value>, CallError>> {
        let page_id = page_id.clone();
        Box::pin(async move {
            let guard = self
                .pages
                .lock()
                .expect("invariant: scripted browser lock is never poisoned");
            let Some(page) = guard.get(&page_id) else {
                return Ok(None);
            };
            if operation == "revisit.signature" {
                let path = goodfetch_frontier::Url::parse(&page.url)
                    .map(|parsed| parsed.path().to_owned())
                    .unwrap_or_default();
                let html = self::page(&path, self.linked).map_or_else(String::new, |doc| {
                    let mut rendered = doc.head;
                    rendered.push_str(
                        std::str::from_utf8(TAIL).expect("invariant: TAIL is valid UTF-8"),
                    );
                    rendered
                });
                return Ok(Some(json!({
                    "html": html,
                    "base": page.url,
                })));
            }
            if function == goodfetch_page::fields::READ {
                let found: Vec<Value> = argument["fields"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|field| {
                        let selector = field["locator"]["selector"].as_str();
                        if field["locator"]["kind"] == "css" && selector == Some("h1") {
                            json!({
                                "tag": "h1",
                                "text": page.title,
                                "attributes": [],
                            })
                        } else {
                            Value::Null
                        }
                    })
                    .collect();
                return Ok(Some(json!({
                    "baseUrl": page.url,
                    "found": found,
                })));
            }
            if function.contains(goodfetch_frontier::trap_links::READ) {
                let elements: Vec<Value> = page
                    .links
                    .iter()
                    .map(|(href, text)| {
                        json!({
                            "href": href,
                            "text": text,
                            "attributes": [["href", href]],
                            "seen": {
                                "noBox": false,
                                "outsidePage": false,
                                "visibilityHidden": false,
                                "transparent": false,
                                "ariaHidden": false,
                                "clipped": false,
                                "nofollow": false,
                                "cosmetic": false,
                                "revealable": false,
                            },
                        })
                    })
                    .collect();
                return Ok(Some(json!({
                    "url": page.url,
                    "baseUrl": page.url,
                    "encoding": "UTF-8",
                    "elements": elements,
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
            let urls = {
                let guard = self
                    .pages
                    .lock()
                    .expect("invariant: scripted browser lock is never poisoned");
                guard
                    .get(&page_id)
                    .map(|page| (page.url.clone(), page.url.clone()))
            }
            .or_else(|| {
                self.tiers.document(&page_id).map(|document| {
                    (
                        document.url.as_str().to_owned(),
                        document.base_url.as_str().to_owned(),
                    )
                })
            });
            let Some((url, base_url)) = urls else {
                return Err(CallError::protocol(
                    ProtocolFailure::InvalidParams,
                    "The scripted browser page is closed.",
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
                passages: None,
                resolved: None,
                text_status: None,
                pages: None,
                omissions: None,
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

/// `hello`'s line.
fn hello() -> String {
    Hello::needing(Product::Foxhound)
        .id("hello")
        .surface(Surface::Rust)
        .with(|params| {
            params.product_version =
                ProductVersion::parse("1.4.0").expect("invariant: 1.4.0 is a Product version");
        })
        .message()
        .to_string()
}

/// Crawls the site from its index on a Foxhound engine whose fetch tiers
/// serve it from memory, on the Goodfetch home `home`, its paused clock
/// starting at `start` and its entropy seeded with `seed`, and answers
/// every Record of `pages` and the body bytes the site sent.
pub(crate) fn crawl(home: &Path, start: SystemTime, seed: u64) -> Crawled {
    crawl_with(home, start, seed, Options::default())
}

/// Where a crawl's handler navigates its page once its `h1` is visible.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Navigation {
    /// Nowhere: it has handled its page.
    #[default]
    Stays,
    /// To [`BESIDE_HOST`], another domain key, which takes a Permit beside
    /// the Run's own: a second copy (#2171).
    Beside,
}

/// What a crawl runs with beyond the fixture: the counts cells' (ADR 0140).
#[derive(Default)]
pub(crate) struct Options {
    /// Where its engine records, among them its Counted work.
    pub(crate) metrics: Metrics,
    /// The settings the cell sets beside the crawl's own.
    pub(crate) settings: serde_json::Map<String, Value>,
    /// One extra unit of work per page served.
    pub(crate) plant: Option<Plant>,
    /// The fields the crawl reads beside `title`.
    pub(crate) fields: serde_json::Map<String, Value>,
    /// The formats the crawl's extraction asks for: none by default.
    pub(crate) formats: serde_json::Map<String, Value>,
    /// A handler serves each page, on its document tier, in place of the
    /// code-free extraction.
    pub(crate) handler: Option<Handler>,
    /// Where the [`Handler::Waits`] handler navigates its page once its `h1`
    /// is visible.
    pub(crate) navigation: Navigation,
    /// The Frontier's outcomes beyond a links batch.
    pub(crate) frontier: Option<Frontier>,
    /// Every page without its paragraphs: the same batches, hops and sitemaps
    /// in less time, for a run under Callgrind, which counts what admission
    /// does and not the size of a page.
    pub(crate) small_pages: bool,
    /// The VFS its run file opens through (ADR 0140's sync counts).
    pub(crate) run_state_vfs: Option<String>,
    /// The most paragraphs a page holds, for a count that does not depend on
    /// a page's size and a tool too slow for the whole site (Callgrind).
    pub(crate) largest_page: Option<usize>,
    /// The site serves a robots.txt, which the crawl parses and obeys (ADR
    /// 0140's E6), in place of answering it 404.
    pub(crate) robots_txt: bool,
    /// The amount of a Limit of `requests` on the install, which each
    /// request of the crawl charges (ADR 0140's E3).
    pub(crate) limit: Option<u64>,
    /// The VFS the fixture's own setup, such as its Limit, writes through,
    /// apart from the crawl's: a counting one counts the fixture's syncs, which
    /// are no row's, so `xtask counts --strace` sees each sync counted.
    pub(crate) setup_vfs: Option<String>,
    /// How many of [`PAGES`] the site links and serves, all of them when
    /// `None`: a shorter crawl of the same pages, whose difference from the
    /// whole one is what each page more costs (ADR 0140's `F2.prepares`).
    pub(crate) linked_pages: Option<usize>,
    /// What the crawl is sent once it started.
    pub(crate) after_start: AfterStart,
    /// A second engine on the same home crawls the same site beside it, as
    /// the Run [`BESIDE_RUN`], with entropy of its own and on the same
    /// runtime: two engines crawling one site, which share its Politeness
    /// through the per-user file (#2173). Their Records, requests and
    /// counts add up.
    pub(crate) second_engine: bool,
    /// The origins a code-free crawl starts from, each at its index.
    pub(crate) origins: Origins,
    /// Whether the site triggers proxy-tier escalation on `/page-0` (issue 1137).
    pub(crate) escalation: Escalation,
    /// Whether the crawl replays the site from a WARC 1.1 Response recording
    /// written before the crawl starts (ADR 0105, ADR 0140 `F1.file_opens`,
    /// #1024).
    pub(crate) recording: Recording,
    /// How the crawl chooses its fetch tier (default: forced `http`;
    /// [`TierMode::Auto`] leaves `fetch.tier` unset with an in-memory scripted
    /// browser so B1 measures the default tier-choice path, issue 2513).
    pub(crate) tier_mode: TierMode,
    /// Whether the crawl declares a `before_request` Hook in code (ADR 0104,
    /// ADR 0140 `F5.messages_no_hook` / `F5.calls` / `F5.builds`, issue 1481).
    pub(crate) hook_mode: HookMode,
}

/// Whether the scenario extraction includes the default `title` (`h1`) field.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum TitleField {
    /// Includes `title` (`h1`), the default 13-page fixture behavior.
    #[default]
    Included,
    /// Omits `title` so links-only diagnostics request zero fields (#4792).
    Omitted,
}

/// Distinct diagnostic cells for isolating the 13-page whole-process allocation
/// residual (#4792) separately from Markdown conversion (#4696).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ResidualDiagnostic {
    /// Unchanged 13-page default fixture (`in_memory_pages`): `follow: scope`,
    /// `title: h1`, no formats (requests no Markdown), default learning and
    /// block classification.
    Default,
    /// Same 13-page default graph and outputs without paragraph bodies,
    /// isolating fixed setup, SQLite, frontier/link refs, and staged records
    /// from body-size-proportional parsing and readability allocations.
    SmallPages,
    /// Same 13-page full-body graph requesting links only (no fields, no
    /// formats) with `frontier.learning: false` and
    /// `fetch.block_classification: false`, running on the streaming path with
    /// zero DOM parses, tree copies, or analysis handoffs.
    LinksOnlyStreaming,
    /// Same 13-page full-body graph requesting links only (no fields, no
    /// formats) with default learning and block classification enabled, proving
    /// that default `page_signature_of` still demands a DOM tree and handoff.
    LinksOnlyDefaultLearning,
    /// Same 13-page full-body graph requesting `formats: { text: true }`.
    TextFormat,
    /// Same 13-page full-body graph requesting `formats: { markdown: true }`,
    /// isolating Markdown-specific work separately from the default fixture.
    MarkdownFormat,
    /// Same 13-page full-body graph under throughput settings
    /// (`run_state.durability: off`, `dataset.records: false`,
    /// `provenance.log: false`, `frontier.learning: false`,
    /// `fetch.block_classification: false`), keeping admission pacing explicit.
    ThroughputSettings,
}

/// Runs one [`ResidualDiagnostic`] cell on `home` (#4792) while leaving
/// [`Options`] and [`crawl`] untouched.
pub(crate) fn crawl_diagnostic(
    home: &Path,
    start: SystemTime,
    seed: u64,
    kind: ResidualDiagnostic,
    metrics: Metrics,
) -> Crawled {
    let (options, title_field) = match kind {
        ResidualDiagnostic::Default => (
            Options {
                metrics,
                ..Options::default()
            },
            TitleField::Included,
        ),
        ResidualDiagnostic::SmallPages => (
            Options {
                metrics,
                small_pages: true,
                ..Options::default()
            },
            TitleField::Included,
        ),
        ResidualDiagnostic::LinksOnlyStreaming => (
            Options {
                metrics,
                settings: serde_json::Map::from_iter([
                    ("frontier".to_owned(), json!({ "learning": false })),
                    (
                        "fetch".to_owned(),
                        json!({ "tier": "http", "block_classification": false }),
                    ),
                ]),
                ..Options::default()
            },
            TitleField::Omitted,
        ),
        ResidualDiagnostic::LinksOnlyDefaultLearning => (
            Options {
                metrics,
                ..Options::default()
            },
            TitleField::Omitted,
        ),
        ResidualDiagnostic::TextFormat => (
            Options {
                metrics,
                formats: serde_json::Map::from_iter([("text".to_owned(), json!(true))]),
                ..Options::default()
            },
            TitleField::Included,
        ),
        ResidualDiagnostic::MarkdownFormat => (
            Options {
                metrics,
                formats: serde_json::Map::from_iter([("markdown".to_owned(), json!(true))]),
                ..Options::default()
            },
            TitleField::Included,
        ),
        ResidualDiagnostic::ThroughputSettings => (
            Options {
                metrics,
                settings: serde_json::Map::from_iter([
                    ("run_state".to_owned(), json!({ "durability": "off" })),
                    ("provenance".to_owned(), json!({ "log": false })),
                    ("dataset".to_owned(), json!({ "records": false })),
                    ("frontier".to_owned(), json!({ "learning": false })),
                    (
                        "fetch".to_owned(),
                        json!({ "tier": "http", "block_classification": false }),
                    ),
                ]),
                ..Options::default()
            },
            TitleField::Omitted,
        ),
    };
    crawl_configured(home, start, seed, options, title_field)
}

/// Fixed process setup diagnostic (#4792): constructs one Foxhound engine on
/// `home`, exchanges `hello` over the in-memory transport, and shuts down
/// without starting a crawl (0 pages, 0 SQLite run file, 0 parsing).
pub(crate) fn fixed_setup(home: &Path, start: SystemTime, seed: u64) -> u64 {
    engine_startup_configuration_reads(home, start, seed)
}

/// Whether the scenario crawl declares a Hook in code.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum HookMode {
    /// No Hooks declared.
    #[default]
    None,
    /// One `before_request` Hook in code (`tag_request`).
    BeforeRequest,
}

/// Whether the scenario crawl runs live or replays a Response recording.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Recording {
    /// Live against the in-memory [`Site`].
    #[default]
    Live,
    /// Replays a WARC 1.1 recording written under `home` before `crawl.start`.
    Replay,
}

/// How B1's crawl chooses its fetch tier.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum TierMode {
    /// Forces `fetch.tier: http`.
    #[default]
    ForcedHttp,
    /// Leaves `fetch.tier` unset (`auto`) with an in-memory scripted browser.
    Auto,
    /// Registers the in-memory scripted browser through
    /// [`FetchTiers::open_scripted_browser`] so `light_browser` runs its
    /// browser-backed opening and Revisit path without launching Lightpanda.
    ScriptedLightBrowser,
}

/// Whether the scenario site triggers a proxy-tier escalation on `/page-0`.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Escalation {
    /// No synthetic 403 block.
    #[default]
    None,
    /// Answers the first request for `/page-0` with a 403 without a challenge
    /// page so B1 exercises proxy-tier escalation (issue 1137).
    FirstPage403,
}

/// The origins of the site a code-free crawl starts from.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Origins {
    /// [`HOST`] alone.
    #[default]
    One,
    /// [`HOST`] and [`SECOND_ORIGIN_HOST`], a second origin under the
    /// site's domain key, which serves the same pages and robots.txt: one
    /// Run over two origins, whose Records, attempts and body bytes add up
    /// (#1899).
    Two,
}

impl Origins {
    /// The hosts it starts from, [`HOST`] first.
    fn hosts(self) -> &'static [&'static str] {
        match self {
            Self::One => &[HOST],
            Self::Two => &[HOST, SECOND_ORIGIN_HOST],
        }
    }
}

/// The Run of the second engine of [`Options::second_engine`].
pub(crate) const BESIDE_RUN: &str = "beside";

/// The handler that serves each page of a handled crawl, on its document
/// tier.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Handler {
    /// Waits on the page's `h1` as attached, then as visible, which the
    /// tier answers from the page's own document, and answers no Record.
    Waits,
    /// One `page.read` of the page's heading by an `XPath` locator, which
    /// the engine parses once for the crawl (issue 2713), then an answer
    /// with no Record.
    XpathRead,
    /// The reference handler of `E1.handled_page_wire_share` (#2407): one
    /// `page.read` of [`REFERENCE_FIELDS`] fields, one `crawl_request.push`
    /// of what it read and one `crawl_request.enqueue_links` of the page's
    /// links, then an answer with no Record.
    Reference,
    /// In-attempt Key-value store writes and reads (issue 2386, moved from
    /// 791): each attempt stages `key_value_store.set` for its page, reads
    /// back its own staged value via `key_value_store.get`, and reads an
    /// untouched key through the run file's read-only connections, then
    /// answers no Record so the staged write commits inside the attempt's
    /// outcome.
    KeyValueWrites,
}

/// What a crawl is sent once it started.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum AfterStart {
    /// `run.finish` at once.
    #[default]
    Finish,
    /// [`BARRIER_CALLS`] calls that no page will make again, each a barrier
    /// at a level that batches (ADR 0142): a `key_value_store.set` outside a
    /// handler and a `run.add_seed` of its index, a duplicate. Its crawl is
    /// `crawl.keep_alive`, so it is still running when they come, and
    /// `run.finish` ends it once both are answered.
    BarrierCalls,
    /// A Continuous crawl (`crawl.continuous: true`, `revisit.policy: every 2s`)
    /// that completes its first pass, advances the paused clock through one full
    /// revisit cycle, and then sends `run.finish` (ADR 0139, ADR 0140).
    Continuous,
}

/// Revisit interval in milliseconds for [`AfterStart::Continuous`].
const CONTINUOUS_INTERVAL_MS: u64 = 2_000;
/// Simulated duration awaited before `run.finish` in [`AfterStart::Continuous`]:
/// past one full revisit interval (plus batch-flush margin) and before the second.
const CONTINUOUS_SETTLE_MS: u64 = 3_000;

/// The calls a crawl sent [`AfterStart::BarrierCalls`] is made: the batches
/// they may each write are `F2.batches`' own term.
pub(crate) const BARRIER_CALLS: u64 = 2;

/// How the crawl meets the Frontier's outcomes beyond a links batch.
#[derive(Clone, Copy)]
pub(crate) struct Frontier {
    /// Whether the seed's Payload has a schema to fit.
    pub(crate) schema: bool,
    /// How many pages `/item?id=<n>` the whole site serves beside its own,
    /// the first a seed and each linking the next: URLs that differ by one
    /// parameter, each page its own, which the Frontier's learning reads
    /// its evidence for (`F2.evidence_reads`).
    pub(crate) items: usize,
    /// Whether the seed that redirects takes a second hop before its page,
    /// a chain of two, which the in-memory crawl's test counts hop by hop.
    pub(crate) second_hop: bool,
}

impl Frontier {
    /// The items a site linking `linked` of [`PAGES`] serves: as large a
    /// share of them as of its pages, so a shorter site's crawl has fewer
    /// of each.
    pub(crate) fn items_on(self, linked: usize) -> usize {
        self.items * linked / PAGES.len()
    }
}

/// A Limit of `amount` `requests` on the install, set in `home`'s ledger at
/// `start` through `vfs`, which each request of the crawl charges (ADR 0140's
/// E3).
fn set_limit(home: &Path, start: SystemTime, amount: u64, vfs: Option<String>) {
    Ledger::at(Home::new(home.to_owned()).usage_ledger(), vfs)
        .add_limit(
            &Limit {
                scope: LimitScope {
                    kind: INSTALL.to_owned(),
                    id: String::new(),
                },
                usage_kind: REQUESTS.to_owned(),
                currency: None,
                period: None,
                amount,
                must_understand: true,
                set_by: LimitSetter::Person,
            },
            Timestamp::try_from(start).expect("invariant: the fixture's start"),
        )
        .expect("invariant: a new home's ledger is writable");
}

/// Writes the user configuration declaring a two-kind `list` Proxy provider
/// (`datacenter` -> `isp`) for B1's `escalating_403` cell (issue 1137).
#[expect(
    clippy::disallowed_methods,
    reason = "fixture setup writes user configuration before the engine starts, on no async worker"
)]
fn write_escalation_list_config(home: &Path) {
    let folder = home.join("1");
    std::fs::create_dir_all(&folder).expect("invariant: the fixture home is writable");
    std::fs::write(
        folder.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings.proxy.providers.list]\nservers = [{ server = \"http://127.0.0.1:1\", kind = \"datacenter\" }, { server = \"http://127.0.0.1:2\", kind = \"isp\" }]\n",
    )
    .expect("invariant: the fixture user configuration is writable");
}

/// Foxhound's engine on `tiers`, counting on `metrics`.
fn foxhound(tiers: FetchTiers, metrics: Metrics) -> Engine {
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").expect("invariant: a literal version"),
        channel: Channel::CratesIo,
    };
    // Foxhound's composition, its tiers serving from memory.
    let composition = goodfetch_foxhound::composition_with(tiers);
    Engine::new(identity, &composition)
        .expect("invariant: one handler each")
        .with_metrics(metrics)
}

fn apply_after_start_settings(
    after_start: AfterStart,
    settings: &mut serde_json::Map<String, Value>,
) {
    if after_start == AfterStart::BarrierCalls {
        let crawl = settings.entry("crawl").or_insert_with(|| json!({}));
        crawl["keep_alive"] = json!(true);
    } else if after_start == AfterStart::Continuous {
        let crawl = settings.entry("crawl").or_insert_with(|| json!({}));
        crawl["continuous"] = json!({ "enabled": true });
        let revisit = settings.entry("revisit").or_insert_with(|| json!({}));
        revisit["policy"] = json!({ "kind": "every", "interval": CONTINUOUS_INTERVAL_MS });
    }
}

/// Writes a WARC 1.1 Response recording of the scenario site (`/` +
/// `/page-0..linked` + `/robots.txt`) under `home` and returns its path and
/// each recorded page's HTML head (ADR 0105, #1024).
#[expect(
    clippy::disallowed_methods,
    reason = "fixture setup writes the WARC recording before the engine starts, on no async worker"
)]
fn write_replay_warc(
    home: &Path,
    linked: usize,
    small_pages: bool,
    largest_page: Option<usize>,
    robots_txt: bool,
) -> (PathBuf, Vec<String>) {
    let mut out = Vec::new();
    let mut seq = 0u64;
    let mut push_warc = |kind: &str,
                         id: &str,
                         headers: &str,
                         content_type: &str,
                         payload: &[u8]| {
        out.extend_from_slice(
            format!(
                "WARC/1.1\r\nWARC-Type: {kind}\r\nWARC-Record-ID: {id}\r\nWARC-Date: 2026-01-10T00:00:00Z\r\n{headers}Content-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
                payload.len()
            )
            .as_bytes(),
        );
        out.extend_from_slice(payload);
        out.extend_from_slice(b"\r\n\r\n");
    };
    let next_id = |n: &mut u64| {
        *n += 1;
        format!("<urn:uuid:00000000-0000-0000-0000-{:012}>", *n)
    };
    let info_id = next_id(&mut seq);
    push_warc(
        "warcinfo",
        &info_id,
        "",
        "application/warc-fields",
        b"software: goodfetch-foxhound-bench/0.1\r\n",
    );
    let mut add_get = |path: &str, status: u16, content_type: &str, body: &[u8]| {
        let url = format!("http://{HOST}{path}");
        let req_id = next_id(&mut seq);
        let resp_id = next_id(&mut seq);
        let req = format!("GET {path} HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
        let mut resp = format!(
            "HTTP/1.1 {status} OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .into_bytes();
        resp.extend_from_slice(body);
        push_warc(
            "request",
            &req_id,
            &format!("WARC-Target-URI: {url}\r\nWARC-Concurrent-To: {resp_id}\r\n"),
            "application/http; msgtype=request",
            req.as_bytes(),
        );
        push_warc(
            "response",
            &resp_id,
            &format!("WARC-Target-URI: {url}\r\nWARC-Concurrent-To: {req_id}\r\n"),
            "application/http; msgtype=response",
            &resp,
        );
    };
    if robots_txt {
        add_get("/robots.txt", 200, "text/plain", ROBOTS_TXT.as_bytes());
    } else {
        add_get("/robots.txt", 404, "text/plain", b"");
    }
    let mut heads = Vec::with_capacity(linked + 1);
    for path in std::iter::once("/".to_owned()).chain((0..linked).map(|n| format!("/page-{n}"))) {
        let mut page = page(&path, linked).expect("invariant: scenario page path exists");
        if small_pages {
            page.paragraphs = 0;
        }
        if let Some(largest) = largest_page {
            page.paragraphs = page.paragraphs.min(largest);
        }
        heads.push(page.head.clone());
        let mut body = Vec::with_capacity(page.len());
        body.extend_from_slice(page.head.as_bytes());
        let mut left = page.paragraphs * PARAGRAPH;
        while left > 0 {
            let chunk = left.min(PARAGRAPHS.len());
            body.extend_from_slice(&PARAGRAPHS[..chunk]);
            left -= chunk;
        }
        body.extend_from_slice(TAIL);
        add_get(&path, 200, "text/html; charset=utf-8", &body);
    }
    let warc_path = home.join("recording-replay.warc");
    std::fs::write(&warc_path, &out).expect("invariant: the fixture home is writable");
    (warc_path, heads)
}

/// [`crawl`], with `options`.
pub(crate) fn crawl_with(home: &Path, start: SystemTime, seed: u64, options: Options) -> Crawled {
    crawl_configured(home, start, seed, options, TitleField::Included)
}

fn crawl_configured(
    home: &Path,
    start: SystemTime,
    seed: u64,
    options: Options,
    title_field: TitleField,
) -> Crawled {
    let Options {
        metrics,
        mut settings,
        plant,
        fields,
        formats,
        handler,
        navigation,
        frontier,
        small_pages,
        run_state_vfs,
        largest_page,
        limit,
        robots_txt,
        setup_vfs,
        linked_pages,
        after_start,
        second_engine,
        origins,
        escalation,
        recording,
        tier_mode,
        hook_mode,
    } = options;
    let (before_request_hook, escalating_403, recording_replay, auto_tier, scripted_light) = (
        hook_mode == HookMode::BeforeRequest,
        escalation == Escalation::FirstPage403,
        recording == Recording::Replay,
        tier_mode == TierMode::Auto,
        tier_mode == TierMode::ScriptedLightBrowser,
    );
    apply_after_start_settings(after_start, &mut settings);
    let linked = linked_pages.unwrap_or(PAGES.len());
    if let Some(amount) = limit {
        set_limit(home, start, amount, setup_vfs);
    }
    if escalating_403 {
        write_escalation_list_config(home);
    }
    let (site_plant_in, scripted_plant) = if scripted_light {
        (None, plant)
    } else {
        (plant, None)
    };
    let replay = prepare_replay(
        home,
        recording_replay,
        linked,
        (small_pages, largest_page, robots_txt),
        &mut settings,
        site_plant_in,
    );
    let site = build_site(
        replay.site_plant,
        frontier,
        linked,
        (small_pages, largest_page, robots_txt, escalating_403),
    );
    let started = crawl_start_with_replay(
        settings,
        (fields, formats),
        handler,
        frontier,
        (linked, origins),
        (auto_tier, before_request_hook, title_field),
        replay.warc_path.as_deref(),
    );
    let driven = |seed: u64| Driven {
        home,
        start,
        seed,
        metrics: metrics.clone(),
        run_state_vfs: run_state_vfs.clone(),
        handler,
        navigation,
        credits: CREDITS,
        after_start,
    };
    let scripted_opens = scripted_light.then(|| Arc::new(AtomicU64::new(0)));
    let (records, handled, unchanged_outcomes, changed_outcomes) = run_site(
        Arc::clone(&site) as Arc<dyn Transport>,
        ScriptedTier {
            mode: tier_mode,
            linked,
            opens: scripted_opens.clone(),
            plant: scripted_plant,
        },
        &started,
        second_engine,
        seed,
        driven,
        replay.replay_plant.as_ref(),
    );
    let engine_configuration_reads = if second_engine { 2_u64 } else { 1_u64 }
        * engine_startup_configuration_reads(home, start, seed);
    finish_crawled(
        &site,
        recording_replay,
        scripted_opens.as_deref(),
        records,
        handled,
        (unchanged_outcomes, changed_outcomes),
        engine_configuration_reads,
    )
}

fn build_site(
    plant: Option<Plant>,
    frontier: Option<Frontier>,
    linked: usize,
    (small_pages, largest, robots_txt, escalating_403): (bool, Option<usize>, bool, bool),
) -> Arc<Site> {
    Arc::new(Site {
        sent: Arc::new(AtomicU64::new(0)),
        attempts: Arc::new(AtomicU64::new(0)),
        plant,
        frontier: frontier.map(|frontier| frontier.items_on(linked)),
        second_hop: frontier.is_some_and(|frontier| frontier.second_hop),
        small_pages,
        hops: Arc::new(AtomicU64::new(0)),
        sitemaps: Arc::new(AtomicU64::new(0)),
        largest,
        robots_txt,
        requests: Arc::new(AtomicU64::new(0)),
        linked,
        besides: Arc::new(AtomicU64::new(0)),
        escalating_403: escalating_403.then(|| Arc::new(AtomicBool::new(true))),
    })
}

struct ReplaySetup {
    warc_path: Option<PathBuf>,
    site_plant: Option<Plant>,
    replay_plant: Option<(Plant, Vec<String>)>,
}

fn prepare_replay(
    home: &Path,
    recording_replay: bool,
    linked: usize,
    (small_pages, largest_page, robots_txt): (bool, Option<usize>, bool),
    settings: &mut serde_json::Map<String, Value>,
    plant: Option<Plant>,
) -> ReplaySetup {
    if !recording_replay {
        return ReplaySetup {
            warc_path: None,
            site_plant: plant,
            replay_plant: None,
        };
    }
    let (warc_path, heads) = write_replay_warc(home, linked, small_pages, largest_page, robots_txt);
    // Clear `network.resolve` so `HOST` is answered from the recording
    // rather than bypassed as a loopback-resolved host (ADR 0105).
    settings.insert("network".to_owned(), json!({ "resolve": {} }));
    ReplaySetup {
        warc_path: Some(warc_path),
        site_plant: None,
        replay_plant: plant.map(|plant| (plant, heads)),
    }
}

fn crawl_start_with_replay(
    settings: serde_json::Map<String, Value>,
    extraction: (
        serde_json::Map<String, Value>,
        serde_json::Map<String, Value>,
    ),
    handler: Option<Handler>,
    frontier: Option<Frontier>,
    site: (usize, Origins),
    (auto_tier, before_request_hook, title_field): (bool, bool, TitleField),
    warc_path: Option<&Path>,
) -> Value {
    let mut started = crawl_start(
        settings,
        extraction,
        handler,
        frontier,
        site,
        auto_tier,
        title_field,
    );
    if let Some(warc_path) = warc_path {
        started["params"]["recording"] = json!({
            "mode": "replay",
            "path": warc_path.to_string_lossy(),
        });
    }
    if before_request_hook {
        started["params"]["hooks"] = json!([{
            "name": "tag_request",
            "stage": "before_request",
        }]);
    }
    started
}

fn finish_crawled(
    site: &Site,
    recording_replay: bool,
    scripted_opens: Option<&AtomicU64>,
    records: Vec<Value>,
    handled: u64,
    (unchanged_outcomes, changed_outcomes): (u64, u64),
    engine_configuration_reads: u64,
) -> Crawled {
    let opens = scripted_opens.map_or(0, |opens| opens.load(Ordering::Relaxed));
    Crawled {
        records,
        handled,
        body_bytes: site.sent.load(Ordering::Relaxed),
        hops: site.hops.load(Ordering::Relaxed),
        sitemaps: site.sitemaps.load(Ordering::Relaxed),
        attempts: if recording_replay {
            changed_outcomes
        } else if scripted_opens.is_some() {
            opens
        } else {
            site.attempts.load(Ordering::Relaxed)
        },
        requests: site.requests.load(Ordering::Relaxed) + opens,
        besides: site.besides.load(Ordering::Relaxed),
        unchanged_outcomes,
        changed_outcomes,
        engine_configuration_reads,
    }
}

/// Measures the machine-settings reads performed by a single engine startup
/// (`hello` without starting any Run): the zero-run baseline
/// `F2.configuration_reads.engine` (Spec #4141 / #4159).
fn engine_startup_configuration_reads(home: &Path, start: SystemTime, seed: u64) -> u64 {
    let metrics = Metrics::default();
    let work = metrics.counted_work().clone();
    let site: Arc<dyn Transport> = Arc::new(Site {
        sent: Arc::default(),
        attempts: Arc::default(),
        plant: None,
        frontier: None,
        second_hop: false,
        small_pages: true,
        hops: Arc::default(),
        sitemaps: Arc::default(),
        largest: None,
        robots_txt: false,
        requests: Arc::default(),
        linked: 0,
        besides: Arc::default(),
        escalating_403: None,
    });
    let engine = foxhound(FetchTiers::serving(site), metrics);
    let (network, dialer) = transport::in_memory();
    let client = async {
        let (reader, mut writer) = dialer
            .connect()
            .await
            .expect("invariant: the engine listens")
            .split();
        let mut lines = BufReader::new(reader).lines();
        send(&mut writer, &hello()).await;
        let reply = next_line(&mut lines)
            .await
            .expect("invariant: hello is answered");
        assert!(decode(&reply).get("result").is_some(), "{reply}");
        writer.shutdown().await.expect("invariant: in memory");
        while let Ok(Some(_)) = lines.next_line().await {}
    };
    goodfetch_test_support::runtime().block_on(async {
        let (served, ()) = tokio::join!(
            engine.run_attached(
                Network::InMemory(network),
                dependencies(home, start, seed, None)
            ),
            client
        );
        served.expect("invariant: the engine got its Connection");
    });
    work.read(goodfetch_counted_work::Row::ConfigurationReads)
}

#[derive(Clone)]
struct ScriptedTier {
    mode: TierMode,
    linked: usize,
    opens: Option<Arc<AtomicU64>>,
    plant: Option<Plant>,
}

fn run_site<'a>(
    site: Arc<dyn Transport>,
    scripted: ScriptedTier,
    started: &Value,
    second_engine: bool,
    seed: u64,
    driven: impl Fn(u64) -> Driven<'a>,
    replay_plant: Option<&(Plant, Vec<String>)>,
) -> (Vec<Value>, u64, u64, u64) {
    if second_engine {
        let mut beside = started.clone();
        beside["params"]["run_id"] = json!(BESIDE_RUN);
        let ((mut records, handled, u1, c1), (more, more_handled, u2, c2)) =
            goodfetch_test_support::runtime().block_on(async {
                tokio::join!(
                    serve_with(
                        Arc::clone(&site),
                        scripted.clone(),
                        started,
                        driven(seed),
                        replay_plant
                    ),
                    serve_with(site, scripted, &beside, driven(seed + 1), replay_plant),
                )
            });
        records.extend(more);
        (records, handled + more_handled, u1 + u2, c1 + c2)
    } else {
        goodfetch_test_support::runtime().block_on(serve_with(
            site,
            scripted,
            started,
            driven(seed),
            replay_plant,
        ))
    }
}

/// What [`drive`] runs a crawl on: the Goodfetch home `home`, a paused
/// clock starting at `start`, entropy seeded with `seed`, `metrics`, where
/// its engine records, among them its Counted work, and the VFS its run
/// file opens through; the `handler` that serves its pages, if any, so it
/// keeps no Record of the code-free extraction; and the `credits` its read
/// of the Records gives, at least one a Record.
pub(crate) struct Driven<'a> {
    pub(crate) home: &'a Path,
    pub(crate) start: SystemTime,
    pub(crate) seed: u64,
    pub(crate) metrics: Metrics,
    pub(crate) run_state_vfs: Option<String>,
    pub(crate) handler: Option<Handler>,
    /// Where the [`Handler::Waits`] handler navigates its page once its `h1`
    /// is visible.
    pub(crate) navigation: Navigation,
    pub(crate) credits: u64,
    /// What the crawl is sent once it started.
    pub(crate) after_start: AfterStart,
}

/// Runs the crawl `crawl_start` starts as the Run `pages`, on a Foxhound
/// engine whose fetch tiers send each hop to `site`, and answers every
/// Record of its Dataset `pages` and how many requests a handler handled:
/// what each in-memory benchmark's crawl is driven by, the site and the
/// crawl its own (B1's above, B4's in `examples/counts-extraction.rs`).
pub(crate) fn drive(
    site: Arc<dyn Transport>,
    crawl_start: &Value,
    on: Driven<'_>,
) -> (Vec<Value>, u64, u64, u64) {
    goodfetch_test_support::runtime().block_on(serve(site, crawl_start, on, None))
}

fn invoke_replay_plant(replay_plant: Option<&(Plant, Vec<String>)>) {
    if let Some((plant, heads)) = replay_plant {
        for head in heads {
            plant(head);
        }
    }
}

/// [`drive`]'s crawl, on the runtime it is awaited on: the Run is the one
/// `crawl_start` names.
async fn serve(
    site: Arc<dyn Transport>,
    crawl_start: &Value,
    on: Driven<'_>,
    replay_plant: Option<&(Plant, Vec<String>)>,
) -> (Vec<Value>, u64, u64, u64) {
    serve_with(
        site,
        ScriptedTier {
            mode: TierMode::ForcedHttp,
            linked: 0,
            opens: None,
            plant: None,
        },
        crawl_start,
        on,
        replay_plant,
    )
    .await
}

/// Drives the in-memory client side of [`serve_with`] through crawl start,
/// handler calls, finish, and record streaming.
async fn drive_client(
    dialer: transport::InMemoryDialer,
    crawl_start: &Value,
    handler: Option<Handler>,
    navigation: Navigation,
    credits: &str,
    after_start: AfterStart,
    replay_plant: Option<&(Plant, Vec<String>)>,
) -> (Vec<Value>, u64, u64, u64) {
    let run = crawl_start["params"]["run_id"]
        .as_str()
        .expect("invariant: a crawl's start names its Run");
    let (reader, mut writer) = dialer
        .connect()
        .await
        .expect("invariant: the engine listens")
        .split();
    let mut lines = BufReader::new(reader).lines();
    send(&mut writer, &hello()).await;
    send(&mut writer, &encode(crawl_start)).await;
    let mut records = Vec::new();
    let mut unchanged_outcomes = 0u64;
    let mut changed_outcomes = 0u64;
    let mut requests = Handled::of(handler, navigation);
    let mut calls_out = 0;
    while let Some(line) = next_line(&mut lines).await {
        let message = decode(&line);
        if message["method"] == "crawl_hook.handle" {
            let reply = json!({
                "jsonrpc": "2.0",
                "id": message["id"],
                "result": {},
            });
            send(&mut writer, &encode(&reply)).await;
            continue;
        }
        if requests.read(&message, &mut writer).await {
            continue;
        }
        if message["id"] == "start" && after_start == AfterStart::BarrierCalls {
            assert!(message.get("result").is_some(), "{message}");
            send(&mut writer, &set(run)).await;
            send(&mut writer, &add_seed(run)).await;
            calls_out = BARRIER_CALLS;
        } else if message["id"] == "start" && after_start == AfterStart::Continuous {
            assert!(message.get("result").is_some(), "{message}");
            tokio::time::sleep(std::time::Duration::from_millis(CONTINUOUS_SETTLE_MS)).await;
            send(&mut writer, &finish(run)).await;
        } else if message["id"] == "start" {
            assert!(message.get("result").is_some(), "{message}");
            invoke_replay_plant(replay_plant);
            send(&mut writer, &finish(run)).await;
        } else if message["id"] == "set" || message["id"] == "add" {
            assert!(message.get("result").is_some(), "{message}");
            calls_out -= 1;
            if calls_out == 0 {
                send(&mut writer, &finish(run)).await;
            }
        } else if message["id"] == "finish" {
            assert!(message.get("result").is_some(), "{message}");
            unchanged_outcomes = message["result"]["requests"]["unchanged"]
                .as_u64()
                .unwrap_or(0);
            changed_outcomes = message["result"]["requests"]["succeeded"]
                .as_u64()
                .unwrap_or(0);
            if handler.is_some() {
                break;
            }
            send(&mut writer, &records_of(run)).await;
            send(&mut writer, credits).await;
        } else if message["method"] == "$/record" {
            records.push(message["params"]["record"]["value"].clone());
        } else if message["id"] == "records" {
            assert!(message.get("result").is_some(), "{message}");
            break;
        }
    }
    writer.shutdown().await.expect("invariant: in memory");
    while let Ok(Some(_)) = lines.next_line().await {}
    (
        records,
        requests.answered(),
        unchanged_outcomes,
        changed_outcomes,
    )
}

/// [`serve`], with an optional in-memory [`BrowserPages`] stand-in for `auto`
/// tier choice or scripted `light_browser` without a real browser process
/// (issues 2513 and 5172).
async fn serve_with(
    site: Arc<dyn Transport>,
    scripted: ScriptedTier,
    crawl_start: &Value,
    on: Driven<'_>,
    replay_plant: Option<&(Plant, Vec<String>)>,
) -> (Vec<Value>, u64, u64, u64) {
    let Driven {
        home,
        start,
        seed,
        metrics,
        run_state_vfs,
        handler,
        navigation,
        credits,
        after_start,
    } = on;
    let tiers = FetchTiers::serving(site);
    match scripted.mode {
        TierMode::ForcedHttp => {}
        TierMode::Auto => {
            tiers.opened(Arc::new(ScriptedBrowser::new(
                scripted.linked,
                tiers.clone(),
                None,
                None,
            )) as Arc<dyn BrowserPages>);
        }
        TierMode::ScriptedLightBrowser => {
            tiers.open_scripted_browser(Arc::new(ScriptedBrowser::new(
                scripted.linked,
                tiers.clone(),
                scripted.opens,
                scripted.plant,
            )) as Arc<dyn BrowserPages>);
        }
    }
    let engine = foxhound(tiers, metrics);
    let credits = json!({
        "jsonrpc": "2.0", "method": "$/credit",
        "params": { "id": "records", "credits": credits },
    })
    .to_string();
    let (network, dialer) = transport::in_memory();
    let client = drive_client(
        dialer,
        crawl_start,
        handler,
        navigation,
        &credits,
        after_start,
        replay_plant,
    );
    let (served, read) = tokio::join!(
        engine.run_attached(
            Network::InMemory(network),
            dependencies(home, start, seed, run_state_vfs)
        ),
        client
    );
    served.expect("invariant: the engine got its Connection");
    read
}

/// `count` links of the site as a shop's pages write them: every fourth one a
/// spelling of the one before (tracking parameters, another order, a
/// fragment, a `;jsessionid=`), the rest distinct pages with encoded
/// characters, so the URL key's every rule runs and identities meet.
pub(crate) fn shop_links(count: usize) -> Vec<String> {
    (0..count)
        .map(|link| {
            let page = link / 4 * 3 + link % 4;
            match link % 4 {
                3 => format!(
                    "http://{HOST}/item/{};jsessionid=0A1B?utm_source=mail&size=m&colour=%7eblue#reviews",
                    page - 1
                ),
                2 => format!("http://{HOST}/item/{page}?colour=%c3%a9t%c3%a9&size=m&&gclid=x"),
                _ => format!("http://{HOST}/item/{page}?size=m&colour=%7eblue"),
            }
        })
        .collect()
}

/// Starts a code-free crawl from `urls`, each a seed, on the fixture's
/// engine, home, clock and entropy, and aborts it once its start answered:
/// the Run's start admits every seed through the crawl's Run state as it
/// makes the run file, which the `admit_seeds` benchmark counts. Answers
/// how many seeds it sent.
pub(crate) fn start_with_seeds(
    home: &Path,
    start: SystemTime,
    seed: u64,
    urls: &[String],
) -> usize {
    let tiers = FetchTiers::serving(Arc::new(Site {
        sent: Arc::default(),
        attempts: Arc::default(),
        plant: None,
        frontier: None,
        second_hop: false,
        small_pages: true,
        hops: Arc::default(),
        sitemaps: Arc::default(),
        largest: None,
        robots_txt: false,
        requests: Arc::default(),
        linked: 0,
        besides: Arc::default(),
        escalating_403: None,
    }));
    let engine = foxhound(tiers, Metrics::default());
    let seeds: Vec<Value> = urls
        .iter()
        .map(|url| json!({ "url": url, "label": "page" }))
        .collect();
    let started = json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": "pages",
            "seeds": seeds,
            "datasets": [],
            "extraction": {
                "formats": {},
                "follow": "scope",
                "fields": { "title": { "locator": { "kind": "css", "selector": "h1" } } },
            },
            "settings": {
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "delay": 0 } },
                "network": { "resolve": { HOST: ["127.0.0.1"] } },
                "egress": { "private_ranges": [HOST] },
            },
        },
    });
    goodfetch_test_support::runtime().block_on(async {
        let (network, dialer) = transport::in_memory();
        let client = async {
            let (reader, mut writer) = dialer
                .connect()
                .await
                .expect("invariant: the engine listens")
                .split();
            let mut lines = BufReader::new(reader).lines();
            send(&mut writer, &hello()).await;
            send(&mut writer, &started.to_string()).await;
            while let Ok(Some(line)) = lines.next_line().await {
                let message: Value =
                    serde_json::from_str(&line).expect("invariant: the engine writes JSON");
                if message["id"] == "start" {
                    assert!(message.get("result").is_some(), "{message}");
                    send(
                        &mut writer,
                        &on_run("abort", "run.abort", "pages", json!({})),
                    )
                    .await;
                } else if message["id"] == "abort" {
                    assert!(message.get("result").is_some(), "{message}");
                    break;
                }
            }
            writer.shutdown().await.expect("invariant: in memory");
            while let Ok(Some(_)) = lines.next_line().await {}
        };
        let (served, ()) = tokio::join!(
            engine.run_attached(
                Network::InMemory(network),
                dependencies(home, start, seed, None)
            ),
            client
        );
        served.expect("invariant: the engine got its Connection");
    });
    urls.len()
}

/// What the engine runs on: the Goodfetch home `home`, a paused clock from
/// `start`, entropy seeded with `seed`, blocking work inline and its run
/// files opened through `run_state_vfs`.
fn dependencies(
    home: &Path,
    start: SystemTime,
    seed: u64,
    run_state_vfs: Option<String>,
) -> Dependencies {
    Dependencies {
        environment: std::collections::BTreeMap::new(),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        // Point at an empty explicit `GOODFETCH_BROWSERS_PATH` so in-memory
        // `FetchTiers::serving` runs never probe a host distribution Chromium
        // when no scripted browser seam is attached.
        home: Home::new(home.to_owned()).with_browsers_path(Some(home.join("no-browser"))),
        clock: Clock::paused(start),
        entropy: Entropy::seeded(seed),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions {
            vfs: run_state_vfs,
            ..RunStateOptions::default()
        },
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

/// The call `id` of `method` on the Run `run`, with `params` beside its
/// Run ID.
fn on_run(id: &str, method: &str, run: &str, mut params: Value) -> String {
    params["run_id"] = json!(run);
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
}

/// `run.finish` of `run`, which answers once the crawl's work items are
/// done.
fn finish(run: &str) -> String {
    on_run("finish", "run.finish", run, json!({}))
}

/// `key_value_store.set` of `run`, outside any handler: a call no page
/// will make again.
fn set(run: &str) -> String {
    on_run(
        "set",
        "key_value_store.set",
        run,
        json!({ "key": "cursor", "value": 3 }),
    )
}

/// `run.add_seed` of the site's index to `run`, outside any attempt: a
/// duplicate of its first seed, which adds no page.
fn add_seed(run: &str) -> String {
    on_run(
        "add",
        "run.add_seed",
        run,
        json!({ "seed": { "url": format!("http://{HOST}/"), "label": "page" } }),
    )
}

/// `run.records` of `run`'s Dataset `pages`, once the Run ended: it answers
/// once every Record is sent.
fn records_of(run: &str) -> String {
    on_run("records", "run.records", run, json!({ "dataset": "pages" }))
}

/// Enough credits for every Record of B1's site.
const CREDITS: u64 = 1000;

fn default_crawl_settings(
    cell: serde_json::Map<String, Value>,
    auto_tier: bool,
) -> serde_json::Map<String, Value> {
    let mut settings = serde_json::Map::from_iter([
        ("politeness".to_owned(), json!({ "domain": { "delay": 0 } })),
        (
            "network".to_owned(),
            json!({ "resolve": {
                HOST: ["127.0.0.1"],
                SECOND_ORIGIN_HOST: ["127.0.0.1"],
                BESIDE_HOST: ["127.0.0.1"],
            } }),
        ),
        (
            "egress".to_owned(),
            json!({ "private_ranges": [HOST, SECOND_ORIGIN_HOST, BESIDE_HOST] }),
        ),
    ]);
    if !auto_tier {
        settings.insert("fetch".to_owned(), json!({ "tier": "http" }));
    }
    settings.extend(cell);
    settings
}

/// The code-free `crawl.start` from the site's index: every in-scope link
/// followed, each page's `h1` its Record's `title`, no Politeness delay,
/// and the site's host mapped to an address the egress policy lets
/// through, which no connection reaches. A cell's own settings, `cell`,
/// replace a key of these whole; its `fields` join `title`, and its
/// extraction asks for its `formats`.
fn crawl_start(
    cell: serde_json::Map<String, Value>,
    (mut fields, formats): (
        serde_json::Map<String, Value>,
        serde_json::Map<String, Value>,
    ),
    handler: Option<Handler>,
    frontier: Option<Frontier>,
    (linked, origins): (usize, Origins),
    auto_tier: bool,
    title_field: TitleField,
) -> Value {
    let mut settings = default_crawl_settings(cell, auto_tier);
    let mut seeds = Vec::new();
    let mut labels = json!({});
    if let Some(frontier) = frontier {
        seeds.extend([
            json!({ "url": format!("http://{HOST}{MOVED}"), "label": "page" }),
            json!({
                "sitemap": format!("http://{HOST}{SITEMAP}"),
                "rules": [{ "pattern": "**", "label": "page" }],
            }),
            json!({
                "url": format!("http://{HOST}{WITH_PAYLOAD}"),
                "label": "typed",
                "payload": { "isbn": "1" },
            }),
        ]);
        if frontier.items_on(linked) > 0 {
            seeds.push(json!({ "url": format!("http://{HOST}{ITEM}?id=0"), "label": "page" }));
        }
        labels = if frontier.schema {
            json!({ "typed": { "payload": {
                "type": "object",
                "required": ["isbn"],
                "properties": { "isbn": { "type": "string" } },
            } } })
        } else {
            json!({ "typed": {} })
        };
    }
    if let Some(handler) = handler {
        settings.insert(
            "crawl".to_owned(),
            json!({ "handler": { "concurrency": 1 } }),
        );
        let pages: Vec<Value> = std::iter::once("/".to_owned())
            .chain((0..linked).map(|number| format!("/page-{number}")))
            .map(|path| json!({ "url": format!("http://{HOST}{path}"), "label": "page" }))
            .collect();
        seeds.splice(0..0, pages);
        labels["page"] = json!({});
        let mut params = json!({
            "run_id": "pages",
            "seeds": seeds,
            "labels": labels,
            "settings": settings,
        });
        // The reference handler pushes what it read into a Dataset of its
        // own.
        if handler == Handler::Reference {
            params["datasets"] = json!([{ "name": "pages" }]);
        }
        return json!({
            "jsonrpc": "2.0",
            "id": "start",
            "method": "crawl.start",
            "params": params,
        });
    }
    if title_field == TitleField::Included {
        fields.insert(
            "title".to_owned(),
            json!({ "locator": { "kind": "css", "selector": "h1" } }),
        );
    }
    let indexes = origins.hosts().iter();
    seeds.splice(
        0..0,
        indexes.map(|host| json!({ "url": format!("http://{host}/"), "label": "page" })),
    );
    json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": "pages",
            "seeds": seeds,
            "labels": labels,
            "datasets": [],
            "extraction": {
                "formats": formats,
                "follow": "scope",
                "fields": fields,
            },
            "settings": settings,
        },
    })
}

/// The handler a crawl's pages are served by, and what it holds between
/// its messages.
enum Handled {
    None,
    Waits(Waits),
    XpathRead(XpathRead),
    Reference(Reference),
    KeyValueWrites(KeyValueWrites),
}

impl Handled {
    fn of(handler: Option<Handler>, navigation: Navigation) -> Self {
        match handler {
            None => Self::None,
            Some(Handler::Waits) => Self::Waits(Waits {
                navigation,
                ..Waits::default()
            }),
            Some(Handler::XpathRead) => Self::XpathRead(XpathRead::default()),
            Some(Handler::Reference) => Self::Reference(Reference::default()),
            Some(Handler::KeyValueWrites) => Self::KeyValueWrites(KeyValueWrites::default()),
        }
    }

    /// Whether `message` was the handler's, having done its next step.
    async fn read(&mut self, message: &Value, writer: &mut ConnectionWriter) -> bool {
        match self {
            Self::None => false,
            Self::Waits(waits) => waits.read(message, writer).await,
            Self::XpathRead(xpath_read) => xpath_read.read(message, writer).await,
            Self::Reference(reference) => reference.read(message, writer).await,
            Self::KeyValueWrites(kv) => kv.read(message, writer).await,
        }
    }

    /// The requests it answered.
    fn answered(&self) -> u64 {
        match self {
            Self::None => 0,
            Self::Waits(waits) => waits.answered,
            Self::XpathRead(xpath_read) => xpath_read.answered,
            Self::Reference(reference) => reference.answered,
            Self::KeyValueWrites(kv) => kv.answered,
        }
    }
}

/// The handler of [`Handler::KeyValueWrites`] (issue 2386, moved from 791):
/// on each `crawl_request.handle`, stages `key_value_store.set` with the
/// attempt, reads back its own staged key, reads an untouched key through the
/// run file's read-only connections, and answers no Record so the staged write
/// commits inside the attempt's outcome.
#[derive(Default)]
struct KeyValueWrites {
    handling: BTreeMap<String, Value>,
    answered: u64,
}

impl KeyValueWrites {
    fn attempt_of(handle: &Value) -> Value {
        json!({
            "crawl_request_id": handle["crawl_request"]["id"],
            "lease_epoch": handle["lease_epoch"],
        })
    }

    /// Whether `message` was the handler's, having done its next step.
    async fn read(&mut self, message: &Value, writer: &mut ConnectionWriter) -> bool {
        let id = message["id"].as_str().unwrap_or_default();
        if message["method"] == "crawl_request.handle" {
            let key = self.handling.len().to_string();
            let handle = &message["params"];
            let set = request(
                &format!("kv-set-{key}"),
                "key_value_store.set",
                &json!({
                    "run_id": handle["run_id"],
                    "key": format!("page/{key}"),
                    "value": { "url": handle["crawl_request"]["url"] },
                    "attempt": Self::attempt_of(handle),
                }),
            );
            send(writer, &encode(&set)).await;
            let mut handling = handle.clone();
            handling["request"] = message["id"].clone();
            self.handling.insert(key, handling);
        } else if let Some(key) = id.strip_prefix("kv-set-") {
            assert!(message.get("result").is_some(), "{message}");
            let handle = &self.handling[key];
            let own = request(
                &format!("kv-own-{key}"),
                "key_value_store.get",
                &json!({
                    "run_id": handle["run_id"],
                    "key": format!("page/{key}"),
                    "attempt": Self::attempt_of(handle),
                }),
            );
            send(writer, &encode(&own)).await;
        } else if let Some(key) = id.strip_prefix("kv-own-") {
            let handle = &self.handling[key];
            assert_eq!(
                message["result"]["value"],
                json!({ "url": handle["crawl_request"]["url"] }),
                "attempt must read back its own staged Key-value write: {message}"
            );
            let untouched = request(
                &format!("kv-read-{key}"),
                "key_value_store.get",
                &json!({
                    "run_id": handle["run_id"],
                    "key": "shared",
                    "attempt": Self::attempt_of(handle),
                }),
            );
            send(writer, &encode(&untouched)).await;
        } else if let Some(key) = id.strip_prefix("kv-read-") {
            assert_eq!(
                message["result"]["value"],
                Value::Null,
                "untouched key read must succeed through the run file's read-only connections: {message}"
            );
            let answer = json!({
                "jsonrpc": "2.0",
                "id": self.handling[key]["request"],
                "result": {},
            });
            send(writer, &encode(&answer)).await;
            self.answered += 1;
        } else {
            return false;
        }
        true
    }
}

/// The handler of [`Handler::XpathRead`]: on each `crawl_request.handle`,
/// reads its page's heading by the `XPath` locator `//h1`, then answers no
/// Record.
#[derive(Default)]
struct XpathRead {
    /// Each request a read is out for, by its key.
    reading: BTreeMap<String, Value>,
    answered: u64,
}

impl XpathRead {
    /// Whether `message` was the handler's, having done its next step.
    async fn read(&mut self, message: &Value, writer: &mut ConnectionWriter) -> bool {
        let id = message["id"].as_str().unwrap_or_default();
        if message["method"] == "crawl_request.handle" {
            let key = self.reading.len().to_string();
            let fields = json!({
                "heading": { "locator": { "kind": "xpath", "selector": "//h1" } },
            });
            let read = request(
                &format!("xpath-{key}"),
                "page.read",
                &json!({ "page_id": message["params"]["page_id"], "fields": fields }),
            );
            send(writer, &encode(&read)).await;
            self.reading.insert(key, message["id"].clone());
        } else if let Some(key) = id.strip_prefix("xpath-") {
            assert!(
                message["result"]["values"]["heading"].is_string(),
                "{message}"
            );
            let answer = json!({
                "jsonrpc": "2.0",
                "id": self.reading[key],
                "result": {},
            });
            send(writer, &encode(&answer)).await;
            self.answered += 1;
        } else {
            return false;
        }
        true
    }
}

/// The handler of a crawl: on each `crawl_request.handle`, waits on its page's
/// `h1` as attached, then as visible, then, when its `navigation` goes
/// beside, navigates the page to [`BESIDE_HOST`], then answers no Record.
#[derive(Default)]
struct Waits {
    /// Each request a wait is out for: its ID and its page's.
    waiting: BTreeMap<String, (Value, Value)>,
    answered: u64,
    navigation: Navigation,
}

impl Waits {
    /// Whether `message` was the handler's, having done its next step.
    async fn read(&mut self, message: &Value, writer: &mut ConnectionWriter) -> bool {
        let id = message["id"].as_str().unwrap_or_default();
        if message["method"] == "crawl_request.handle" {
            let key = self.waiting.len().to_string();
            let page = message["params"]["page_id"].clone();
            send(
                writer,
                &wait_for(&format!("attached-{key}"), &page, "attached"),
            )
            .await;
            self.waiting.insert(key, (message["id"].clone(), page));
        } else if let Some(key) = id.strip_prefix("attached-") {
            assert!(message.get("result").is_some(), "{message}");
            let (_, page) = &self.waiting[key];
            send(
                writer,
                &wait_for(&format!("visible-{key}"), page, "visible"),
            )
            .await;
        } else if let Some(key) = id.strip_prefix("visible-")
            && self.navigation == Navigation::Beside
        {
            assert!(message.get("result").is_some(), "{message}");
            let (_, page) = &self.waiting[key];
            let goto = json!({
                "jsonrpc": "2.0",
                "id": format!("beside-{key}"),
                "method": "page.goto",
                "params": { "page_id": page, "url": format!("http://{BESIDE_HOST}/") },
            });
            send(writer, &goto.to_string()).await;
        } else if let Some(key) = id
            .strip_prefix("visible-")
            .or_else(|| id.strip_prefix("beside-"))
        {
            assert!(message.get("result").is_some(), "{message}");
            let (request, _) = &self.waiting[key];
            let answer = json!({ "jsonrpc": "2.0", "id": request, "result": {} });
            send(writer, &answer.to_string()).await;
            self.answered += 1;
        } else {
            return false;
        }
        true
    }
}

/// `locator.wait_for` on the served page `page`'s `h1`, reaching `state`.
fn wait_for(id: &str, page: &Value, state: &str) -> String {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "locator.wait_for",
        "params": {
            "locator": { "page_id": page, "selector": "h1" },
            "state": state,
        },
    })
    .to_string()
}

/// The fields the reference handler reads of each page in one `page.read`.
pub(crate) const REFERENCE_FIELDS: usize = 20;

/// The paragraphs of the fixture's smallest page, each of which the
/// reference handler's fields read in turn: every page holds as many.
const READ_PARAGRAPHS: usize = PAGES[0];

/// The reference handler (#2407): on each `crawl_request.handle`, one
/// `page.read` of [`REFERENCE_FIELDS`] fields, then one `crawl_request.push`
/// of the values it read, then one `crawl_request.enqueue_links` of the
/// page's links, which the crawl's seeds already hold, then an answer with
/// no Record.
#[derive(Default)]
struct Reference {
    /// Each request a step is out for: the handle's params.
    handling: BTreeMap<String, Value>,
    answered: u64,
}

impl Reference {
    /// Whether `message` was the handler's, having done its next step.
    async fn read(&mut self, message: &Value, writer: &mut ConnectionWriter) -> bool {
        let id = message["id"].as_str().unwrap_or_default();
        if message["method"] == "crawl_request.handle" {
            let key = self.handling.len().to_string();
            let handle = &message["params"];
            let read = request(
                &format!("read-{key}"),
                "page.read",
                &json!({ "page_id": handle["page_id"], "fields": reference_fields() }),
            );
            send(writer, &encode(&read)).await;
            let mut handling = handle.clone();
            handling["request"] = message["id"].clone();
            self.handling.insert(key, handling);
        } else if let Some(key) = id.strip_prefix("read-") {
            let values = &message["result"]["values"];
            assert_eq!(
                values.as_object().map(serde_json::Map::len),
                Some(REFERENCE_FIELDS),
                "{message}"
            );
            let handle = &self.handling[key];
            let push = request(
                &format!("push-{key}"),
                "crawl_request.push",
                &json!({
                    "run_id": handle["run_id"],
                    "crawl_request_id": handle["crawl_request"]["id"],
                    "lease_epoch": handle["lease_epoch"],
                    "dataset": "pages",
                    "records": [values],
                }),
            );
            send(writer, &encode(&push)).await;
        } else if let Some(key) = id.strip_prefix("push-") {
            assert!(message.get("result").is_some(), "{message}");
            let handle = &self.handling[key];
            let enqueue = request(
                &format!("enqueue-{key}"),
                "crawl_request.enqueue_links",
                &json!({
                    "run_id": handle["run_id"],
                    "crawl_request_id": handle["crawl_request"]["id"],
                    "lease_epoch": handle["lease_epoch"],
                    "locator": { "page_id": handle["page_id"], "selector": "nav a" },
                    "label": "page",
                }),
            );
            send(writer, &encode(&enqueue)).await;
        } else if let Some(key) = id.strip_prefix("enqueue-") {
            assert!(message.get("result").is_some(), "{message}");
            let answer = json!({
                "jsonrpc": "2.0",
                "id": self.handling[key]["request"],
                "result": {},
            });
            send(writer, &encode(&answer)).await;
            self.answered += 1;
        } else {
            return false;
        }
        true
    }
}

/// The request `method` with `params`, sent under `id`.
fn request(id: &str, method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params })
}

/// The reference handler's [`REFERENCE_FIELDS`] fields: the page's title,
/// its heading, its first link's `href`, and its paragraphs' texts in turn
/// for the rest.
fn reference_fields() -> Value {
    let css = |selector: &str| json!({ "kind": "css", "selector": selector });
    let mut fields = serde_json::Map::from_iter([
        ("title".to_owned(), json!({ "locator": css("title") })),
        ("heading".to_owned(), json!({ "locator": css("h1") })),
        (
            "link".to_owned(),
            json!({ "locator": css("nav a"), "attribute": "href" }),
        ),
    ]);
    for field in fields.len()..REFERENCE_FIELDS {
        let paragraph = field % READ_PARAGRAPHS + 1;
        fields.insert(
            format!("paragraph_{field}"),
            json!({ "locator": css(&format!("main > p:nth-of-type({paragraph})")) }),
        );
    }
    Value::Object(fields)
}

/// The client's wire, each step in a function of its own that Callgrind
/// names (`E1.handled_page_wire_share`): `message` encoded as its line.
#[inline(never)]
pub(crate) fn encode(message: &Value) -> String {
    message.to_string()
}

/// The message `line` holds, decoded.
#[inline(never)]
pub(crate) fn decode(line: &str) -> Value {
    serde_json::from_str(line).expect("invariant: the engine writes JSON")
}

/// The next line the engine wrote, `None` once it wrote its last.
async fn next_line(lines: &mut Lines<BufReader<ConnectionReader>>) -> Option<String> {
    Wire(pin!(lines.next_line())).await.ok().flatten()
}

/// Writes `line` and its newline.
async fn send(writer: &mut ConnectionWriter, line: &str) {
    Wire(pin!(async {
        writer
            .write_all(line.as_bytes())
            .await
            .expect("invariant: in memory");
        writer.write_all(b"\n").await.expect("invariant: in memory");
    }))
    .await;
}

/// The client reading or writing its Connection, `future`, each poll in a
/// function of its own that Callgrind names (`E1.handled_page_wire_share`).
struct Wire<'a, F>(Pin<&'a mut F>);

impl<F: Future> Future for Wire<'_, F> {
    type Output = F::Output;

    #[inline(never)]
    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<F::Output> {
        self.0.as_mut().poll(context)
    }
}

#[cfg(test)]
mod residual_isolation_tests {
    use super::*;

    fn run_diagnostic(kind: ResidualDiagnostic) -> (Crawled, CountedWork) {
        let home = tempfile::tempdir().expect("invariant: tempdir");
        let metrics = Metrics::none();
        let work = metrics.counted_work().clone();
        let crawled = crawl_diagnostic(home.path(), std::time::UNIX_EPOCH, 0, kind, metrics);
        (crawled, work)
    }

    #[test]
    fn default_fixture_requests_no_markdown_and_preserves_13_page_denominator() {
        let (crawled, work) = run_diagnostic(ResidualDiagnostic::Default);
        let pages = u64::try_from(PAGES.len() + 1).expect("invariant: 13 pages");

        assert_eq!(crawled.body_bytes, body_bytes());
        assert_eq!(crawled.attempts, pages);
        assert_eq!(crawled.records.len(), PAGES.len() + 1);
        assert!(
            crawled
                .records
                .iter()
                .all(|record| record.get("markdown").is_none() && record.get("text").is_none()),
            "default 13-page fixture must request neither Markdown nor text"
        );
        assert_eq!(work.read(Row::PageParses), pages);
        assert_eq!(work.read(Row::PageReadabilityRuns), pages);
        // Goodfetch's own counted tree copy is 0 when no formats are requested;
        // the 30.35 MB (11.30x) Tree::clone measured under DHAT occurs inside
        // dom_smoothie::Readability::grab_article via page_signature_of.
        assert_eq!(work.read(Row::PageTreeCopies), 0);
        assert_eq!(work.read(Row::PageAnalysisHandoffs), pages);
    }

    #[test]
    fn links_text_and_markdown_are_distinct_diagnostics_with_explicit_tree_and_handoff_needs() {
        let pages = u64::try_from(PAGES.len() + 1).expect("invariant: 13 pages");
        let (links_streaming, links_streaming_work) =
            run_diagnostic(ResidualDiagnostic::LinksOnlyStreaming);
        let (links_learning, links_learning_work) =
            run_diagnostic(ResidualDiagnostic::LinksOnlyDefaultLearning);
        let (text, text_work) = run_diagnostic(ResidualDiagnostic::TextFormat);
        let (markdown, markdown_work) = run_diagnostic(ResidualDiagnostic::MarkdownFormat);

        // Links-only without learning/classification runs streaming with 0 parses,
        // 0 readability runs, 0 tree copies, and 0 analysis handoffs while keeping
        // the exact 13-page graph and body-byte denominator.
        assert_eq!(links_streaming.body_bytes, body_bytes());
        assert_eq!(links_streaming.attempts, pages);
        assert_eq!(links_streaming_work.read(Row::PageParses), 0);
        assert_eq!(links_streaming_work.read(Row::PageReadabilityRuns), 0);
        assert_eq!(links_streaming_work.read(Row::PageTreeCopies), 0);
        assert_eq!(links_streaming_work.read(Row::PageAnalysisHandoffs), 0);

        // Links-only with default learning enabled still forces a full DOM parse,
        // readability run, and analysis handoff per page for signatures (with 0
        // Goodfetch-level tree copies; dom_smoothie clones internally).
        assert_eq!(links_learning.body_bytes, body_bytes());
        assert_eq!(links_learning.attempts, pages);
        assert_eq!(links_learning_work.read(Row::PageParses), pages);
        assert_eq!(links_learning_work.read(Row::PageReadabilityRuns), pages);
        assert_eq!(links_learning_work.read(Row::PageTreeCopies), 0);
        assert_eq!(links_learning_work.read(Row::PageAnalysisHandoffs), pages);

        // Text and Markdown diagnostics preserve the 13-page graph and each produce
        // their own nonempty format output separately from the default fixture.
        assert_eq!(text.body_bytes, body_bytes());
        assert_eq!(text.attempts, pages);
        assert_eq!(text.records.len(), PAGES.len() + 1);
        assert!(text.records.iter().all(|record| {
            record["text"].as_str().is_some_and(|s| !s.is_empty())
                && record.get("markdown").is_none()
        }));
        assert_eq!(text_work.read(Row::PageParses), pages);
        assert_eq!(text_work.read(Row::PageAnalysisHandoffs), pages);

        assert_eq!(markdown.body_bytes, body_bytes());
        assert_eq!(markdown.attempts, pages);
        assert_eq!(markdown.records.len(), PAGES.len() + 1);
        assert!(markdown.records.iter().all(|record| {
            record["markdown"].as_str().is_some_and(|s| !s.is_empty())
                && record.get("text").is_none()
        }));
        assert_eq!(markdown_work.read(Row::PageParses), pages);
        assert_eq!(markdown_work.read(Row::PageAnalysisHandoffs), pages);
    }

    #[test]
    fn fixed_setup_small_pages_and_throughput_settings_stay_distinct_from_default() {
        let pages = u64::try_from(PAGES.len() + 1).expect("invariant: 13 pages");
        let home = tempfile::tempdir().expect("invariant: tempdir");
        let startup_reads = fixed_setup(home.path(), std::time::UNIX_EPOCH, 0);
        assert!(startup_reads >= 1, "engine startup reads machine settings");

        let (small, small_work) = run_diagnostic(ResidualDiagnostic::SmallPages);
        assert_eq!(small.attempts, pages);
        assert_eq!(small.records.len(), PAGES.len() + 1);
        assert!(
            small.body_bytes < body_bytes() / 100,
            "small-pages isolates fixed/per-page overhead from 2.68 MB paragraph bodies"
        );
        assert_eq!(small_work.read(Row::PageParses), pages);

        let (throughput, throughput_work) = run_diagnostic(ResidualDiagnostic::ThroughputSettings);
        assert_eq!(throughput.body_bytes, body_bytes());
        assert_eq!(throughput.attempts, pages);
        assert!(
            throughput.records.is_empty(),
            "throughput diagnostic disables record retention"
        );
        // Zero politeness delay still goes through Politeness admission per request.
        assert!(
            throughput.requests >= pages,
            "zero delay still paces requests through admission"
        );
        assert_eq!(throughput_work.read(Row::PageParses), 0);
        assert_eq!(throughput_work.read(Row::PageReadabilityRuns), 0);
        assert_eq!(throughput_work.read(Row::PageAnalysisHandoffs), 0);
    }
}
