//! The crawl benchmark's scenario (ADR 0134's bytes per crawled page), run
//! as a test: a code-free crawl fed from memory through the fetch tiers'
//! test seam fetches each page of the site once, and the body bytes the
//! site sent are those `benches/pages.source.toml` records, which `xtask
//! perf` divides the crawl's total bytes by.
#![expect(
    clippy::disallowed_methods,
    reason = "ADR 0138: a test's own parse, on no page's path"
)]

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::home::Home;
use goodfetch_engine::ledger::Ledger;
use goodfetch_engine::metrics::Metrics;
use goodfetch_test_support::{CountingVfs, TestEnv};
use jiff::Timestamp;
use rstest::rstest;
use serde_json::{Map, Value, json};

use crate::crawl_plants::{Counted, politeness_plant, run_state_plant};
use crate::crawl_scenario::{
    Frontier, Handler, Options, PAGES, Plant, Recording, body_bytes, crawl, crawl_with, entries,
    page_analysis_plant, run_trace_plant,
};

/// The total body bytes `benches/pages.source.toml` records.
#[expect(
    clippy::disallowed_methods,
    reason = "the test reads the fixture's source file before the engine starts, on no async worker"
)]
fn recorded_body_bytes() -> u64 {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("benches/pages.source.toml");
    let recorded: toml::Table = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    recorded["body-bytes"]
        .as_integer()
        .and_then(|bytes| u64::try_from(bytes).ok())
        .unwrap()
}

/// The crawl from the index admits, fetches, parses and follows every page
/// it links, and extracts one Record per page holding its `h1`; the site
/// sends each body once, as many bytes as the fixture's source file
/// records.
#[test]
fn a_crawl_fed_from_memory_extracts_each_page_once_and_reads_the_body_bytes_its_fixture_records() {
    let env = TestEnv::new();
    let recorded = recorded_body_bytes();

    let crawled = crawl(env.home(), env.start_time(), env.seed());

    let titles: BTreeSet<String> = crawled
        .records
        .iter()
        .map(|record| record["title"].as_str().unwrap_or_default().to_owned())
        .collect();
    let expected: BTreeSet<String> = std::iter::once("Index".to_owned())
        .chain((0..PAGES.len()).map(|number| format!("Page {number}")))
        .collect();
    assert_eq!(
        (
            crawled.records.len(),
            titles,
            crawled.body_bytes,
            body_bytes()
        ),
        (PAGES.len() + 1, expected, recorded, recorded),
        "{:?}",
        crawled
            .records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
    );
}

/// What a crawl under `options` counted, on an engine of its own.
fn worked(options: Options) -> CountedWork {
    let env = TestEnv::new();
    let work = options.metrics.counted_work().clone();
    crawl_with(env.home(), env.start_time(), env.seed(), options);
    work
}

/// What a crawl under `options` counted on `row`.
fn counted(row: Row, options: Options) -> u64 {
    worked(options).read(row)
}

/// One extra unit of a Page analysis row's work per page served adds exactly
/// its pages' worth, through its one counted function (ADR 0140): each counter
/// sees the work `xtask counts` holds to its limit.
#[rstest]
#[case::selector_compilations(Row::PageSelectorCompilations)]
#[case::readability_runs(Row::PageReadabilityRuns)]
#[case::file_opens(Row::PageFileOpens)]
#[case::locale_form_builds(Row::PageLocaleFormBuilds)]
#[case::plugin_serializations(Row::PagePluginSerializations)]
#[case::plugin_answer_parses(Row::PagePluginAnswerParses)]
#[case::tree_copies(Row::PageTreeCopies)]
#[case::share_readability_runs(Row::PageShareReadabilityRuns)]
#[case::block_classifications(Row::PageBlockClassifications)]
fn a_planted_unit_of_a_page_analysis_row_adds_one_a_page(#[case] row: Row) {
    let default = counted(row, Options::default());
    let metrics = Metrics::none();
    let plant = page_analysis_plant(row, metrics.counted_work());
    let planted = counted(
        row,
        Options {
            metrics,
            plant,
            ..Options::default()
        },
    );

    assert_eq!(planted - default, u64::try_from(PAGES.len() + 1).unwrap());
}

/// One extra unit of a Run-trace row's work per page served adds exactly its
/// pages' worth, through its one counted function or at its seam (ADR 0140):
/// each counter sees the work `xtask counts` holds to its limit per entry or
/// per Run.
#[rstest]
#[case::run_file_opens(Row::RunTraceRunFileOpens)]
#[case::run_spawns(Row::RunTraceRunSpawns)]
#[case::file_opens(Row::RunTraceFileOpens)]
#[case::spawns(Row::RunTraceSpawns)]
#[case::formatting_off(Row::RunTraceFormattingOff)]
fn a_planted_unit_of_a_run_trace_row_adds_one_a_page(#[case] row: Row) {
    let default = counted(row, Options::default());
    let metrics = Metrics::none();
    let plant = run_trace_plant(row, metrics.counted_work());
    let planted = counted(
        row,
        Options {
            metrics,
            plant,
            ..Options::default()
        },
    );

    assert_eq!(planted - default, u64::try_from(PAGES.len() + 1).unwrap());
}

/// The crawl writes Run-trace entries, all Provenance's, and each costs what
/// the Run-trace rows count: nothing, as its Run's one writer is spawned
/// once, its folder created and its file opened once, all the Run's work, and
/// no page opens any. No kind of entry the crawl writes can be switched off,
/// so none is formatted while off.
#[test]
fn the_crawl_s_run_trace_entries_go_through_one_writer_that_its_run_starts_once() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();

    crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            ..Options::default()
        },
    );

    let entries = entries(env.home());
    assert!(entries > 0, "the crawl wrote no Run-trace entry");
    assert_eq!(
        [
            Row::RunTraceRunFileOpens,
            Row::RunTraceRunSpawns,
            Row::RunTraceFileOpens,
            Row::RunTraceSpawns,
            Row::RunTraceFormattingOff,
            Row::PageFileOpens,
        ]
        .map(|row| work.read(row)),
        [2, 1, 0, 0, 0, 0]
    );
}

