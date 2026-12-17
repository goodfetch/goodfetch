//! B4's counts cells (ADR 0140's note of 2026-11-14, spec #2164): the
//! extraction path's work per page. Each cell runs a code-free crawl with
//! `formats: { text: true }` and the field `title`, on the engine and
//! through the driver `benches/scenarios.rs` gives B1, over the Proving
//! ground's article site served from memory, and prints what it counted as
//! one JSON line, which `xtask counts` divides and holds to the Quality
//! register's limits.
//!
//! The site is the fixture `benches/fixtures/article-site-16.html`: the 16
//! documents of the article site of 16 pages, which the Proving ground's
//! own test holds equal to what it serves (#2136's page: a header, a nav,
//! an article of a few paragraphs with one ad slot a default Filter list's
//! cosmetic rule matches, an aside and a footer). No benchmark links the
//! Proving ground, so the pages are served from here.
//!
//! The cells:
//!
//! - `default`: the crawl at its defaults, from the site's first page,
//!   every link followed, on one host;
//! - `filter_lists_off`: `filter_lists.ads`, `.trackers` and `.annoyances`
//!   off, so no rule list is built and no rule tested, and the ad stays;
//! - `host_cache_off`: `filter_lists.host_cache: 0`, so each page builds
//!   its own rule list;
//! - `single_attempt`: `extraction.readability: single_attempt`, so the
//!   main-content step tries each page once; it runs the step as often as
//!   `default` does, which the example checks;
//! - `many_hosts`: the same pages, one on each of [`HOSTS`] hosts, each a
//!   seed and no link followed, since a host enters the host cache only
//!   through a page: more hosts than the cache's default bound.
//!
//! The rows are those B4 holds: `F1.rule_list_builds`, `F1.rule_tests`,
//! `F1.analysis_handoffs`, `F1.parses` and `F1.tree_copies` per page, and
//! `F1.host_cache_entries` and `F1.host_cache_bytes` per crawl, read as the
//! crawl ended. A code-free crawl that asks for a format reads its formats
//! ahead in its page's one hand-off, on a copy of the tree its untouched
//! readers parsed (#2189): one parse a page. It prints no
//! `F1.readability_runs`, 2 a page here, the formats' main-content step on
//! the cleaned tree beside the Page signature's on the tree as served (ADR
//! 0138), which stays B1's row. `F1.tree_copies` is 1 a page, the read
//! ahead's copy, as the landmarks fallback reads the tree its built-in kept
//! (#2639), and 2 in `single_attempt`, whose step reads the tree in place,
//! so the fallback reads a copy taken before it: the register names that
//! cell's figure (the owner, 2026-11-16, #2639's option A).
//!
//! `F1.clean_up_instructions` is the instructions Callgrind counts in the
//! clean-up's removal and whatever it calls, on the `default` cell, for
//! which this example runs again as `--callgrind default` under Callgrind:
//! the base of spec #2164's 40 % criterion. That run crawls the site twice,
//! on engines sharing one cache of compilations, and Callgrind counts the
//! second crawl alone, so the rules' selectors, compiled once per engine,
//! are no page's instructions. It is the figure of this
//! example's build, the `dev` profile, whose parsing, selector matching and
//! Filter-list engine are optimized (`Cargo.toml`); `just compare`'s
//! Callgrind cell reads the release build's whole page. Without Valgrind
//! it goes unprinted, which `xtask counts` fails as a row not counted.
//!
//! `F1.selector_compilation_instructions` is what that first crawl left
//! out: the instructions Callgrind counts in the compilation of each
//! selector, the one counted function every compilation goes through
//! (`CountedWork::compile_selector`), over one crawl of the `default` cell
//! on an engine whose cache of compilations starts empty, for which this
//! example runs again as `--callgrind-compilations default`. A crawl on
//! an engine of its own runs first and goes uncounted: what the process
//! sets up once, such as the table of HTML names a first compilation
//! would otherwise fill, is no crawl's compilation. It is paid
//! once per engine and rules version whatever the pages that follow (ADR
//! 0138), so it is read per crawl: the Clean-up rules' selectors and the
//! engine's own, compiled as the crawl starts. The cache's insert of each
//! is not in it, its cost varying from run to run with its hasher's seed.
//!
//! `F1.generic_set_instructions` is the other work that crawl leaves out:
//! the instructions Callgrind counts in the build of the version's generic
//! set (`Generic::of`), which the Filter lists' load does once per version
//! (ADR 0138, issue 2191), not a page's removal. A third run of this example
//! under Callgrind reads it, as `--callgrind default` again, over the same
//! counted crawl, whose engine loads its own Filter lists: per crawl.
//!
//! `--plant <row>` does one extra unit of that row's work per page served,
//! in every cell: a count more, for `F1.clean_up_instructions` one more
//! removal of the page served, for `F1.selector_compilation_instructions`
//! [`PLANTED_SELECTORS`] selectors more compiled, and for
//! `F1.generic_set_instructions` one more load of the embedded Filter lists
//! in the crawl. The crawl fails here if it read a page's text wrong, if
//! the work it counts did not happen, or if the Filter lists off did not
//! take their work away.
#![expect(clippy::disallowed_methods, reason = "benchmark harness, ADR 0071")]
#![expect(
    clippy::print_stderr,
    reason = "the counts harness (ADR 0140): why a row goes unprinted, which `xtask counts` fails, beside its finding"
)]
#![expect(
    clippy::print_stdout,
    reason = "the counts harness (ADR 0140): the benchmark's one output, which `xtask counts` reads"
)]

