//! B1's counts cell (ADR 0140), beside the in-memory crawl's heap cell: runs
//! `benches/scenarios.rs`' crawl once with its default features on and once
//! per feature on its paths that can be switched off, and prints what each
//! counted as one JSON line, which `xtask counts` divides and holds to the
//! Quality register's limits. An example and not a `[[bench]]`, as `xtask
//! perf` runs every bench target under gungraun: counts need no optimized
//! build, but for `E1.handled_page_wire_share`.
//!
//! `F3.prepares` is what no wrapper sees (the spec's "What wrappers cannot
//! see"): each outcome's is Callgrind's call count of SQLite's prepare inside
//! the one function that does that outcome's admission. Each cell runs small
//! under Valgrind once per outcome for it, so this needs Valgrind; without it
//! those counts are not printed, and `xtask counts` says so.
//!
//! `--plant <row>` does one extra unit of that row's work per page served,
//! through its one counted function, in every cell: a row's limit is its
//! worst cell's, often not the default's, which a unit more per page in the
//! default cell alone stays under. The crawl fails here if the work it counts
//! did not happen, or if a feature off did not take its work away.
//!
//! A page's rows of [`FROM_FIRST_PAGE`] leave out what the crawl's start did
//! before its first page: a selector checked and a locale's forms built once
//! per crawl are no page's work (ADRs 0138 and 0140), and a build moved onto
//! each page counts at once.
//!
//! The run file's work no wrapper sees is read from outside it too: syncs
//! through a counting VFS under the run file, and `F2.prepares` from
//! Callgrind's call count of `sqlite3_prepare_v3` beneath the `run_state`
//! writer's functions, for which each cell runs this example again as
//! `--callgrind <cell>`, on pages of about 1 kB, as Callgrind takes minutes
//! on a crawl with no large page and far longer on the whole site. A page's
//! size moves no statement. What each page more prepares is the row: each
//! cell runs a second time as `--callgrind <cell> --shorter`, on a site
//! linking [`SHORTER`] of its pages, and the row is the difference between
//! the two runs over the pages the whole site adds, so what a Run prepares
//! once (its file's tables, each statement's first preparation, its end)
//! counts for no page, and a statement its cache let go counts again
//! (ADR 0138). Without Valgrind `F2.prepares` goes unprinted, which `xtask
//! counts` fails as a row not counted.
//!
//! `F3.counted_work_constructions` is read from the same two runs, as a
//! `CountedWork` being built has no instance to count on: Callgrind's call
//! count of its constructor on the whole site, less on [`SHORTER`] of its
//! pages, over the pages the whole site adds. The engine's own and each
//! owner's placeholder are built once and count for no page; one an
//! admission builds counts for its page. The whole run must see the engine
//! build its own, or the constructor's name has changed. It goes unprinted
//! without Valgrind too.
//!
//! `E1.handled_page_wire_share` (#2407) is the wire's share of a handled
//! page: `--valgrind` runs the handled cell, its pages served by the
//! reference handler, under Callgrind as `--wire-share`, on the whole site
//! and on [`SHORTER`] of its pages, and prints what the added pages take
//! beneath [`WIRE`] over a hundredth of what they take beneath
//! [`WHOLE_RUN`]. `xtask counts --valgrind` builds this example in the
//! benchmarks' profile for it: unoptimized, the decoding and encoding code
//! would weigh several times what the product's does. It builds it with
//! `GOODFETCH_CALLGRIND_NAMES` set, on which the build scripts of
//! `goodfetch-engine` and `goodfetch-fetch-tier` set
//! `goodfetch_callgrind_names` on those two crates alone, in a build folder
//! of its own, under which the wire's functions are never inlined, so that
//! Callgrind names them; the
//! product keeps them inlined. The line's read is an `async`
//! function, whose body Callgrind names as its closure.
//!
//! The cells of the run file's own switches (`concurrency_1`,
//! `concurrency_16`, `durability_fast`, `durability_full`,
//! `durability_off`) and the handler's cell crawl without the Frontier's
//! outcomes beyond a links batch: a hop's, a sitemap's and a Payload's rows
//! say "no hops" there.
//!
//! `F2.page_waits` divides by the pages of the cells at a level that batches
//! attempts, the unit `batched_pages`, and `F2.page_waits.full` by those of
//! the cell at `full`, `full_pages`: each counts nothing in the other's
//! cells, nor at `fast`. The cells at `batch` (`default`), `off` and `full`
//! are each made two calls once their crawl started that no page will make
//! again, a `key_value_store.set` outside a handler and a `run.add_seed` of
//! a duplicate: those explicit one-off calls seal under `BatchSeal::OneOff`
//! separately from early seals, so `F2.batches` directly counts the batches
//! the writer sealed early before their planned pages, bytes, or interval
//! triggers, per Run.
//!
//! `F3.lease_reads` divides by the leases, a page's and a sitemap's, of the
//! cells at a level that batches attempts whose memory budget holds their
//! pending work items, the unit `batched_leases`, and
//! `F3.lease_reads.spilled` by those of the cell `memory_budget_0`, whose
//! budget holds none, `spilled_leases` (#2169). The cell
//! `memory_budget_1mib` runs at the test budget of 1 MiB, which the site
//! fits in.
//!
//! `F3.state_reads` divides by the links batches of the same cells within
//! their budget, the unit `held_links_batches`: once the crawl opened, an
//! admission reads none of the Frontier's state from the run file (#2169).
//! The cell `bounded` sets `crawl.max_requests` and a path budget, far
//! above the site, at 16 requests at once, so the row holds the Bounds'
//! counts too, with several attempts' staged pages in flight.
//!
//! The cell `round_robin` gives its free request slots to the domain keys
//! each in turn, `crawl.domain_order: round_robin`, at 16 requests at once,
//! beside the default order's cells (#2197).
//!
//! `F3.hop_round_trips.end` divides by the redirected chains that ended on
//! their document, the unit `chains`: the site's redirects are one hop
//! each, so its chains are its hops.
//!
//! `F3.second_copy_round_trips` divides by the second copies a cell sent,
//! the unit `second_copies`: in the cell `document_tier_handler_beside`,
//! whose handler navigates each page to another domain key once its `h1`
//! is visible, each a Permit taken beside the Run's own; none elsewhere.
//! That cell's Run keeps its Politeness to itself, the case #2171 builds,
//! and its pages and origins count those navigations and their host: each
//! is a page the document tier fetched, parsed and classified.
//!
//! `F3.politeness_read_round_trips` divides by the attempts that ended, the
//! unit `attempts_ended`: a message whose answer a crawl's task waits for
//! from the task that holds its Run's own Politeness, held in memory, in the
//! cells `politeness_sharing_run` and `document_tier_handler_beside`; on
//! the file, in every other cell, it counts none (#2171).
//!
//! `E6.transactions` counts, in every cell but `politeness_delegation_off`
//! and `concurrency_1_delegation_off`,
//! the Politeness file's transactions outside a Delegation: 0, as the Run
//! is the one that uses the site's key, which its engine then serves from
//! memory (ADR 0142, #2172). Those two cells run at `politeness.delegation:
//! false`, the second at `concurrency_1`'s settings too, and take each
//! Permit in the file: their transactions count on
//! `E6.undelegated_transactions` alone, over their attempts, the unit
//! `undelegated_attempts`. `E6.delegation_transactions`
//! divides by the Delegations taken, the unit `delegations`,
//! `E6.delegations` and `E6.run_transactions` by the cell's one Run, and
//! `E6.origin_transactions` by its origins (#1899). The cell `two_origins`
//! crawls the site from two origins of one domain key, `pages.test` and
//! `second.pages.test`, which serve the same pages and robots.txt: one Run
//! and one Delegation over two origins, so a Run's own transactions and an
//! origin's are each measured, not inferred.
//!
//! `F3.actor_round_trips` and `F3.in_flight_serializations` divide by the
//! attempts that ended, the unit `attempts_ended`: the attempts the site
//! served a page to and the one that read each sitemap, which is a Work
//! item's attempt as a page's is and serves no page. No cell reads its Run's
//! progress or subscribes to the engine's events, so the second counts what
//! the attempts alone serialize.
//!
//! The cell `varying_parameter` crawls, beside the site, as many pages
//! `/item?id=<n>` as the site has pages, each its own, with learning on: the
//! input `F2.evidence_reads` and `F2.admission_evidence` are read on, and its
//! `--shorter` run serves half of them, so `F2.prepares` sees what each of
//! them prepares too. The cell `learning_off` crawls the same site with
//! `frontier.learning` off: `F2.learning_off_evidence` is the evidence rows
//! those two counted in it, over its pages, the unit `learning_off_pages`.
//!
//! The default cell's crawl meets a Limit of `requests`, so each request is
//! charged through the counted ledger (E3), and fails if nothing was; B3
//! holds E3's rows. The other cells meet none, so the ledger's prepares stay
//! out of the run-state cells' `F2.prepares`.
//!
//! The Run-trace rows count per entry, and its writer's start and opens per
//! Run: each cell prints, beside its pages, the entries its Run trace holds,
//! read from the trace's files once its engine stopped, and fails if it
//! wrote none.
//!
//! The site serves its robots.txt (E6). `E6.opens` is the Politeness file's
//! opens after the first page and the statements Callgrind sees prepared
//! beneath its functions in the `--callgrind` run, its opening's left out,
//! and goes unprinted without Valgrind too. `E6.off_work` is what the E6
//! counters counted in the cell with Politeness and robots.txt off, over its
//! attempts. `E6.private_transactions` is the Politeness transactions and
//! opens counted in the cells whose Run keeps its Politeness to itself
//! (`politeness.sharing: run`), over their attempts.
//!
//! `--strace` runs the cells as `xtask counts --strace` watches them, under
//! `strace`, with nothing beside them: no run under Callgrind, so their
//! prepares go unprinted. Each cell prints the files its counting VFS opened,
//! whose syncs `strace` is held to. `--strace --bypass <work>` has the default
//! cell alone do one raw unit of that work per page beside its counted
//! function (an `open` of a Run-trace file, a `directory` of a Run trace
//! created, a `sync` of a file the counting VFS holds), which no counter sees
//! and `strace` does, so the cross-check proves it fails.
#![expect(clippy::disallowed_methods, reason = "benchmark harness, ADR 0071")]
#![expect(
    clippy::print_stderr,
    reason = "the counts harness (ADR 0140): why a row goes unprinted, which `xtask counts` fails, beside its finding"
)]
#![expect(
    clippy::print_stdout,
    reason = "the counts harness (ADR 0140): the benchmark's one output, which `xtask counts` reads"
)]

#[path = "../benches/plants.rs"]
mod plants;
#[path = "../benches/scenarios.rs"]
#[expect(
    dead_code,
    reason = "the fixture's plain crawl, which the heap benchmark runs and this one does not"
)]
mod scenarios;

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::metrics::Metrics;
use goodfetch_protocol::run::durability::{
    DURABILITY_BATCH, DURABILITY_FAST, DURABILITY_FULL, DURABILITY_OFF, DURABILITY_PERIODIC,
};
use goodfetch_test_support::CountingVfs;
use goodfetch_test_support::callgrind;
use plants::{Counted as PlantOn, politeness_plant, run_state_plant};
use scenarios::{
    AfterStart, Escalation, Frontier, Handler, HookMode, Navigation, Options, Origins, PAGES,
    Plant, Recording, TierMode, body_bytes, committed_key_values, committed_revisits, crawl_with,
    entries, page_analysis_plant, page_zero_bytes, run_trace_plant, tier_choices_chosen,
};
use serde_json::{Map, Value, json};

/// The cell whose pages a handler serves, on their document tier.
const HANDLED_CELL: &str = "document_tier_handler";

/// The wire's share of a handled page, which `--valgrind` reads.
const WIRE_SHARE: &str = "E1.handled_page_wire_share";

/// Its unit: a hundredth of the instructions the pages the whole site adds
/// take, so the figure reads as a percent.
const HANDLED_PAGE_HUNDREDTHS: &str = "handled_page_hundredths";

/// What a `--wire-share` run does once it started, as Callgrind names it:
/// all of a handled page's work is beneath it.
const WHOLE_RUN: &str = "counts_foxhound::main";

/// The wire, as Callgrind names its functions: on the engine's side, each
/// message's line read from the connection, framed and decoded, its params
/// read, each answer the handler gives read, and each result, answer and
/// request encoded and written; on the client's, the reference handler's,
/// each line encoded, written, read and decoded. A handled page sends no
/// notification. None calls another, so Callgrind counts each instruction
/// once, and each must be entered, or the work has moved. The engine's
/// routing of a message to its handler and the hops between its tasks are
/// not the wire's, nor the handler's building of the messages it sends. The
/// writing task's poll stands for its writing, its one work, with the two
/// small steps it takes on each line beside it: the line's receipt from the
/// channel that hands it over, and the Connection's mask pass.
const WIRE: [&str; 11] = [
    "<goodfetch_engine::rpc::connection::Reading>::read::{closure#0}",
    "goodfetch_engine::framing::decode",
    "<goodfetch_engine::composition::params::Params>::read::<*>",
    "goodfetch_fetch_tier::tiers::calls::encoded::<*>",
    "goodfetch_engine::wire::success_line::<*>",
    "goodfetch_engine::wire::request_line::<*>",
    "<goodfetch_engine::wire::Received>::read::<*>",
    "tokio::runtime::task::raw::poll::<*goodfetch_engine::rpc::connection::write_lines*>",
    "counts_foxhound::scenarios::encode",
    "counts_foxhound::scenarios::decode",
    "<counts_foxhound::scenarios::Wire<*> as core::future::future::Future>::poll",
];

/// The Limit of `requests` the default cell's crawl meets, far above what it
/// charges.
const LIMIT: u64 = 1_000_000;

/// Each outcome's `F3.prepares`, and the one function that does its
/// admission: a links batch's is its attempt's commit's, which holds all the
/// admission work a commit does, a batch deferred to it and what a staged
/// one decided alike (#2245), named as Callgrind names a method.
const PREPARES: [(&str, &str); 3] = [
    ("F3.prepares", "<goodfetch_crawl::staging::Staged>::admit"),
    ("F3.prepares.hop", "goodfetch_frontier::identity::admit_hop"),
    (
        "F3.prepares.sitemap",
        "goodfetch_crawl::work_items::admission::read_sitemap",
    ),
];

/// SQLite's prepare, whose calls Callgrind counts.
const PREPARE: &str = "sqlite3_prepare_v3";

/// [`planted_prepare`], as Callgrind names it.
const PLANTED_PREPARE: &str = "counts_foxhound::planted_prepare";

/// The one prepare a planted `F3.prepares` does, in a function of its own, as
/// Callgrind counts only what its named functions call.
#[inline(never)]
fn planted_prepare(connection: &rusqlite::Connection) {
    connection
        .prepare("SELECT 1")
        .expect("invariant: a literal statement");
}

/// Fixed-intercept companion rows emitted beside the marginal-slope rows
/// (Spec #4141 / #4159).
const SELECTOR_COMPILATIONS_STARTUP: &str = "F1.selector_compilations.startup";
const TRANSACTIONS_RUN: &str = "F2.transactions.run";
const SYNCS_RUN: &str = "F2.syncs.run";
const CONFIGURATION_READS_ENGINE: &str = "F2.configuration_reads.engine";

/// The plant of the row named `name`, a run-state row's on its own file
/// through the VFS `vfs`, a Politeness permit row's on a Politeness file of
/// its own.
fn plant(name: &str, work: &CountedWork, vfs: &str) -> Plant {
    if [
        SELECTOR_COMPILATIONS_STARTUP,
        TRANSACTIONS_RUN,
        SYNCS_RUN,
        CONFIGURATION_READS_ENGINE,
    ]
    .contains(&name)
    {
        return Arc::new(|_: &str| {});
    }
    if name.starts_with("F2.") {
        return run_state_plant(name, &PlantOn { work, vfs });
    }
    if name.starts_with("E6.") {
        return politeness_plant(name, work);
    }
    if name == LEASE_READS_SPILLED {
        return counting(work.clone(), Row::LeaseReads);
    }
    if name == WIRE_SHARE {
        // One message more a page, encoded and decoded as the reference
        // handler's are.
        return Arc::new(|head: &str| {
            let message =
                json!({ "jsonrpc": "2.0", "method": "planted", "params": { "head": head } });
            std::hint::black_box(scenarios::decode(&scenarios::encode(&message)));
        });
    }
    if name == CONSTRUCTIONS {
        return Arc::new(|_: &str| {
            std::hint::black_box(CountedWork::default());
        });
    }
    let work = work.clone();
    if name == "F1.parses" {
        return Arc::new(move |head: &str| {
            let _ = work.parse_html(Row::PageParses, head);
        });
    }
    if name == "F1.url_parses" {
        return Arc::new(move |_: &str| {
            let _ = goodfetch_engine::ParsedUrl::parse_counted(&work, "https://planted.test/");
        });
    }
    if name == "F4.validator_builds" {
        return Arc::new(move |_: &str| {
            let _ = goodfetch_dataset::counted_validator(&work, &json!({}));
        });
    }
    if name == "F5.messages_no_hook" {
        return Arc::new(move |_: &str| {
            goodfetch_crawl::count_hook_wire_message(&work, false);
        });
    }
    if PREPARES.iter().any(|(row, _)| *row == name) {
        return Arc::new(move |_: &str| {
            let connection = rusqlite::Connection::open_in_memory()
                .expect("invariant: SQLite opens a database in memory");
            planted_prepare(&connection);
        });
    }
    let Some(row) = Row::ALL.into_iter().find(|row| row.name() == name) else {
        panic!("no plant for the row {name}");
    };
    page_analysis_plant(row, &work)
        .or_else(|| run_trace_plant(row, &work))
        .unwrap_or_else(|| counting(work, row))
}