/// The fixture does what the Page analysis rows count: a crawl runs readability,
/// compiles selectors, and opens its trace's files, the Filter lists compile no
/// selector of their own in a crawl that asks for no format, and a field's Value
/// transform builds its forms once, however many pages it reads.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "three crawls of a dozen pages side by side, each on its own paused runtime, none waiting on another"
)]
fn the_crawl_does_the_work_its_page_analysis_rows_count() {
    let lists_off = Map::from_iter([(
        "filter_lists".to_owned(),
        json!({ "ads": false, "trackers": false, "annoyances": false, "first_party_scripts": false }),
    )]);
    let field = json!({
        "locator": { "kind": "css", "selector": "h1" },
        "transform": { "kind": "number", "locale": "de-DE" },
    });
    let number = Map::from_iter([("number".to_owned(), field)]);
    let compilations = Row::PageSelectorCompilations;

    let (default, off, forms) = std::thread::scope(|scope| {
        let default = scope.spawn(|| worked(Options::default()));
        let off = scope.spawn(|| {
            worked(Options {
                settings: lists_off,
                ..Options::default()
            })
        });
        let forms = scope.spawn(|| {
            worked(Options {
                fields: number,
                ..Options::default()
            })
        });
        (
            default.join().unwrap(),
            off.join().unwrap(),
            forms.join().unwrap(),
        )
    });

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    // The crawl asks for no format, so the demand plan runs no Clean-up and
    // its rules compile none of their 613 selectors, with the Filter lists on
    // or off (ADR 0138's demand plan, #1909). The untouched page's readers
    // compile their 9 once a Run (#1910; `base[href]`, which two of them
    // read, once), and the main-content step's 5 and a handler's markup
    // waits' 2 with them, into the engine's cache, which every page then
    // reads: no page compiles any (#1912). The streaming pass of the AI-use
    // signals' markup compiles its 4 once a Run (#1917). The Run holds its
    // Provenance log's file, so no page opens one.
    assert_eq!(
        (
            default.read(Row::PageReadabilityRuns),
            default.read(compilations),
            off.read(compilations),
            default.read(Row::PageFileOpens),
            default.read(Row::PageLocaleFormBuilds),
            forms.read(Row::PageLocaleFormBuilds),
        ),
        (pages, 20, 20, 0, 0, 1)
    );
}

/// The crawl's fallback reads an `XPath` list field on each page, as the
/// untouched page's readers read no list: its expression is parsed once for
/// the engine, as the crawl starts and checks its fields, and no page parses
/// it again (issue 2713).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "two crawls of a dozen pages side by side, each on its own paused runtime, none waiting on another"
)]
fn an_xpath_list_fields_expression_is_parsed_once_a_crawl() {
    let links = Map::from_iter([(
        "links".to_owned(),
        json!({ "list": { "locator": { "kind": "xpath", "selector": "//nav//a" } } }),
    )]);
    let compilations = Row::PageSelectorCompilations;

    let (default, (crawled, listed)) = std::thread::scope(|scope| {
        let default = scope.spawn(|| counted(compilations, Options::default()));
        let listed = scope.spawn(|| {
            let env = TestEnv::new();
            let metrics = Metrics::none();
            let work = metrics.counted_work().clone();
            let options = Options {
                metrics,
                fields: links,
                ..Options::default()
            };
            let crawled = crawl_with(env.home(), env.start_time(), env.seed(), options);
            (crawled, work.read(compilations))
        });
        (default.join().unwrap(), listed.join().unwrap())
    });
    let read = crawled
        .records
        .iter()
        .filter(|record| {
            record["links"]
                .as_array()
                .is_some_and(|links| !links.is_empty())
        })
        .count();

    assert_eq!((read, listed), (PAGES.len() + 1, default + 1));
}

/// A handler on a document tier waits on each page, which the tier answers from
/// the page's kept tree: the page is parsed once for its attempt, its Page
/// signature reads a copy, and the wait's selector comes from the engine's
/// cache, compiled once for the crawl.
#[test]
fn a_handlers_waits_on_a_document_tier_count_as_the_pages_work() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();

    let crawled = crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            handler: Some(Handler::Waits),
            ..Options::default()
        },
    );

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    // One parse a page, which its waits read on the kept tree (#1918), and
    // one copy a page, which its Page signature reads. The
    // untouched page's readers compile 7 once a Run (#1910; `base[href]`,
    // which two of them read, once), and the main-content step's and the
    // markup waits' 7 with them. The handler's own `h1` compiles once, at its
    // first wait, into the engine's cache, which every later wait reads
    // (#1912). The streaming pass of the AI-use signals' markup parses its 4
    // once a Run (#1917).
    assert_eq!(
        (
            crawled.handled,
            work.read(Row::PageParses),
            work.read(Row::PageTreeCopies),
            work.read(Row::PageSelectorCompilations),
        ),
        (pages, pages, pages, 19)
    );
}

/// Each call a document tier answers decodes its params once (ADR 0140's
/// E1, issue 2617): the read into its handler's type, which the tier
/// answers from, as every other request does. The Client sends `hello`,
/// `crawl.start`, `run.finish`, and the handler's two waits a page.
#[test]
fn a_call_a_document_tier_answers_decodes_its_params_once() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();

    let crawled = crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            handler: Some(Handler::Waits),
            ..Options::default()
        },
    );

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert_eq!(
        (crawled.handled, work.read(Row::MessageDecodes)),
        (pages, 3 + 2 * pages)
    );
}

/// A crawl that needs no tree, asking for no format with learning off,
/// reads each page's links and fields in one streaming pass: it parses no
/// page (#1911).
#[test]
fn a_crawl_that_needs_no_tree_parses_no_page() {
    assert_eq!(
        parses(&json!({ "frontier": { "learning": false } }), false),
        0
    );
}

/// A page makes one hand-off to the analysis pool when a reader needs its
/// tree, and none otherwise (issue 2189): its Block cause is read in that
/// hand-off, a code-free crawl's formats on a copy of its tree there, and a
/// handler's reads are counted apart. A page no reader needs a tree of keeps
/// Block classification's hand-off of its own, and with it off makes none.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "five crawls of a dozen pages side by side, each on its own paused runtime, none waiting on another"
)]
fn a_page_makes_one_analysis_hand_off_when_a_reader_needs_its_tree_and_none_otherwise() {
    let settings = |value: Value| value.as_object().unwrap().clone();
    let text = Map::from_iter([("text".to_owned(), json!(true))]);
    let cells = [
        Options::default(),
        Options {
            settings: settings(json!({ "frontier": { "learning": false } })),
            ..Options::default()
        },
        Options {
            settings: settings(json!({
                "frontier": { "learning": false },
                "fetch": { "tier": "http", "block_classification": false },
            })),
            ..Options::default()
        },
        Options {
            handler: Some(Handler::Waits),
            ..Options::default()
        },
        Options {
            formats: text,
            ..Options::default()
        },
    ];

    let worked: Vec<CountedWork> = std::thread::scope(|scope| {
        let crawls: Vec<_> = cells
            .into_iter()
            .map(|options| scope.spawn(|| worked(options)))
            .collect();
        crawls
            .into_iter()
            .map(|crawl| crawl.join().unwrap())
            .collect()
    });

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    let read = |work: &CountedWork| {
        (
            work.read(Row::PageAnalysisHandoffs),
            work.read(Row::HandlerAnalysisHandoffs),
            work.read(Row::PageParses),
            work.read(Row::PageTreeCopies),
        )
    };
    // The default cell learns, so its Page signature reads each page's tree
    // in its one hand-off. With learning off each page is read in one
    // streaming pass, and only Block classification hands it off. The
    // handler's two waits a page read its kept tree, each in a hand-off of
    // the handler's. Asking for a format, the formats read takes a copy of
    // the page's tree in its one hand-off, and the Page signature the tree;
    // the main-content step keeps the copy it reads for its landmarks
    // fallback, so it takes none of its own (issue 2639).
    assert_eq!(
        worked.iter().map(read).collect::<Vec<_>>(),
        [
            (pages, 0, pages, 0),
            (pages, 0, 0, 0),
            (0, 0, 0, 0),
            (pages, 2 * pages, pages, pages),
            (pages, 0, pages, pages),
        ]
    );
}