#[path = "../benches/scenarios.rs"]
#[expect(
    dead_code,
    reason = "B1's site and crawl, which its own benchmarks run and this one does not"
)]
mod scenarios;

use std::sync::{Arc, LazyLock};

use bytes::Bytes;
use goodfetch_clean_up_rules::matching::Choices;
use goodfetch_clean_up_rules::removal::{self, HostCache, Rules};
use goodfetch_clean_up_rules::rules::FilterLists;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::politeness::PolitenessOptions;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::BlockingPolicy;
use goodfetch_engine::transport::{self, ConnectionWriter, Network};
use goodfetch_engine::{Channel, Dependencies, Engine, Identity};
use goodfetch_fetch_tier::{Body, FetchTiers, Hop, Reuse, Sending, Sent, Transport};
use goodfetch_protocol::catalog::Product;
use goodfetch_protocol::connection::{ProductVersion, Surface};
use goodfetch_test_client::Hello;
use goodfetch_test_support::callgrind;
use scenarios::{AfterStart, Driven, Navigation, Plant, drive};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};

/// The article site of 16 pages, its documents in page order.
const SITE: &str = include_str!("../benches/fixtures/article-site-16.html");

/// The end of each of [`SITE`]'s documents.
const DOCUMENT_END: &str = "</html>\n";

/// The host of the one-host cells.
const HOST: &str = "article.test";

/// The hosts of the `many_hosts` cell, one page each: twice the host
/// cache's default bound of 1,024 (spec #2164), so the cell reaches it.
/// Their names are of one length, so whichever the cache keeps, it holds
/// the same bytes.
const HOSTS: usize = 2_048;

/// The ad's marker, which the right answer of a page cleaned at the
/// defaults does not hold (`proving-ground`'s article site).
const AD: &str = "Sponsored offer from Harbourline Freight";

/// The rows B4 holds per page.
const PER_PAGE: [Row; 5] = [
    Row::PageRuleListBuilds,
    Row::PageRuleTests,
    Row::PageAnalysisHandoffs,
    Row::PageParses,
    Row::PageTreeCopies,
];

/// The rows B4 holds per crawl, read as the crawl ended.
const PER_CRAWL: [Row; 2] = [Row::PageHostCacheEntries, Row::PageHostCacheBytes];

/// The clean-up's instructions, and the function Callgrind counts them
/// beneath, named as Callgrind names it.
const INSTRUCTIONS: &str = "F1.clean_up_instructions";
const REMOVAL: &str = "goodfetch_clean_up_rules::removal::remove";

/// The selectors' compilations' instructions, and the function Callgrind
/// counts them beneath, named as Callgrind names it.
const COMPILATIONS: &str = "F1.selector_compilation_instructions";
const COMPILE: &str = "<goodfetch_counted_work::CountedWork>::compile_selector";

/// The generic set's build's instructions, and the function Callgrind
/// counts them beneath, named as Callgrind names it.
const GENERIC_SET: &str = "F1.generic_set_instructions";
const GENERIC_BUILD: &str = "<goodfetch_clean_up_rules::generic::Generic>::of";

/// How many selectors the plant of [`COMPILATIONS`] compiles per page:
/// enough for its instructions to clear the row's tolerance.
const PLANTED_SELECTORS: usize = 64;

/// The cell whose crawl runs again under Callgrind.
const DEFAULT: &str = "default";

/// The cell whose main-content step tries each page once.
const SINGLE_ATTEMPT: &str = "single_attempt";

/// The cell that reads explicitly selected PDF documents via `page.formats`
/// across text, Markdown, opt-in per-page Markdown, opt-in layout, and a
/// repeated read alongside an unlisted PDF inactive control (ADR 0119, #4853).
const PDF_DOCUMENTS_CELL: &str = "pdf_documents";

/// Number of explicitly selected PDF documents crawled by [`PDF_DOCUMENTS_CELL`].
const PDF_DOCUMENT_COUNT: usize = 4;

/// The pages of [`SITE`].
fn pages() -> Vec<&'static str> {
    SITE.split_inclusive(DOCUMENT_END).collect()
}

/// The site, served from memory: the page `/sites/16/<n>` on any host, and
/// nothing else, so each host's robots.txt is answered 404.
struct Site {
    pages: Vec<&'static str>,
    /// Run once per page it serves: the benchmark's own extra unit of work.
    plant: Option<Plant>,
}