/// The rows counted from the crawl's first page on, not from its start: the
/// Politeness file opens and the Hook chains build once as the crawl starts.
const FROM_FIRST_PAGE: [Row; 8] = [
    Row::PageSelectorCompilations,
    Row::PageReadabilityRuns,
    Row::PageFileOpens,
    Row::PageLocaleFormBuilds,
    Row::PagePluginSerializations,
    Row::PagePluginAnswerParses,
    Row::PolitenessOpens,
    Row::HookBuilds,
];

/// The field whose Value transform has the crawl build a locale's forms:
/// the `h1`'s number, under `de-DE`, which only the pages holding one have.
/// It is the code-free crawl's field with a locator ladder (issue 2886):
/// its first two rungs find nothing on any page, so its last supplies the
/// number, each rung one more lookup on the page's one tree, compiled as
/// the Run starts, adding no parse or selector compilation to a page.
fn number_field() -> Map<String, Value> {
    let field = json!({
        "locator": { "kind": "css", "selector": "h2" },
        "fallbacks": [
            { "kind": "css", "selector": "header h1" },
            { "kind": "css", "selector": "h1" },
        ],
        "match": { "pattern": "[0-9]+", "group": 0 },
        "transform": { "kind": "number", "locale": "de-DE" },
    });
    Map::from_iter([("number".to_owned(), field)])
}

/// The run-state row Callgrind reads over a whole cell.
const RUN_STATE_PREPARES: &str = "F2.prepares";

/// The row Callgrind reads over a whole cell as the calls of
/// [`CONSTRUCTION`] each page adds.
const CONSTRUCTIONS: &str = "F3.counted_work_constructions";

/// `CountedWork`'s constructor, as Callgrind names it.
const CONSTRUCTION: &str =
    "<goodfetch_counted_work::CountedWork as core::default::Default>::default";

/// The row Callgrind adds the Politeness file's preparations to: those
/// beneath its functions, but its opening's.
const POLITENESS_OPENS: &str = "E6.opens";
const POLITENESS: &str = "goodfetch_engine::politeness::";
const OPENING: [&str; 2] = ["politeness::open_file", "politeness::create_tables"];

/// How many callers up Callgrind looks for the Politeness file's functions:
/// more than SQLite's wrapper, a contribution's rule and the file's actor take.
const CALLERS: u32 = 32;

/// The row of the cell with Politeness and robots.txt off, and that cell.
const OFF_WORK: &str = "E6.off_work";
const OFF_CELL: &str = "politeness_and_robots_txt_off";

/// The row of the cell whose Run keeps its Politeness to itself, and that
/// cell.
const PRIVATE_TRANSACTIONS: &str = "E6.private_transactions";
const PRIVATE_CELL: &str = "politeness_sharing_run";

/// The handler's cell whose handler also navigates each page to another
/// domain key, a second copy of a request its Run admitted, which takes a
/// Permit beside the Run's own: `F3.second_copy_round_trips` divides by
/// those navigations, the unit `second_copies`, none in any other cell
/// (#2171). Its Run keeps its Politeness to itself, as [`PRIVATE_CELL`]'s
/// does, and each navigation is a page the document tier fetched and
/// analysed, of the second origin [`BESIDE_ORIGINS`] counts.
const BESIDE_CELL: &str = "document_tier_handler_beside";

/// The handler's cell whose handler reads each page's heading by an
/// `XPath` locator in one `page.read`, waiting on nothing: the engine
/// parses the expression once for the crawl, so it compiles as
/// [`HANDLED_CELL`] does, 1 over its pages (issue 2713).
const XPATH_CELL: &str = "document_tier_xpath_read";

/// The handler's cell whose handler stages a `key_value_store.set` per
/// attempt, reads back its own staged value, and reads an untouched key
/// through the run file's read-only connections, holding `F2.transactions`,
/// `F2.prepares`, `F2.writer_reads`, `F2.batches`, and `F2.page_waits` with
/// Key-value writes in B1 (issue 2386, moved from 791).
const KEY_VALUE_WRITES_CELL: &str = "key_value_writes";

/// The handler that serves the pages of the handler's cell `cell`.
fn handler_of(cell: &Cell) -> Handler {
    match cell.name {
        XPATH_CELL => Handler::XpathRead,
        KEY_VALUE_WRITES_CELL => Handler::KeyValueWrites,
        _ => Handler::Waits,
    }
}

/// The row of the cells whose Run takes each Permit in the Politeness
/// file, and those cells (#2172): at the default settings, and at
/// `concurrency_1`'s, the cell whose transactions ADR 0140's note of #1899
/// measured, which a delivery pass per request makes the worst.
const UNDELEGATED_TRANSACTIONS: &str = "E6.undelegated_transactions";
const UNDELEGATED_CELL: &str = "politeness_delegation_off";
const UNDELEGATED_CONCURRENCY_1: &str = "concurrency_1_delegation_off";

/// The row of two engines crawling B1's site on one home, each its own
/// Run, which share its Politeness through the Politeness file (#2173),
/// and their cell: every transaction on the file over both Runs' attempts.
/// No other cell has a second engine, so each prints none of this row.
const SHARED_TRANSACTIONS: &str = "E6.shared_transactions";
const SHARED_CELL: &str = "two_engines";

/// The transactions on a Politeness file: a Permit's, a Delegation's, a
/// Run's own and an origin's.
const FILE_TRANSACTIONS: [Row; 4] = [
    Row::PolitenessTransactions,
    Row::PolitenessDelegationTransactions,
    Row::PolitenessRunTransactions,
    Row::PolitenessOriginTransactions,
];

/// Whether the cell named `name` takes each Permit in the Politeness file.
fn takes_permits_in_file(name: &str) -> bool {
    name == UNDELEGATED_CELL || name == UNDELEGATED_CONCURRENCY_1
}

/// The per-domain Politeness of the cell `concurrency_1` and of
/// [`UNDELEGATED_CONCURRENCY_1`]: no delay, one request at a time.
fn concurrency_1_domain() -> Value {
    json!({ "delay": 0, "concurrency": 1 })
}

/// Whether the cell named `name` keeps its Run's Politeness to itself.
fn private(name: &str) -> bool {
    name == PRIVATE_CELL || name == BESIDE_CELL
}

/// The rows a Run's own Politeness, in memory, counts none of (#2171): no
/// file's transaction, open or Delegation.
const PRIVATE_ROWS: [Row; 6] = [
    Row::PolitenessTransactions,
    Row::PolitenessDelegationTransactions,
    Row::PolitenessRunTransactions,
    Row::PolitenessOriginTransactions,
    Row::PolitenessDelegations,
    Row::PolitenessOpens,
];

/// The rows a cell with robots.txt off, and so pacing nothing under the
/// fixture's delay of 0, counts fewer of: no robots.txt read or parsed
/// (#1919), and no Politeness store consulted (#1920): the default cell's
/// Run takes its Permits under a Delegation (#2172), with the file's
/// transactions of its open, its robots.txt copy and its end.
const OFF_REMOVES: &[Row] = &[
    Row::PolitenessRunTransactions,
    Row::PolitenessOriginTransactions,
    Row::RobotsParses,
    Row::RobotsReads,
];

/// The Politeness permit's rows a counter counts, whose sum in [`OFF_CELL`]
/// is its work.
const POLITENESS_ROWS: [Row; 9] = [
    Row::PolitenessTransactions,
    Row::PolitenessDelegationTransactions,
    Row::PolitenessRunTransactions,
    Row::PolitenessOriginTransactions,
    Row::PolitenessDelegations,
    Row::PolitenessOpens,
    Row::PolitenessScriptSends,
    Row::RobotsParses,
    Row::RobotsReads,
];

/// The origins the fixture's robots.txt is read for: the site's one.
const ORIGINS: u64 = 1;

/// The origins of [`BESIDE_CELL`]: the site's and the one its handler
/// navigates to beside each page.
const BESIDE_ORIGINS: u64 = ORIGINS + 1;

/// The cell whose code-free crawl also starts from the fixture's second
/// origin, a subdomain of the site's host and so of its domain key, which
/// serves the same pages and robots.txt (#1899): one Run and one
/// Delegation over [`TWO_ORIGINS`], each serving the whole site.
const TWO_ORIGINS_CELL: &str = "two_origins";

/// The origins of [`TWO_ORIGINS_CELL`].
const TWO_ORIGINS: u64 = ORIGINS + 1;

/// The origins the cell named `name` reads a robots.txt for.
fn origins(name: &str) -> u64 {
    match name {
        BESIDE_CELL => BESIDE_ORIGINS,
        TWO_ORIGINS_CELL => TWO_ORIGINS,
        _ => ORIGINS,
    }
}

/// The copies of the site the cell named `name` crawls: one an origin in
/// [`TWO_ORIGINS_CELL`], one elsewhere ([`BESIDE_CELL`]'s second origin
/// serves the navigations beside the site's pages, not a copy of it).
fn sites(name: &str) -> usize {
    if name == TWO_ORIGINS_CELL { 2 } else { 1 }
}

fn two_origins() -> Cell {
    Cell {
        name: TWO_ORIGINS_CELL,
        settings: json!({}),
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The owner of the run file's statements: each preparation `F2.prepares`
/// counts has one of its functions among its [`CALLERS`] nearest callers.
const RUN_STATE: &str = "goodfetch_engine::run_state::";

/// How many of [`PAGES`] a `--shorter` run's site links: half of them.
const SHORTER: usize = PAGES.len() / 2;

/// The row the counting VFS reads.
const SYNCS: &str = "F2.syncs";

/// A page's waits for the run file's writer, held at the levels that batch
/// attempts (`batch` and `off`) and, with a limit of its own, at `full`:
/// each row counts in its own cells alone, and none in the others (ADR
/// 0140's note on batching).
const PAGE_WAITS: &str = "F2.page_waits";
const PAGE_WAITS_FULL: &str = "F2.page_waits.full";

/// The Run state's read transactions on the run file per lease, held at
/// the levels that batch attempts, within the memory budget (#2169): none
/// counts in the other cells, whose leases read their rows.
const LEASE_READS: &str = "F3.lease_reads";

/// The same past the memory budget, in the cell whose budget holds no
/// pending work item ([`MEMORY_BUDGET_0`]): at most one a lease (ADR
/// 0140's F3 contract), from the first page.
const LEASE_READS_SPILLED: &str = "F3.lease_reads.spilled";

/// The Frontier's state an admission reads from the run file per links
/// batch, held at the levels that batch attempts, within the memory budget
/// (#2169): none counts in the other cells, whose admissions read it.
const STATE_READS: &str = "F3.state_reads";

/// The batches the writer sealed early before their planned triggers (`pages`,
/// `bytes`, `interval`), excluding explicit one-off calls (`Syncing::OneOff`)
/// classified separately by the writer (never subtracted from unrelated early
/// seals): what is left is the Run's own, at most its start's and its end's.
const BATCHES: &str = "F2.batches";

/// The cells whose crawl is sent one-off calls (`AfterStart::BarrierCalls`),
/// one at each level `F2.batches` and `F2.page_waits` are held at: those calls
/// seal separately as one-off commits without hiding unrelated early seals.
const BARRIER_CELLS: [&str; 3] = ["default", "durability_off", "durability_full"];

/// The Durability level `cell` runs at, `batch` when it sets none.
fn level(cell: &Cell) -> &'static str {
    match cell.settings["run_state"]["durability"].as_str() {
        None => DURABILITY_BATCH,
        Some(DURABILITY_FULL) => DURABILITY_FULL,
        Some(DURABILITY_FAST) => DURABILITY_FAST,
        Some(DURABILITY_PERIODIC) => DURABILITY_PERIODIC,
        Some(DURABILITY_OFF) => DURABILITY_OFF,
        Some(other) => panic!("the cell {} sets the level {other}", cell.name),
    }
}

/// The units the rows of no outcome of this fixture divide by: one Run, and
/// no Effect until the Effect journal lands (#1550).
const RUNS: u64 = 1;
const EFFECTS: u64 = 0;

/// The paragraphs of the fixture's smallest page, about 1 kB: all a
/// `--callgrind` run serves a page.
const CALLGRIND_PAGE: usize = PAGES[0];

/// How a run is watched: counted with Callgrind prepares beside it, fast
/// in-memory counting alone (`--fast`, zero Valgrind), or under `strace` with
/// nothing beside it and a bypass planted.
#[derive(Clone, Copy)]
enum Watched<'a> {
    Counted,
    Fast,
    Traced { bypass: Option<&'a str> },
}

/// The plant of `bypass`: one raw unit of its work per page beside the
/// counted function, in a Run trace or on a file of `vfs` of its own under
/// `home`, made first through what counts.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140's strace cross-check: each bypass opens, creates or syncs beside the counted function on purpose, which no counter sees"
)]
fn bypass(bypass: &str, home: &Path, work: &CountedWork, vfs: &str) -> Plant {
    let folder = home.join("bypass").join("trace");
    work.create_dir_all(Row::RunTraceRunFileOpens, &folder)
        .expect("invariant: the bypass's Run trace is created");
    match bypass {
        "open" => Arc::new(move |_: &str| {
            drop(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(folder.join("bypass.jsonl"))
                    .expect("invariant: the bypass's file opens"),
            );
        }),
        "directory" => Arc::new(move |_: &str| {
            std::fs::create_dir_all(&folder).expect("invariant: the bypass's folder is there");
        }),
        "sync" => {
            let file = home.join("bypass.sqlite");
            rusqlite::Connection::open_with_flags_and_vfs(
                &file,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE
                    | rusqlite::OpenFlags::SQLITE_OPEN_CREATE,
                vfs,
            )
            .and_then(|connection| connection.execute_batch("CREATE TABLE items (value INTEGER)"))
            .expect("invariant: the bypass's database is made through the counting VFS");
            Arc::new(move |_: &str| {
                std::fs::File::open(&file)
                    .and_then(|opened| opened.sync_all())
                    .expect("invariant: the bypass's database syncs");
            })
        }
        other => panic!("no bypass {other}: open, directory or sync"),
    }
}

/// The plant of a row counted at its seam, which no function wraps.
fn counting(work: CountedWork, row: Row) -> Plant {
    Arc::new(move |_: &str| work.count(row))
}

/// One cell: a name, the settings it runs with beside the fixture's, the
/// Frontier's outcomes it meets beyond a links batch, and the rows it must
/// count fewer of than the default cell: a feature's work goes with the
/// feature (ADR 0140).
struct Cell {
    name: &'static str,
    settings: Value,
    frontier: Option<Frontier>,
    removes: &'static [Row],
    /// Whether it must sync less than the default cell.
    removes_syncs: bool,
    handler: bool,
    /// Whether its crawl meets a Limit, which each request charges (E3).
    limit: bool,
}

/// The Frontier's outcomes, the Payload under its schema.
const FRONTIER: Option<Frontier> = Some(Frontier {
    schema: true,
    items: 0,
    second_hop: false,
});

/// The Frontier's outcomes with a seed whose Payload has no schema to fit.
const UNTYPED: Option<Frontier> = Some(Frontier {
    schema: false,
    items: 0,
    second_hop: false,
});

/// How many items the cells [`VARYING_PARAMETER`] and [`LEARNING_OFF`]
/// serve: as many as their pages.
const ITEMS: usize = PAGES.len();

/// The Frontier's outcomes with [`ITEMS`] pages `/item?id=<n>` beside the
/// site's: URLs whose query varies, which learning reads and writes its
/// evidence for.
const WITH_ITEMS: Option<Frontier> = Some(Frontier {
    schema: true,
    items: ITEMS,
    second_hop: false,
});

/// The cell whose site also serves [`ITEMS`] pages `/item?id=<n>`, each its
/// own, with learning on: the second refuses `id`, and each later one reads
/// the pair that refused it and no more (`F2.evidence_reads`, ADR 0005's
/// note of 2026-11-10). Its crawl fails if learning read no evidence.
const VARYING_PARAMETER: &str = "varying_parameter";