/// The parses of a crawl with `settings` and, when `planted`, one more parse
/// per page served through the one counted function, each on its own engine.
fn parses(settings: &Value, planted: bool) -> u64 {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let plant: Option<Plant> = planted.then(|| {
        let work = work.clone();
        Arc::new(move |head: &str| {
            let _ = work.parse_html(Row::PageParses, head);
        }) as Plant
    });
    crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            settings: settings.as_object().unwrap().clone(),
            plant,
            ..Options::default()
        },
    );
    work.read(Row::PageParses)
}

/// B1 meets a Limit (ADR 0140's E3): every page's request is charged through
/// the counted ledger, on the crawl's own engine, which the crawl with no
/// Limit also reads and no Slice's transaction commits; a Slice's commit is
/// the difference. A charge the Slices the Run holds cover runs no SQL
/// (issue 1888), so the ledger counts one statement, the first charge's
/// read of the Limits, which stay current on the crawl's paused clock;
/// and the ledger holds one request per page as charged to the Limit once
/// the crawl ended.
#[test]
fn a_crawl_under_a_limit_charges_each_page_through_the_counted_ledger() {
    const LIMIT: u64 = 1_000_000;
    let charged = |limit: Option<u64>| {
        let env = TestEnv::new();
        let metrics = Metrics::none();
        let work = metrics.counted_work().clone();
        crawl_with(
            env.home(),
            env.start_time(),
            env.seed(),
            Options {
                metrics,
                limit,
                ..Options::default()
            },
        );
        let ledger = Ledger::at(Home::new(env.home().to_owned()).usage_ledger(), None);
        let now = Timestamp::try_from(env.start_time()).unwrap();
        let used: Vec<u64> = ledger
            .limits()
            .unwrap()
            .iter()
            .map(|limit| limit.amount - ledger.left(limit, now).unwrap())
            .collect();
        (
            (
                work.read(Row::ChargeStatements),
                work.read(Row::ChargeTransactions),
            ),
            used,
        )
    };

    let ((limited, used), (free, _)) = (charged(Some(LIMIT)), charged(None));

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert_eq!(
        (limited.0, used),
        (1, vec![pages]),
        "one read of the Limits, and each of the {pages} pages charged: {limited:?}"
    );
    assert!(
        limited.1 > free.1,
        "a Slice taken commits: {limited:?} with a Limit, {free:?} without"
    );
}

/// B1's counts cell (ADR 0140): the crawl's parses are counted from the
/// parse, a planted one per page adds exactly its pages' worth, and turning
/// the Filter lists off changes nothing in a crawl that asks for no format,
/// which runs no clean-up either way (ADR 0138's demand plan). `xtask counts` holds
/// the figure to the register, and `--prove` runs the plant through it.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "three crawls of a dozen pages side by side, each on its own paused runtime, none waiting on another"
)]
fn the_crawl_counts_its_parses_a_plant_adds_one_a_page_and_the_filter_lists_off_change_nothing() {
    let lists_off = json!({ "filter_lists": {
        "ads": false, "trackers": false, "annoyances": false, "first_party_scripts": false,
    } });
    let (default, planted, off) = std::thread::scope(|scope| {
        let default = scope.spawn(|| parses(&json!({}), false));
        let planted = scope.spawn(|| parses(&json!({}), true));
        let off = scope.spawn(|| parses(&lists_off, false));
        (
            default.join().unwrap(),
            planted.join().unwrap(),
            off.join().unwrap(),
        )
    });

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert!(default > 0, "the crawl counted no parse");
    assert_eq!(planted - default, pages);
    assert_eq!(
        off, default,
        "{off} parses with the lists off, {default} on"
    );
}

/// A crawl that asks for a format cleans each page with the Filter lists'
/// cosmetic rules. At its default `filter_lists.host_cache`, the Run keeps
/// the one host's rule list built, so the crawl builds it once and ends
/// holding that host; at `0` each page builds its own and the Run holds
/// none. Either way each page reads the same text (spec #2164).
///
/// Covers: `setting:filter_lists.host_cache`
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "two crawls of a dozen pages side by side, each on its own paused runtime, none waiting on another"
)]
fn the_host_cache_setting_bounds_the_rule_lists_a_crawl_builds_and_changes_no_text() {
    let crawled = |settings: Value| {
        let env = TestEnv::new();
        let metrics = Metrics::none();
        let work = metrics.counted_work().clone();
        let crawled = crawl_with(
            env.home(),
            env.start_time(),
            env.seed(),
            Options {
                metrics,
                settings: settings.as_object().unwrap().clone(),
                formats: Map::from_iter([("text".to_owned(), json!(true))]),
                ..Options::default()
            },
        );
        let mut texts: Vec<String> = crawled
            .records
            .iter()
            .map(|record| record["text"].as_str().unwrap_or_default().to_owned())
            .collect();
        texts.sort();
        let counts = (
            work.read(Row::PageRuleListBuilds),
            work.read(Row::PageHostCacheEntries),
        );
        (counts, texts)
    };

    let (kept, off) = std::thread::scope(|scope| {
        let kept = scope.spawn(|| crawled(json!({})));
        let off = scope.spawn(|| crawled(json!({ "filter_lists": { "host_cache": 0 } })));
        (kept.join().unwrap(), off.join().unwrap())
    });

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert!(
        kept.1.iter().all(|text| !text.is_empty()),
        "a page read no text: {:?}",
        kept.1
    );
    assert_eq!((kept.0, off.0), ((1, 1), (pages, 0)));
    assert_eq!(kept.1, off.1);
}

/// The rows of a Record's work (F4).
const RECORD_ROWS: [Row; 7] = [
    Row::RecordDeclarationReads,
    Row::RecordValidatorBuilds,
    Row::RecordValidations,
    Row::RecordSerializations,
    Row::RecordDeepCopies,
    Row::RecordConstantLookups,
    Row::RecordTransactions,
];