impl Transport for Site {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let page = hop
            .url
            .path()
            .strip_prefix("/sites/16/")
            .and_then(|number| number.parse::<usize>().ok())
            .and_then(|number| self.pages.get(number.checked_sub(1)?))
            .copied();
        if let (Some(plant), Some(page)) = (&self.plant, page) {
            plant(page);
        }
        let (status, content_type) = match page {
            Some(_) => (200, "text/html; charset=utf-8"),
            None => (404, "text/plain"),
        };
        let body = page.unwrap_or_default();
        Box::pin(std::future::ready(Ok(Sent {
            status,
            headers: [
                ("content-type", content_type.to_owned()),
                ("content-length", body.len().to_string()),
            ]
            .into_iter()
            .collect(),
            body: Box::new(Whole(Some(Bytes::from_static(body.as_bytes())))),
            reused: false,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        })))
    }
}

/// A page's body, arriving in one chunk borrowed from the fixture.
struct Whole(Option<Bytes>);

impl Body for Whole {
    fn chunk(&mut self) -> Sending<'_, Option<Bytes>> {
        let chunk = self.0.take().filter(|chunk| !chunk.is_empty());
        Box::pin(std::future::ready(Ok(chunk)))
    }
}

/// One cell: its name, the settings it runs with beside the crawl's own,
/// whether its pages are spread one a host, whether its Filter lists are
/// off, so it builds no rule list and keeps the ad, and whether its host
/// cache is, so each page builds its own.
struct Cell {
    name: &'static str,
    settings: Value,
    many_hosts: bool,
    filter_lists_off: bool,
    host_cache_off: bool,
}

fn cells() -> [Cell; 5] {
    let cell = |name, settings| Cell {
        name,
        settings,
        many_hosts: false,
        filter_lists_off: false,
        host_cache_off: false,
    };
    [
        cell(DEFAULT, json!({})),
        Cell {
            filter_lists_off: true,
            ..cell(
                "filter_lists_off",
                json!({ "filter_lists": { "ads": false, "trackers": false, "annoyances": false } }),
            )
        },
        Cell {
            host_cache_off: true,
            ..cell(
                "host_cache_off",
                json!({ "filter_lists": { "host_cache": 0 } }),
            )
        },
        cell(
            SINGLE_ATTEMPT,
            json!({ "extraction": { "readability": "single_attempt" } }),
        ),
        Cell {
            many_hosts: true,
            ..cell("many_hosts", json!({}))
        },
    ]
}

impl Cell {
    /// The URL of each page its crawl starts from: the site's first page,
    /// or, spread over [`HOSTS`] hosts, each host's one page.
    fn seeds(&self) -> Vec<String> {
        if self.many_hosts {
            (0..HOSTS)
                .map(|host| format!("http://h{host:04}.{HOST}/sites/16/{}", host % 16 + 1))
                .collect()
        } else {
            vec![format!("http://{HOST}/sites/16/1")]
        }
    }

    /// The pages its crawl reaches.
    fn pages(&self) -> usize {
        if self.many_hosts { HOSTS } else { 16 }
    }

    /// Its `crawl.start`: each page's text and its `title`, every link
    /// followed from the first page, or the seeds alone where each is a
    /// host's one page, on the `http` tier with no Politeness delay, each
    /// host mapped to an address the egress policy lets through, which no
    /// connection reaches. Its own settings replace a key of these whole.
    fn crawl_start(&self) -> Value {
        let seeds = self.seeds();
        let hosts: Vec<String> = seeds
            .iter()
            .filter_map(|seed| Some(url::Url::parse(seed).ok()?.host_str()?.to_owned()))
            .collect();
        let resolve: Map<String, Value> = hosts
            .iter()
            .map(|host| (host.clone(), json!(["127.0.0.1"])))
            .collect();
        let mut settings = Map::from_iter([
            ("fetch".to_owned(), json!({ "tier": "http" })),
            ("politeness".to_owned(), json!({ "domain": { "delay": 0 } })),
            ("network".to_owned(), json!({ "resolve": resolve })),
            ("egress".to_owned(), json!({ "private_ranges": hosts })),
        ]);
        if let Value::Object(own) = &self.settings {
            settings.extend(own.clone());
        }
        let seeds: Vec<Value> = seeds
            .iter()
            .map(|url| json!({ "url": url, "label": "page" }))
            .collect();
        json!({
            "jsonrpc": "2.0",
            "id": "start",
            "method": "crawl.start",
            "params": {
                "run_id": "pages",
                "seeds": seeds,
                "labels": {},
                "datasets": [],
                "extraction": {
                    "formats": { "text": true },
                    "follow": if self.many_hosts { "none" } else { "scope" },
                    "fields": {
                        "title": { "locator": { "kind": "css", "selector": "title" } },
                    },
                },
                "settings": settings,
            },
        })
    }
}

/// The embedded Filter lists, for the plant of [`INSTRUCTIONS`].
static LISTS: LazyLock<FilterLists> =
    LazyLock::new(|| FilterLists::embedded().expect("invariant: the embedded Filter lists load"));