fn varying_parameter() -> Cell {
    Cell {
        name: VARYING_PARAMETER,
        settings: scoped(json!({})),
        frontier: WITH_ITEMS,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// A glob in the Scope, which is what a Frontier's reads of it compile.
/// Preserves any other subkeys already set under `"crawl"`.
fn scoped(mut settings: Value) -> Value {
    let crawl = settings
        .as_object_mut()
        .expect("invariant: a cell's settings are an object")
        .entry("crawl")
        .or_insert_with(|| json!({}));
    crawl["scope"] = json!({ "exclude": ["http://pages.test/never/**"] });
    settings
}

/// The cell whose site answers `/page-0` with a 403 once so the domain climbs
/// from `datacenter` to `isp` and commits its tier change in the attempt's
/// outcome transaction (issue 1137).
const ESCALATING_403_CELL: &str = "escalating_403";

/// The cell whose crawl leaves `fetch.tier` unset (`auto`) with an in-memory
/// scripted browser stand-in, so `F2.transactions` and `F2.prepares` cover
/// the default tier-choice path without starting a browser or opening a
/// socket (issue 2513).
const AUTO_TIER_CELL: &str = "auto_tier";

fn auto_tier() -> Cell {
    Cell {
        name: AUTO_TIER_CELL,
        settings: json!({}),
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cell whose crawl serves each page from its document on `light_browser`
/// (`fetch.tier: light_browser`, `fetch.light_browser: true`) through the
/// handler that runs served waits on its heading, keeping `F1.parses` and
/// `F1.selector_compilations` on B1 to the page's one analysis (issues 936
/// and 1653).
const LIGHT_BROWSER_CELL: &str = "light_browser";

fn light_browser() -> Cell {
    Cell {
        name: LIGHT_BROWSER_CELL,
        settings: json!({ "fetch": { "tier": "light_browser", "light_browser": true } }),
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: true,
        limit: false,
    }
}

/// B1's Hook cell (ADR 0104, ADR 0140 `F5.messages_no_hook`, `F5.calls`,
/// `F5.builds`, issue 1481): declares one `before_request` Hook in code and no
/// Hook on the other three HTTP stages (`after_response`, `page_ready`,
/// `before_record_commit`), proving the chain builds once at Run start, each
/// Hook call sends one request, and stages without a Hook send none.
const HOOK_BEFORE_REQUEST_CELL: &str = "hook_before_request";

/// Stages visited per HTTP page in B1: `before_request`, `after_response`,
/// `page_ready`, and `before_record_commit`.
const HTTP_STAGES_PER_PAGE: u64 = 4;

fn hook_before_request() -> Cell {
    Cell {
        name: HOOK_BEFORE_REQUEST_CELL,
        settings: json!({}),
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

fn hook_units(cell_name: &str, pages: u64) -> (u64, u64) {
    if cell_name == HOOK_BEFORE_REQUEST_CELL {
        (pages * (HTTP_STAGES_PER_PAGE - 1), pages)
    } else {
        (pages * HTTP_STAGES_PER_PAGE, 0)
    }
}

/// The cell [`ESCALATING_403_CELL`]: B1's fixture with a 403 that escalates
/// across two configured `list` proxy kinds (`datacenter` -> `isp`) so
/// `F2.transactions`, `F2.writer_reads` and `F2.prepares` are held across a
/// proxy-tier climb (issue 1137).
fn escalating_403() -> Cell {
    Cell {
        name: ESCALATING_403_CELL,
        settings: scoped(json!({
            "session": { "pool": { "max_size": 1 } },
            "proxy": { "provider": "list" },
            "escalation": { "proxy_kinds": ["datacenter", "isp"] },
        })),
        frontier: FRONTIER,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// B1's Response recording replay cell (ADR 0105, ADR 0140 `F1.file_opens`,
/// #1024): replays the fixture's site from a WARC 1.1 recording opened and
/// indexed once at Run start, answering every page from memory with zero file
/// opens, zero network requests and zero Politeness work.
const RECORDING_REPLAY_CELL: &str = "recording_replay";

fn recording_replay() -> Cell {
    Cell {
        name: RECORDING_REPLAY_CELL,
        settings: scoped(json!({})),
        frontier: None,
        removes: &[
            Row::PolitenessRunTransactions,
            Row::PolitenessOriginTransactions,
            Row::RobotsReads,
        ],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cell `name` of the Durability level `level`, on the fixture's own
/// site, which syncs less than the default cell when `removes_syncs`.
fn durability(name: &'static str, level: &str, removes_syncs: bool) -> Cell {
    Cell {
        name,
        settings: json!({ "run_state": { "durability": level } }),
        frontier: None,
        removes: &[],
        removes_syncs,
        handler: false,
        limit: false,
    }
}

/// The cell whose memory budget holds nothing: every lease reads the run
/// file, counted on [`LEASE_READS_SPILLED`] and not on [`LEASE_READS`].
const MEMORY_BUDGET_0: &str = "memory_budget_0";

/// B1's Continuous crawl cells (#1839, #5172, ADR 0139, ADR 0140): one within
/// the memory budget (0 `F3.revisits_due_window_reads`), one at
/// `run_state.memory.budget: 0` (bounded reader due-window fills on `revisits`,
/// <= 1 per revisit), and one on browser-backed `light_browser` over scripted
/// `BrowserPages` (`revisit.on_unchanged: skip`, proving pass-2 unchanged
/// skips run zero handler/extraction work within existing F1/F3 limits).
const CONTINUOUS_CELL: &str = "continuous";
const CONTINUOUS_SPILLED_CELL: &str = "continuous_spilled";
const CONTINUOUS_LIGHT_BROWSER_CELL: &str = "continuous_light_browser";

fn is_continuous(name: &str) -> bool {
    name == CONTINUOUS_CELL
        || name == CONTINUOUS_SPILLED_CELL
        || name == CONTINUOUS_LIGHT_BROWSER_CELL
}

fn passes(name: &str) -> usize {
    if is_continuous(name) { 2 } else { 1 }
}

fn continuous_cell(name: &'static str, settings: Value) -> Cell {
    Cell {
        name,
        settings,
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cell `name` at `run_state.memory.budget: budget` (#2169), with the
/// Frontier's outcomes beyond a links batch, as the default cell meets
/// them.
fn memory_budget(name: &'static str, budget: u64) -> Cell {
    Cell {
        name,
        settings: scoped(json!({ "run_state": { "memory": { "budget": budget } } })),
        frontier: FRONTIER,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cell whose crawl `crawl.max_requests` and a path budget bound, each
/// at [`BOUND`] requests, at 16 requests at once (#2169).
fn bounded() -> Cell {
    let mut settings = scoped(json!({
        "politeness": { "domain": { "delay": 0, "concurrency": 16 } },
    }));
    settings["crawl"]["max_requests"] = json!(BOUND);
    settings["crawl"]["path_budgets"] = json!([{ "pattern": "/**", "max_requests": BOUND }]);
    Cell {
        name: "bounded",
        settings,
        frontier: FRONTIER,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cell whose free request slots go to its domain keys each in turn,
/// `crawl.domain_order: round_robin`, beside the default's
/// `fewest_in_flight`, at 16 requests at once: either order takes the first
/// key of one index, so it counts what the default cell does (#2197).
fn round_robin() -> Cell {
    let mut settings = scoped(json!({
        "politeness": { "domain": { "delay": 0, "concurrency": 16 } },
    }));
    settings["crawl"]["domain_order"] = json!("round_robin");
    Cell {
        name: "round_robin",
        settings,
        frontier: FRONTIER,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cell with `crawl.analysis.max_pending_bytes` unset (`null`), beside the
/// default 16 MiB analysis byte budget, at 16 requests at once: checking the
/// atomic pending-bytes count at admission adds no counted work (spec #2194;
/// #3245).
fn analysis_budget_off() -> Cell {
    let mut settings = scoped(json!({
        "politeness": { "domain": { "delay": 0, "concurrency": 16 } },
    }));
    settings["crawl"]["analysis"] = json!({ "max_pending_bytes": null });
    Cell {
        name: "analysis_budget_off",
        settings,
        frontier: FRONTIER,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The bound of the cell `bounded`, far above the site's requests: it
/// refuses none, so the cell crawls the default cell's site.
const BOUND: u64 = 1_000;

/// The cell with `frontier.learning` off, on the site of
/// [`VARYING_PARAMETER`]: its admissions read and write no evidence
/// ([`LEARNING_OFF_EVIDENCE`], #2169).
const LEARNING_OFF: &str = "learning_off";

/// The rows of learning's evidence the cell [`LEARNING_OFF`] read and
/// wrote, over its pages: 0, as learning off does no evidence work.
const LEARNING_OFF_EVIDENCE: &str = "F2.learning_off_evidence";

/// The counters of learning's evidence, whose sum in [`LEARNING_OFF`] is
/// its evidence work.
const EVIDENCE_ROWS: [Row; 2] = [Row::EvidenceReads, Row::AdmissionEvidence];

/// The cell with no format asked and `frontier.learning` off: the crawl
/// runs neither the clean-up nor the main-content step (ADR 0138), and no
/// reader of its untouched page needs a tree, so each page is read in one
/// streaming pass and parsed none (#1911). It compiles no selector a page,
/// as no page of the default cell does since the engine keeps its
/// compilations (#1912).
fn learning_off() -> Cell {
    Cell {
        name: LEARNING_OFF,
        settings: scoped(json!({ "frontier": { "learning": false } })),
        frontier: WITH_ITEMS,
        removes: &[Row::PageParses, Row::PageReadabilityRuns],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cell [`BESIDE_CELL`]: the handler's, whose Run keeps its Politeness
/// to itself, and whose handler navigates each page beside it.
fn beside() -> Cell {
    Cell {
        name: BESIDE_CELL,
        settings: json!({ "politeness": { "sharing": "run" } }),
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: true,
        limit: false,
    }
}

/// A handler's cell `name` at the default settings: [`HANDLED_CELL`],
/// [`XPATH_CELL`], whose handler reads each page's heading by an `XPath`
/// locator, or [`KEY_VALUE_WRITES_CELL`], whose handler stages and reads
/// Key-value writes per attempt.
fn handled(name: &'static str) -> Cell {
    Cell {
        name,
        settings: json!({}),
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: true,
        limit: false,
    }
}

/// The cell [`PRIVATE_CELL`]: a Run that keeps its Politeness to itself
/// takes its Permits and reads its robots.txt copy in memory, with no
/// SQLite (#2171).
fn kept_to_itself() -> Cell {
    Cell {
        name: PRIVATE_CELL,
        settings: json!({ "politeness": { "sharing": "run" } }),
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cells [`takes_permits_in_file`] names: a Run at `politeness.delegation:
/// false` takes each Permit in a transaction of the Politeness file, as
/// ADR 0053 decided (ADR 0142's Nothing-removed row, #2172), at the default
/// settings and at `concurrency_1`'s.
fn undelegated() -> [Cell; 2] {
    [
        undelegated_at(
            UNDELEGATED_CELL,
            json!({ "politeness": { "delegation": false } }),
        ),
        undelegated_at(
            UNDELEGATED_CONCURRENCY_1,
            json!({ "politeness": { "delegation": false, "domain": concurrency_1_domain() } }),
        ),
    ]
}

/// A cell named `name` whose Run runs at `settings`.
fn undelegated_at(name: &'static str, settings: Value) -> Cell {
    Cell {
        name,
        settings,
        frontier: None,
        removes: &[],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// The cells of the per-page features ADR 0138's inventory switches off,
/// each against the default cell: the Provenance log, whose Run trace then
/// holds no entry; the Records, none of which is then validated, serialized
/// or committed, nor its fields read; and the Block classification, which
/// then reads no document (#1921); and the Block classification with
/// `frontier.learning` off, scenario 1's combination, whose pages no reader
/// needs a tree of and which then hands none to the analysis pool (#2189).
fn switched_off() -> [Cell; 5] {
    [
        Cell {
            name: "provenance_off",
            settings: scoped(json!({ "provenance": { "log": false } })),
            frontier: FRONTIER,
            removes: &[Row::RunTraceRunSpawns, Row::RunTraceRunFileOpens],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        Cell {
            name: RECORDS_OFF_CELL,
            settings: scoped(json!({ "dataset": { "records": false } })),
            frontier: FRONTIER,
            removes: &[Row::RecordValidations, Row::RecordSerializations],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        Cell {
            name: "block_classification_off",
            // The fixture's `fetch` with the switch beside it: a cell's
            // settings replace each of the fixture's top-level keys.
            settings: scoped(json!({
                "fetch": { "tier": "http", "block_classification": false },
            })),
            frontier: FRONTIER,
            removes: &[Row::PageBlockClassifications],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        Cell {
            name: "learning_and_block_classification_off",
            settings: scoped(json!({
                "frontier": { "learning": false },
                "fetch": { "tier": "http", "block_classification": false },
            })),
            frontier: FRONTIER,
            removes: &[
                Row::PageParses,
                Row::PageReadabilityRuns,
                Row::PageBlockClassifications,
                Row::PageAnalysisHandoffs,
            ],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        Cell {
            name: "trap_links_avoid_off",
            settings: scoped(json!({ "crawl": { "trap_links": { "avoid": false } } })),
            frontier: FRONTIER,
            removes: &[],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
    ]
}

/// The cell that keeps no Record, whose crawl's checks of its Records it
/// skips.
const RECORDS_OFF_CELL: &str = "records_off";

/// Whether the cell's Run trace holds a Provenance log.
fn logs_provenance(cell: &Cell) -> bool {
    cell.settings["provenance"]["log"] != json!(false)
}

/// robots.txt off reads and parses no robots.txt (#1919); with the default
/// `politeness.domain.concurrency: 1` (ADR 0086), admission still paces
/// concurrency, while [`OFF_CELL`] clears `concurrency` too so admission
/// consults no Politeness store and takes no Permit (#1920).
fn robots_txt_off() -> Cell {
    Cell {
        name: "robots_txt_off",
        settings: json!({ "site_preferences": { "respect_robots_txt": false } }),
        frontier: None,
        removes: &[Row::RobotsParses, Row::RobotsReads],
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

fn cells() -> Vec<Cell> {
    let mut cells = vec![
        Cell {
            name: "default",
            settings: scoped(json!({})),
            frontier: FRONTIER,
            removes: &[],
            removes_syncs: false,
            handler: false,
            limit: true,
        },
        Cell {
            name: "filter_lists_off",
            settings: scoped(json!({ "filter_lists": {
                "ads": false, "trackers": false, "annoyances": false, "first_party_scripts": false,
            } })),
            frontier: FRONTIER,
            // The crawl asks for no format, so it runs no clean-up with the
            // Filter lists on either (ADR 0138's demand plan).
            removes: &[],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        learning_off(),
        handled(HANDLED_CELL),
        beside(),
        handled(XPATH_CELL),
        handled(KEY_VALUE_WRITES_CELL),
        Cell {
            name: "scope_globs_off",
            settings: json!({}),
            frontier: FRONTIER,
            // The Scope's globs compile once, as the crawl starts (#1896):
            // a page compiles none whichever the Scope.
            removes: &[],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        Cell {
            name: "payload_schema_off",
            settings: scoped(json!({})),
            frontier: UNTYPED,
            // The schema compiles once, as the crawl starts (#1896).
            removes: &[Row::PayloadValidations],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        // A transaction counts one job whatever group it commits in (ADR
        // 0138's note), so a row is read where commits group least and where
        // they group most. The crawl's own jobs differ between the two: one
        // request at a time runs a delivery pass per request. Each is held to
        // the limit, so neither hides the other's work.
        Cell {
            name: "concurrency_1",
            settings: json!({ "politeness": { "domain": concurrency_1_domain() } }),
            frontier: None,
            removes: &[],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        Cell {
            name: "concurrency_16",
            settings: json!({ "politeness": { "domain": { "delay": 0, "concurrency": 16 } } }),
            frontier: None,
            removes: &[],
            removes_syncs: false,
            handler: false,
            limit: false,
        },
        durability("durability_fast", "fast", true),
        // The levels `F2.page_waits` and `F2.batches` are held at beside
        // the default's `batch` (ADR 0142), on the same site as
        // `durability_fast`.
        durability("durability_full", "full", false),
        durability("durability_off", "off", true),
        // ADR 0140's F3 rows at the test budget of 1 MiB, which the
        // fixture's crawl fits in as at the default, and at 0, where it
        // fits in none from the first page (#2169).
        memory_budget("memory_budget_1mib", 1 << 20),
        memory_budget(MEMORY_BUDGET_0, 0),
        continuous_cell(CONTINUOUS_CELL, json!({})),
        continuous_cell(
            CONTINUOUS_SPILLED_CELL,
            json!({ "run_state": { "memory": { "budget": 0 } } }),
        ),
        continuous_cell(
            CONTINUOUS_LIGHT_BROWSER_CELL,
            json!({
                "fetch": { "tier": "light_browser", "light_browser": true },
                "consent": { "handling": "off" },
                "revisit": { "on_unchanged": "skip" },
            }),
        ),
        bounded(),
        round_robin(),
        analysis_budget_off(),
        robots_txt_off(),
        politeness_off(),
        kept_to_itself(),
        two_origins(),
    ];
    cells.extend(undelegated());
    cells.extend(switched_off().into_iter().chain([
        varying_parameter(),
        escalating_403(),
        recording_replay(),
        auto_tier(),
        light_browser(),
        hook_before_request(),
    ]));
    cells
}

fn politeness_off() -> Cell {
    Cell {
        name: OFF_CELL,
        settings: json!({
            "politeness": { "domain": { "delay": 0, "concurrency": null } },
            "site_preferences": { "respect_robots_txt": false },
        }),
        frontier: None,
        removes: OFF_REMOVES,
        removes_syncs: false,
        handler: false,
        limit: false,
    }
}

/// What a cell's runs under Callgrind prepared and built.
#[derive(Clone, Copy)]
struct Prepared {
    /// Beneath the Politeness file's functions, its opening's left out, on
    /// the whole site: `E6.opens`' part.
    politeness: u64,
    /// Beneath the `run_state` writer's, on the whole site less on
    /// [`SHORTER`] of its pages: `F2.prepares`, over [`added_pages`].
    per_added_pages: u64,
    /// The `CountedWork` values built on the whole site less on [`SHORTER`]
    /// of its pages: `F3.counted_work_constructions`, over [`added_pages`].
    constructions: u64,
}

/// Shorter-crawl baseline `(N1, C(N1))` paired with the whole crawl `(N2, C(N2))`
/// to compute affine marginal slopes `(C(N2) - C(N1)) / (N2 - N1)` and fixed
/// intercepts `a = C(N1) - b*N1` (Spec #4141 / #4159).
struct AffineBaseline {
    pages: u64,
    attempts: u64,
    records: u64,
    stages: u64,
    hook_calls: u64,
    selector_compilations: u64,
    transactions: u64,
    syncs: u64,
    validations: u64,
    hook_messages_no_hook: u64,
    hook_calls_count: u64,
    hook_builds: u64,
}

/// What one cell counted.
struct Counted {
    name: &'static str,
    pages: u64,
    /// The pages its whole site serves beyond a `--shorter` run's.
    added_pages: u64,
    hops: u64,
    sitemaps: u64,
    /// The entries its Run trace holds, read from its files.
    entries: u64,
    work: CountedWork,
    /// What [`FROM_FIRST_PAGE`] held when the first page was asked for.
    started: Arc<OnceLock<Vec<u64>>>,
    removes: &'static [Row],
    /// Each outcome's `F3.prepares`, when Valgrind ran.
    prepares: BTreeMap<&'static str, u64>,
    attempts: u64,
    /// Every request the site was sent, each under a Politeness permit.
    requests: u64,
    /// The handler's navigations beside its pages: second copies.
    besides: u64,
    syncs: u64,
    /// The files the counting VFS opened, whose syncs `syncs` holds.
    vfs_files: Vec<PathBuf>,
    /// The syncs the fixture's own setup did through a counting VFS of its
    /// own, on files of `vfs_files`: no row's work.
    setup_syncs: u64,
    removes_syncs: bool,
    /// `F2.prepares`, and the preparations beneath the Politeness file's
    /// functions, when Valgrind ran.
    prepare_calls: Option<Prepared>,
    /// Whether it met the Frontier's outcomes beyond a links batch.
    frontier: bool,
    /// Whether a handler served its pages, following no links.
    handler: bool,
    /// Its Durability level.
    level: &'static str,
    /// Outcomes ending `unchanged` in a Continuous crawl (ADR 0139, ADR 0140).
    unchanged_outcomes: u64,
    /// Outcomes ending `succeeded` (changed / first visit) in a Continuous crawl.
    changed_outcomes: u64,
    /// Engine-startup configuration reads recorded before `crawl.start`.
    engine_configuration_reads: u64,
    /// Shorter-crawl affine baseline point when not running under `strace`.
    baseline: Option<AffineBaseline>,
    /// Name of the planted intercept row when `--plant` targets one.
    planted_intercept: Option<&'static str>,
}

impl Counted {
    /// What this cell counted on `row`.
    fn count(&self, row: Row) -> u64 {
        let before = FROM_FIRST_PAGE
            .iter()
            .position(|counted| *counted == row)
            .map_or(0, |at| self.started.get().map_or(0, |started| started[at]));
        self.work.read(row) - before
    }

    /// Whether its memory budget holds no pending work item.
    fn spills(&self) -> bool {
        self.name == MEMORY_BUDGET_0 || self.name == CONTINUOUS_SPILLED_CELL
    }
}

/// What a crawl of a cell answered and counted, what [`FROM_FIRST_PAGE`]
/// held when its first page was asked for, its run file's syncs and the
/// entries its Run trace holds.
struct Crawl {
    crawled: scenarios::Crawled,
    work: CountedWork,
    started: Arc<OnceLock<Vec<u64>>>,
    syncs: u64,
    vfs_files: Vec<PathBuf>,
    setup_syncs: u64,
    entries: u64,
}

/// The pages a crawl serves: whole, each without its paragraphs (a
/// `--small-cell` run), or none past [`CALLGRIND_PAGE`]'s (a `--callgrind`
/// run), on the whole site or on [`SHORTER`] of its pages (`--shorter`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pages {
    Whole,
    Shorter,
    Small,
    Callgrind,
    CallgrindShorter,
}

/// The crawl of `cell`, on an engine and in a home of its own, with the row
/// `planted` or the bypass `bypassed` planted.
fn crawl(
    cell: &Cell,
    planted: Option<&str>,
    bypassed: Option<&str>,
    pages: Pages,
    handler: Handler,
) -> Crawl {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let vfs = CountingVfs::register();
    let setup = CountingVfs::register();
    let settings: Map<String, Value> = match &cell.settings {
        Value::Object(settings) => settings.clone(),
        other => panic!("a cell's settings are an object, not {other}"),
    };
    let is_planted = planted.is_some() || bypassed.is_some();
    let planted = planted
        .map(|name| plant(name, &work, vfs.name()))
        .or_else(|| bypassed.map(|name| bypass(name, home.path(), &work, vfs.name())));
    let started = Arc::new(OnceLock::new());
    let first_page: Plant = {
        let (work, started) = (work.clone(), Arc::clone(&started));
        Arc::new(move |head: &str| {
            started.get_or_init(|| FROM_FIRST_PAGE.map(|row| work.read(row)).to_vec());
            if let Some(planted) = &planted {
                planted(head);
            }
        })
    };
    let crawled = crawl_with(
        home.path(),
        std::time::UNIX_EPOCH,
        0,
        Options {
            metrics,
            settings,
            plant: Some(first_page),
            fields: if cell.handler {
                Map::new()
            } else {
                number_field()
            },
            handler: cell.handler.then_some(handler),
            navigation: if cell.name == BESIDE_CELL {
                Navigation::Beside
            } else {
                Navigation::Stays
            },
            frontier: cell.frontier,
            small_pages: pages == Pages::Small,
            run_state_vfs: Some(vfs.name().to_owned()),
            largest_page: matches!(pages, Pages::Callgrind | Pages::CallgrindShorter)
                .then_some(CALLGRIND_PAGE),
            linked_pages: matches!(pages, Pages::Shorter | Pages::CallgrindShorter)
                .then_some(SHORTER),
            limit: cell.limit.then_some(LIMIT),
            robots_txt: true,
            setup_vfs: Some(setup.name().to_owned()),
            formats: Map::new(),
            after_start: if BARRIER_CELLS.contains(&cell.name) {
                AfterStart::BarrierCalls
            } else if is_continuous(cell.name) {
                AfterStart::Continuous
            } else {
                AfterStart::Finish
            },
            second_engine: false,
            origins: if cell.name == TWO_ORIGINS_CELL {
                Origins::Two
            } else {
                Origins::One
            },
            escalation: if cell.name == ESCALATING_403_CELL {
                Escalation::FirstPage403
            } else {
                Escalation::None
            },
            recording: if cell.name == RECORDING_REPLAY_CELL {
                Recording::Replay
            } else {
                Recording::Live
            },
            tier_mode: if cell.name == AUTO_TIER_CELL {
                TierMode::Auto
            } else if cell.name == CONTINUOUS_LIGHT_BROWSER_CELL {
                TierMode::ScriptedLightBrowser
            } else {
                TierMode::ForcedHttp
            },
            hook_mode: if cell.name == HOOK_BEFORE_REQUEST_CELL {
                HookMode::BeforeRequest
            } else {
                HookMode::None
            },
        },
    );
    assert_cell_postconditions(cell, home.path(), &crawled, &work, &started, is_planted);
    Crawl {
        crawled,
        work,
        started,
        syncs: vfs.syncs(),
        // The setup's own files too, such as the ledger's journal before
        // the engine opens it in WAL: `setup_syncs` counts their syncs.
        vfs_files: vfs.files().into_iter().chain(setup.files()).collect(),
        setup_syncs: setup.syncs(),
        entries: entries(home.path()),
    }
}

fn assert_cell_postconditions(
    cell: &Cell,
    home: &Path,
    crawled: &scenarios::Crawled,
    work: &CountedWork,
    started: &OnceLock<Vec<u64>>,
    is_planted: bool,
) {
    if cell.name == AUTO_TIER_CELL {
        let (sampled, compared, forced) = tier_choices_chosen(home);
        assert!(
            sampled > 0 && compared > 0 && forced == 0,
            "auto_tier must let the engine choose tiers (sampled={sampled}, compared={compared}, forced={forced})"
        );
    }
    if cell.name == CONTINUOUS_LIGHT_BROWSER_CELL {
        let single_pass = u64::try_from(crawled.records.len()).expect("invariant: a dozen pages");
        assert!(
            single_pass > 0,
            "continuous_light_browser must extract pass-1 pages"
        );
        assert_eq!(
            crawled.attempts,
            single_pass * 2,
            "continuous_light_browser must complete both passes (initial + revisit)"
        );
        assert_eq!(
            crawled.unchanged_outcomes, single_pass,
            "continuous_light_browser pass 2 must skip every unchanged revisit"
        );
        assert_eq!(
            crawled.handled, 0,
            "continuous_light_browser pass-2 unchanged skips must run zero handler calls"
        );
        assert!(
            work.read(Row::PageParses) >= crawled.attempts,
            "continuous_light_browser must compute real browser_signature parses on every visit"
        );
        let revisits = committed_revisits(home);
        assert_eq!(
            revisits.len(),
            crawled.records.len(),
            "continuous_light_browser must persist one revisit row per crawled page"
        );
        assert!(
            revisits.iter().all(|row| {
                row.last_tier.as_deref() == Some("light_browser")
                    && row.visits == 2
                    && row.changes == 1
                    && row.has_signature
            }),
            "continuous_light_browser must persist light_browser revisits with unchanged pass 2: {revisits:?}"
        );
    }
    if cell.name == KEY_VALUE_WRITES_CELL {
        let committed = committed_key_values(home);
        let expected = usize::try_from(crawled.handled).expect("invariant: a dozen pages");
        assert_eq!(
            committed, expected,
            "key_value_writes must commit every attempt's staged Key-value write"
        );
    }
    if !is_planted {
        let builds_at_start = FROM_FIRST_PAGE
            .iter()
            .position(|row| *row == Row::HookBuilds)
            .and_then(|at| started.get().map(|values| values[at]));
        assert_eq!(
            builds_at_start,
            Some(1),
            "cell {} must build its Hook chains once at Run start",
            cell.name
        );
        assert_eq!(
            work.read(Row::HookMessagesNoHook),
            0,
            "cell {} must send zero Hook messages for stages without a Hook",
            cell.name
        );
        let expected_calls = if cell.name == HOOK_BEFORE_REQUEST_CELL {
            u64::try_from(crawled.records.len()).expect("invariant: a dozen pages")
        } else {
            0
        };
        assert_eq!(
            work.read(Row::HookCalls),
            expected_calls,
            "cell {} HookCalls must match its declared Hooks",
            cell.name
        );
    }
}

/// The pages a crawl of `cell` on a site linking `linked` of [`PAGES`]
/// serves: the index and its pages, and with the Frontier's outcomes the
/// redirect's target, the sitemap's entry, the seed with a Payload and
/// its items, on each copy of the site it crawls.
fn pages_of(cell: &Cell, linked: usize) -> usize {
    sites(cell.name)
        * passes(cell.name)
        * (linked
            + cell
                .frontier
                .map_or(1, |frontier| 4 + frontier.items_on(linked)))
}

/// The pages the whole site of `cell` serves beyond a `--shorter` run's:
/// the unit `F2.prepares` divides by.
fn added_pages(cell: &Cell) -> usize {
    pages_of(cell, PAGES.len()) - pages_of(cell, SHORTER)
}

/// Asserts that a code-free crawl extracted each of its `pages` once, its
/// field's last rung supplying Page 3's number, and that it built that
/// field's forms and compiled its rungs as it started, before its first
/// page: the compilations' unless `planted` plants one a page.
fn extracted_once(
    crawled: &scenarios::Crawled,
    pages: usize,
    started: &OnceLock<Vec<u64>>,
    work: &CountedWork,
    planted: Option<&str>,
) {
    assert_eq!(
        crawled.records.len(),
        pages,
        "the crawl extracts each page once"
    );
    assert!(
        crawled
            .records
            .iter()
            .any(|record| record["title"] == "Page 3" && record["number"] == 3),
        "the field's last rung supplied no number to its Value transform: {:?}",
        crawled.records
    );
    let forms = FROM_FIRST_PAGE
        .iter()
        .position(|row| *row == Row::PageLocaleFormBuilds);
    let built = forms.and_then(|at| started.get().map(|started| started[at]));
    assert_eq!(
        built,
        Some(1),
        "the crawl builds its field's forms once, as it starts"
    );
    // The register holds `F1.selector_compilations` to its worst cell's
    // figure, a handler's own `h1` (Exception X1): a code-free cell is held
    // to 0 here, so a rung compiled on a page fails even where one
    // compilation stays under that figure.
    if planted != Some(Row::PageSelectorCompilations.name()) {
        let compilations = FROM_FIRST_PAGE
            .iter()
            .position(|row| *row == Row::PageSelectorCompilations)
            .and_then(|at| started.get().map(|started| started[at]));
        assert_eq!(
            compilations,
            Some(work.read(Row::PageSelectorCompilations)),
            "a code-free crawl compiles its field's rungs as it starts, none on a page"
        );
    }
}

/// Asserts that the handler of `cell`'s crawl handled each of its `pages`
/// once, and navigated beside each once in [`BESIDE_CELL`] alone.
fn handled_once(cell: &Cell, crawled: &scenarios::Crawled, pages: usize) {
    assert_eq!(
        crawled.handled,
        u64::try_from(pages).expect("invariant: a dozen pages"),
        "the handler handles each page once"
    );
    let besides = if cell.name == BESIDE_CELL {
        crawled.handled
    } else {
        0
    };
    assert_eq!(
        crawled.besides, besides,
        "the handler navigates beside each page once in its cell alone"
    );
}

fn expected_body_bytes(cell: &Cell) -> u64 {
    let total = u64::try_from(sites(cell.name) * passes(cell.name))
        .expect("invariant: four passes at most")
        * body_bytes();
    if cell.name == ESCALATING_403_CELL {
        total - page_zero_bytes()
    } else {
        total
    }
}

/// Verifies that B1's `recording_replay` cell answered every page from the
/// WARC index with zero live requests, zero file opens and zero Politeness
/// work (ADR 0105, ADR 0140 `F1.file_opens`, #1024).
fn assert_recording_replay(
    crawled: &scenarios::Crawled,
    work: &CountedWork,
    planted: Option<&str>,
) {
    assert_eq!(
        crawled.body_bytes, 0,
        "the replaying cell must not read bodies from the live site"
    );
    assert_eq!(
        crawled.requests, 0,
        "the replaying cell must send zero requests to the live site"
    );
    if planted.is_none() {
        assert_eq!(
            work.read(Row::PageFileOpens),
            0,
            "replaying a recording must open zero files per page (`F1.file_opens`)"
        );
        for row in [
            Row::PolitenessTransactions,
            Row::PolitenessOpens,
            Row::PolitenessDelegations,
            Row::PolitenessRunTransactions,
            Row::PolitenessOriginTransactions,
        ] {
            assert_eq!(
                work.read(row),
                0,
                "replaying a recording must do zero {} work",
                row.name()
            );
        }
    }
}

/// Runs `cell`, and each outcome's prepares when `planted` asks for no other row
/// and nothing traces it.
fn run(cell: &Cell, planted: Option<&str>, watched: Watched) -> Counted {
    let (counted, bypassed) = match watched {
        Watched::Counted => (true, None),
        Watched::Fast => (false, None),
        Watched::Traced { bypass } => (false, bypass),
    };
    let (prepare_calls, mut ran) = prepare_calls(cell.name, planted, counted, || {
        let Crawl {
            crawled,
            work,
            started,
            syncs,
            vfs_files,
            setup_syncs,
            entries,
        } = crawl(cell, planted, bypassed, Pages::Whole, handler_of(cell));
        assert!(
            entries > 0 || !logs_provenance(cell),
            "the crawl wrote no Run-trace entry"
        );
        assert!(
            !cell.limit
                || (work.read(Row::ChargeStatements) > 0 && work.read(Row::ChargeOpens) > 0),
            "the crawl charged nothing against its Limit"
        );
        if cell.name == RECORDING_REPLAY_CELL {
            assert_recording_replay(&crawled, &work, planted);
        } else if cell.name == CONTINUOUS_LIGHT_BROWSER_CELL {
            assert_eq!(
                crawled.body_bytes, 0,
                "continuous_light_browser serves its pages through scripted BrowserPages, not the HTTP site"
            );
        } else {
            assert_eq!(
                crawled.body_bytes,
                expected_body_bytes(cell),
                "the site sends each body once per pass from each of its origins (cell={})",
                cell.name
            );
        }
        let pages = pages_of(cell, PAGES.len());
        assert!(
            cell.name != CONTINUOUS_SPILLED_CELL || work.read(Row::RevisitsDueWindowReads) > 0,
            "the spilled Continuous cell read no due window from `revisits`"
        );
        assert!(
            cell.name != VARYING_PARAMETER
                || (work.read(Row::EvidenceReads) > 0 && work.read(Row::AdmissionEvidence) > 0),
            "the crawl's learning read or its admissions kept no evidence"
        );
        if cell.name == RECORDS_OFF_CELL {
            assert!(crawled.records.is_empty(), "the crawl kept a Record");
        } else if cell.handler {
            handled_once(cell, &crawled, pages);
        } else {
            // `escalating_403` answers `/page-0` with a bare 403, which the
            // status rules end `response_not_ok` without extracting a Record.
            let expected_records =
                pages / passes(cell.name) - usize::from(cell.name == ESCALATING_403_CELL);
            extracted_once(&crawled, expected_records, &started, &work, planted);
        }
        let baseline = (!matches!(watched, Watched::Traced { .. })).then(|| baseline_of(cell));
        let planted_intercept = planted_intercept_row(planted);
        Counted {
            name: cell.name,
            pages: u64::try_from(pages).expect("invariant: a dozen pages"),
            added_pages: u64::try_from(added_pages(cell)).expect("invariant: a dozen pages"),
            hops: crawled.hops,
            sitemaps: crawled.sitemaps,
            entries,
            work,
            started,
            removes: cell.removes,
            prepares: if counted {
                prepares(cell.name, cell.frontier.is_some(), cell.handler, planted)
            } else {
                BTreeMap::new()
            },
            attempts: crawled.attempts,
            requests: crawled.requests,
            besides: crawled.besides,
            syncs,
            vfs_files,
            setup_syncs,
            removes_syncs: cell.removes_syncs,
            prepare_calls: None,
            frontier: cell.frontier.is_some(),
            handler: cell.handler,
            level: level(cell),
            unchanged_outcomes: crawled.unchanged_outcomes,
            changed_outcomes: crawled.changed_outcomes,
            engine_configuration_reads: crawled.engine_configuration_reads,
            baseline,
            planted_intercept,
        }
    });
    ran.prepare_calls = prepare_calls;
    ran
}

/// Runs `cell` under Callgrind for `F2.prepares`, `E6.opens` and
/// `F3.counted_work_constructions` beside `beside`, which runs on this
/// thread, when this run reads their rows and is `counted`: a plant of
/// another row has no use for their figures and would wait for them, and
/// `strace` would trace that run too. The run is scoped to this call, so its
/// Valgrind child never outlives a panic of `beside`.
#[expect(
    clippy::disallowed_methods,
    reason = "the ADR 0140 counts harness runs Callgrind beside the crawl on a scoped thread, which nothing else waits on"
)]
fn prepare_calls<T>(
    cell: &str,
    planted: Option<&str>,
    counted: bool,
    beside: impl FnOnce() -> T,
) -> (Option<Prepared>, T) {
    std::thread::scope(|scope| {
        let calls = scope.spawn(|| {
            if !counted
                || planted.is_some_and(|row| {
                    ![RUN_STATE_PREPARES, POLITENESS_OPENS, CONSTRUCTIONS].contains(&row)
                })
            {
                return None;
            }
            let executable = std::env::current_exe().expect("invariant: this process has a path");
            let owners: [(&str, &[&str]); 2] = [(POLITENESS, &OPENING), (RUN_STATE, &[])];
            let run = |shorter: bool| {
                let mut arguments = vec!["--callgrind", cell];
                if shorter {
                    arguments.push("--shorter");
                }
                if let Some(row) = planted {
                    arguments.extend(["--plant", row]);
                }
                callgrind::calls_beneath_each(
                    PREPARE,
                    CALLERS,
                    &owners,
                    &[CONSTRUCTION],
                    &executable,
                    &arguments,
                )
            };
            let (whole, shorter) = std::thread::scope(|scope| {
                let shorter = scope.spawn(|| run(true));
                let whole = run(false);
                (
                    whole,
                    shorter
                        .join()
                        .expect("invariant: the shorter run under Callgrind ended"),
                )
            });
            match whole.and_then(|whole| shorter.map(|shorter| (whole, shorter))) {
                Ok((whole, shorter)) => {
                    // A constructor renamed or inlined would otherwise
                    // count no construction, and pass.
                    assert!(
                        whole.others[0] > 0,
                        "Callgrind saw no `CountedWork` built, not even the engine's: {CONSTRUCTION} no longer names its constructor"
                    );
                    Some(Prepared {
                        politeness: whole.beneath[0].beneath,
                        per_added_pages: whole.beneath[1]
                            .beneath
                            .checked_sub(shorter.beneath[1].beneath)
                            .expect(
                                "invariant: the whole site prepares at least what half of it does",
                            ),
                        constructions: whole.others[0].checked_sub(shorter.others[0]).expect(
                            "invariant: the whole site builds at least what half of it does",
                        ),
                    })
                }
                Err(error) => {
                    eprintln!(
                        "{RUN_STATE_PREPARES}, {POLITENESS_OPENS} and {CONSTRUCTIONS} are not read: {error}"
                    );
                    None
                }
            }
        });
        let beside = beside();
        let calls = calls
            .join()
            .expect("invariant: the run under Callgrind ended");
        (calls, beside)
    })
}

/// Each outcome's `F3.prepares` in the cell `cell`, side by side, the planted
/// one's alone when a row is planted, and none when another row is. A cell
/// with no `frontier` meets no hop and no sitemap: theirs are 0, once
/// Valgrind ran. A handler's cell follows no links, so it admits no links
/// batch either, and every outcome's is 0.
#[expect(
    clippy::disallowed_methods,
    reason = "the ADR 0140 counts harness runs each outcome under Callgrind on a scoped thread, none waiting on another"
)]
fn prepares(
    cell: &'static str,
    frontier: bool,
    handler: bool,
    planted: Option<&str>,
) -> BTreeMap<&'static str, u64> {
    if handler {
        return PREPARES.iter().map(|(row, _)| (*row, 0)).collect();
    }
    let mut prepares: BTreeMap<&'static str, u64> = std::thread::scope(|scope| {
        let runs: Vec<_> = PREPARES
            .iter()
            .filter(|(row, _)| planted.is_none_or(|planted| planted == *row))
            .filter(|(row, _)| frontier || *row == PREPARES[0].0)
            .map(|(row, function)| {
                scope.spawn(move || {
                    under_callgrind(cell, function, planted).map(|count| (*row, count))
                })
            })
            .collect();
        runs.into_iter()
            .filter_map(|run| run.join().expect("invariant: a run under Callgrind ended"))
            .collect()
    });
    if !frontier && !prepares.is_empty() {
        for (row, _) in &PREPARES[1..] {
            prepares.insert(row, 0);
        }
    }
    prepares
}

/// The prepares inside `function` in the cell `cell`, with `planted`'s plant,
/// under Callgrind. `None` when Valgrind cannot run here.
///
/// Callgrind's call counts ignore its collection state, so `--toggle-collect`
/// scopes nothing: each call of `function` zeroes the counters on entry and
/// dumps them on exit, and each numbered dump holds that one call's prepares.
/// Its last, unnumbered dump holds what ran after and counts for nothing.
fn under_callgrind(cell: &str, function: &str, planted: Option<&str>) -> Option<u64> {
    let folder = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let out = folder.path().join("out");
    let mut command = Command::new("valgrind");
    command
        .arg("--tool=callgrind")
        .arg(format!("--callgrind-out-file={}", out.display()))
        .args(["--compress-strings=no", "--compress-pos=no"])
        .arg("--log-file=/dev/null");
    let window = |command: &mut Command, function: &str| {
        command
            .arg(format!("--zero-before={function}"))
            .arg(format!("--dump-after={function}"));
    };
    window(&mut command, function);
    if planted.is_some() {
        window(&mut command, PLANTED_PREPARE);
    }
    command
        .arg(std::env::current_exe().expect("invariant: this executable has a path"))
        .args(["--small-cell", cell]);
    if let Some(planted) = planted {
        command.args(["--plant", planted]);
    }
    let Ok(status) =
        callgrind::bounded(|| command.stdout(Stdio::null()).stderr(Stdio::null()).status())
    else {
        return None;
    };
    assert!(status.success(), "Callgrind's run of {function} failed");
    let dumps: Vec<String> = std::fs::read_dir(folder.path())
        .expect("invariant: Callgrind's folder is there")
        .map(|entry| entry.expect("invariant: the folder reads").path())
        .filter(|path| path.extension().is_some())
        .map(|path| std::fs::read_to_string(path).expect("invariant: Callgrind wrote its dump"))
        .collect();
    // A function renamed would otherwise count no prepare, and pass.
    assert!(
        !dumps.is_empty(),
        "Callgrind never entered {function}: the function that does this outcome's admission has moved"
    );
    Some(dumps.iter().map(|dump| calls_to_prepare(dump)).sum())
}

/// The calls of [`PREPARE`] the Callgrind dump `dump` records.
fn calls_to_prepare(dump: &str) -> u64 {
    let mut lines = dump.lines();
    let mut calls = 0;
    while let Some(line) = lines.next() {
        if line.strip_prefix("cfn=") == Some(PREPARE) {
            calls += lines
                .next()
                .and_then(|line| line.strip_prefix("calls="))
                .and_then(|line| line.split(' ').next())
                .and_then(|count| count.parse::<u64>().ok())
                .expect("invariant: `calls=` follows a `cfn=`");
        }
    }
    calls
}

/// What `arguments` ask for: the pages a crawl serves, the one cell a child
/// run crawls, the row planted and how the cells are watched.
fn asked<'a>(arguments: &[&'a str]) -> (Pages, Option<&'a str>, Option<&'a str>, Watched<'a>) {
    match arguments {
        [] => (Pages::Whole, None, None, Watched::Counted),
        ["--fast"] => (Pages::Whole, None, None, Watched::Fast),
        ["--fast", "--plant", row] | ["--plant", row, "--fast"] => {
            (Pages::Whole, None, Some(*row), Watched::Fast)
        }
        ["--plant", row] => (Pages::Whole, None, Some(*row), Watched::Counted),
        ["--strace"] => (Pages::Whole, None, None, Watched::Traced { bypass: None }),
        ["--strace", "--bypass", bypass] => (
            Pages::Whole,
            None,
            None,
            Watched::Traced {
                bypass: Some(*bypass),
            },
        ),
        ["--small-cell", cell] => (Pages::Small, Some(*cell), None, Watched::Counted),
        ["--small-cell", cell, "--plant", row] => {
            (Pages::Small, Some(*cell), Some(*row), Watched::Counted)
        }
        ["--callgrind", cell] => (Pages::Callgrind, Some(*cell), None, Watched::Counted),
        ["--callgrind", cell, "--plant", row] => {
            (Pages::Callgrind, Some(*cell), Some(*row), Watched::Counted)
        }
        ["--callgrind", cell, "--shorter"] => {
            (Pages::CallgrindShorter, Some(*cell), None, Watched::Counted)
        }
        ["--callgrind", cell, "--shorter", "--plant", row] => (
            Pages::CallgrindShorter,
            Some(*cell),
            Some(*row),
            Watched::Counted,
        ),
        other => panic!(
            "usage: counts [--small-cell <cell> | --callgrind <cell> [--shorter]] [--plant <row>] | --strace [--bypass <work>], not {other:?}"
        ),
    }
}

/// Prints `E1.handled_page_wire_share` (#2407), with `planted`'s plant: the
/// handled cell's crawl, its pages served by the reference handler, runs
/// under Callgrind on the whole site and as `--shorter`, each twice side by
/// side, once counting beneath [`WIRE`] and once beneath [`WHOLE_RUN`]. The
/// row is what the whole site adds beneath the first over a hundredth of
/// what it adds beneath the second, so what the crawl does once, its start
/// and its end, counts for no page. Without Valgrind the row goes
/// unprinted, which `xtask counts` fails as a row not counted.
#[expect(
    clippy::disallowed_methods,
    reason = "the ADR 0140 counts harness runs each run under Callgrind on a scoped thread, none waiting on another"
)]
fn wire_share(planted: Option<&str>) {
    let program = std::env::current_exe().expect("invariant: this executable has a path");
    let beneath = |functions: &[&str], shorter: bool| {
        let mut arguments = vec!["--wire-share"];
        if shorter {
            arguments.push("--shorter");
        }
        if let Some(planted) = planted {
            arguments.extend(["--plant", planted]);
        }
        match callgrind::instructions_beneath(functions, None, &program, &arguments) {
            Ok(Some(instructions)) => Some(instructions),
            // A function renamed or inlined would otherwise read as free.
            Ok(None) => panic!(
                "Callgrind never entered one of {functions:?}: the work {WIRE_SHARE} counts has moved"
            ),
            Err(error) => {
                eprintln!("{WIRE_SHARE} is not read: {error}");
                None
            }
        }
    };
    let [wire, shorter_wire, page, shorter_page] = std::thread::scope(|scope| {
        [
            (&WIRE[..], false),
            (&WIRE[..], true),
            (&[WHOLE_RUN][..], false),
            (&[WHOLE_RUN][..], true),
        ]
        .map(|(functions, shorter)| scope.spawn(move || beneath(functions, shorter)))
        .map(|run| {
            run.join()
                .expect("invariant: the run under Callgrind passed")
        })
    });
    let (units, counts) = match (wire, shorter_wire, page, shorter_page) {
        (Some(wire), Some(shorter_wire), Some(page), Some(shorter_page)) => (
            json!({ HANDLED_PAGE_HUNDREDTHS: page.saturating_sub(shorter_page) / 100 }),
            json!({ WIRE_SHARE: wire.saturating_sub(shorter_wire) }),
        ),
        _ => (json!({}), json!({})),
    };
    println!(
        "{}",
        json!({ "cell": HANDLED_CELL, "units": units, "counts": counts })
    );
}

/// What [`SHARED_CELL`] counted: its two Runs' attempts and their
/// transactions on the Politeness file.
struct Shared {
    attempts: u64,
    transactions: u64,
}

/// The crawl of [`SHARED_CELL`], with the row `planted` planted: two
/// engines on one home crawl the fixture's site, each its own Run, and
/// each extracts each page once.
fn two_engines(planted: Option<&str>) -> Shared {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let vfs = CountingVfs::register();
    let crawled = crawl_with(
        home.path(),
        std::time::UNIX_EPOCH,
        0,
        Options {
            metrics,
            plant: planted.map(|name| plant(name, &work, vfs.name())),
            fields: number_field(),
            run_state_vfs: Some(vfs.name().to_owned()),
            robots_txt: true,
            second_engine: true,
            ..Options::default()
        },
    );
    assert_eq!(
        crawled.body_bytes,
        2 * body_bytes(),
        "each engine is sent each body once"
    );
    assert_eq!(
        crawled.records.len(),
        2 * (PAGES.len() + 1),
        "each engine extracts each page once"
    );
    Shared {
        attempts: crawled.attempts,
        transactions: FILE_TRANSACTIONS.iter().map(|row| work.read(*row)).sum(),
    }
}

/// Every count and unit of `printed`, the default cell's line, at 0 but
/// [`SHARED_TRANSACTIONS`] and its unit, which [`SHARED_CELL`] alone
/// counts: no other row divides by its two Runs.
fn shared_line(printed: &Value, shared: &Shared) -> Value {
    let zeroed = |field: &str| -> Map<String, Value> {
        printed[field]
            .as_object()
            .expect("invariant: a cell prints its counts and units")
            .keys()
            .map(|key| (key.clone(), json!(0)))
            .collect()
    };
    let (mut units, mut counts) = (zeroed("units"), zeroed("counts"));
    units.insert("shared_attempts".to_owned(), json!(shared.attempts));
    counts.insert(SHARED_TRANSACTIONS.to_owned(), json!(shared.transactions));
    json!({
        "cell": SHARED_CELL,
        "units": units,
        "counts": counts,
        "vfs_files": [],
        "setup_syncs": 0,
    })
}

/// The shorter site's crawl of `cell`, `ran`, served [`added_pages`] pages
/// fewer than the whole site's, as its Records or its handler count them; a
/// cell that keeps no Record has none to count.
fn assert_shorter(cell: &Cell, ran: &Crawl) {
    let shorter_pages = pages_of(cell, SHORTER);
    let served = if cell.handler {
        usize::try_from(ran.crawled.handled).unwrap_or(usize::MAX)
    } else if cell.name == RECORDS_OFF_CELL {
        return;
    } else {
        ran.crawled.records.len()
    };
    let expected = if cell.handler {
        shorter_pages
    } else {
        shorter_pages / passes(cell.name) - usize::from(cell.name == ESCALATING_403_CELL)
    };
    assert_eq!(
        served,
        expected,
        "the shorter site serves {} pages fewer",
        added_pages(cell)
    );
    if is_continuous(cell.name) {
        assert_eq!(
            ran.crawled.attempts,
            u64::try_from(shorter_pages).expect("invariant: a dozen pages"),
            "the shorter Continuous site completes both passes"
        );
    }
}

/// One run [`wire_share`] reads under Callgrind, as `rest` asks: the handled
/// cell's crawl, each page served by the reference handler, on the whole site
/// or on [`SHORTER`] of its pages.
fn wire_share_crawl(rest: &[&str]) {
    let (pages, planted) = match rest {
        [] => (Pages::Callgrind, None),
        ["--shorter"] => (Pages::CallgrindShorter, None),
        ["--plant", row] => (Pages::Callgrind, Some(*row)),
        ["--shorter", "--plant", row] => (Pages::CallgrindShorter, Some(*row)),
        other => {
            panic!("usage: counts --wire-share [--shorter] [--plant <row>], not {other:?}")
        }
    };
    let cell = cells()
        .into_iter()
        .find(|cell| cell.name == HANDLED_CELL)
        .expect("invariant: B1 has a handled cell");
    let ran = crawl(&cell, planted, None, pages, Handler::Reference);
    if pages == Pages::CallgrindShorter {
        assert_shorter(&cell, &ran);
    } else {
        assert_eq!(
            usize::try_from(ran.crawled.handled).unwrap_or(usize::MAX),
            pages_of(&cell, PAGES.len()),
            "the reference handler answers every page"
        );
    }
}

/// Asserts that `cell` counts fewer of each row it removes, and fewer syncs
/// when it removes them, than the `default` cell.
fn assert_removes(cell: &Counted, default: &Counted) {
    for row in cell.removes {
        assert!(
            cell.count(*row) < default.count(*row),
            "the cell {} leaves {} as it is ({} vs {})",
            cell.name,
            row.name(),
            cell.count(*row),
            default.count(*row)
        );
    }
    assert!(
        !cell.removes_syncs || cell.syncs < default.syncs,
        "the cell {} leaves {SYNCS} as it is",
        cell.name
    );
}

/// Runs every cell, each with `planted`'s plant and watched as `watched`
/// asks, and [`SHARED_CELL`] beside them unless `strace` watches.
#[expect(
    clippy::disallowed_methods,
    reason = "the ADR 0140 counts harness runs each cell on a scoped thread, none waiting on another"
)]
fn run_cells(planted: Option<&str>, watched: Watched) -> (Vec<Counted>, Option<Shared>) {
    let bypassed = matches!(watched, Watched::Traced { bypass: Some(_) });
    // Side by side, each on its own paused runtime: no cell waits on another,
    // so a family's rows stay within their minute. A plant runs in every
    // cell: a row's Today is its worst cell's, often not the default's
    // (`concurrency_1` for F2 and E6, the run-state cells for `F3.prepares`),
    // which a unit more per page in the default cell alone stays under, and
    // `E6.off_work` is held in its off cell alone. A bypass needs the default
    // cell alone, the one `strace` watches, and the two engines are left out
    // under `strace`, which reads the whole process against the cells' Run
    // traces.
    let traced = matches!(watched, Watched::Traced { .. });
    let selected: Vec<Cell> = cells()
        .into_iter()
        .filter(|cell| !bypassed || cell.name == "default")
        .collect();
    // Bound concurrent cell threads so 35+ cells + `two_engines` (each opening
    // a Tokio runtime, SQLite run state, RunIndex, Politeness DB, and resolver
    // configuration) never exceed the default `ulimit -n = 1024` FD limit
    // (`EMFILE`).
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(8)
        .min(selected.len().max(1));
    let mut buckets: Vec<Vec<(usize, Cell)>> = (0..workers).map(|_| Vec::new()).collect();
    for (idx, cell) in selected.into_iter().enumerate() {
        buckets[idx % workers].push((idx, cell));
    }
    let mut indexed: Vec<(usize, Counted)> = std::thread::scope(|scope| {
        let handles: Vec<_> = buckets
            .into_iter()
            .map(|bucket| {
                scope.spawn(move || {
                    bucket
                        .into_iter()
                        .map(|(idx, cell)| (idx, run(&cell, planted, watched)))
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().expect("invariant: a cell's checks passed"))
            .collect()
    });
    indexed.sort_by_key(|(idx, _)| *idx);
    let counted = indexed.into_iter().map(|(_, counted)| counted).collect();
    let shared = (!traced).then(|| two_engines(planted));
    (counted, shared)
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    if f6_sink::try_handle_cli(&arguments) {
        return;
    }
    if let ["--valgrind", rest @ ..] = arguments.as_slice() {
        let planted = match rest {
            [] => None,
            ["--plant", row] => Some(*row),
            other => panic!("usage: counts --valgrind [--plant <row>], not {other:?}"),
        };
        wire_share(planted);
        return;
    }
    if let ["--wire-share", rest @ ..] = arguments.as_slice() {
        wire_share_crawl(rest);
        return;
    }
    let (pages, cell, planted, watched) = asked(&arguments);
    if let Some(name) = cell {
        let cell = cells()
            .into_iter()
            .find(|cell| cell.name == name)
            .expect("invariant: its parent named a cell");
        let ran = crawl(&cell, planted, None, pages, handler_of(&cell));
        if pages == Pages::CallgrindShorter {
            assert_shorter(&cell, &ran);
        }
        return;
    }
    let crawl_planted = planted.filter(|row| !f6_sink::is_row(row));
    let (counted, shared) = run_cells(crawl_planted, watched);
    let f6_measured = if matches!(watched, Watched::Traced { .. }) {
        None
    } else if planted.is_none() {
        Some(f6_sink::verify_all_with_negative_self_checks())
    } else {
        Some(f6_sink::measure(planted))
    };
    let default = &counted[0];
    for cell in &counted {
        assert_removes(cell, default);
        let printed = cell_json(cell);
        println!("{printed}");
        if cell.name == default.name {
            if let Some(shared) = shared.as_ref() {
                println!("{}", shared_line(&printed, shared));
            }
            if let Some(f6) = f6_measured.as_ref() {
                println!("{}", f6_sink::cell_line(&printed, f6));
            }
        }
    }
}

fn cell_json(cell: &Counted) -> Value {
    let counts = counts_of(cell);
    let off = cell.name == OFF_CELL;
    let undelegated = takes_permits_in_file(cell.name);
    let batched = matches!(cell.level, DURABILITY_BATCH | DURABILITY_OFF);
    let full = cell.level == DURABILITY_FULL;
    let leases = cell.attempts + cell.sitemaps;
    let (stages, hook_calls) = hook_units(cell.name, cell.pages);
    let units = json!({
        // A handler's navigation beside its page is a page too: the
        // document tier fetched and analysed it, though it keeps no
        // Record.
        "pages": cell.pages + cell.besides,
        "added_pages": cell.added_pages,
        "records": if cell.name == RECORDS_OFF_CELL { 0 } else { cell.pages },
        "stages": stages,
        "hook_calls": hook_calls,
        "links_batches": if cell.handler { 0 } else { cell.pages },
        "hops": cell.hops,
        // Each of the site's redirects leads straight to a page: a
        // chain of one hop.
        "chains": cell.hops,
        "sitemaps": cell.sitemaps,
        "payloads": u64::from(cell.frontier),
        "attempts": cell.attempts,
        "attempts_ended": cell.attempts + cell.sitemaps,
        "second_copies": cell.besides,
        "runs": RUNS,
        "engines": RUNS,
        "effects": EFFECTS,
        "entries": cell.entries,
        "permits": cell.requests,
        "requests": cell.requests,
        "origins": origins(cell.name),
        "off_attempts": if off { cell.attempts } else { 0 },
        "private_attempts": if private(cell.name) { cell.attempts } else { 0 },
        "undelegated_attempts": if undelegated { cell.attempts } else { 0 },
        "shared_attempts": 0,
        "delegations": cell.count(Row::PolitenessDelegations),
        "learning_off_pages": if cell.name == LEARNING_OFF { cell.pages } else { 0 },
        "batched_pages": if batched { cell.pages } else { 0 },
        "batched_leases": if batched && !cell.spills() { leases } else { 0 },
        "spilled_leases": if batched && cell.spills() { leases } else { 0 },
        "held_links_batches": if batched && !cell.spills() && !cell.handler {
            cell.pages
        } else {
            0
        },
        "revisits": if is_continuous(cell.name) { cell.pages / 2 } else { 0 },
        "unchanged_outcomes": if is_continuous(cell.name) { cell.unchanged_outcomes } else { 0 },
        "changed_outcomes": if is_continuous(cell.name) { cell.changed_outcomes } else { 0 },
        "full_pages": if full { cell.pages } else { 0 },
        "batches": 0,
    });
    let (baseline_units, baseline_counts) = baseline_json(cell.baseline.as_ref());
    json!({
        "cell": cell.name,
        "units": units,
        "counts": counts,
        "baseline_units": baseline_units,
        "baseline_counts": baseline_counts,
        "vfs_files": cell.vfs_files,
        "setup_syncs": cell.setup_syncs,
    })
}

/// Measures a shorter-crawl baseline `(N1, C(N1))` for `cell`.
fn baseline_of(cell: &Cell) -> AffineBaseline {
    let shorter = crawl(cell, None, None, Pages::Shorter, handler_of(cell));
    let shorter_before = FROM_FIRST_PAGE
        .iter()
        .position(|row| *row == Row::PageSelectorCompilations)
        .map_or(0, |at| {
            shorter.started.get().map_or(0, |started| started[at])
        });
    let shorter_pages = u64::try_from(pages_of(cell, SHORTER)).expect("invariant: a dozen pages");
    let (shorter_stages, shorter_hook_calls) = hook_units(cell.name, shorter_pages);
    let shorter_hook_builds_before = FROM_FIRST_PAGE
        .iter()
        .position(|row| *row == Row::HookBuilds)
        .map_or(0, |at| {
            shorter.started.get().map_or(0, |started| started[at])
        });
    AffineBaseline {
        pages: shorter_pages + shorter.crawled.besides,
        attempts: shorter.crawled.attempts,
        records: if cell.name == RECORDS_OFF_CELL {
            0
        } else {
            shorter_pages
        },
        stages: shorter_stages,
        hook_calls: shorter_hook_calls,
        selector_compilations: shorter
            .work
            .read(Row::PageSelectorCompilations)
            .saturating_sub(shorter_before),
        transactions: shorter.work.read(Row::RunTransactions),
        syncs: shorter.syncs,
        validations: shorter.work.read(Row::RecordValidations),
        hook_messages_no_hook: shorter.work.read(Row::HookMessagesNoHook),
        hook_calls_count: shorter.work.read(Row::HookCalls),
        hook_builds: shorter
            .work
            .read(Row::HookBuilds)
            .saturating_sub(shorter_hook_builds_before),
    }
}

fn planted_intercept_row(planted: Option<&str>) -> Option<&'static str> {
    [
        SELECTOR_COMPILATIONS_STARTUP,
        TRANSACTIONS_RUN,
        SYNCS_RUN,
        CONFIGURATION_READS_ENGINE,
    ]
    .into_iter()
    .find(|row| planted == Some(*row))
}

fn baseline_json(baseline: Option<&AffineBaseline>) -> (Value, Value) {
    match baseline {
        Some(base) => (
            json!({
                "pages": base.pages,
                "attempts": base.attempts,
                "records": base.records,
                "stages": base.stages,
                "hook_calls": base.hook_calls,
            }),
            json!({
                Row::PageSelectorCompilations.name(): base.selector_compilations,
                Row::RunTransactions.name(): base.transactions,
                SYNCS: base.syncs,
                Row::RecordValidations.name(): base.validations,
                Row::HookMessagesNoHook.name(): base.hook_messages_no_hook,
                Row::HookCalls.name(): base.hook_calls_count,
                Row::HookBuilds.name(): base.hook_builds,
            }),
        ),
        None => (json!({}), json!({})),
    }
}

/// Inserts the fixed-intercept companion rows and separates engine-startup vs
/// per-Run configuration reads (Spec #4141 / #4159).
fn insert_intercept_counts(cell: &Counted, counts: &mut Map<String, Value>) {
    let bump = |row: &str| u64::from(cell.planted_intercept == Some(row));
    counts.insert(
        Row::ConfigurationReads.name().to_owned(),
        json!(
            cell.count(Row::ConfigurationReads)
                .saturating_sub(cell.engine_configuration_reads)
        ),
    );
    counts.insert(
        CONFIGURATION_READS_ENGINE.to_owned(),
        json!(cell.engine_configuration_reads + bump(CONFIGURATION_READS_ENGINE)),
    );
    let (startup_compiles, txns_run, syncs_run) = match &cell.baseline {
        Some(base) => (
            base.selector_compilations,
            affine_intercept(
                base.transactions,
                cell.count(Row::RunTransactions),
                base.attempts,
                cell.attempts,
            ),
            affine_intercept(base.syncs, cell.syncs, base.attempts, cell.attempts),
        ),
        None => (0, 0, 0),
    };
    counts.insert(
        SELECTOR_COMPILATIONS_STARTUP.to_owned(),
        json!(startup_compiles + bump(SELECTOR_COMPILATIONS_STARTUP)),
    );
    counts.insert(
        TRANSACTIONS_RUN.to_owned(),
        json!(txns_run + bump(TRANSACTIONS_RUN)),
    );
    counts.insert(SYNCS_RUN.to_owned(), json!(syncs_run + bump(SYNCS_RUN)));
}

/// Estimates the fixed per-run intercept `a = C(N1) - b*N1` from two points
/// `(N1, C(N1))` and `(N2, C(N2))` on the affine curve `C(N) = a + b*N`.
fn affine_intercept(base_count: u64, whole_count: u64, base_units: u64, whole_units: u64) -> u64 {
    if whole_units <= base_units {
        return base_count;
    }
    let delta_units = whole_units - base_units;
    let delta_count = whole_count.saturating_sub(base_count);
    let marginal_at_base =
        (u128::from(delta_count) * u128::from(base_units)) / u128::from(delta_units);
    base_count.saturating_sub(u64::try_from(marginal_at_base).unwrap_or(u64::MAX))
}

/// The counts `cell` prints, each row's beside the ones read only in it.
fn counts_of(cell: &Counted) -> Map<String, Value> {
    let mut counts: Map<String, Value> = Row::ALL
        .iter()
        .map(|row| (row.name().to_owned(), json!(cell.count(*row))))
        .collect();
    for (row, count) in &cell.prepares {
        counts.insert((*row).to_owned(), json!(count));
    }
    counts.insert(SYNCS.to_owned(), json!(cell.syncs));
    insert_intercept_counts(cell, &mut counts);
    match cell.prepare_calls {
        Some(calls) => {
            counts.insert(RUN_STATE_PREPARES.to_owned(), json!(calls.per_added_pages));
            counts.insert(CONSTRUCTIONS.to_owned(), json!(calls.constructions));
            let opens = cell.count(Row::PolitenessOpens) + calls.politeness;
            counts.insert(POLITENESS_OPENS.to_owned(), json!(opens));
        }
        None => {
            counts.remove(POLITENESS_OPENS);
        }
    }
    let off = cell.name == OFF_CELL;
    let off_work: u64 = POLITENESS_ROWS.iter().map(|row| cell.count(*row)).sum();
    counts.insert(OFF_WORK.to_owned(), json!(if off { off_work } else { 0 }));
    let private = private(cell.name);
    let private_work: u64 = PRIVATE_ROWS.iter().map(|row| cell.count(*row)).sum();
    counts.insert(
        PRIVATE_TRANSACTIONS.to_owned(),
        json!(if private { private_work } else { 0 }),
    );
    let undelegated = takes_permits_in_file(cell.name);
    let transactions = cell.count(Row::PolitenessTransactions);
    counts.insert(
        Row::PolitenessTransactions.name().to_owned(),
        json!(if undelegated { 0 } else { transactions }),
    );
    counts.insert(
        UNDELEGATED_TRANSACTIONS.to_owned(),
        json!(if undelegated { transactions } else { 0 }),
    );
    counts.insert(SHARED_TRANSACTIONS.to_owned(), json!(0));
    let evidence: u64 = EVIDENCE_ROWS.iter().map(|row| cell.count(*row)).sum();
    let learning_off = cell.name == LEARNING_OFF;
    counts.insert(
        LEARNING_OFF_EVIDENCE.to_owned(),
        json!(if learning_off { evidence } else { 0 }),
    );
    let batched = matches!(cell.level, DURABILITY_BATCH | DURABILITY_OFF);
    let full = cell.level == DURABILITY_FULL;
    let page_waits = cell.count(Row::RunPageWaits);
    counts.insert(
        PAGE_WAITS.to_owned(),
        json!(if batched { page_waits } else { 0 }),
    );
    counts.insert(
        PAGE_WAITS_FULL.to_owned(),
        json!(if full { page_waits } else { 0 }),
    );
    let lease_reads = cell.count(Row::LeaseReads);
    counts.insert(
        LEASE_READS.to_owned(),
        json!(if batched && !cell.spills() {
            lease_reads
        } else {
            0
        }),
    );
    counts.insert(
        LEASE_READS_SPILLED.to_owned(),
        json!(if batched && cell.spills() {
            lease_reads
        } else {
            0
        }),
    );
    let state_reads = cell.count(Row::StateReads);
    counts.insert(
        STATE_READS.to_owned(),
        json!(if batched && !cell.spills() {
            state_reads
        } else {
            0
        }),
    );
    let early = cell.count(Row::RunBatches);
    counts.insert(BATCHES.to_owned(), json!(early));
    counts.insert(f6_sink::F6_POSTGRES_ROUND_TRIPS.to_owned(), json!(0));
    counts
}

/// Deterministic `F6` (Sink delivery) counted-work driver and negative
/// self-checks (ADR 0140; Spec #4663 / Ticket #4705).
///
/// Measures per delivered batch:
/// - `F6.opens`: store opens per delivered batch (`0`),
/// - `F6.transactions`: destination transactions per delivered batch (`<= 1`),
/// - `F6.writer_reads`: reads through the run file's writer per delivered batch (`0`),
/// - `F6.postgres_round_trips_per_batch`: SQL round trips per steady-state
///   PostgreSQL/Supabase batch (`<= 3`, invariant across batch sizes 1, 100, 256).
#[expect(
    clippy::disallowed_types,
    reason = "counted-work harness counts SQLite commit-hook and writer-read invocations in-process"
)]
mod f6_sink {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use goodfetch_engine::clock::Clock;
    use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
    use goodfetch_protocol::foxhound::sink::{SchemaContract, WriteMode};
    use goodfetch_sink::{
        Batch, Delivered, DeliveryId, Driver, PostgresSink, Primitives as _, RunCopy, SqliteSink,
        Status, Written,
    };
    use goodfetch_test_support::CountingVfs;
    use rusqlite::trace::{TraceEvent, TraceEventCodes};
    use rusqlite::{Connection, OpenFlags};
    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    pub(super) const F6_OPENS: &str = "F6.opens";
    pub(super) const F6_TRANSACTIONS: &str = "F6.transactions";
    pub(super) const F6_WRITER_READS: &str = "F6.writer_reads";
    pub(super) const F6_POSTGRES_ROUND_TRIPS: &str = "F6.postgres_round_trips_per_batch";

    pub(super) fn is_row(row: &str) -> bool {
        matches!(
            row,
            F6_OPENS | F6_TRANSACTIONS | F6_WRITER_READS | F6_POSTGRES_ROUND_TRIPS
        )
    }

    const BATCH_SIZE: usize = 8;
    const MEASURED_BATCHES: u64 = 5;

    static WRITER_READS: AtomicU64 = AtomicU64::new(0);

    fn count_writer_reads(event: TraceEvent<'_>) {
        if let TraceEvent::Stmt(stmt, _) = event {
            let sql = stmt.sql();
            let trimmed = sql.trim_start();
            if trimmed.len() >= 6 && trimmed[..6].eq_ignore_ascii_case("SELECT") {
                WRITER_READS.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub(super) struct F6Measured {
        pub(super) batches: u64,
        pub(super) opens: u64,
        pub(super) transactions: u64,
        pub(super) writer_reads: u64,
        pub(super) postgres_round_trips: u64,
    }

    fn setup_run_file(writer: &Connection) {
        writer
            .execute_batch("PRAGMA journal_mode = WAL;")
            .expect("invariant: WAL mode");
        for statement in goodfetch_dataset::TABLES.statements {
            writer
                .execute_batch(statement)
                .expect("invariant: run file schema creates");
        }
    }

    fn commit_batch(writer: &Connection, start_number: u64, count: usize) {
        let tx = writer
            .unchecked_transaction()
            .expect("invariant: run file tx");
        {
            let mut insert = tx
                .prepare_cached(
                    "INSERT INTO records (dataset, number, work_item, url, committed_at, data, schema_hash, provenance)
                     VALUES (?1, ?2, 'req-f6', 'https://shop.test/p', '2026-12-13T00:00:00Z', ?3, NULL, '{\"request_id\":\"req-f6\"}')",
                )
                .expect("invariant: record insert stmt");
            for offset in 0..count {
                let n = start_number + u64::try_from(offset).unwrap_or(0);
                let value = json!({ "sku": format!("sku-{n}"), "price": n });
                insert
                    .execute((
                        "items",
                        i64::try_from(n).unwrap_or(i64::MAX),
                        value.to_string(),
                    ))
                    .expect("invariant: record insert");
            }
        }
        tx.commit().expect("invariant: dataset tx commit");
    }

    fn make_pg_batch(start_number: u64, size: usize) -> Batch {
        let records: Vec<Delivered> = (0..size)
            .map(|offset| {
                let n = start_number + u64::try_from(offset).unwrap_or(0);
                // Repeat conflict keys in larger batches to exercise Upsert
                // intra-batch deduplication (preventing PostgreSQL ERROR 21000).
                let sku = format!("sku-{}", (offset % 17) + 1);
                Delivered {
                    delivery_id: DeliveryId::new("run-f6", "pg", "items", n),
                    number: n,
                    committed_at: "2026-12-13T00:00:00Z".to_owned(),
                    value: json!({ "sku": sku, "price": i64::try_from(n).unwrap_or(0) }),
                    key: Some(json!([sku])),
                }
            })
            .collect();
        Batch {
            run: RunCopy {
                run_id: "run-f6".to_owned(),
                run_epoch: 1,
            },
            dataset: "items".to_owned(),
            declared_schema: None,
            records: Arc::from(records),
        }
    }

    fn measure_sqlite_delivery(planted: Option<&str>) -> (u64, u64, u64) {
        let dir = tempfile::tempdir().expect("invariant: temp dir");
        let run_path = dir.path().join("run.sqlite");
        let sink_path = dir.path().join("sink.sqlite");
        let vfs = CountingVfs::register();

        let writer = Connection::open_with_flags_and_vfs(
            &run_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            vfs.name(),
        )
        .expect("invariant: run writer opens");
        setup_run_file(&writer);

        let reader = Connection::open_with_flags_and_vfs(
            &run_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
            vfs.name(),
        )
        .expect("invariant: run reader opens");

        let sink_conn = Connection::open_with_flags_and_vfs(
            &sink_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            vfs.name(),
        )
        .expect("invariant: sink db opens");
        sink_conn
            .execute_batch("CREATE TABLE IF NOT EXISTS _f6_plant (n INTEGER NOT NULL);")
            .expect("invariant: plant table creates");
        let sink_txns = Arc::new(AtomicU64::new(0));
        let sink_txns_hook = Arc::clone(&sink_txns);
        let _ = sink_conn.commit_hook(Some(move || {
            sink_txns_hook.fetch_add(1, Ordering::Relaxed);
            false
        }));

        let sink = SqliteSink::new(sink_conn, "items");
        let mut driver = Driver::new(
            "f6_sqlite",
            sink,
            RunCopy {
                run_id: "run-f6".to_owned(),
                run_epoch: 1,
            },
            vec!["items".to_owned()],
        )
        .with_clock(Clock::system())
        .with_batch_records(BATCH_SIZE);

        // Warm-up batch 1 establishes Sink tables, schema, and prepared statements.
        commit_batch(&writer, 1, BATCH_SIZE);
        assert_eq!(
            driver.deliver(&reader).expect("invariant: warm deliver"),
            Status::Complete
        );

        WRITER_READS.store(0, Ordering::Relaxed);
        writer.trace_v2(TraceEventCodes::SQLITE_TRACE_STMT, Some(count_writer_reads));

        let mut opens_total = 0_u64;
        let mut txns_total = 0_u64;
        let mut writer_reads_total = 0_u64;

        for batch_idx in 0..MEASURED_BATCHES {
            let start = 1 + (batch_idx + 1) * u64::try_from(BATCH_SIZE).unwrap_or(0);
            commit_batch(&writer, start, BATCH_SIZE);

            let opens_before = vfs.opens();
            let txns_before = sink_txns.load(Ordering::Relaxed);
            let reads_before = WRITER_READS.load(Ordering::Relaxed);

            assert_eq!(
                driver.deliver(&reader).expect("invariant: batch deliver"),
                Status::Complete
            );

            if planted == Some(F6_OPENS) {
                let _extra = Connection::open_with_flags_and_vfs(
                    &sink_path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY,
                    vfs.name(),
                )
                .expect("invariant: planted open");
            }
            if planted == Some(F6_TRANSACTIONS) {
                // Plant one real extra destination write transaction observed by
                // `sink_conn`'s commit hook.
                driver
                    .sink()
                    .connection()
                    .execute_batch("BEGIN IMMEDIATE; INSERT INTO _f6_plant (n) VALUES (1); COMMIT;")
                    .expect("invariant: planted sink transaction");
            }
            if planted == Some(F6_WRITER_READS) {
                // Plant one real SELECT read on `writer` observed by `trace_v2`.
                let _: i64 = writer
                    .query_row("SELECT COUNT(*) FROM records", [], |r| r.get(0))
                    .expect("invariant: planted writer read");
            }

            opens_total += vfs.opens().saturating_sub(opens_before);
            txns_total += sink_txns
                .load(Ordering::Relaxed)
                .saturating_sub(txns_before);
            writer_reads_total += WRITER_READS
                .load(Ordering::Relaxed)
                .saturating_sub(reads_before);
        }

        writer.trace_v2(TraceEventCodes::empty(), None);

        (opens_total, txns_total, writer_reads_total)
    }

    fn push_pg_msg(out: &mut Vec<u8>, tag: u8, payload: &[u8]) {
        out.push(tag);
        let len = i32::try_from(payload.len() + 4).expect("invariant: pg frame length fits i32");
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
    }

    fn read_cstr(buf: &[u8], pos: &mut usize) -> String {
        let start = *pos;
        let end = buf[start..]
            .iter()
            .position(|&b| b == 0)
            .map_or(buf.len(), |off| start + off);
        let s = String::from_utf8_lossy(&buf[start..end]).into_owned();
        *pos = (end + 1).min(buf.len());
        s
    }

    fn read_i16(buf: &[u8], pos: &mut usize) -> i16 {
        let bytes: [u8; 2] = buf[*pos..*pos + 2]
            .try_into()
            .expect("invariant: pg i16 bounds");
        *pos += 2;
        i16::from_be_bytes(bytes)
    }

    fn read_i32(buf: &[u8], pos: &mut usize) -> i32 {
        let bytes: [u8; 4] = buf[*pos..*pos + 4]
            .try_into()
            .expect("invariant: pg i32 bounds");
        *pos += 4;
        i32::from_be_bytes(bytes)
    }

    fn describe_pg_statement(sql: &str) -> (Vec<i32>, Vec<(&'static str, i32, i16)>) {
        const OID_TEXT: i32 = 25;
        const OID_INT8: i32 = 20;
        const OID_TEXT_ARRAY: i32 = 1009;
        const OID_INT8_ARRAY: i32 = 1016;
        const OID_JSONB_ARRAY: i32 = 3807;
        const OID_FLOAT8_ARRAY: i32 = 1022;
        const OID_BOOL_ARRAY: i32 = 1000;

        if sql.contains("information_schema.columns") {
            return (
                vec![OID_TEXT],
                vec![("column_name", OID_TEXT, -1), ("data_type", OID_TEXT, -1)],
            );
        }
        if sql.contains("_goodfetch_deliveries") && sql.contains("RETURNING run_epoch") {
            return (
                vec![OID_TEXT, OID_TEXT, OID_INT8],
                vec![("run_epoch", OID_INT8, 8)],
            );
        }
        if sql.contains("FROM _goodfetch_delivery_log") && sql.contains("GROUP BY dataset") {
            return (
                vec![OID_TEXT, OID_TEXT, OID_INT8],
                vec![("dataset", OID_TEXT, -1), ("max", OID_INT8, 8)],
            );
        }
        if sql.contains("INTO _goodfetch_delivery_log") {
            return (
                vec![
                    OID_TEXT,
                    OID_TEXT,
                    OID_INT8,
                    OID_TEXT,
                    OID_TEXT_ARRAY,
                    OID_INT8_ARRAY,
                ],
                vec![("delivery_id", OID_TEXT, -1)],
            );
        }
        if sql.contains("FROM UNNEST(") {
            let mut oids = vec![OID_TEXT, OID_TEXT, OID_INT8];
            let mut idx = 4_usize;
            loop {
                let marker = format!("${idx}::");
                let Some(pos) = sql.find(&marker) else {
                    break;
                };
                let rest = &sql[pos + marker.len()..];
                let oid = if rest.starts_with("TEXT[]") {
                    OID_TEXT_ARRAY
                } else if rest.starts_with("BIGINT[]") {
                    OID_INT8_ARRAY
                } else if rest.starts_with("JSONB[]") {
                    OID_JSONB_ARRAY
                } else if rest.starts_with("DOUBLE PRECISION[]") {
                    OID_FLOAT8_ARRAY
                } else if rest.starts_with("BOOLEAN[]") {
                    OID_BOOL_ARRAY
                } else {
                    OID_TEXT_ARRAY
                };
                oids.push(oid);
                idx += 1;
            }
            return (oids, Vec::new());
        }
        (Vec::new(), Vec::new())
    }

    fn decode_pg_text_array(bytes: &[u8]) -> Vec<Vec<u8>> {
        if bytes.len() < 12 {
            return Vec::new();
        }
        let mut pos = 0_usize;
        let ndim = read_i32(bytes, &mut pos);
        let _has_null = read_i32(bytes, &mut pos);
        let _elem_oid = read_i32(bytes, &mut pos);
        if ndim <= 0 || bytes.len() < pos + 8 {
            return Vec::new();
        }
        let dim = usize::try_from(read_i32(bytes, &mut pos)).unwrap_or(0);
        let _lbound = read_i32(bytes, &mut pos);
        let mut elems = Vec::with_capacity(dim);
        for _ in 0..dim {
            if pos + 4 > bytes.len() {
                break;
            }
            let len = read_i32(bytes, &mut pos);
            if len < 0 {
                continue;
            }
            let n = usize::try_from(len).unwrap_or(0);
            if pos + n > bytes.len() {
                break;
            }
            elems.push(bytes[pos..pos + n].to_vec());
            pos += n;
        }
        elems
    }

    fn write_row_description(out: &mut Vec<u8>, cols: &[(&str, i32, i16)]) {
        let mut payload = Vec::new();
        let count = i16::try_from(cols.len()).expect("invariant: col count fits i16");
        payload.extend_from_slice(&count.to_be_bytes());
        for &(name, oid, ty_size) in cols {
            payload.extend_from_slice(name.as_bytes());
            payload.push(0);
            payload.extend_from_slice(&0_i32.to_be_bytes()); // table oid
            payload.extend_from_slice(&0_i16.to_be_bytes()); // attr num
            payload.extend_from_slice(&oid.to_be_bytes());
            payload.extend_from_slice(&ty_size.to_be_bytes());
            payload.extend_from_slice(&(-1_i32).to_be_bytes()); // typmod
            payload.extend_from_slice(&1_i16.to_be_bytes()); // binary format
        }
        push_pg_msg(out, b'T', &payload);
    }

    fn write_data_row(out: &mut Vec<u8>, fields: &[&[u8]]) {
        let mut payload = Vec::new();
        let count = i16::try_from(fields.len()).expect("invariant: field count fits i16");
        payload.extend_from_slice(&count.to_be_bytes());
        for field in fields {
            let len = i32::try_from(field.len()).expect("invariant: field len fits i32");
            payload.extend_from_slice(&len.to_be_bytes());
            payload.extend_from_slice(field);
        }
        push_pg_msg(out, b'D', &payload);
    }

    struct BoundPortal {
        stmt_name: String,
        params: Vec<Option<Vec<u8>>>,
    }

    struct PgWireState {
        tx_status: u8,
        prepared: HashMap<String, String>,
        portals: HashMap<String, BoundPortal>,
        out: Vec<u8>,
        wire_executes: Arc<AtomicU64>,
        wire_parses: Arc<AtomicU64>,
    }

    impl PgWireState {
        fn new(wire_executes: Arc<AtomicU64>, wire_parses: Arc<AtomicU64>) -> Self {
            Self {
                tx_status: b'I',
                prepared: HashMap::new(),
                portals: HashMap::new(),
                out: Vec::new(),
                wire_executes,
                wire_parses,
            }
        }

        fn handle_simple_query(&mut self, payload: &[u8]) {
            let mut pos = 0;
            let sql = read_cstr(payload, &mut pos);
            let upper = sql.trim_start().to_ascii_uppercase();
            if upper.starts_with("BEGIN") {
                self.tx_status = b'T';
                push_pg_msg(&mut self.out, b'C', b"BEGIN\0");
            } else if upper.starts_with("COMMIT") {
                self.tx_status = b'I';
                push_pg_msg(&mut self.out, b'C', b"COMMIT\0");
            } else if upper.starts_with("ROLLBACK") {
                self.tx_status = b'I';
                push_pg_msg(&mut self.out, b'C', b"ROLLBACK\0");
            } else {
                push_pg_msg(&mut self.out, b'C', b"OK\0");
            }
            push_pg_msg(&mut self.out, b'Z', &[self.tx_status]);
        }

        fn handle_describe(&mut self, payload: &[u8]) {
            let kind = payload[0];
            let mut pos = 1;
            let name = read_cstr(payload, &mut pos);
            let sql = if kind == b'S' {
                self.prepared.get(&name).map_or("", String::as_str)
            } else {
                self.portals
                    .get(&name)
                    .and_then(|p| self.prepared.get(&p.stmt_name))
                    .map_or("", String::as_str)
            };
            let (param_oids, result_cols) = describe_pg_statement(sql);
            if kind == b'S' {
                let mut pdesc = Vec::with_capacity(2 + param_oids.len() * 4);
                let n = i16::try_from(param_oids.len()).expect("invariant: param count fits i16");
                pdesc.extend_from_slice(&n.to_be_bytes());
                for oid in param_oids {
                    pdesc.extend_from_slice(&oid.to_be_bytes());
                }
                push_pg_msg(&mut self.out, b't', &pdesc);
            }
            if result_cols.is_empty() {
                push_pg_msg(&mut self.out, b'n', &[]);
            } else {
                write_row_description(&mut self.out, &result_cols);
            }
        }

        fn handle_bind(&mut self, payload: &[u8]) {
            let mut pos = 0;
            let portal_name = read_cstr(payload, &mut pos);
            let stmt_name = read_cstr(payload, &mut pos);
            let n_pfmt = usize::try_from(read_i16(payload, &mut pos)).unwrap_or(0);
            pos += n_pfmt * 2;
            let n_params = usize::try_from(read_i16(payload, &mut pos)).unwrap_or(0);
            let mut params = Vec::with_capacity(n_params);
            for _ in 0..n_params {
                let plen = read_i32(payload, &mut pos);
                if plen < 0 {
                    params.push(None);
                } else {
                    let n = usize::try_from(plen).unwrap_or(0);
                    params.push(Some(payload[pos..pos + n].to_vec()));
                    pos += n;
                }
            }
            self.portals
                .insert(portal_name, BoundPortal { stmt_name, params });
            push_pg_msg(&mut self.out, b'2', &[]);
        }

        fn handle_execute(&mut self, payload: &[u8]) {
            let mut pos = 0;
            let portal_name = read_cstr(payload, &mut pos);
            self.wire_executes.fetch_add(1, Ordering::Relaxed);
            if let Some(portal) = self.portals.get(&portal_name) {
                let sql = self
                    .prepared
                    .get(&portal.stmt_name)
                    .map_or("", String::as_str);
                if sql.contains("_goodfetch_deliveries") && sql.contains("RETURNING run_epoch") {
                    let default_epoch = 1_i64.to_be_bytes();
                    let epoch_bytes = portal
                        .params
                        .get(2)
                        .and_then(Option::as_deref)
                        .unwrap_or(&default_epoch[..]);
                    write_data_row(&mut self.out, &[epoch_bytes]);
                    push_pg_msg(&mut self.out, b'C', b"INSERT 0 1\0");
                } else if sql.contains("INTO _goodfetch_delivery_log") {
                    let ids = portal
                        .params
                        .get(4)
                        .and_then(Option::as_deref)
                        .map(decode_pg_text_array)
                        .unwrap_or_default();
                    for id in &ids {
                        write_data_row(&mut self.out, &[id.as_slice()]);
                    }
                    let tag = format!("INSERT 0 {}\0", ids.len());
                    push_pg_msg(&mut self.out, b'C', tag.as_bytes());
                } else if sql.contains("information_schema.columns")
                    || sql.contains("GROUP BY dataset")
                {
                    push_pg_msg(&mut self.out, b'C', b"SELECT 0\0");
                } else {
                    push_pg_msg(&mut self.out, b'C', b"INSERT 0 1\0");
                }
            } else {
                push_pg_msg(&mut self.out, b'C', b"OK\0");
            }
        }
    }

    async fn pg_startup_handshake(stream: &mut TcpStream) -> bool {
        loop {
            let mut len_buf = [0_u8; 4];
            if stream.read_exact(&mut len_buf).await.is_err() {
                return false;
            }
            let total_len = usize::try_from(i32::from_be_bytes(len_buf)).unwrap_or(0);
            if total_len < 8 {
                return false;
            }
            let mut body = vec![0_u8; total_len - 4];
            if stream.read_exact(&mut body).await.is_err() {
                return false;
            }
            let code = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
            if code == 80_877_103 {
                if stream.write_all(b"N").await.is_err() {
                    return false;
                }
                continue;
            }
            break;
        }
        let mut reply = Vec::new();
        push_pg_msg(&mut reply, b'R', &0_i32.to_be_bytes());
        for (k, v) in [
            ("server_encoding", "UTF8"),
            ("client_encoding", "UTF8"),
            ("standard_conforming_strings", "on"),
            ("TimeZone", "UTC"),
        ] {
            let mut p = Vec::new();
            p.extend_from_slice(k.as_bytes());
            p.push(0);
            p.extend_from_slice(v.as_bytes());
            p.push(0);
            push_pg_msg(&mut reply, b'S', &p);
        }
        let mut backend_key = Vec::with_capacity(8);
        backend_key.extend_from_slice(&1_i32.to_be_bytes());
        backend_key.extend_from_slice(&1_i32.to_be_bytes());
        push_pg_msg(&mut reply, b'K', &backend_key);
        push_pg_msg(&mut reply, b'Z', b"I");
        stream.write_all(&reply).await.is_ok()
    }

    async fn serve_pg_wire_conn(
        mut stream: TcpStream,
        wire_executes: Arc<AtomicU64>,
        wire_parses: Arc<AtomicU64>,
    ) {
        if !pg_startup_handshake(&mut stream).await {
            return;
        }
        let mut state = PgWireState::new(wire_executes, wire_parses);
        loop {
            let mut hdr = [0_u8; 5];
            if stream.read_exact(&mut hdr).await.is_err() {
                return;
            }
            let tag = hdr[0];
            let len =
                usize::try_from(i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]])).unwrap_or(4);
            let mut payload = vec![0_u8; len.saturating_sub(4)];
            if !payload.is_empty() && stream.read_exact(&mut payload).await.is_err() {
                return;
            }
            let flush = match tag {
                b'X' => return,
                b'Q' => {
                    state.handle_simple_query(&payload);
                    true
                }
                b'P' => {
                    let mut pos = 0;
                    let stmt_name = read_cstr(&payload, &mut pos);
                    let sql = read_cstr(&payload, &mut pos);
                    state.prepared.insert(stmt_name, sql);
                    state.wire_parses.fetch_add(1, Ordering::Relaxed);
                    push_pg_msg(&mut state.out, b'1', &[]);
                    false
                }
                b'D' => {
                    state.handle_describe(&payload);
                    false
                }
                b'B' => {
                    state.handle_bind(&payload);
                    false
                }
                b'E' => {
                    state.handle_execute(&payload);
                    false
                }
                b'C' => {
                    let kind = payload[0];
                    let mut pos = 1;
                    let name = read_cstr(&payload, &mut pos);
                    if kind == b'S' {
                        state.prepared.remove(&name);
                    } else {
                        state.portals.remove(&name);
                    }
                    push_pg_msg(&mut state.out, b'3', &[]);
                    false
                }
                b'H' => true,
                b'S' => {
                    push_pg_msg(&mut state.out, b'Z', &[state.tx_status]);
                    true
                }
                _ => false,
            };
            if flush {
                if stream.write_all(&state.out).await.is_err() {
                    return;
                }
                state.out.clear();
            }
        }
    }

    fn run_pg_wire_measurement(
        port: u16,
        exec_client: &AtomicU64,
        parse_client: &AtomicU64,
        planted_pg: bool,
    ) -> u64 {
        let dsn = format!("postgres://goodfetch@127.0.0.1:{port}/goodfetch?sslmode=disable");
        let mut sink = PostgresSink::new(
            dsn,
            "items",
            WriteMode::Upsert,
            SchemaContract::Evolve,
            false,
        )
        .expect("invariant: valid loopback postgres sink");

        // Warm-up batch establishes tables, schema, and cached prepared statements.
        let warm = make_pg_batch(1, 1);
        assert_eq!(
            sink.write(&warm).expect("invariant: warm pg write"),
            Written::Delivered
        );

        // Verify steady-state wire Execute count is invariant across batch sizes
        // 1, 100, and 256 with 0 steady-state Parse calls.
        let mut measure_size = |start: u64, size: usize| -> u64 {
            exec_client.store(0, Ordering::Relaxed);
            parse_client.store(0, Ordering::Relaxed);
            let batch = make_pg_batch(start, size);
            assert_eq!(
                sink.write(&batch).expect("invariant: steady pg write"),
                Written::Delivered
            );
            let parses = parse_client.load(Ordering::Relaxed);
            assert_eq!(
                parses, 0,
                "steady-state Postgres batch (size {size}) must prepare 0 new statements, saw {parses}"
            );
            let executes = exec_client.load(Ordering::Relaxed);
            assert_eq!(
                sink.last_batch_round_trips(),
                executes,
                "PostgresSink::last_batch_round_trips must match wire Execute count"
            );
            executes
        };

        let rt_1 = measure_size(1_000, 1);
        let rt_100 = measure_size(2_000, 100);
        let rt_256 = measure_size(3_000, 256);
        assert_eq!(
            rt_100, rt_1,
            "PostgreSQL batch size 100 must execute the same wire round trips as batch size 1"
        );
        assert_eq!(
            rt_256, rt_1,
            "PostgreSQL batch size 256 must execute the same wire round trips as batch size 1"
        );

        // Measure `MEASURED_BATCHES` steady-state batches on the wire.
        exec_client.store(0, Ordering::Relaxed);
        parse_client.store(0, Ordering::Relaxed);
        for batch_idx in 0..MEASURED_BATCHES {
            let start = 10_000 + batch_idx * 1_000;
            let batch = make_pg_batch(start, 100);
            assert_eq!(
                sink.write(&batch).expect("invariant: measured pg write"),
                Written::Delivered
            );
            if planted_pg {
                // Plant a real extra wire round trip on the same loopback PG socket.
                let _ = sink
                    .probe(&batch.run)
                    .expect("invariant: planted extra wire round trip");
            }
        }
        exec_client.load(Ordering::Relaxed)
    }

    fn measure_postgres_round_trips(planted: Option<&str>) -> u64 {
        let rt = goodfetch_runtime::multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("invariant: tokio runtime");

        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("invariant: loopback PG responder binds");
            let port = listener
                .local_addr()
                .expect("invariant: loopback PG addr")
                .port();
            let wire_executes = Arc::new(AtomicU64::new(0));
            let wire_parses = Arc::new(AtomicU64::new(0));

            let owner = TaskOwner::root(BlockingPolicy::Threads);
            let exec_srv = Arc::clone(&wire_executes);
            let parse_srv = Arc::clone(&wire_parses);
            let srv_starter = (*owner).clone();
            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
            owner.spawn(async move {
                loop {
                    tokio::select! {
                        _ = &mut stop_rx => break,
                        accepted = listener.accept() => {
                            let Ok((stream, _)) = accepted else {
                                break;
                            };
                            let e = Arc::clone(&exec_srv);
                            let p = Arc::clone(&parse_srv);
                            srv_starter.spawn(async move {
                                serve_pg_wire_conn(stream, e, p).await;
                            });
                        }
                    }
                }
            });

            let exec_client = Arc::clone(&wire_executes);
            let parse_client = Arc::clone(&wire_parses);
            let planted_pg = planted == Some(F6_POSTGRES_ROUND_TRIPS);
            let total_round_trips = owner
                .blocking(move || {
                    run_pg_wire_measurement(port, &exec_client, &parse_client, planted_pg)
                })
                .await;

            let _ = stop_tx.send(());
            owner.stop().await;
            total_round_trips
        })
    }

    pub(super) fn measure(planted: Option<&str>) -> F6Measured {
        let (opens, transactions, writer_reads) = measure_sqlite_delivery(planted);
        let postgres_round_trips = measure_postgres_round_trips(planted);
        F6Measured {
            batches: MEASURED_BATCHES,
            opens,
            transactions,
            writer_reads,
            postgres_round_trips,
        }
    }

    /// Handles `--f6 [--plant <row>]` CLI invocations, returning `true` if handled.
    pub(super) fn try_handle_cli(arguments: &[&str]) -> bool {
        let ["--f6", rest @ ..] = arguments else {
            return false;
        };
        let planted = match rest {
            [] => None,
            ["--plant", row] => Some(*row),
            other => panic!("usage: counts --f6 [--plant <row>], not {other:?}"),
        };
        print_json(planted);
        true
    }

    fn verify_bounds(m: &F6Measured) -> Result<(), String> {
        if m.batches == 0 {
            return Err("F6 measured zero batches".to_owned());
        }
        if m.opens > 0 {
            return Err(format!(
                "{F6_OPENS} exceeded limit 0: {} over {} batches",
                m.opens, m.batches
            ));
        }
        if m.transactions > m.batches {
            return Err(format!(
                "{F6_TRANSACTIONS} exceeded limit 1/batch: {} over {} batches",
                m.transactions, m.batches
            ));
        }
        if m.writer_reads > 0 {
            return Err(format!(
                "{F6_WRITER_READS} exceeded limit 0: {} over {} batches",
                m.writer_reads, m.batches
            ));
        }
        if m.postgres_round_trips > 3 * m.batches {
            return Err(format!(
                "{F6_POSTGRES_ROUND_TRIPS} exceeded limit 3/batch: {} over {} batches",
                m.postgres_round_trips, m.batches
            ));
        }
        Ok(())
    }

    /// Runs the `F6` counted-work verification and negative self-checks for
    /// all four `F6` rows (panicking if any bound fails or if any planted
    /// extra unit fails to trip its bound), returning the clean measurement.
    pub(super) fn verify_all_with_negative_self_checks() -> F6Measured {
        let clean = measure(None);
        if let Err(err) = verify_bounds(&clean) {
            panic!("F6 counted-work verification failed: {err}");
        }
        for row in [
            F6_OPENS,
            F6_TRANSACTIONS,
            F6_WRITER_READS,
            F6_POSTGRES_ROUND_TRIPS,
        ] {
            let planted = measure(Some(row));
            assert!(
                verify_bounds(&planted).is_err(),
                "F6 negative self-check failed: planting 1 extra unit of {row} did not fail verification"
            );
        }
        clean
    }

    /// Formats `f6` as a B1 JSON cell matching every unit and count key of
    /// `printed` (zeroed for non-F6 rows) so `xtask counts` evaluates all four
    /// `F6.*` rows directly inside the B1 stream.
    pub(super) fn cell_line(printed: &serde_json::Value, m: &F6Measured) -> serde_json::Value {
        let zeroed = |field: &str| -> serde_json::Map<String, serde_json::Value> {
            printed[field]
                .as_object()
                .expect("invariant: a cell prints its counts and units")
                .keys()
                .map(|key| (key.clone(), json!(0)))
                .collect()
        };
        let (mut units, mut counts) = (zeroed("units"), zeroed("counts"));
        units.insert("batches".to_owned(), json!(m.batches));
        counts.insert(F6_OPENS.to_owned(), json!(m.opens));
        counts.insert(F6_TRANSACTIONS.to_owned(), json!(m.transactions));
        counts.insert(F6_WRITER_READS.to_owned(), json!(m.writer_reads));
        counts.insert(
            F6_POSTGRES_ROUND_TRIPS.to_owned(),
            json!(m.postgres_round_trips),
        );
        json!({
            "cell": "f6_sink",
            "units": units,
            "counts": counts,
            "vfs_files": [],
            "setup_syncs": 0,
        })
    }

    /// Prints the `F6` cell in `xtask counts` JSON line format for `--f6`.
    #[expect(
        clippy::print_stdout,
        reason = "counts-foxhound prints one JSON cell per line to stdout for xtask counts"
    )]
    pub(super) fn print_json(planted: Option<&str>) {
        let m = measure(planted);
        println!(
            "{}",
            json!({
                "cell": "f6_sink",
                "units": { "batches": m.batches },
                "counts": {
                    F6_OPENS: m.opens,
                    F6_TRANSACTIONS: m.transactions,
                    F6_WRITER_READS: m.writer_reads,
                    F6_POSTGRES_ROUND_TRIPS: m.postgres_round_trips,
                }
            })
        );
    }
}