/// Each of [`RECORD_ROWS`]' counts in a crawl and, when `planted`, with one
/// more unit of each per page served, and how many Records it committed.
fn record_counts(planted: bool) -> ([u64; 7], u64) {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let plant: Option<Plant> = planted.then(|| {
        let work = work.clone();
        Arc::new(move |_head: &str| {
            for row in RECORD_ROWS {
                if row == Row::RecordValidatorBuilds {
                    let _ = goodfetch_dataset::counted_validator(&work, &json!({}));
                } else {
                    work.count(row);
                }
            }
        }) as Plant
    });
    let crawled = crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            plant,
            ..Options::default()
        },
    );
    (
        RECORD_ROWS.map(|row| work.read(row)),
        u64::try_from(crawled.records.len()).unwrap(),
    )
}

/// B1's counts cell (ADR 0140): each Record of the code-free crawl, under its
/// Dataset's schema, is validated and serialized once and commits in its
/// attempt's transaction, reading no declaration and building no validator,
/// both done when the crawl starts (ADR 0138); its commit copies none of its
/// data and looks up no value constant for the Run, and one planted unit per
/// page adds exactly its Records' worth to every row. `xtask counts` holds the figures
/// to the register, and `--prove` runs each plant through it.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "two crawls of a dozen pages side by side, each on its own paused runtime, none waiting on another"
)]
fn each_record_of_the_crawl_counts_its_work_and_a_plant_adds_one_a_record_to_every_row() {
    let ((default, records), (planted, _)) = std::thread::scope(|scope| {
        let default = scope.spawn(|| record_counts(false));
        let planted = scope.spawn(|| record_counts(true));
        (default.join().unwrap(), planted.join().unwrap())
    });

    let [
        reads,
        builds,
        validations,
        serializations,
        copies,
        lookups,
        transactions,
    ] = default;
    assert_eq!(records, u64::try_from(PAGES.len() + 1).unwrap());
    assert_eq!(
        (
            reads,
            builds,
            validations,
            serializations,
            copies,
            lookups,
            transactions
        ),
        (0, 0, records, records, 0, 0, 0)
    );
    assert_eq!(
        std::array::from_fn::<u64, 7, _>(|row| planted[row] - default[row]),
        [records; 7],
    );
}

/// The rows of the Frontier's admission, which every outcome reaches.
const FRONTIER_ROWS: [Row; 14] = [
    Row::BatchInvariantReads,
    Row::BatchCompilations,
    Row::BatchTransactions,
    Row::HopInvariantReads,
    Row::HopCompilations,
    Row::HopTransactions,
    Row::HopRoundTrips,
    Row::HopEndRoundTrips,
    Row::SitemapInvariantReads,
    Row::SitemapCompilations,
    Row::SitemapTransactions,
    Row::PayloadCompilations,
    Row::PayloadSerializations,
    Row::PayloadValidations,
];

/// What one crawl of the Frontier's fixture counted: each row of
/// [`FRONTIER_ROWS`], the Records, the hops and the sitemaps.
struct Frontiers {
    counts: Vec<u64>,
    pages: u64,
    hops: u64,
    sitemaps: u64,
}

impl Frontiers {
    fn of(&self, row: Row) -> u64 {
        let at = FRONTIER_ROWS.iter().position(|each| *each == row).unwrap();
        self.counts[at]
    }
}

/// A crawl of the Frontier's fixture, each page small, and when `planted`,
/// one more unit of every row per page served.
fn frontier_crawl(globs: bool, schema: bool, planted: bool) -> Frontiers {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let plant: Option<Plant> = planted.then(|| {
        let work = work.clone();
        Arc::new(move |_: &str| {
            for row in FRONTIER_ROWS {
                work.count(row);
            }
        }) as Plant
    });
    let settings = if globs {
        json!({ "crawl": { "scope": { "exclude": ["http://pages.test/never/**"] } } })
    } else {
        json!({})
    };
    let crawled = crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            settings: settings.as_object().unwrap().clone(),
            plant,
            frontier: Some(Frontier {
                schema,
                items: 0,
                second_hop: true,
            }),
            small_pages: true,
            ..Options::default()
        },
    );
    Frontiers {
        counts: FRONTIER_ROWS.iter().map(|row| work.read(*row)).collect(),
        pages: u64::try_from(crawled.records.len()).unwrap(),
        hops: crawled.hops,
        sitemaps: crawled.sitemaps,
    }
}

/// The rows of [`FRONTIER_ROWS`] that the Run's invariants, built once as
/// it starts, keep at 0 on every outcome: none reads the Scope, the Payload
/// rules or the Fragments again, nor compiles a glob of the Scope, a
/// sitemap's rule or a Label's schema (#1896).
const BUILT_ONCE: [Row; 7] = [
    Row::BatchInvariantReads,
    Row::BatchCompilations,
    Row::HopInvariantReads,
    Row::HopCompilations,
    Row::SitemapInvariantReads,
    Row::SitemapCompilations,
    Row::PayloadCompilations,
];

/// B1's Frontier rows (ADR 0140): a batch's, a hop's, a sitemap's and a
/// Payload's work are each counted on their own row; a plant per page adds
/// exactly its pages' worth to each; the Run's invariants are built once,
/// so no outcome reads or compiles one, a glob in the Scope or a schema on
/// the Label included; the one seed with a Payload is serialized once and
/// validated once, and with no schema on its Label not validated (#1896);
/// a redirect hop's check and its chain's end are one round trip each to
/// the actor that owns the crawl's Run state (#2246).
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "four crawls of a few small pages side by side, each on its own paused runtime, none waiting on another"
)]
fn each_outcome_of_the_frontier_counts_on_its_own_row_a_plant_adds_one_a_page_and_off_removes_its_work()
 {
    let (default, planted, no_globs, no_schema) = std::thread::scope(|scope| {
        let default = scope.spawn(|| frontier_crawl(true, true, false));
        let planted = scope.spawn(|| frontier_crawl(true, true, true));
        let no_globs = scope.spawn(|| frontier_crawl(false, true, false));
        let no_schema = scope.spawn(|| frontier_crawl(true, false, false));
        (
            default.join().unwrap(),
            planted.join().unwrap(),
            no_globs.join().unwrap(),
            no_schema.join().unwrap(),
        )
    });

    // The index and its pages, the redirect's target, which its chain
    // reaches in two hops, the sitemap's entry and the seed with a Payload.
    assert_eq!(
        (default.pages, default.hops, default.sitemaps),
        (u64::try_from(PAGES.len()).unwrap() + 4, 2, 1)
    );
    for row in FRONTIER_ROWS {
        assert_eq!(planted.of(row) - default.of(row), default.pages, "{row:?}");
    }
    let built_once = |crawl: &Frontiers| BUILT_ONCE.map(|row| crawl.of(row));
    assert_eq!(
        (built_once(&default), built_once(&no_globs)),
        ([0; 7], [0; 7])
    );
    // At batch a redirect hop is judged on a reader beside the visits not
    // written yet, and opens no writer transaction (#2168).
    assert_eq!(default.of(Row::HopTransactions), 0);
    // A code-free page's links ride its outcome's job (#2245), and a
    // sitemap's read keys its entries in its fetch's (#2167).
    assert_eq!(
        (
            default.of(Row::BatchTransactions),
            default.of(Row::SitemapTransactions)
        ),
        (0, 0)
    );
    // Each of the redirect's two hops asks the actor that owns the Run
    // state once, and their one chain's end once more (#2246).
    assert_eq!(
        (
            default.of(Row::HopRoundTrips),
            default.of(Row::HopEndRoundTrips)
        ),
        (default.hops, 1)
    );
    assert_eq!(
        (
            default.of(Row::PayloadSerializations),
            default.of(Row::PayloadValidations),
            no_schema.of(Row::PayloadSerializations),
            no_schema.of(Row::PayloadValidations),
        ),
        (1, 1, 1, 0)
    );
}