/// The plant of the row named `name`: one more count on `work`, the
/// crawl's, for [`INSTRUCTIONS`] one more removal of the page served, and
/// for [`COMPILATIONS`] [`PLANTED_SELECTORS`] selectors more compiled,
/// and for [`GENERIC_SET`] one more load of the Filter lists in the crawl,
/// counted nowhere but by Callgrind.
fn plant(name: &str, work: &CountedWork) -> Plant {
    if name == GENERIC_SET {
        let loaded = Arc::new(std::sync::Once::new());
        return Arc::new(move |_: &str| {
            loaded.call_once(|| {
                std::hint::black_box(
                    FilterLists::embedded().expect("invariant: the embedded Filter lists load"),
                );
            });
        });
    }
    if name == COMPILATIONS {
        return Arc::new(|_: &str| {
            let apart = CountedWork::default();
            for at in 0..PLANTED_SELECTORS {
                let selector = format!("div.planted-{at} > p:nth-child(2n+1)");
                std::hint::black_box(
                    apart.compile_selector(Row::PageSelectorCompilations, &selector),
                );
            }
        });
    }
    if name == INSTRUCTIONS {
        return Arc::new(|page: &str| {
            let apart = CountedWork::default();
            let document = apart.parse_html(Row::PageParses, page);
            let choices = Choices {
                ads: true,
                trackers: true,
                annoyances: true,
                ..Choices::default()
            };
            let rules = Rules {
                lists: &LISTS,
                version: "planted",
                choices: &choices,
                hosts: &HostCache::new(0),
            };
            let url = format!("http://{HOST}/planted");
            std::hint::black_box(removal::remove(&document, &url, rules, &apart));
        });
    }
    if name == Row::PageDocumentParses.name() {
        return Arc::new(|_: &str| {});
    }
    let Some(row) = PER_PAGE
        .into_iter()
        .chain(PER_CRAWL)
        .find(|row| row.name() == name)
    else {
        panic!("no plant for the row {name}");
    };
    let work = work.clone();
    Arc::new(move |_: &str| work.count(row))
}

/// Builds a minimal valid two-page PDF 1.4 document with distinct text per
/// document index so `counts-extraction` exercises real PDF parsing without
/// external fixture files.
fn build_minimal_pdf(doc_index: usize) -> Bytes {
    let stream1 = format!(
        "BT /F1 18 Tf 72 720 Td (Report {doc_index} Heading) Tj /F1 12 Tf 0 -24 Td (Document {doc_index} page one body text.) Tj ET"
    );
    let stream2 = format!("BT /F1 12 Tf 72 700 Td (Document {doc_index} page two details.) Tj ET");
    let objects: Vec<String> = vec![
        "1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_owned(),
        "2 0 obj\n<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>\nendobj\n".to_owned(),
        "3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 7 0 R >> >> /Contents 4 0 R >>\nendobj\n".to_owned(),
        format!(
            "4 0 obj\n<< /Length {} >>\nstream\n{stream1}\nendstream\nendobj\n",
            stream1.len()
        ),
        "5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>\nendobj\n".to_owned(),
        format!(
            "6 0 obj\n<< /Length {} >>\nstream\n{stream2}\nendstream\nendobj\n",
            stream2.len()
        ),
        "7 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n".to_owned(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::with_capacity(objects.len());
    for obj in &objects {
        offsets.push(out.len());
        out.extend_from_slice(obj.as_bytes());
    }
    let xref_offset = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for offset in offsets {
        out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    Bytes::from(out)
}

/// In-memory PDF site serving [`PDF_DOCUMENT_COUNT`] selected PDFs and one
/// unlisted PDF inactive control.
struct PdfSite {
    docs: Vec<Bytes>,
    unlisted: Bytes,
    plant_document_parse: Option<CountedWork>,
}

impl Transport for PdfSite {
    fn send<'a>(&'a self, hop: &'a Hop, _reuse: Reuse) -> Sending<'a, Sent> {
        let path = hop.url.path();
        let selected = path
            .strip_prefix("/pdfs/doc-")
            .and_then(|rest| rest.strip_suffix(".pdf"))
            .and_then(|num| num.parse::<usize>().ok())
            .and_then(|num| self.docs.get(num.checked_sub(1)?))
            .cloned();
        if selected.is_some()
            && let Some(work) = &self.plant_document_parse
        {
            work.count(Row::PageDocumentParses);
        }
        let (status, content_type, body) = if let Some(pdf) = selected {
            (200, "application/pdf", pdf)
        } else if path == "/pdfs/unlisted.pdf" {
            (200, "application/pdf", self.unlisted.clone())
        } else {
            (404, "text/plain", Bytes::new())
        };
        Box::pin(std::future::ready(Ok(Sent {
            status,
            headers: [
                ("content-type", content_type.to_owned()),
                ("content-length", body.len().to_string()),
            ]
            .into_iter()
            .collect(),
            body: Box::new(Whole(Some(body))),
            reused: false,
            decoded: false,
            certificate_exception: None,
            custom_tls: false,
            origin: None,
            forwarded: false,
        })))
    }
}

/// Runs the [`PDF_DOCUMENTS_CELL`] crawl: [`PDF_DOCUMENT_COUNT`] explicitly
/// selected PDFs each queried for text+Markdown, opt-in per-page Markdown,
/// opt-in layout, and a repeated text read, plus one unlisted PDF inactive
/// control skipped at the response head.
fn crawl_pdf_documents(planted: Option<&str>) -> CountedWork {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let plant_document_parse =
        (planted == Some(Row::PageDocumentParses.name())).then(|| work.clone());
    let site = Arc::new(PdfSite {
        docs: (1..=PDF_DOCUMENT_COUNT).map(build_minimal_pdf).collect(),
        unlisted: build_minimal_pdf(99),
        plant_document_parse,
    });
    let tiers = FetchTiers::serving(site);
    let identity = Identity {
        product: Product::Foxhound,
        product_version: ProductVersion::parse("1.4.0").expect("invariant: a literal version"),
        channel: Channel::CratesIo,
    };
    let composition = goodfetch_foxhound::composition_with(tiers);
    let engine = Engine::new(identity, &composition)
        .expect("invariant: one handler each")
        .with_metrics(metrics);
    let home_path = home.path().to_owned();
    let mut seeds: Vec<Value> = (1..=PDF_DOCUMENT_COUNT)
        .map(|idx| json!({ "url": format!("http://{HOST}/pdfs/doc-{idx}.pdf"), "label": "pdf" }))
        .collect();
    seeds.push(json!({ "url": format!("http://{HOST}/pdfs/unlisted.pdf"), "label": "html" }));
    let start_call = json!({
        "jsonrpc": "2.0",
        "id": "start",
        "method": "crawl.start",
        "params": {
            "run_id": "pdfs",
            "seeds": seeds,
            "labels": {
                "pdf": {
                    "settings": {
                        "crawl": { "content_types": ["application/pdf"] }
                    }
                },
                "html": {}
            },
            "datasets": [],
            "settings": {
                "crawl": { "handler": { "concurrency": 1 } },
                "fetch": { "tier": "http" },
                "politeness": { "domain": { "delay": 0 } },
                "site_preferences": { "respect_robots_txt": false },
                "network": { "resolve": { HOST: ["127.0.0.1"] } },
                "egress": { "private_ranges": [HOST] }
            }
        }
    });

    let handled = goodfetch_test_support::runtime().block_on(async move {
        let deps = Dependencies {
            environment: std::collections::BTreeMap::new(),
            keychain: goodfetch_engine::secrets::Keychain::absent(),
            home: Home::new(home_path),
            clock: Clock::paused(std::time::UNIX_EPOCH),
            entropy: Entropy::seeded(0),
            blocking: BlockingPolicy::Inline,
            run_state_location: RunStateLocation::PerMajor,
            run_state: RunStateOptions::default(),
            politeness: PolitenessOptions::default(),
        };
        let (network, dialer) = transport::in_memory();
        let client = async move {
            let (reader, mut writer) = dialer
                .connect()
                .await
                .expect("invariant: the engine listens")
                .split();
            let mut lines = BufReader::new(reader).lines();
            async fn send_json(writer: &mut ConnectionWriter, value: &Value) {
                let mut line = serde_json::to_string(value).expect("invariant: JSON encodes");
                line.push('\n');
                writer
                    .write_all(line.as_bytes())
                    .await
                    .expect("invariant: in-memory stream");
                writer.flush().await.expect("invariant: in-memory stream");
            }
            let hello = Hello::needing(Product::Foxhound)
                .id("hello")
                .surface(Surface::Rust)
                .with(|params| {
                    params.product_version =
                        ProductVersion::parse("1.4.0").expect("invariant: 1.4.0 is valid");
                })
                .message();
            send_json(&mut writer, &hello).await;
            send_json(&mut writer, &start_call).await;
            let mut next_call_id = 1_u64;
            let mut handled_pdfs = 0_usize;
            let mut pending: std::collections::BTreeMap<
                String,
                (Value, String, usize, Option<String>),
            > = std::collections::BTreeMap::new();
            while let Some(line) = lines
                .next_line()
                .await
                .expect("invariant: in-memory stream")
            {
                let msg: Value = serde_json::from_str(&line).expect("invariant: valid JSON");
                if msg["method"] == "crawl_request.handle" {
                    let label = msg["params"]["crawl_request"]["label"]
                        .as_str()
                        .unwrap_or_default();
                    assert_eq!(
                        label, "pdf",
                        "unlisted PDF must be skipped at response head: {msg}"
                    );
                    let page_id = msg["params"]["page_id"]
                        .as_str()
                        .expect("invariant: page_id")
                        .to_owned();
                    let call_id = format!("fmt-{next_call_id}");
                    next_call_id += 1;
                    send_json(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": call_id,
                            "method": "page.formats",
                            "params": {
                                "page_id": page_id,
                                "formats": { "text": true, "markdown": true }
                            }
                        }),
                    )
                    .await;
                    pending.insert(call_id, (msg["id"].clone(), page_id, 0, None));
                    continue;
                }
                if let Some(id_str) = msg["id"].as_str()
                    && let Some((handle_id, page_id, step, first_text)) = pending.remove(id_str)
                {
                    assert!(
                        msg.get("result").is_some(),
                        "pdf_documents page.formats step {step} failed: {msg}"
                    );
                    let res = &msg["result"];
                    assert_eq!(res["text_status"], "present", "{res}");
                    assert_eq!(res["pages"].as_array().map(Vec::len), Some(2), "{res}");
                    match step {
                        0 => {
                            let text = res["text"].as_str().unwrap_or_default().to_owned();
                            assert!(text.contains("page one body text"), "{res}");
                            let next_id = format!("fmt-{next_call_id}");
                            next_call_id += 1;
                            send_json(
                                &mut writer,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": next_id,
                                    "method": "page.formats",
                                    "params": {
                                        "page_id": page_id,
                                        "formats": { "per_page_markdown": true }
                                    }
                                }),
                            )
                            .await;
                            pending.insert(next_id, (handle_id, page_id, 1, Some(text)));
                        }
                        1 => {
                            assert!(res["pages"][0]["markdown"].is_string(), "{res}");
                            let next_id = format!("fmt-{next_call_id}");
                            next_call_id += 1;
                            send_json(
                                &mut writer,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": next_id,
                                    "method": "page.formats",
                                    "params": {
                                        "page_id": page_id,
                                        "formats": { "layout": true }
                                    }
                                }),
                            )
                            .await;
                            pending.insert(next_id, (handle_id, page_id, 2, first_text));
                        }
                        2 => {
                            let layout = res["pages"][0]["layout"]
                                .as_array()
                                .expect("layout requested");
                            assert!(!layout.is_empty(), "{res}");
                            let next_id = format!("fmt-{next_call_id}");
                            next_call_id += 1;
                            send_json(
                                &mut writer,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": next_id,
                                    "method": "page.formats",
                                    "params": {
                                        "page_id": page_id,
                                        "formats": { "text": true }
                                    }
                                }),
                            )
                            .await;
                            pending.insert(next_id, (handle_id, page_id, 3, first_text));
                        }
                        _ => {
                            assert_eq!(res["text"].as_str(), first_text.as_deref(), "{res}");
                            handled_pdfs += 1;
                            send_json(
                                &mut writer,
                                &json!({
                                    "jsonrpc": "2.0",
                                    "id": handle_id,
                                    "result": {}
                                }),
                            )
                            .await;
                        }
                    }
                    continue;
                }
                if msg["id"] == "hello" {
                    assert!(msg.get("result").is_some(), "hello failed: {msg}");
                    continue;
                }
                if msg["id"] == "start" {
                    assert!(msg.get("result").is_some(), "{msg}");
                    send_json(
                        &mut writer,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": "finish",
                            "method": "run.finish",
                            "params": { "run_id": "pdfs" }
                        }),
                    )
                    .await;
                } else if msg["id"] == "finish" {
                    assert!(msg.get("result").is_some(), "{msg}");
                    break;
                }
            }
            writer.shutdown().await.expect("invariant: in memory");
            while let Ok(Some(_)) = lines.next_line().await {}
            handled_pdfs
        };
        let (served, handled) = tokio::join!(
            engine.run_attached(Network::InMemory(network), deps),
            client
        );
        served.expect("invariant: the engine got its Connection");
        handled
    });

    assert_eq!(
        handled, PDF_DOCUMENT_COUNT,
        "pdf_documents cell handled every selected PDF once"
    );
    assert_eq!(
        work.read(Row::PageParses),
        0,
        "pdf_documents cell must record zero HTML parses"
    );
    let expected_docs = u64::try_from(PDF_DOCUMENT_COUNT).expect("invariant: small count");
    if planted != Some(Row::PageDocumentParses.name()) {
        assert_eq!(
            work.read(Row::PageDocumentParses),
            expected_docs,
            "pdf_documents cell must parse each selected PDF exactly once across repeated views"
        );
    }
    work
}