/// The run-state rows a crawl with `settings` counted and, when `planted`,
/// with one extra unit of that row's work per page served.
struct RunStateCounts {
    transactions: u64,
    syncs: u64,
    writer_reads: u64,
    evidence_reads: u64,
    configuration_reads: u64,
    prunes: u64,
    effect_syncs: u64,
    attempts: u64,
}

impl RunStateCounts {
    /// The figure of the row named `row`.
    fn of(&self, row: &str) -> u64 {
        match row {
            "F2.transactions" => self.transactions,
            "F2.syncs" => self.syncs,
            "F2.writer_reads" => self.writer_reads,
            "F2.evidence_reads" => self.evidence_reads,
            "F2.configuration_reads" => self.configuration_reads,
            "F2.prunes" => self.prunes,
            "F2.effect_syncs" => self.effect_syncs,
            other => panic!("no such row: {other}"),
        }
    }
}

fn run_state_counts(settings: &Value, planted: Option<&str>) -> RunStateCounts {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let vfs = CountingVfs::register();
    let plant = planted.map(|row| {
        run_state_plant(
            row,
            &Counted {
                work: &work,
                vfs: vfs.name(),
            },
        )
    });
    let crawled = crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            settings: settings.as_object().unwrap().clone(),
            plant,
            run_state_vfs: Some(vfs.name().to_owned()),
            // Small pages: a page's size moves none of these counts.
            largest_page: Some(PAGES[0]),
            ..Options::default()
        },
    );
    RunStateCounts {
        transactions: work.read(Row::RunTransactions),
        syncs: vfs.syncs(),
        writer_reads: work.read(Row::WriterReads),
        evidence_reads: work.read(Row::EvidenceReads),
        configuration_reads: work.read(Row::ConfigurationReads),
        prunes: work.read(Row::Prunes),
        effect_syncs: work.read(Row::EffectSyncs),
        attempts: crawled.attempts,
    }
}

/// B1's counts cell (ADR 0140): each counter of the run-state writer sees one
/// extra unit of its work per page, done for real where it can be.
#[rstest]
#[case::transactions("F2.transactions")]
#[case::syncs("F2.syncs")]
#[case::writer_reads("F2.writer_reads")]
#[case::evidence_reads("F2.evidence_reads")]
#[case::configuration_reads("F2.configuration_reads")]
#[case::prunes("F2.prunes")]
#[case::effect_syncs("F2.effect_syncs")]
fn a_planted_unit_per_page_moves_its_run_state_row_by_a_page_each(#[case] row: &str) {
    let default = run_state_counts(&json!({}), None);
    let planted = run_state_counts(&json!({}), Some(row));

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert_eq!(default.attempts, pages);
    assert!(
        planted.of(row) >= default.of(row) + pages,
        "{row}: {} planted, {} not",
        planted.of(row),
        default.of(row)
    );
}

/// The crawl does the writer's work the rows count at concurrency 1 and 16,
/// reading the machine's settings once as the Run opens, however many
/// admissions and settlings follow (ADR 0138), beside the engine's own read
/// as it starts, for its managed Limits (ADR 0041); and durability changes how a
/// transaction reaches the disk and not how many there are: `fast` keeps its
/// transactions and takes syncs away. That a count does not depend on how its
/// jobs group is `run_state`'s own test.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "three crawls of a dozen pages side by side, each on its own paused runtime, none waiting on another"
)]
fn the_crawl_does_the_writers_work_at_any_concurrency_and_fast_syncs_less() {
    let at = |concurrency: u64| json!({ "politeness": { "domain": { "delay": 0, "concurrency": concurrency } } });
    let (one, sixteen, full, fast) = std::thread::scope(|scope| {
        let one = scope.spawn(|| run_state_counts(&at(1), None));
        let sixteen = scope.spawn(|| run_state_counts(&at(16), None));
        let full = scope
            .spawn(|| run_state_counts(&json!({ "run_state": { "durability": "full" } }), None));
        let fast = scope
            .spawn(|| run_state_counts(&json!({ "run_state": { "durability": "fast" } }), None));
        (
            one.join().unwrap(),
            sixteen.join().unwrap(),
            full.join().unwrap(),
            fast.join().unwrap(),
        )
    });

    for counts in [&one, &sixteen, &full] {
        assert!(counts.transactions > 0 && counts.syncs > 0);
        assert_eq!(counts.configuration_reads, 2);
    }
    assert_eq!(full.transactions, fast.transactions);
    assert!(
        fast.syncs < full.syncs,
        "{} at fast, {} at full",
        fast.syncs,
        full.syncs
    );
}

/// What a crawl of the site serving its robots.txt, with `settings`, counted
/// on the Politeness permit's rows (E6) and, when `planted`, with one extra
/// unit of that row's work per page served; and the requests the site was
/// sent.
fn politeness_counts(settings: &Value, planted: Option<&str>) -> (CountedWork, u64) {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let plant = planted.map(|row| politeness_plant(row, &work));
    let crawled = crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            settings: settings.as_object().unwrap().clone(),
            plant,
            robots_txt: true,
            largest_page: Some(PAGES[0]),
            ..Options::default()
        },
    );
    assert_eq!(crawled.records.len(), PAGES.len() + 1);
    (work, crawled.requests)
}