/// The crawl of `cell`, on an engine and in a home of its own, with the
/// row `planted` planted: what it counted, having read each page right.
fn crawl(cell: &Cell, planted: Option<&str>) -> CountedWork {
    crawl_on(cell, planted, Metrics::none())
}

/// Where the run under Callgrind starts to count: Callgrind zeroes its
/// costs as this is entered, named as Callgrind names it.
const COUNTED_FROM: &str = "counts_extraction::counted_from_here";

/// Entered once the engine's cache holds the Clean-up rules' selectors
/// compiled, or, before the compilations are counted, once a first crawl
/// has set up what the process sets up once ([`COUNTED_FROM`]).
#[inline(never)]
fn counted_from_here() {
    std::hint::black_box(());
}

/// The crawl of `cell` as [`crawl`] runs it, on an engine that counts on
/// `metrics` and compiles into its Counted work's cache.
fn crawl_on(cell: &Cell, planted: Option<&str>, metrics: Metrics) -> CountedWork {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let work = metrics.counted_work().clone();
    // An earlier crawl on the same metrics counted its own builds.
    let built_before = work.read(Row::PageRuleListBuilds);
    let site = Arc::new(Site {
        pages: pages(),
        plant: planted.map(|name| plant(name, &work)),
    });
    let (records, _, _, _) = drive(
        site,
        &cell.crawl_start(),
        Driven {
            home: home.path(),
            start: std::time::UNIX_EPOCH,
            seed: 0,
            metrics,
            run_state_vfs: None,
            handler: None,
            navigation: Navigation::Stays,
            credits: u64::try_from(cell.pages()).expect("invariant: a few thousand pages"),
            after_start: AfterStart::Finish,
        },
    );
    assert_eq!(
        records.len(),
        cell.pages(),
        "the cell {} extracts each page once",
        cell.name
    );
    for record in &records {
        let text = record["text"].as_str().unwrap_or_default();
        assert!(
            text.contains("of the catalogue.") && record["title"].is_string(),
            "the cell {} read no article and title: {record}",
            cell.name
        );
        assert_eq!(
            text.contains(AD),
            cell.filter_lists_off,
            "the cell {} kept the ad, or removed it with its Filter lists off: {record}",
            cell.name
        );
    }
    let builds = work.read(Row::PageRuleListBuilds) - built_before;
    if planted.is_none() && !cell.filter_lists_off {
        // One rule list per host the host cache misses: each page's at
        // `host_cache_off` and on `many_hosts`, the crawl's one otherwise.
        let hosts = if cell.many_hosts || cell.host_cache_off {
            cell.pages()
        } else {
            1
        };
        assert_eq!(
            builds,
            u64::try_from(hosts).expect("invariant: a few thousand pages"),
            "the cell {} built a rule list for a host its host cache holds",
            cell.name
        );
    }
    let cleaned = builds > 0 && work.read(Row::PageRuleTests) > 0;
    assert_eq!(
        cleaned || planted.is_some(),
        !cell.filter_lists_off || planted.is_some(),
        "the cell {} built no rule list, or built one with its Filter lists off",
        cell.name
    );
    work
}

/// The instructions the `default` cell's counted crawl runs beneath
/// `function`, the row `row`'s, with the row `planted` planted, from a run
/// of this example under Callgrind with `--{run} default`; none without
/// Valgrind, said on stderr.
fn instructions_beneath(
    (row, function): (&str, &str),
    run: &str,
    planted: Option<&str>,
) -> Option<u64> {
    let program = std::env::current_exe().expect("invariant: this executable has a path");
    let flag = format!("--{run}");
    let mut arguments = vec![flag.as_str(), DEFAULT];
    if let Some(planted) = planted {
        arguments.extend(["--plant", planted]);
    }
    match callgrind::instructions_beneath(&[function], Some(COUNTED_FROM), &program, &arguments) {
        Ok(Some(instructions)) => Some(instructions),
        // A function renamed would otherwise read as free, and pass.
        Ok(None) => panic!("Callgrind never entered {function}: the work {row} counts has moved"),
        Err(error) => {
            eprintln!("{row} is not read: {error}");
            None
        }
    }
}

/// Number of Callgrind trials run per `adblock` hash-seeded row so `xtask
/// counts --deep` judges the median of 3 runs rather than worst-of-N, with
/// zero test-only production `cfg` seams.
const MEDIAN_TRIALS: usize = 3;

/// Runs [`instructions_beneath`] [`MEDIAN_TRIALS`] times and returns all
/// collected samples (empty if Valgrind is unavailable).
fn instructions_samples(row: (&str, &str), run: &str, planted: Option<&str>) -> Option<Vec<u64>> {
    let mut samples = Vec::with_capacity(MEDIAN_TRIALS);
    for _ in 0..MEDIAN_TRIALS {
        samples.push(instructions_beneath(row, run, planted)?);
    }
    Some(samples)
}

fn median(samples: &[u64]) -> u64 {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    sorted[sorted.len() / 2]
}