/// B1's counts cell (ADR 0140): the crawl's engine takes its site's key's
/// Delegation in one transaction of the Politeness file it opened and
/// serves each Permit from memory (ADR 0142, #2172), and reads and parses
/// the robots.txt copy its user's runs share, which its site serves.
#[test]
fn the_crawl_does_the_politeness_work_its_rows_count() {
    let (work, requests) = politeness_counts(&json!({}), None);

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert!(
        requests > pages,
        "{requests} requests: no robots.txt was sent"
    );
    assert_eq!(
        work.read(Row::PolitenessTransactions),
        0,
        "a delegated key's Permits take no transaction"
    );
    assert_eq!(work.read(Row::PolitenessDelegations), 1);
    assert_eq!(work.read(Row::PolitenessDelegationTransactions), 1);
    // Each request reads the robots.txt's Crawl-delay again; one that did
    // not change is no ask to write to the file.
    let others =
        work.read(Row::PolitenessRunTransactions) + work.read(Row::PolitenessOriginTransactions);
    assert!(
        others < requests / 2,
        "{others} other Politeness transactions for {requests} requests"
    );
    assert_eq!(work.read(Row::PolitenessOpens), 1, "the file opens once");
    assert!(
        work.read(Row::RobotsReads) > 0,
        "the crawl read no robots.txt copy"
    );
    assert!(
        work.read(Row::RobotsParses) > 0,
        "the crawl parsed no robots.txt"
    );
    assert_eq!(work.read(Row::PolitenessScriptSends), 0);
}

/// With `politeness.delegation: false` the crawl takes each Permit in a
/// transaction of the Politeness file and no Delegation (#2172).
#[test]
fn an_undelegated_crawl_takes_each_permit_in_a_transaction() {
    let (work, requests) = politeness_counts(&json!({"politeness": {"delegation": false}}), None);

    assert!(
        work.read(Row::PolitenessTransactions) >= requests,
        "{} Politeness transactions for {requests} requests",
        work.read(Row::PolitenessTransactions)
    );
    assert_eq!(work.read(Row::PolitenessDelegations), 0);
}

/// B1's counts cell (ADR 0140): each counter of the Politeness permit sees one
/// extra unit of its work per page, done for real where it can be. `E6.opens`'
/// preparations are Callgrind's, which `xtask counts --prove` plants.
#[rstest]
#[case::transactions("E6.transactions", Row::PolitenessTransactions)]
#[case::script_sends("E6.script_sends", Row::PolitenessScriptSends)]
#[case::robots_parses("E6.robots_parses", Row::RobotsParses)]
#[case::robots_reads("E6.robots_reads", Row::RobotsReads)]
fn a_planted_unit_per_page_moves_its_politeness_row_by_a_page_each(
    #[case] name: &str,
    #[case] row: Row,
) {
    let (default, _) = politeness_counts(&json!({}), None);
    let (planted, _) = politeness_counts(&json!({}), Some(name));

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert!(
        planted.read(row) >= default.read(row) + pages,
        "{name}: {} planted, {} not",
        planted.read(row),
        default.read(row)
    );
}

/// B1's `recording_replay` cell (ADR 0105, ADR 0140 `F1.file_opens`, #1024):
/// replays the scenario site from a WARC 1.1 recording opened and indexed once
/// at Run start, extracting every page with zero live site requests, zero file
/// opens per page, zero Politeness permits/opens/transactions and no
/// `politeness.sqlite` created, while still seeing a planted `F1.file_opens`
/// unit per page.
///
/// Covers: `story:6-249`
#[test]
fn the_recording_replay_cell_answers_every_page_with_zero_file_opens_and_zero_politeness() {
    let env = TestEnv::new();
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let started_reads = Arc::new(std::sync::OnceLock::new());
    let first_page: Plant = {
        let (work, started_reads) = (work.clone(), Arc::clone(&started_reads));
        Arc::new(move |_: &str| {
            started_reads.get_or_init(|| {
                (
                    work.read(Row::PageFileOpens),
                    work.read(Row::PageReadabilityRuns),
                    work.read(Row::PageSelectorCompilations),
                )
            });
        })
    };
    let crawled = crawl_with(
        env.home(),
        env.start_time(),
        env.seed(),
        Options {
            metrics,
            plant: Some(first_page),
            robots_txt: true,
            recording: Recording::Replay,
            ..Options::default()
        },
    );
    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert_eq!(crawled.records.len(), PAGES.len() + 1);
    assert_eq!(crawled.body_bytes, 0);
    assert_eq!(crawled.requests, 0);
    assert_eq!(crawled.attempts, pages);
    assert_eq!(work.read(Row::PageFileOpens), 0);
    let (start_opens, start_readability, start_compilations) = *started_reads
        .get()
        .expect("recording_replay must invoke the first-page hook");
    assert_eq!(start_opens, 0);
    assert_eq!(start_readability, 0);
    assert_eq!(start_compilations, work.read(Row::PageSelectorCompilations));
    assert_eq!(work.read(Row::PolitenessTransactions), 0);
    assert_eq!(work.read(Row::PolitenessOpens), 0);
    assert_eq!(work.read(Row::PolitenessDelegations), 0);
    assert_eq!(work.read(Row::PolitenessRunTransactions), 0);
    assert_eq!(work.read(Row::PolitenessOriginTransactions), 0);
    assert_eq!(work.read(Row::RobotsReads), 0);
    assert!(
        !env.home().join("politeness.sqlite").exists(),
        "replaying a recording must not create politeness.sqlite"
    );

    let planted_env = TestEnv::new();
    let planted_metrics = Metrics::none();
    let planted_work = planted_metrics.counted_work().clone();
    let plant = page_analysis_plant(Row::PageFileOpens, &planted_work);
    let planted = crawl_with(
        planted_env.home(),
        planted_env.start_time(),
        planted_env.seed(),
        Options {
            metrics: planted_metrics,
            plant,
            robots_txt: true,
            recording: Recording::Replay,
            ..Options::default()
        },
    );
    assert_eq!(planted.records.len(), PAGES.len() + 1);
    assert_eq!(planted_work.read(Row::PageFileOpens), pages);
}

/// B1's `auto_tier` cell (issue 2513): leaves `fetch.tier` unset (`auto`),
/// drives the browser side from an in-memory stand-in (no browser process, no
/// socket), records engine-chosen tiers (`sample` and `compared`, zero
/// `forced`), stays within `F2.transactions`'s limit, and sees a planted extra
/// transaction per page.
#[test]
fn the_auto_tier_cell_chooses_tiers_in_memory_and_sees_a_planted_transaction() {
    let run_crawl = |auto_tier: bool, planted: Option<&str>| {
        let env = TestEnv::new();
        let metrics = Metrics::none();
        let work = metrics.counted_work().clone();
        let vfs = CountingVfs::register();
        let plant = planted.map(|row| {
            run_state_plant(
                row,
                &Counted {
                    work: &work,
                    vfs: vfs.name(),
                },
            )
        });
        let crawled = crawl_with(
            env.home(),
            env.start_time(),
            env.seed(),
            Options {
                metrics,
                plant,
                run_state_vfs: Some(vfs.name().to_owned()),
                robots_txt: true,
                tier_mode: if auto_tier {
                    crate::crawl_scenario::TierMode::Auto
                } else {
                    crate::crawl_scenario::TierMode::ForcedHttp
                },
                ..Options::default()
            },
        );
        let chosen = crate::crawl_scenario::tier_choices_chosen(env.home());
        (crawled, work.read(Row::RunTransactions), chosen)
    };

    let (forced_crawled, _, (forced_sampled, forced_compared, forced_count)) =
        run_crawl(false, None);
    assert_eq!(forced_crawled.records.len(), PAGES.len() + 1);
    assert_eq!(
        (forced_sampled, forced_compared),
        (0, 0),
        "forced http must not record engine-chosen tiers"
    );
    assert!(
        forced_count > 0,
        "forced http must record forced tier entries"
    );

    let (crawled, transactions, (sampled, compared, forced)) = run_crawl(true, None);
    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert_eq!(crawled.records.len(), PAGES.len() + 1);
    assert_eq!(crawled.body_bytes, body_bytes());
    assert_eq!(
        crawled.attempts, pages,
        "expected every page served over http (samples + learned http): attempts={}, sampled={sampled}, compared={compared}, forced={forced}, transactions={transactions}",
        crawled.attempts
    );
    assert!(
        sampled > 0 && compared > 0 && forced == 0,
        "expected engine-chosen tiers under auto: sampled={sampled}, compared={compared}, forced={forced}"
    );
    assert!(
        transactions * 1_000 <= crawled.attempts * 1_616,
        "F2.transactions on auto_tier ({transactions} / {}) exceeded Today limit 1.616",
        crawled.attempts,
    );

    let (_, planted_transactions, _) = run_crawl(true, Some("F2.transactions"));
    assert!(
        planted_transactions >= transactions + pages,
        "planted F2.transactions ({planted_transactions}) did not exceed unplanted ({transactions}) by at least {pages}"
    );
}

/// B1's `light_browser` cell (issues 936 and 1653): serves each page from its
/// document on `fetch.tier: light_browser` (`fetch.light_browser: true`)
/// through the handler that runs served waits and reads its heading from the
/// page's one analysis, holding `F1.parses` to 1 per page and
/// `F1.selector_compilations` to 1 across the crawl (0.077 per page).
#[test]
fn the_light_browser_cell_keeps_parses_and_selector_compilations_from_its_document() {
    let has_light_browser_build = goodfetch_engine::browser_cache::Platform::current()
        .build_platform()
        .is_some_and(|platform| {
            goodfetch_fetch_tier::light_browser_pins()
                .iter()
                .any(|pin| pin.platform == Some(platform))
        });
    if !has_light_browser_build {
        // Platforms with no pinned Lightpanda build (Windows, native musl)
        // refuse a forced `light_browser` crawl at start with
        // `capability_unavailable`.
        let env = TestEnv::new();
        let mut engine = crate::attached(&env);
        let reply = engine.call(
            "start",
            "crawl.start",
            &json!({
                "run_id": "in-memory-light-browser-unbuilt",
                "labels": { "page": {} },
                "seeds": [{ "url": "https://example.test/", "label": "page" }],
                "settings": {
                    "fetch": { "tier": "light_browser", "light_browser": true },
                },
            }),
            &mut |_| None,
        );
        assert!(engine.finished());
        assert_eq!(
            (
                &reply["error"]["data"]["code"],
                &reply["error"]["data"]["kind"],
            ),
            (&json!("capability_unavailable"), &json!("light_browser")),
            "{reply}"
        );
        return;
    }

    let run_crawl = |plant_row: Option<Row>| {
        let env = TestEnv::new();
        let metrics = Metrics::none();
        let work = metrics.counted_work().clone();
        let started = Arc::new(std::sync::OnceLock::new());
        let inner = plant_row.and_then(|row| page_analysis_plant(row, &work));
        let plant: Plant = {
            let (work, started) = (work.clone(), Arc::clone(&started));
            Arc::new(move |head: &str| {
                started.get_or_init(|| work.read(Row::PageSelectorCompilations));
                if let Some(inner) = &inner {
                    inner(head);
                }
            })
        };
        let mut settings = Map::new();
        settings.insert(
            "fetch".to_owned(),
            json!({ "tier": "light_browser", "light_browser": true }),
        );
        let crawled = crawl_with(
            env.home(),
            env.start_time(),
            env.seed(),
            Options {
                metrics,
                settings,
                plant: Some(plant),
                fields: Map::new(),
                handler: Some(Handler::Waits),
                robots_txt: true,
                ..Options::default()
            },
        );
        let compilations_from_first_page =
            work.read(Row::PageSelectorCompilations) - started.get().copied().unwrap_or(0);
        (
            crawled,
            work.read(Row::PageParses),
            compilations_from_first_page,
        )
    };

    let (crawled, parses, compilations) = run_crawl(None);
    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    assert_eq!(crawled.attempts, pages);
    assert_eq!(crawled.body_bytes, body_bytes());
    assert_eq!(
        parses, pages,
        "F1.parses on light_browser must stay at 1 per page"
    );
    assert_eq!(
        compilations, 1,
        "F1.selector_compilations on light_browser ({compilations} / {pages}) must compile once for the crawl (0.077)"
    );

    let (_, _, planted_compilations) = run_crawl(Some(Row::PageSelectorCompilations));
    assert_eq!(planted_compilations - compilations, pages);
}