/// The cell named `name`, which a parent names for its run under Callgrind.
fn cell_named(name: &str) -> Cell {
    cells()
        .into_iter()
        .find(|cell| cell.name == name)
        .expect("invariant: its parent named a cell")
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let value_of = |flag: &str| {
        arguments
            .iter()
            .position(|argument| argument == flag)
            .and_then(|at| arguments.get(at + 1))
            .map(String::as_str)
    };
    let planted = value_of("--plant");
    let fast = arguments.iter().any(|argument| argument == "--fast");
    if let Some(name) = value_of("--callgrind-compilations") {
        // A first crawl on an engine of its own sets up what the process
        // sets up once whatever its engines, the table of HTML names among
        // them, which no crawl's compilation pays; the counted crawl's
        // engine starts with its cache of compilations empty, so each
        // selector it meets is compiled once.
        let cell = cell_named(name);
        crawl_on(&cell, None, Metrics::none());
        counted_from_here();
        crawl_on(&cell, planted, Metrics::none());
        return;
    }
    if let Some(name) = value_of("--callgrind") {
        let cell = cell_named(name);
        // The crawl runs twice on engines that share one cache of
        // compilations, as an engine's later Runs do, and only the second
        // is counted. The first compiles the rules' selectors, once for the
        // engine and their version whatever the pages that follow (ADR
        // 0138): no page's work, and what the cache's table costs to fill
        // differs from run to run with its hasher's seed, by more than the
        // row's tolerance on a site this short.
        let metrics = Metrics::none();
        crawl_on(&cell, None, metrics.clone());
        counted_from_here();
        crawl_on(&cell, planted, metrics);
        return;
    }
    // Side by side, each on its own paused runtime, the run under Callgrind
    // beside them: no cell waits on another, so the family's rows stay
    // within their minute. In `--fast` mode, skip all Callgrind runs completely
    // so deterministic `CountedWork` counters run natively across every OS.
    let reads = |row: &str| !fast && planted.is_none_or(|planted| planted == row);
    let (counted, pdf_work, read_under_callgrind) = std::thread::scope(|scope| {
        let runs = [
            ((INSTRUCTIONS, REMOVAL), "callgrind"),
            ((COMPILATIONS, COMPILE), "callgrind-compilations"),
            ((GENERIC_SET, GENERIC_BUILD), "callgrind"),
        ]
        .map(|(row, run)| {
            (
                row.0,
                reads(row.0).then(|| scope.spawn(move || instructions_samples(row, run, planted))),
            )
        });
        let pdf_handle = scope.spawn(move || crawl_pdf_documents(planted));
        let cells: Vec<_> = cells()
            .into_iter()
            .map(|cell| scope.spawn(move || (crawl(&cell, planted), cell)))
            .collect();
        let counted: Vec<(CountedWork, Cell)> = cells
            .into_iter()
            .map(|cell| cell.join().expect("invariant: a cell's checks passed"))
            .collect();
        let pdf_work = pdf_handle
            .join()
            .expect("invariant: the pdf_documents cell's checks passed");
        let read_under_callgrind = runs.map(|(row, run)| {
            let samples = run.and_then(|run| {
                run.join()
                    .expect("invariant: the run under Callgrind passed")
            });
            (row, samples)
        });
        (counted, pdf_work, read_under_callgrind)
    });
    if planted.is_none() {
        // The number of attempts is inside one run of the step: a single
        // attempt runs it as often as the retries do.
        let runs = |name: &str| {
            counted
                .iter()
                .find(|(_, cell)| cell.name == name)
                .map(|(work, _)| work.read(Row::PageReadabilityRuns))
        };
        assert_eq!(
            runs(SINGLE_ATTEMPT),
            runs(DEFAULT),
            "the cell {SINGLE_ATTEMPT} ran the main-content step another number of times than {DEFAULT}"
        );
    }
    for (work, cell) in &counted {
        let mut counts: Map<String, Value> = PER_PAGE
            .iter()
            .chain(&PER_CRAWL)
            .chain(std::iter::once(&Row::PageDocumentParses))
            .map(|row| (row.name().to_owned(), json!(work.read(*row))))
            .collect();
        let mut samples_map: Map<String, Value> = Map::new();
        // The other cells run under no Callgrind: they print the row with
        // none of its unit, which `xtask counts` reads as no figure.
        let read = cell.name == DEFAULT;
        for (row, samples) in &read_under_callgrind {
            if let Some(samples) = samples.as_ref().filter(|_| read) {
                counts.insert((*row).to_owned(), json!(median(samples)));
                samples_map.insert((*row).to_owned(), json!(samples));
            } else if !read && !fast {
                counts.insert((*row).to_owned(), json!(0));
            }
        }
        println!(
            "{}",
            json!({
                "cell": cell.name,
                "units": {
                    "pages": cell.pages(),
                    "crawls": 1,
                    "pdf_documents": 0,
                    "callgrind_pages": if read && !fast { cell.pages() } else { 0 },
                    "callgrind_crawls": usize::from(read && !fast),
                },
                "counts": counts,
                "samples": samples_map,
            })
        );
    }
    let mut pdf_counts: Map<String, Value> = PER_PAGE
        .iter()
        .chain(&PER_CRAWL)
        .chain(std::iter::once(&Row::PageDocumentParses))
        .map(|row| (row.name().to_owned(), json!(pdf_work.read(*row))))
        .collect();
    if !fast {
        for (row, _) in &read_under_callgrind {
            pdf_counts.insert((*row).to_owned(), json!(0));
        }
    }
    println!(
        "{}",
        json!({
            "cell": PDF_DOCUMENTS_CELL,
            "units": {
                "pages": 0,
                "crawls": 1,
                "pdf_documents": PDF_DOCUMENT_COUNT,
                "callgrind_pages": 0,
                "callgrind_crawls": 0,
            },
            "counts": pdf_counts,
            "samples": {},
        })
    );
}