/// B1's `key_value_writes` cell (issue 2386, moved from 791): each handled
/// attempt stages a `key_value_store.set`, reads back its own staged key, and
/// reads an untouched key through the run file's read-only connections. Staged
/// writes commit inside the attempt's outcome — never in a transaction of their
/// own — holding `F2.transactions` (within Today 1.616) and `F2.batches` to
/// the no-KV handler baseline at `batch`, `F2.transactions` to the no-KV
/// baseline at `full`, `F2.page_waits` to 0, and `F2.writer_reads` to 0, while
/// planted units still move each counter.
#[test]
fn the_key_value_writes_cell_commits_staged_writes_with_no_extra_transaction_or_writer_read() {
    let run_crawl = |handler: Handler, durability: Option<&str>, planted: Option<&str>| {
        let env = TestEnv::new();
        let metrics = Metrics::none();
        let work = metrics.counted_work().clone();
        let vfs = CountingVfs::register();
        let plant = planted.map(|row| {
            run_state_plant(
                row,
                &Counted {
                    work: &work,
                    vfs: vfs.name(),
                },
            )
        });
        let mut settings = Map::new();
        if let Some(level) = durability {
            settings.insert("run_state".to_owned(), json!({ "durability": level }));
        }
        let crawled = crawl_with(
            env.home(),
            env.start_time(),
            env.seed(),
            Options {
                metrics,
                settings,
                plant,
                fields: Map::new(),
                handler: Some(handler),
                run_state_vfs: Some(vfs.name().to_owned()),
                robots_txt: true,
                ..Options::default()
            },
        );
        let committed = crate::crawl_scenario::committed_key_values(env.home());
        (
            crawled,
            committed,
            work.read(Row::RunTransactions),
            work.read(Row::WriterReads),
            work.read(Row::RunBatches),
            work.read(Row::RunPageWaits),
        )
    };

    let pages = u64::try_from(PAGES.len() + 1).unwrap();
    let (_, _, base_batch_tx, _, base_batch_early, _) = run_crawl(Handler::Waits, None, None);
    let (crawled, committed, batch_tx, batch_writer_reads, batch_early, batch_waits) =
        run_crawl(Handler::KeyValueWrites, None, None);
    assert_eq!(crawled.handled, pages);
    assert_eq!(crawled.body_bytes, body_bytes());
    assert_eq!(
        committed,
        usize::try_from(pages).unwrap(),
        "every page's staged Key-value write must commit into the run file"
    );
    assert_eq!(
        batch_tx, base_batch_tx,
        "in-attempt Key-value writes must ride the Run-state batch without adding a transaction"
    );
    assert!(
        batch_tx * 1_000 <= pages * 1_616,
        "F2.transactions on key_value_writes ({batch_tx} / {pages}) exceeded Today limit 1.616"
    );
    assert_eq!(batch_writer_reads, 0, "F2.writer_reads must stay 0");
    assert_eq!(
        batch_early, base_batch_early,
        "in-attempt Key-value writes must not seal extra early batches"
    );
    assert_eq!(batch_waits, 0, "F2.page_waits must stay 0");

    let (_, _, base_full_tx, _, _, _) = run_crawl(Handler::Waits, Some("full"), None);
    let (_, full_committed, full_tx, full_writer_reads, _, _) =
        run_crawl(Handler::KeyValueWrites, Some("full"), None);
    assert_eq!(full_committed, usize::try_from(pages).unwrap());
    assert_eq!(
        full_tx, base_full_tx,
        "in-attempt Key-value writes at full must commit in their attempt's outcome transaction"
    );
    assert_eq!(full_writer_reads, 0, "F2.writer_reads at full must stay 0");

    let (_, _, planted_tx, _, _, _) =
        run_crawl(Handler::KeyValueWrites, None, Some("F2.transactions"));
    assert!(
        planted_tx >= batch_tx + pages,
        "planted F2.transactions ({planted_tx}) did not exceed unplanted ({batch_tx}) by at least {pages}"
    );
    let (_, _, _, planted_writer_reads, _, _) =
        run_crawl(Handler::KeyValueWrites, None, Some("F2.writer_reads"));
    assert!(
        planted_writer_reads >= batch_writer_reads + pages,
        "planted F2.writer_reads ({planted_writer_reads}) did not exceed unplanted ({batch_writer_reads}) by at least {pages}"
    );
}

/// B1's `continuous_light_browser` cell (Spec #5154, #5172; ADR 0139, ADR 0140):
/// runs two Continuous crawl passes over scripted in-memory `BrowserPages` with
/// `fetch.tier: light_browser`, `fetch.light_browser: true`,
/// `consent.handling: off`, and `revisit.on_unchanged: skip`, persisting
/// `last_tier = "light_browser"`, skipping pass-2 unchanged Revisits without
/// running a handler or re-extracting records, staying within F1/F3 limits,
/// and seeing a planted extra parse per page.
#[test]
fn the_continuous_light_browser_cell_skips_unchanged_revisits_over_scripted_browser_and_holds_counted_work()
 {
    let has_light_browser_build = goodfetch_engine::browser_cache::Platform::current()
        .build_platform()
        .is_some_and(|platform| {
            goodfetch_fetch_tier::light_browser_pins()
                .iter()
                .any(|pin| pin.platform == Some(platform))
        });
    if !has_light_browser_build {
        return;
    }

    let run_crawl = |plant_parse: bool| {
        let env = TestEnv::new();
        let metrics = Metrics::none();
        let work = metrics.counted_work().clone();
        let plant: Option<Plant> = plant_parse.then(|| {
            let work = work.clone();
            Arc::new(move |head: &str| {
                let _ = work.parse_html(Row::PageParses, head);
            }) as Plant
        });
        let mut settings = Map::new();
        settings.insert(
            "fetch".to_owned(),
            json!({ "tier": "light_browser", "light_browser": true }),
        );
        settings.insert("consent".to_owned(), json!({ "handling": "off" }));
        settings.insert("revisit".to_owned(), json!({ "on_unchanged": "skip" }));
        let crawled = crawl_with(
            env.home(),
            env.start_time(),
            env.seed(),
            Options {
                metrics,
                settings,
                plant,
                robots_txt: true,
                after_start: crate::crawl_scenario::AfterStart::Continuous,
                tier_mode: crate::crawl_scenario::TierMode::ScriptedLightBrowser,
                ..Options::default()
            },
        );
        let revisits = crate::crawl_scenario::committed_revisits(env.home());
        (crawled, work, revisits)
    };

    let (crawled, work, revisits) = run_crawl(false);
    let single_pass = PAGES.len() + 1;
    let total_visits = u64::try_from(single_pass * 2).unwrap();
    assert_eq!(crawled.body_bytes, 0);
    assert_eq!(crawled.records.len(), single_pass);
    assert_eq!(crawled.attempts, total_visits);
    assert_eq!(crawled.handled, 0);
    assert_eq!(
        crawled.unchanged_outcomes,
        u64::try_from(single_pass).unwrap()
    );
    assert_eq!(revisits.len(), single_pass);
    assert!(
        revisits.iter().all(|row| {
            row.last_tier.as_deref() == Some("light_browser")
                && row.visits == 2
                && row.changes == 1
                && row.has_signature
        }),
        "expected every revisit row persisted on light_browser with 2 visits, 1 change, and a signature: {revisits:?}"
    );
    assert_eq!(work.read(Row::PageParses), total_visits);
    assert_eq!(work.read(Row::PageReadabilityRuns), total_visits);
    assert_eq!(work.read(Row::PageAnalysisHandoffs), total_visits);
    assert_eq!(work.read(Row::RevisitsDueWindowReads), 0);

    let (_, planted_work, _) = run_crawl(true);
    assert_eq!(
        planted_work.read(Row::PageParses) - work.read(Row::PageParses),
        total_visits
    );
}
