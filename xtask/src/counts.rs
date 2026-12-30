//! `xtask counts` (ADR 0140): runs a family's benchmark or a path's rows,
//! reads the Counted work each cell did, divides each count by the units of
//! the outcome that did the work (or computes affine marginal slopes
//! `(C(N2) - C(N1)) / (N2 - N1)` for `Scaling::MarginalSlope` rows with
//! baseline points), reads each row's limit and tier from
//! `ci/quality-register.toml`, prints every figure, fails over a limit on
//! `tier = "enforced"` rows, and reports non-blocking notes on
//! `tier = "telemetry"` rows pre-`0.1.0`.
//!
//! - `--fast`: runs cross-platform deterministic in-memory `CountedWork` and
//!   `CountingVfs` invariants (`runs_at = "counts_fast"`) across `B1`–`B4`
//!   with zero Valgrind, zero `strace`, and zero `--prove`.
//! - `--deep`: runs Callgrind/DHAT rows under the unified `bench` profile
//!   (including `B4` median-of-3 Callgrind), `E1.handled_page_wire_share`
//!   under `GOODFETCH_CALLGRIND_NAMES`, and Linux `strace` cross-checks
//!   (`runs_at = "counts_deep"`).
//! - `--plant <row>` has the benchmark do one extra unit of the row's work, as
//!   `--prove` (or conditional `--prove-if-changed <rev>`) does for every row
//!   and expects the failure: each counter proves it can fail (the register's
//!   rules).
//! - `--strace` runs B1 and B2 under `strace` and fails when what it sees of
//!   the Run trace's folders and files, and of the syncs of the files a
//!   counting VFS holds, differs from the counters (ADR 0140), so a bypass of
//!   the counted functions fails; `--bypass <work>` plants one.
//! - `--valgrind` runs the rows read under Valgrind in place of the counted
//!   ones (ADR 0140's "Runs at"): each family's Callgrind and DHAT targets and
//!   B1's `E1.handled_page_wire_share`.
//!
//! Size: one concern, the command's one register of counted rows (`ROWS`, a
//! row per counted work of every family) and the run, verdict and proof that
//! hold them to the register; the rows' table is most of its length.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs, process, thread and env bans target async crates (STYLE.md)"
)]
#![expect(
    clippy::disallowed_types,
    reason = "xtask is a synchronous CLI tool outside loom-tested async crates (ADR 0060)"
)]

mod strace;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Read as _;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use crate::check::{self, Finding};
use crate::child_cargo;
use crate::environment::{CALLGRIND_AT_ONCE_VARIABLE, Environment};
use crate::output;
use crate::perf::BENCH_FEATURE_UNIFIER_PACKAGE;
use crate::perf::{self, Figure, Measured};
use crate::products;
use crate::register::manifest::{Limit, QualityRegister, Row as RegisterRow, RunsAt, Tier};

/// A benchmark family: the one target whose run reads every row it counts.
struct Family {
    /// Its name in ADR 0140.
    name: &'static str,
    /// The package holding its target.
    package: &'static str,
    /// Its example target: `<target> [--plant <row>]` prints one JSON line
    /// per cell.
    target: &'static str,
    /// Its benchmark under Valgrind, if it has rows read there.
    valgrind: Option<ValgrindBenchmark>,
    /// The bypasses of a counted function its benchmark plants under
    /// `strace`, each one raw unit of that work: none when `--strace` does
    /// not run it.
    bypasses: &'static [&'static str],
}

/// A family's benchmark in its Callgrind and DHAT targets.
struct ValgrindBenchmark {
    /// The `#[library_benchmark]` function, which filters the run.
    function: &'static str,
    /// Its `#[bench::…]` that sends nothing, which each scenario is measured
    /// against.
    empty: &'static str,
    /// The messages each of its scenarios dispatches beyond `empty`'s.
    units: u64,
    /// Each cell, by the suffix of its `#[bench::…]`s.
    cells: &'static [(&'static str, &'static str)],
}

const B1: Family = Family {
    name: "B1",
    package: products::FOXHOUND.package,
    target: "counts-foxhound",
    valgrind: None,
    bypasses: &[strace::OPEN, strace::DIRECTORY, strace::SYNC],
};

const B3: Family = Family {
    name: "B3",
    package: "goodfetch-engine",
    target: "counts-engine",
    valgrind: Some(ValgrindBenchmark {
        function: "dispatch_messages",
        empty: "no_messages",
        units: 100,
        cells: &[
            (DEFAULT_CELL, ""),
            ("log_off", "_log_off"),
            ("websocket", "_websocket"),
            ("http_rpc", "_http_rpc"),
        ],
    }),
    bypasses: &[],
};

const B2: Family = Family {
    name: "B2",
    package: "goodfetch-page",
    target: "counts-page",
    valgrind: None,
    bypasses: &[strace::OPEN, strace::DIRECTORY],
};

/// The extraction path's benchmark (ADR 0140's note of 2026-11-14): the
/// in-memory crawl, as B1's, over the Proving ground's article site.
const B4: Family = Family {
    name: "B4",
    package: products::FOXHOUND.package,
    target: "counts-extraction",
    valgrind: None,
    bypasses: &[],
};

const FAMILIES: [Family; 4] = [B1, B2, B3, B4];

/// The variable a Valgrind target reads its plant from: gungraun takes no
/// argument for it.
const PLANT_VARIABLE: &str = "GOODFETCH_COUNTS_PLANT";

/// The folder under the workspace's `target/` of the Valgrind rows' reports.
const VALGRIND_OUT: &str = "target/counts";

/// The folder under the workspace's `target/` of each family's built
/// benchmark, under its family's name.
const EXECUTABLES_OUT: &str = "target/counts/executables";

/// The variable on which the build scripts of `goodfetch-engine` and
/// `goodfetch-fetch-tier`, the only readers of `goodfetch_callgrind_names`,
/// set that `cfg` on their own crate, named after it: the build a row is
/// read in under Callgrind sets it, and the wire's functions are never
/// inlined there, so that Callgrind names them in
/// `E1.handled_page_wire_share` (ADR 0140).
const CALLGRIND_NAMES_VARIABLE: &str = "GOODFETCH_CALLGRIND_NAMES";

/// The folder, in the workspace's target folder, that the build setting
/// [`CALLGRIND_NAMES_VARIABLE`] builds in, named after the `cfg`.
const CALLGRIND_NAMES_FOLDER: &str = "goodfetch_callgrind_names";

/// One counted row of the register.
struct Row {
    /// Its name in the register, `<path>.<work>`, and the name its
    /// benchmark prints its count under.
    name: &'static str,
    /// The family that counts it. A row the register puts on two
    /// families is counted on the one its entry names (`E5.file_opens`, on
    /// B1), or has an entry for each, which holds each family's count to
    /// that family's own figure (`F1.analysis_handoffs` and `F1.parses`, on
    /// B1 and B4), or to one cell's where the register names it
    /// (`F1.tree_copies` in B4's `single_attempt`).
    family: &'static str,
    /// The key of the units of the outcome that does the work, in its
    /// benchmark's line.
    unit: &'static str,
    /// Whether the default cell must do this work: a benchmark that did
    /// none of what its row counts proves nothing. A row whose contract is
    /// 0 says no; its plant still proves its counter.
    happens: bool,
    /// Where a row read under Valgrind gets its figure.
    valgrind: Option<UnderValgrind>,
}

/// Where a row read under Valgrind gets its figure.
#[derive(Clone, Copy)]
enum UnderValgrind {
    /// A scenario of its family's benchmark under Valgrind.
    Benchmark(ValgrindFigure),
    /// Its family's example, run as `<target> --valgrind`, which runs itself
    /// under Callgrind and prints its cells as `xtask counts` reads them.
    Example,
}

/// Which B3 Valgrind transport cell a figure applies to: `stdio` (`default`
/// and `log_off`), `websocket` (`websocket`, `#3629`), or `http_rpc`
/// (`http_rpc`, `#4056`).
#[derive(Clone, Copy, Eq, PartialEq)]
enum ValgrindTransport {
    Stdio,
    WebSocket,
    HttpRpc,
}

impl ValgrindTransport {
    fn matches_cell(self, cell: &str) -> bool {
        match self {
            Self::Stdio => cell != "websocket" && cell != "http_rpc",
            Self::WebSocket => cell == "websocket",
            Self::HttpRpc => cell == "http_rpc",
        }
    }
}

/// A figure read under Valgrind, of one scenario of its family's benchmark.
#[derive(Clone, Copy)]
struct ValgrindFigure {
    /// The bench target that measures it: `instructions` under Callgrind,
    /// `heap` under DHAT.
    target: &'static str,
    figure: Figure,
    /// The `#[bench::…]`, its cell's suffix left out.
    scenario: &'static str,
    /// Which transport cell(s) this row holds.
    transport: ValgrindTransport,
}

const fn message_row_for_transport(
    name: &'static str,
    target: &'static str,
    figure: Figure,
    scenario: &'static str,
    transport: ValgrindTransport,
) -> Row {
    Row {
        name,
        family: "B3",
        unit: "messages",
        happens: true,
        valgrind: Some(UnderValgrind::Benchmark(ValgrindFigure {
            target,
            figure,
            scenario,
            transport,
        })),
    }
}

const fn message_row(
    name: &'static str,
    target: &'static str,
    figure: Figure,
    scenario: &'static str,
) -> Row {
    message_row_for_transport(name, target, figure, scenario, ValgrindTransport::Stdio)
}

const fn message_row_websocket(
    name: &'static str,
    target: &'static str,
    figure: Figure,
    scenario: &'static str,
) -> Row {
    message_row_for_transport(name, target, figure, scenario, ValgrindTransport::WebSocket)
}

const fn message_row_http_rpc(
    name: &'static str,
    target: &'static str,
    figure: Figure,
    scenario: &'static str,
) -> Row {
    message_row_for_transport(name, target, figure, scenario, ValgrindTransport::HttpRpc)
}

/// The two scenarios of [`message_row`]s.
const SMALL: &str = "small_params";
const LARGE: &str = "large_params";

/// Every row with a counter. Adding one here, with its counter and its
/// plant in the family's benchmark, is what gives a row its command.
static ROWS: [Row; 200] = [
    Row {
        name: "F1.parses",
        family: "B1",
        unit: "pages",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "F1.selector_compilations",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    b1("F1.selector_compilations.startup", "engines", false),
    b1("F2.transactions.run", "runs", true),
    b1("F2.syncs.run", "runs", true),
    b1("F2.configuration_reads.engine", "engines", true),
    Row {
        name: "F1.readability_runs",
        family: "B1",
        unit: "pages",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "F1.file_opens",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F1.locale_form_builds",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F1.plugin_serializations",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F1.plugin_answer_parses",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F1.tree_copies",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F1.share_readability_runs",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F1.block_classifications",
        family: "B1",
        unit: "pages",
        happens: true,
        valgrind: None,
    },
    b1("F1.analysis_handoffs", "pages", true),
    b4("F1.analysis_handoffs", "pages", true),
    // A handler's own reads of its page's tree, counted apart from the
    // page's hand-off (#2189): B1's default cell runs no handler.
    b1("F1.analysis_handoffs.handler", "pages", false),
    // Redundant URL parses per page beyond initial link/seed/redirect parse (#5017).
    b1("F1.url_parses", "pages", false),
    // A code-free crawl that asks for a format reads it in its page's one
    // hand-off, on a copy of the tree its untouched readers parsed (#2189).
    b4("F1.parses", "pages", true),
    // One document parse per explicitly selected PDF across text, per-page
    // Markdown, layout, and repeated reads; 0 on HTML pages and unselected PDFs
    // (ADR 0119, #4853).
    b4("F1.document_parses", "pdf_documents", false),
    // The read ahead's copy for the landmarks fallback, once a page, and
    // twice in `single_attempt`, a cell the register names (#2639).
    b4("F1.tree_copies", "pages", true),
    b4("F1.rule_list_builds", "pages", true),
    b4("F1.rule_tests", "pages", true),
    // Read as each cell's crawl ended.
    b4("F1.host_cache_entries", CRAWLS, true),
    b4("F1.host_cache_bytes", CRAWLS, true),
    // Callgrind's count beneath the clean-up's removal, which B4's own run
    // reads on its default cell alone: the other cells print none of its
    // unit.
    b4(CLEAN_UP_INSTRUCTIONS, CALLGRIND_PAGES, true),
    // Callgrind's count beneath each selector's compilation over the
    // default cell's one crawl on an empty cache, read per crawl as
    // `F1.clean_up_instructions` is: work once per engine and rules version.
    b4(SELECTOR_COMPILATION_INSTRUCTIONS, CALLGRIND_CRAWLS, true),
    // Callgrind's count beneath the build of the version's generic set,
    // which the Filter lists' load does once per version (issue 2191),
    // over the same crawl as `F1.clean_up_instructions`, per crawl.
    b4(GENERIC_SET_INSTRUCTIONS, CALLGRIND_CRAWLS, true),
    Row {
        name: "F2.transactions",
        family: "B1",
        unit: "attempts",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "F2.syncs",
        family: "B1",
        unit: "attempts",
        happens: true,
        valgrind: None,
    },
    // What each page more prepares: the whole site's run less a run on half
    // its pages, over the pages it adds (ADR 0138).
    Row {
        name: "F2.prepares",
        family: "B1",
        unit: ADDED_PAGES,
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F2.writer_reads",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    // A page's waits for the run file's writer, held per page at the levels
    // that batch attempts and, apart, at `full` (ADR 0140's note on
    // batching): each row's unit is its own cells' pages, none elsewhere.
    Row {
        name: "F2.page_waits",
        family: "B1",
        unit: "batched_pages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F2.page_waits.full",
        family: "B1",
        unit: "full_pages",
        happens: false,
        valgrind: None,
    },
    // The batches sealed before their plan, less one for each call the
    // crawl was made that no page will make again, per Run.
    Row {
        name: "F2.batches",
        family: "B1",
        unit: "runs",
        happens: false,
        valgrind: None,
    },
    // The rows of evidence the Frontier's learning reads, where it runs
    // (ADR 0140's note of 2026-11-10): none on a site whose URLs have no
    // query, so the default cell does none.
    Row {
        name: "F2.evidence_reads",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    // The rows of evidence the Frontier's admissions read and write, where
    // learning runs (#2169): none with `frontier.learning` off.
    Row {
        name: "F2.admission_evidence",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    // The lessons the Frontier learns on a page's path, outside the end of
    // a batch the writer commits (#2169): none, as a crawl's pages and
    // admissions note them for that end.
    Row {
        name: "F2.page_learning",
        family: "B1",
        unit: "pages",
        happens: false,
        valgrind: None,
    },
    // Its unit is the pages of the cell with learning off: none in any
    // other cell, where its count is 0.
    Row {
        name: "F2.learning_off_evidence",
        family: "B1",
        unit: "learning_off_pages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F2.configuration_reads",
        family: "B1",
        unit: "runs",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "F2.prunes",
        family: "B1",
        unit: "attempts",
        happens: false,
        valgrind: None,
    },
    // Its unit is the Effects its benchmark meets: none until the Effect
    // journal lands (#1550), so 0 passes and a planted one fails.
    Row {
        name: "F2.effect_syncs",
        family: "B1",
        unit: "effects",
        happens: false,
        valgrind: None,
    },
    b1("F3.invariant_reads", LINKS_BATCHES, false),
    b1("F3.invariant_reads.hop", HOPS, false),
    b1("F3.invariant_reads.sitemap", SITEMAPS, false),
    b1("F3.compilations", LINKS_BATCHES, false),
    b1("F3.compilations.hop", HOPS, false),
    b1("F3.compilations.sitemap", SITEMAPS, false),
    b1("F3.compilations.payload", PAYLOADS, false),
    b1("F3.prepares", LINKS_BATCHES, false),
    b1("F3.prepares.hop", HOPS, false),
    b1("F3.prepares.sitemap", SITEMAPS, false),
    b1("F3.transactions", LINKS_BATCHES, false),
    b1("F3.transactions.hop", HOPS, false),
    b1("F3.transactions.sitemap", SITEMAPS, false),
    b1("F3.payload_serializations", PAYLOADS, true),
    b1("F3.validations", PAYLOADS, true),
    b1("F3.actor_round_trips", ATTEMPTS_ENDED, true),
    // A second copy's take of its Permit, a round trip to the actor that
    // holds its Run's Politeness (#2171): at most one per second copy. Its
    // unit is the cell whose handler sends each page's navigation to
    // another domain key, none elsewhere, where its count is 0.
    b1("F3.second_copy_round_trips", SECOND_COPIES, false),
    // A message whose answer a crawl's task waits for from the task that
    // holds its Run's own Politeness, held in memory (#2171, the owner's
    // option A): a paced key's start after its robots.txt, a proxy's
    // Permit. A robots.txt copy's read counts on `E6.robots_reads` and a
    // second copy's take on the row above instead; on the file it counts
    // none, nor where no key is paced and no proxy is set.
    b1("F3.politeness_read_round_trips", ATTEMPTS_ENDED, false),
    b1("F3.hop_round_trips", HOPS, true),
    b1("F3.hop_round_trips.end", CHAINS, true),
    b1("F3.in_flight_serializations", ATTEMPTS_ENDED, false),
    // The read transactions on the run file per lease, at the levels that
    // batch attempts, within the memory budget (#2169): none, as the Run
    // state holds every pending work item. Its unit is those cells'
    // leases, a page's and a sitemap's, none elsewhere.
    b1("F3.lease_reads", BATCHED_LEASES, false),
    // The same past the memory budget, from the first page in the cell
    // whose budget holds no pending work item: at most one a lease (ADR
    // 0140's F3 contract). Its unit is that cell's leases.
    b1("F3.lease_reads.spilled", SPILLED_LEASES, false),
    // The Frontier's state an admission reads from the run file per links
    // batch, in the same cells as `F3.lease_reads` (#2169): none, as the
    // crawl's opening read the learned rules and identities, the Bounds'
    // counts and the trap marks into memory. Its unit is those cells'
    // links batches, none elsewhere.
    b1("F3.state_reads", HELD_LINKS_BATCHES, false),
    // Bounded due-window reads of the `revisits` table per revisit in
    // Continuous crawl cells: 0 within the memory budget, at most 1 per queue
    // fill past it, and 0 in every batch cell (#1839).
    b1("F3.revisits_due_window_reads", REVISITS, false),
    // What each page more builds, read as `F2.prepares` is: the whole
    // site's run less a run on half its pages, over the pages it adds.
    b1("F3.counted_work_constructions", ADDED_PAGES, false),
    Row {
        name: "C1.encodes",
        family: "B2",
        unit: "commands",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C1.sends",
        family: "B2",
        unit: "commands",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C1.file_opens",
        family: "B2",
        unit: "commands",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C1.log_sends_off",
        family: "B2",
        unit: "commands",
        happens: false,
        valgrind: None,
    },
    // Per event the browser sent, on any session: the readers the driver
    // visits to hand it on.
    Row {
        name: "C1.event_visits",
        family: "B2",
        unit: "events",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C1.pending_orphans",
        family: "B2",
        unit: "commands",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C1.event_decodes",
        family: "B2",
        unit: "events",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C1.decodes",
        family: "B2",
        unit: "commands",
        happens: true,
        valgrind: None,
    },
    // Page events built and encoded per page with no `page.on` listener armed
    // (ADR 0140, #2374): 0 on every cell with no listener, and its unit is 0
    // on `route_and_listener` where a listener is armed.
    Row {
        name: "C1.page_events_no_listener",
        family: "B2",
        unit: "no_listener_pages",
        happens: false,
        valgrind: None,
    },
    // C6, a Live view frame's work: B2's default cell has a viewer watch
    // its Session, which gets a frame as the screencast starts and one per
    // navigation; its other cells have none. Each frame is acknowledged to
    // the browser with one command, and nothing is opened, compiled or
    // spawned per frame.
    Row {
        name: "C6.file_opens",
        family: "B2",
        unit: "frames",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C6.compilations",
        family: "B2",
        unit: "frames",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C6.spawns",
        family: "B2",
        unit: "frames",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C6.acknowledgements",
        family: "B2",
        unit: "frames",
        happens: true,
        valgrind: None,
    },
    // C7, page opening in the browser pool: B2's pool cell opens its pages
    // in a pool its scripted launcher starts (ADR 0143); the Borrowed
    // browser of its other cells skips the pool's walk.
    Row {
        name: "C7.pool_walks",
        family: "B2",
        unit: "pages_opened",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C7.opening_commands",
        family: "B2",
        unit: "pages_opened",
        happens: true,
        valgrind: None,
    },
    // CDP commands awaited per page target created to apply a `stealth`
    // Session's Fingerprint method (`emulate_opening` or stealth init-script
    // setup; ADR 0140, #4621): 0 when `stealth` is off or `none`.
    Row {
        name: "C7.stealth_setup_commands",
        family: "B2",
        unit: "pages_opened",
        happens: false,
        valgrind: None,
    },
    // A Session's browser context, made as it opens in the pool; the
    // Borrowed browser of the default cell makes none.
    Row {
        name: "C7.contexts_created",
        family: "B2",
        unit: "sessions_opened",
        happens: false,
        valgrind: None,
    },
    // The tasks and actors a page's opening starts itself, its Page's owner
    // among them (ADR 0146); those they start in turn are theirs.
    Row {
        name: "C7.page_tasks",
        family: "B2",
        unit: "pages_opened",
        happens: true,
        valgrind: None,
    },
    // Consent prompt runner registrations per page target created (ADR 0143;
    // #2182): once per target, never re-registered on Spare-page reuse.
    Row {
        name: "C7.runner_registrations",
        family: "B2",
        unit: "pages_opened",
        happens: true,
        valgrind: None,
    },
    // CDP commands sent to release a page back to its Session as a Spare page
    // (ADR 0143; #2182): 0 under `live`, 1 under `spare_page: blank`.
    Row {
        name: "C7.release_commands",
        family: "B2",
        unit: "pages_released",
        happens: false,
        valgrind: None,
    },
    // Hidden page targets created per browser-fetch HTTP hop after a Session's
    // first hop under `auto` (ADR 0143; #3266): 0 with `page_reuse` on.
    Row {
        name: "C7.hop_pages_opened",
        family: "B2",
        unit: "hops",
        happens: false,
        valgrind: None,
    },
    // CDP commands sent per browser-fetch HTTP hop after a Session's first hop
    // (ADR 0143; #3266): 4 (`Page.navigate`, `Fetch.continueRequest`,
    // `Fetch.getResponseBody`, `Fetch.continueResponse`).
    Row {
        name: "C7.hop_commands",
        family: "B2",
        unit: "hops",
        happens: false,
        valgrind: None,
    },
    // `Fetch.requestPaused` events answered per browser-fetch HTTP hop
    // (ADR 0143; #3266): 2 (request stage and response stage).
    Row {
        name: "C7.hop_pauses",
        family: "B2",
        unit: "hops",
        happens: false,
        valgrind: None,
    },
    // The hidden page opened once per clean relayed Session to supply the
    // egress relay's 407 credentials so its program pages pause nothing (#1895).
    Row {
        name: "C7.relay_auth_pages",
        family: "B2",
        unit: "sessions_opened",
        happens: false,
        valgrind: None,
    },
    // Full content digests of a held build's files in the Browser cache per
    // browser launch (#2180): 0 on B2's pool cell with a matching record.
    Row {
        name: "C7.cache_digests",
        family: "B2",
        unit: "launches",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E4.configuration_reads",
        family: "B3",
        unit: "samples",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E4.meminfo_opens",
        family: "B3",
        unit: "samples",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "E4.static_opens",
        family: "B3",
        unit: "samples",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E4.process_reads",
        family: "B3",
        unit: "process_samples",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "E1.deep_copies",
        family: "B3",
        unit: "incoming_messages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E1.encodes",
        family: "B3",
        unit: "answers_and_events",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "E1.decodes",
        family: "B3",
        unit: "requests",
        happens: true,
        valgrind: None,
    },
    // 0 in every cell: dispatch reads a Connection's principal from memory
    // (ADR 0149), so the row has no counting site but its plant's.
    Row {
        name: "E1.store_reads",
        family: "B3",
        unit: "incoming_messages",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E2.configuration_reads",
        family: "B3",
        unit: "audit_entries",
        happens: false,
        valgrind: None,
    },
    // 0 in every cell: the writer opens its store and prepares its
    // statements once a log, which the log's rows count (#1887). Callgrind
    // reads `E2.prepares` over the entries after the log's first, whose
    // preparations are the log's.
    Row {
        name: "E2.opens",
        family: "B3",
        unit: "audit_entries",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E2.prepares",
        family: "B3",
        unit: "later_audit_entries",
        happens: false,
        valgrind: None,
    },
    // 0 in every cell: no append prunes, the engine pruning as it starts
    // and once a day (#1887).
    Row {
        name: "E2.prunes",
        family: "B3",
        unit: "audit_entries",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E2.transactions",
        family: "B3",
        unit: "audit_entries",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "E2.syncs",
        family: "B3",
        unit: "audit_entries",
        happens: true,
        valgrind: None,
    },
    // The writer's own work, once a log: the store's first open, its
    // schema set-up's commits and what its first entry prepares (#1887).
    Row {
        name: "E2.log_opens",
        family: "B3",
        unit: "audit_logs",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "E2.log_transactions",
        family: "B3",
        unit: "audit_logs",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "E2.log_prepares",
        family: "B3",
        unit: "audit_logs",
        happens: true,
        valgrind: None,
    },
    message_row(
        "E1.instructions",
        "instructions",
        Figure::Instructions,
        SMALL,
    ),
    message_row(
        "E1.instructions_large",
        "instructions",
        Figure::Instructions,
        LARGE,
    ),
    message_row("E1.allocations", "heap", Figure::TotalAllocations, SMALL),
    message_row(
        "E1.allocations_large",
        "heap",
        Figure::TotalAllocations,
        LARGE,
    ),
    message_row("E1.bytes_allocated", "heap", Figure::TotalBytes, SMALL),
    message_row(
        "E1.bytes_allocated_large",
        "heap",
        Figure::TotalBytes,
        LARGE,
    ),
    message_row_websocket(
        "E1.instructions.websocket",
        "instructions",
        Figure::Instructions,
        SMALL,
    ),
    message_row_websocket(
        "E1.instructions_large.websocket",
        "instructions",
        Figure::Instructions,
        LARGE,
    ),
    message_row_websocket(
        "E1.allocations.websocket",
        "heap",
        Figure::TotalAllocations,
        SMALL,
    ),
    message_row_websocket(
        "E1.allocations_large.websocket",
        "heap",
        Figure::TotalAllocations,
        LARGE,
    ),
    message_row_websocket(
        "E1.bytes_allocated.websocket",
        "heap",
        Figure::TotalBytes,
        SMALL,
    ),
    message_row_websocket(
        "E1.bytes_allocated_large.websocket",
        "heap",
        Figure::TotalBytes,
        LARGE,
    ),
    message_row_http_rpc(
        "E1.instructions.http_rpc",
        "instructions",
        Figure::Instructions,
        SMALL,
    ),
    message_row_http_rpc(
        "E1.instructions_large.http_rpc",
        "instructions",
        Figure::Instructions,
        LARGE,
    ),
    message_row_http_rpc(
        "E1.allocations.http_rpc",
        "heap",
        Figure::TotalAllocations,
        SMALL,
    ),
    message_row_http_rpc(
        "E1.allocations_large.http_rpc",
        "heap",
        Figure::TotalAllocations,
        LARGE,
    ),
    message_row_http_rpc(
        "E1.bytes_allocated.http_rpc",
        "heap",
        Figure::TotalBytes,
        SMALL,
    ),
    message_row_http_rpc(
        "E1.bytes_allocated_large.http_rpc",
        "heap",
        Figure::TotalBytes,
        LARGE,
    ),
    // The wire's share of a handled page (#2407): B1's example runs its
    // handled cell's crawl under Callgrind, with the reference handler, and
    // prints the instructions spent on messages, both sides, over a
    // hundredth of the page's, so the figure reads as a percent.
    Row {
        name: "E1.handled_page_wire_share",
        family: "B1",
        unit: HANDLED_PAGE_HUNDREDTHS,
        happens: true,
        valgrind: Some(UnderValgrind::Example),
    },
    Row {
        name: "E3.statements",
        family: "B3",
        unit: "covered_charges",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E3.slice_transactions",
        family: "B3",
        unit: "slices",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "E3.opens",
        family: "B3",
        unit: "charges",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E3.prepares",
        family: "B3",
        unit: "slices",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F4.declaration_reads",
        family: "B1",
        unit: "records",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F4.validator_builds",
        family: "B1",
        unit: "records",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F4.validations",
        family: "B1",
        unit: "records",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "F4.serializations",
        family: "B1",
        unit: "records",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "F4.deep_copies",
        family: "B1",
        unit: "records",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F4.constant_lookups",
        family: "B1",
        unit: "records",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "F4.transactions",
        family: "B1",
        unit: "records",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E5.file_opens",
        family: "B1",
        unit: "entries",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E5.spawns",
        family: "B1",
        unit: "entries",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E5.formatting_off",
        family: "B1",
        unit: "entries",
        happens: false,
        valgrind: None,
    },
    // The Run's one writer: its start, its trace's folder and each file's
    // first open, once a Run.
    Row {
        name: "E5.run_file_opens",
        family: "B1",
        unit: "runs",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "E5.run_spawns",
        family: "B1",
        unit: "runs",
        happens: true,
        valgrind: None,
    },
    // The default cell's Run serves each Permit from its engine's
    // Delegation and takes none in a transaction (ADR 0142, #2172): its
    // figure is 0, and `E6.undelegated_transactions` counts the work.
    Row {
        name: "E6.transactions",
        family: "B1",
        unit: "attempts",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E6.opens",
        family: "B1",
        unit: "permits",
        happens: false,
        valgrind: None,
    },
    // No Politeness store sends a script until one lands: 0 passes and a
    // planted one fails.
    Row {
        name: "E6.script_sends",
        family: "B1",
        unit: "permits",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "E6.robots_parses",
        family: "B1",
        unit: "origins",
        happens: true,
        valgrind: None,
    },
    // A Run reads each origin's copy from the Politeness file once, then
    // keeps its parse (« ok a tous », 2026-11-16).
    Row {
        name: "E6.robots_reads",
        family: "B1",
        unit: "origins",
        happens: true,
        valgrind: None,
    },
    // Its unit is the attempts of the cell with Politeness and robots.txt
    // off: none in any other cell, where its count is 0.
    Row {
        name: "E6.off_work",
        family: "B1",
        unit: "off_attempts",
        happens: false,
        valgrind: None,
    },
    // Its unit is the attempts of the cell whose Run keeps its Politeness
    // to itself (`politeness.sharing: run`), in memory: none in any other
    // cell, where its count is 0 (#2171).
    Row {
        name: "E6.private_transactions",
        family: "B1",
        unit: "private_attempts",
        happens: false,
        valgrind: None,
    },
    // Its unit is the attempts of the cell whose Run takes each Permit in
    // the Politeness file (`politeness.delegation: false`): none in any
    // other cell, where `E6.transactions` counts the rest (#2172).
    Row {
        name: "E6.undelegated_transactions",
        family: "B1",
        unit: "undelegated_attempts",
        happens: false,
        valgrind: None,
    },
    // Its unit is the attempts of the cell where two engines crawl the
    // site, each its own Run, and its count every transaction on the
    // Politeness file they share: none in any other cell, where its count
    // is 0 (#2173).
    Row {
        name: "E6.shared_transactions",
        family: "B1",
        unit: "shared_attempts",
        happens: false,
        valgrind: None,
    },
    // The Delegations a Run's engine takes, per Run: one for the site's
    // key, given back at the Run's end (ADR 0142, #2172).
    Row {
        name: "E6.delegations",
        family: "B1",
        unit: "runs",
        happens: true,
        valgrind: None,
    },
    // The transactions that take Delegations, per Delegation taken: at most
    // one, fewer when a group asks for several keys.
    Row {
        name: "E6.delegation_transactions",
        family: "B1",
        unit: "delegations",
        happens: true,
        valgrind: None,
    },
    // A Run's own transactions on the file, per Run: its open, a Delegation
    // given back idle, waiters withdrawn and its stop, which no attempt or
    // origin repeats (#1899).
    Row {
        name: "E6.run_transactions",
        family: "B1",
        unit: "runs",
        happens: true,
        valgrind: None,
    },
    // An origin's transactions on the file, per origin a Run reads a
    // robots.txt for: its robots.txt copy and the site's asks, read or
    // written as learned (#1899).
    Row {
        name: "E6.origin_transactions",
        family: "B1",
        unit: "origins",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C2.commands",
        family: "B2",
        unit: "reads",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C2.world_creations",
        family: "B2",
        unit: "reads",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C2.document_worlds",
        family: "B2",
        unit: "documents",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C2.serialization_commands",
        family: "B2",
        unit: "serializations",
        happens: true,
        valgrind: None,
    },
    // Each `page.read` the program makes, at one field and at twenty: the
    // benchmark's test holds the two equal.
    Row {
        name: "C2.read_commands",
        family: "B2",
        unit: "field_reads",
        happens: true,
        valgrind: None,
    },
    // An engine read's ask to its Page's owner (ADR 0146): one per read, a
    // wait asking once for all its checks.
    Row {
        name: "C2.owner_round_trips",
        family: "B2",
        unit: "reads",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C5.fetch_messages_no_rule",
        family: "B2",
        unit: "no_rule_requests",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.pauses_at_defaults",
        family: "B2",
        unit: "default_requests",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C5.spawns",
        family: "B2",
        unit: "pauses",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.file_opens",
        family: "B2",
        unit: "refusals",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.matches",
        family: "B2",
        unit: "pauses",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C5.answers",
        family: "B2",
        unit: "pauses",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C5.compilations",
        family: "B2",
        unit: "pauses",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.entries",
        family: "B2",
        unit: "refusals",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C5.observed_body_reads",
        family: "B2",
        unit: "observed_responses",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C2.closed_root_commands",
        family: "B2",
        unit: "closed_root_reads",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.cache_lookups",
        family: "B2",
        unit: "requests",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.cache_file_opens",
        family: "B2",
        unit: "hits",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.cache_body_writes",
        family: "B2",
        unit: "stored_responses",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.body_reads",
        family: "B2",
        unit: "recorded_responses",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C5.charset_refetches",
        family: "B2",
        unit: "documents",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C3.script_sends",
        family: "B2",
        unit: "checks",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C3.check_commands",
        family: "B2",
        unit: "checks",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C3.commands.click",
        family: "B2",
        unit: "click_attempts",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C3.commands.fill",
        family: "B2",
        unit: "fill_attempts",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C3.commands.press",
        family: "B2",
        unit: "press_attempts",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C3.commands.human_input",
        family: "B2",
        unit: "human_input_attempts",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C3.commands.human_typing",
        family: "B2",
        unit: "human_typing_chars",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C3.commands.scroll_collect",
        family: "B2",
        unit: "scroll_collect_attempts",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C3.commands.click_to_enqueue",
        family: "B2",
        unit: "click_to_enqueue_attempts",
        happens: true,
        valgrind: None,
    },
    // An action attempt's ask to its Page's owner (ADR 0146), over every
    // kind's attempts.
    Row {
        name: "C3.owner_round_trips",
        family: "B2",
        unit: "attempts",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C4.detection_reads",
        family: "B2",
        unit: "navigations",
        happens: true,
        valgrind: None,
    },
    Row {
        name: "C4.compilations",
        family: "B2",
        unit: "navigations",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C4.script_compilations",
        family: "B2",
        unit: "navigations",
        happens: false,
        valgrind: None,
    },
    Row {
        name: "C4.provenance_entries",
        family: "B2",
        unit: "navigations",
        happens: true,
        valgrind: None,
    },
    b1("F5.messages_no_hook", "stages", false),
    b1("F5.calls", "hook_calls", false),
    b1("F5.builds", "stages", false),
    b1("F6.opens", "batches", false),
    b1("F6.transactions", "batches", false),
    b1("F6.writer_reads", "batches", false),
    b1("F6.postgres_round_trips_per_batch", "batches", false),
];

/// A row of a Shared path whose code does not exist yet: it holds its limit
/// and says it has not run, until the ticket that builds the path counts its
/// work and moves it to [`ROWS`].
struct NotRunYet {
    /// Its name in the register, and the name its benchmark prints it under.
    name: &'static str,
    /// The family that will count it.
    family: &'static str,
    /// The ticket that builds its path.
    builder: &'static str,
    /// Whether its Contract caps it: a ratchet's (`no cap (ratchet)`) is
    /// held only to its first figure, so it has no limit before one.
    capped: bool,
}

const NOT_RUN_YET: [NotRunYet; 3] = [
    NotRunYet {
        name: "C2.live_view_commands",
        family: "B2",
        builder: "#1683",
        capped: false,
    },
    // A relayed viewer's frame is sealed per fragment once the relay
    // carries the Live view channel.
    NotRunYet {
        name: "C6.seals",
        family: "B2",
        builder: "#1646",
        capped: true,
    },
    NotRunYet {
        name: "E4.cpu_stat_opens",
        family: "B3",
        builder: "#1306",
        capped: true,
    },
];

/// The pages B1's whole site serves beyond a run on half of it.
const ADDED_PAGES: &str = "added_pages";

/// The links batches B1's crawl admitted.
const LINKS_BATCHES: &str = "links_batches";
/// The redirect hops it took through the Frontier.
const HOPS: &str = "hops";
/// The redirected chains that ended on their document.
const CHAINS: &str = "chains";
/// The sitemaps it read.
const SITEMAPS: &str = "sitemaps";
/// The URLs it enqueued with a Payload.
const PAYLOADS: &str = "payloads";

/// The attempts that ended in it: a page's, and each sitemap's read.
const ATTEMPTS_ENDED: &str = "attempts_ended";
/// The second copies of requests its Run admitted that it sent: a
/// handler's navigations to another domain key.
const SECOND_COPIES: &str = "second_copies";

/// The leases of a cell at a level that batches attempts whose memory
/// budget holds its pending work items, a page's and a sitemap's: none in
/// any other cell.
const BATCHED_LEASES: &str = "batched_leases";

/// The leases of the cell at a level that batches attempts whose memory
/// budget holds no pending work item: none in any other cell.
const SPILLED_LEASES: &str = "spilled_leases";

/// The links batches of a cell at a level that batches attempts whose
/// memory budget holds its pending work items: none in any other cell.
const HELD_LINKS_BATCHES: &str = "held_links_batches";

/// The revisit attempts of a Continuous crawl cell: none in any batch cell.
const REVISITS: &str = "revisits";

const fn b1(name: &'static str, unit: &'static str, happens: bool) -> Row {
    Row {
        name,
        family: "B1",
        unit,
        happens,
        valgrind: None,
    }
}

/// A cell's one crawl, the unit of what is read as the crawl ended.
const CRAWLS: &str = "crawls";
/// The pages of the cell that B4's benchmark runs again under Callgrind.
const CALLGRIND_PAGES: &str = "callgrind_pages";
/// The one crawl of that cell its run under Callgrind counts.
const CALLGRIND_CRAWLS: &str = "callgrind_crawls";

/// A hundredth of the instructions the pages B1's handled cell adds take,
/// the unit of `E1.handled_page_wire_share`, which reads as a percent.
const HANDLED_PAGE_HUNDREDTHS: &str = "handled_page_hundredths";

/// The clean-up's instructions per page, which B4's benchmark reads under
/// Callgrind in its own run: a figure that varies, so held within the
/// tolerance of a figure read under Valgrind (the register's ratchet).
const CLEAN_UP_INSTRUCTIONS: &str = "F1.clean_up_instructions";

/// The instructions of a crawl's selector compilations on an empty cache,
/// which B4's benchmark reads under Callgrind as it reads
/// [`CLEAN_UP_INSTRUCTIONS`], and holds within the same tolerance.
const SELECTOR_COMPILATION_INSTRUCTIONS: &str = "F1.selector_compilation_instructions";

/// The instructions of the generic set's build as a crawl's Filter lists
/// load, which B4's benchmark reads under Callgrind as it reads
/// [`CLEAN_UP_INSTRUCTIONS`], and holds within the same tolerance.
const GENERIC_SET_INSTRUCTIONS: &str = "F1.generic_set_instructions";

const fn b4(name: &'static str, unit: &'static str, happens: bool) -> Row {
    Row {
        name,
        family: "B4",
        unit,
        happens,
        valgrind: None,
    }
}

/// How `xtask counts` selects and runs rows.
#[derive(Clone, Copy, Eq, PartialEq)]
enum RunMode {
    /// Legacy counted rows (all `valgrind: None` rows).
    Default,
    /// Fast, cross-platform deterministic in-memory `CountedWork` + `CountingVfs`
    /// invariants (`runs_at = "counts_fast"`): zero Valgrind, zero `strace`.
    Fast,
    /// Deep Callgrind, DHAT (`bench` profile, including `B4`),
    /// `E1.handled_page_wire_share` (`GOODFETCH_CALLGRIND_NAMES`), and Linux
    /// `strace` cross-checks (`runs_at = "counts_deep"`).
    Deep,
    /// Legacy Valgrind-only mode (`--valgrind`).
    Valgrind,
}

/// Cargo build profile for a family's example binary.
#[derive(Clone, Copy, Eq, PartialEq)]
enum BuildProfile {
    /// Unoptimized `dev` profile (fast builds for `--fast` / `--strace`).
    Dev,
    /// Unified `--profile bench` build without `GOODFETCH_CALLGRIND_NAMES`
    /// (upgrades `B4` and other `--deep` Callgrind examples to `bench`).
    Bench,
    /// `--profile bench` in [`CALLGRIND_NAMES_FOLDER`] with
    /// `GOODFETCH_CALLGRIND_NAMES=1` for `E1.handled_page_wire_share`.
    BenchCallgrindNames,
}

#[derive(Default, clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI boolean flags (--fast, --deep, --valgrind, --strace, --prove) resolved into RunMode"
)]
pub(crate) struct Arguments {
    /// Only this family's rows (B1, B2, B3, B4).
    #[arg(long)]
    family: Option<String>,
    /// Only this path's rows (F1 to F6, C1 to C7, E1 to E6).
    #[arg(long)]
    path: Option<String>,
    /// Only this row, by its name in the register (F1.parses), each of its
    /// kinds for a row with a figure per kind (C3.commands).
    #[arg(long)]
    row: Option<String>,
    /// Has the benchmark do one extra unit of this row's work.
    #[arg(long, conflicts_with_all = ["prove", "prove_if_changed"])]
    plant: Option<String>,
    /// Plants one extra unit of each row's work in turn and fails unless
    /// each is caught, naming its row.
    #[arg(long, conflicts_with = "prove_if_changed")]
    prove: bool,
    /// Runs `--prove` only when counter-infrastructure inputs changed since
    /// `REV` (for example `origin/main`); skips cleanly when untouched.
    #[arg(long, value_name = "REV", conflicts_with_all = ["plant", "prove"])]
    prove_if_changed: Option<String>,
    /// Runs only fast, cross-platform deterministic in-memory `CountedWork`
    /// and `CountingVfs` invariants (`runs_at = "counts_fast"`): zero
    /// Valgrind, zero `strace`.
    #[arg(long, conflicts_with_all = ["deep", "valgrind", "strace"])]
    fast: bool,
    /// Runs deep Callgrind/DHAT checks under the unified `bench` profile
    /// (including `B4`), `E1.handled_page_wire_share`, and Linux `strace`
    /// cross-checks (`runs_at = "counts_deep"`).
    #[arg(long, conflicts_with_all = ["fast", "valgrind", "strace"])]
    deep: bool,
    /// Runs this executable as the family `<family>=<path>` names, in place
    /// of building its target.
    #[arg(long, value_name = "FAMILY=PATH", value_parser = named_executable)]
    executable: Vec<NamedExecutable>,
    /// Runs the rows read under Valgrind, in place of the counted ones.
    #[arg(long, conflicts_with = "executable")]
    valgrind: bool,
    /// Runs B1 and B2 under `strace`, in place of the counted rows, and fails
    /// when what it sees of the opens, folders and syncs the counters count
    /// differs from them.
    #[arg(long, conflicts_with_all = ["valgrind", "fast", "deep", "plant", "path", "row"])]
    strace: bool,
    /// With `--strace`, has the benchmark do one raw unit of this work
    /// (`open`, `directory`, `sync`) beside its counted function.
    #[arg(long, requires = "strace", conflicts_with_all = ["prove", "prove_if_changed"])]
    bypass: Option<String>,
    /// Lets each benchmark run at most this many Callgrind processes at
    /// once, below its own bound of half the cores, at most eight; without
    /// it, `GOODFETCH_COUNTS_CALLGRIND_AT_ONCE` sets it.
    #[arg(long, value_name = "N")]
    callgrind_at_once: Option<NonZeroUsize>,
}

/// One `--executable` value: the family it runs as, and its path.
#[derive(Clone, Debug)]
struct NamedExecutable {
    family: String,
    path: PathBuf,
}

/// Reads `FAMILY=PATH`, refusing a value with no `=`.
fn named_executable(value: &str) -> Result<NamedExecutable, String> {
    let (family, path) = value
        .split_once('=')
        .ok_or_else(|| format!("`{value}` is no FAMILY=PATH"))?;
    Ok(NamedExecutable {
        family: family.to_owned(),
        path: PathBuf::from(path),
    })
}

/// The cell that runs with every default feature on.
const DEFAULT_CELL: &str = "default";

/// One line a benchmark prints: what one cell of it counted.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Cell {
    /// `default`, or the feature it runs with off.
    #[serde(rename = "cell")]
    name: String,
    /// The units of each outcome.
    units: BTreeMap<String, u64>,
    /// Each row's whole count.
    counts: BTreeMap<String, u64>,
    /// Optional baseline units `N1` from a shorter point on the same affine
    /// curve `C(N) = a + b*N`, used with `baseline_counts` to evaluate
    /// `Scaling::MarginalSlope` as `(C(N2) - C(N1)) / (N2 - N1)`.
    #[serde(default)]
    baseline_units: BTreeMap<String, u64>,
    /// Optional baseline counts `C(N1)` paired with `baseline_units`.
    #[serde(default)]
    baseline_counts: BTreeMap<String, u64>,
    /// Optional multi-trial Callgrind samples (for example median-of-3 runs
    /// for `adblock` hash-seeded rows): when non-empty for a row, `verdict`
    /// judges the median sample rather than worst-of-N.
    #[serde(default)]
    samples: BTreeMap<String, Vec<u64>>,
    /// The files a counting VFS opened, whose syncs it counts: what
    /// `--strace` holds its syncs to.
    #[serde(default)]
    vfs_files: Vec<PathBuf>,
    /// The syncs of those files the benchmark's own setup did through a
    /// counting VFS of its own: no row's work, and no bypass either.
    #[serde(default)]
    setup_syncs: u64,
}

pub(crate) fn run(arguments: &Arguments, environment: &Environment) -> Result<ExitCode> {
    // A cap that is no whole number of 1 or more fails before anything runs.
    arguments.callgrind_at_once(environment)?;
    let ProveDecision::Run {
        prove: should_prove,
    } = arguments.resolve_prove(environment)?
    else {
        return Ok(ExitCode::SUCCESS);
    };
    if arguments.strace {
        return strace::run(arguments, should_prove, environment);
    }
    let mode = arguments.mode();
    let root = environment.root.as_path();
    let register = QualityRegister::read(root)?;
    let uncounted = uncounted(&register, arguments, mode);
    if !uncounted.is_empty() {
        return Ok(check::report(&uncounted));
    }
    let rows = select_rows(arguments, mode, &register);
    let not_run_yet: Vec<&NotRunYet> = NOT_RUN_YET
        .iter()
        .filter(|_| matches!(mode, RunMode::Default | RunMode::Fast))
        .filter(|row| arguments.selects_row(row.family, row.name))
        .collect();
    if rows.is_empty() && not_run_yet.is_empty() {
        bail!("no counted row matches the family, path and row asked for");
    }
    if let Some(planted) = &arguments.plant
        && !rows.iter().any(|row| row.name == planted)
    {
        if let Some(row) = not_run_yet.iter().find(|row| row.name == planted) {
            bail!("{planted} has not run yet: {} builds its path", row.builder);
        }
        bail!("{planted} is no counted row of what runs");
    }
    let unheld = unheld(&rows, &register);
    if !unheld.is_empty() {
        return Ok(check::report(&unheld));
    }
    for row in &not_run_yet {
        let limit = match register.limit(row.name, row.family, DEFAULT_CELL) {
            Some(limit) => format!("limit {limit}"),
            None if !row.capped => "a ratchet with no figure yet".to_owned(),
            None => bail!("the Quality register has no row {}", row.name),
        };
        output::line(&format!(
            "{}: not run yet, {limit}, until {} builds its path",
            row.name, row.builder
        ));
    }
    let executables = arguments.executables(environment, &rows, mode, &register)?;
    if should_prove {
        return prove(&rows, &executables, &register, arguments, environment);
    }
    let mut findings = run_selected_rows(
        &rows,
        &not_run_yet,
        &executables,
        &register,
        arguments,
        environment,
    )?;
    if arguments.should_run_deep_strace(mode)
        && strace::run(arguments, false, environment)? != ExitCode::SUCCESS
    {
        findings.push(Finding::new(
            "strace-failed",
            "strace",
            "`xtask counts --deep` Linux strace cross-check failed",
        ));
    }
    Ok(check::report(&findings))
}

/// Whether `xtask counts` should skip altogether (conditional `--prove-if-changed`
/// with no counter-infrastructure edits) or run with or without `--prove`.
enum ProveDecision {
    Skip,
    Run { prove: bool },
}

/// Whether `path` (repository-relative, forward-slash separated) is part of the
/// counter infrastructure whose edits require running `--prove`.
pub(crate) fn is_counter_infra_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/");
    normalized.starts_with("crates/goodfetch-counted-work/")
        || normalized.starts_with("crates/goodfetch-test-support/src/callgrind")
        || normalized.starts_with("crates/goodfetch-test-support/src/counting_vfs")
        || normalized.starts_with("crates/goodfetch-engine/benches/")
        || normalized.starts_with("crates/goodfetch-engine/examples/support/")
        || normalized.starts_with("xtask/src/counts")
        || normalized.ends_with("/examples/counts.rs")
        || normalized.ends_with("/examples/counts-extraction.rs")
}

fn changed_files_since(root: &Path, base: &str) -> Result<Vec<String>> {
    let range = format!("{base}...HEAD");
    let output = Command::new("git")
        .args(["diff", "--name-only", &range])
        .current_dir(root)
        .output()
        .with_context(|| format!("running git diff --name-only {range}"))?;
    if !output.status.success() {
        bail!(
            "git diff --name-only {range} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

fn select_rows<'a>(
    arguments: &Arguments,
    mode: RunMode,
    register: &QualityRegister,
) -> Vec<&'a Row> {
    ROWS.iter()
        .filter(|row| arguments.selects_row(row.family, row.name))
        .filter(|row| match mode {
            RunMode::Default => row.valgrind.is_none(),
            RunMode::Valgrind => row.valgrind.is_some(),
            RunMode::Fast => {
                row.valgrind.is_none()
                    && register
                        .resolve_counted(row.name)
                        .is_none_or(|(reg, _)| reg.is_runs_at(RunsAt::CountsFast))
            }
            RunMode::Deep => register
                .resolve_counted(row.name)
                .is_none_or(|(reg, _)| reg.is_runs_at(RunsAt::CountsDeep)),
        })
        .collect()
}

/// Key for built executables: a family may need distinct binaries in `--deep`
/// (its normal `bench` example for Callgrind prepares and its
/// `GOODFETCH_CALLGRIND_NAMES` example for `E1.handled_page_wire_share`).
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct ExecutableKey {
    family: &'static str,
    valgrind_example: bool,
}

/// Pure build plan for `Arguments::executables`: pre-supplied `--executable`
/// overrides, `Dev` examples, Build 1 (`BenchCallgrindNames`), Build 2
/// (unified `--profile bench` batch), and post-Build-2 merged Valgrind
/// benchmark `--no-run` prebuilds.
#[derive(Default)]
struct BuildPlan {
    supplied: BTreeMap<ExecutableKey, PathBuf>,
    dev_families: Vec<&'static Family>,
    valgrind_example_families: Vec<&'static Family>,
    bench_families: Vec<&'static Family>,
    valgrind_bench_prebuilds: Vec<(&'static Family, Vec<&'static str>)>,
}

/// Minimum core budget required before splitting Build 1 and Build 2 into two
/// concurrent Cargo invocations. At >= 8 cores (including Lane M's 8 cores),
/// running the Valgrind example build and bench batch concurrently overlaps
/// compilation and thin-LTO linking without oversubscribing.
const MIN_CORES_FOR_PARALLEL_CARGO_BUILDS: usize = 8;

/// Splits the available Cargo job budget evenly across Build 1 and Build 2 when
/// the total budget is at least `MIN_CORES_FOR_PARALLEL_CARGO_BUILDS` (8),
/// returning `None` below that threshold so callers run Build 2 then Build 1
/// sequentially at full width.
fn parallel_cargo_build_jobs(
    cargo_build_jobs_env: Option<&str>,
    gate_cores: Option<usize>,
    available_parallelism: usize,
) -> Option<usize> {
    let parsed_env = cargo_build_jobs_env
        .map(str::trim)
        .and_then(|raw| raw.parse::<usize>().ok())
        .filter(|&jobs| jobs > 0);
    let total = match (parsed_env, gate_cores) {
        (Some(env_jobs), Some(cores)) => env_jobs.min(cores),
        (Some(env_jobs), None) => env_jobs,
        (None, Some(cores)) => cores,
        (None, None) => available_parallelism.max(1),
    };
    if total < MIN_CORES_FOR_PARALLEL_CARGO_BUILDS {
        return None;
    }
    Some((total / 2).max(1))
}

fn concurrent_cargo_build_jobs(environment: &Environment) -> Option<usize> {
    let env_jobs = std::env::var("CARGO_BUILD_JOBS").ok();
    let available = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    parallel_cargo_build_jobs(env_jobs.as_deref(), environment.gate_cores, available)
}

type BuiltExecutables = Vec<(&'static str, PathBuf)>;

fn build_valgrind_and_bench_targets(
    valgrind_example_families: &[&'static Family],
    bench_families: &[&'static Family],
    environment: &Environment,
) -> Result<(BuiltExecutables, BuiltExecutables)> {
    let has_valgrind_examples = !valgrind_example_families.is_empty();
    let has_bench_batch = !bench_families.is_empty();
    match (has_valgrind_examples, has_bench_batch) {
        (true, true) => {
            let callgrind_names_dir =
                crate::metadata::target_directory(&environment.cargo, &environment.root)?
                    .join(CALLGRIND_NAMES_FOLDER);
            if let Some(per_build_jobs) = concurrent_cargo_build_jobs(environment) {
                run_parallel_builds(
                    |cancel| {
                        build_valgrind_examples(
                            valgrind_example_families,
                            &callgrind_names_dir,
                            Some(per_build_jobs),
                            environment,
                            cancel,
                        )
                    },
                    |cancel| {
                        build_bench_batch(bench_families, Some(per_build_jobs), environment, cancel)
                    },
                )
            } else {
                let never_cancel = AtomicBool::new(false);
                let bench_built =
                    build_bench_batch(bench_families, None, environment, &never_cancel)?;
                let valgrind_built = build_valgrind_examples(
                    valgrind_example_families,
                    &callgrind_names_dir,
                    None,
                    environment,
                    &never_cancel,
                )?;
                Ok((valgrind_built, bench_built))
            }
        }
        (true, false) => {
            let callgrind_names_dir =
                crate::metadata::target_directory(&environment.cargo, &environment.root)?
                    .join(CALLGRIND_NAMES_FOLDER);
            let never_cancel = AtomicBool::new(false);
            Ok((
                build_valgrind_examples(
                    valgrind_example_families,
                    &callgrind_names_dir,
                    None,
                    environment,
                    &never_cancel,
                )?,
                Vec::new(),
            ))
        }
        (false, true) => {
            let never_cancel = AtomicBool::new(false);
            Ok((
                Vec::new(),
                build_bench_batch(bench_families, None, environment, &never_cancel)?,
            ))
        }
        (false, false) => Ok((Vec::new(), Vec::new())),
    }
}

fn run_selected_rows(
    rows: &[&Row],
    not_run_yet: &[&NotRunYet],
    executables: &BTreeMap<ExecutableKey, PathBuf>,
    register: &QualityRegister,
    arguments: &Arguments,
    environment: &Environment,
) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    let mut groups: Vec<(&'static str, RowBucket)> = rows
        .iter()
        .map(|row| (row.family, RowBucket::of(row)))
        .collect();
    groups.sort_unstable();
    groups.dedup();
    for (family, bucket) in groups {
        let of_group: Vec<&Row> = rows
            .iter()
            .copied()
            .filter(|row| row.family == family && RowBucket::of(row) == bucket)
            // A plant's run answers for what it planted: it counts no other
            // row Valgrind would have to run for.
            .filter(|row| {
                arguments
                    .plant
                    .as_deref()
                    .is_none_or(|plant| plant == row.name)
            })
            .collect();
        let plant = arguments
            .plant
            .as_deref()
            .filter(|planted| of_group.iter().any(|row| row.name == *planted));
        let cells = bucket_cells(
            family,
            bucket,
            &of_group,
            executables,
            plant,
            arguments,
            environment,
        )?;
        let verdict_mode = if plant.is_some() {
            VerdictMode::Prove
        } else {
            VerdictMode::Normal
        };
        findings.extend(verdict(&of_group, &cells, register, verdict_mode)?);
        if bucket == RowBucket::Example {
            findings.extend(
                not_run_yet
                    .iter()
                    .filter(|row| row.family == family)
                    .filter_map(|row| done_though_not_run(row, &cells)),
            );
        }
    }
    Ok(findings)
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
enum RowBucket {
    Example,
    ValgrindExample,
    ValgrindBenchmark,
}

impl RowBucket {
    fn of(row: &Row) -> Self {
        match row.valgrind {
            None => Self::Example,
            Some(UnderValgrind::Example) => Self::ValgrindExample,
            Some(UnderValgrind::Benchmark(_)) => Self::ValgrindBenchmark,
        }
    }
}

/// Each enforced row of the register's counted work, of a family and name
/// this run asks for, that [`ROWS`] has no counter for: it would go uncounted
/// and pass.
fn uncounted(register: &QualityRegister, arguments: &Arguments, mode: RunMode) -> Vec<Finding> {
    let runs_at = match mode {
        RunMode::Fast => Some(RunsAt::CountsFast),
        RunMode::Deep => Some(RunsAt::CountsDeep),
        RunMode::Default | RunMode::Valgrind => None,
    };
    register
        .uncounted_enforced_row_ids(
            runs_at,
            |family, id| arguments.selects_row(family, id),
            |name| ROWS.iter().any(|counter| counter.name == name),
        )
        .into_iter()
        .map(|id| {
            Finding::new(
                "row-without-counter",
                id,
                "the register enforces this row, and `xtask counts`' ROWS has no counter for it",
            )
        })
        .collect()
}

/// Each of `rows`, the counters this run reads, that no row of the register
/// holds.
fn unheld(rows: &[&Row], register: &QualityRegister) -> Vec<Finding> {
    rows.iter()
        .filter(|counter| !register.holds_counter(counter.name))
        .map(|counter| {
            Finding::new(
                "counter-without-row",
                counter.name,
                "`xtask counts`' ROWS counts this row, and the Quality register holds no row of it",
            )
        })
        .collect()
}

/// Plants one extra unit of each of `rows`' work in turn and fails each
/// counter that does not see it.
fn prove(
    rows: &[&Row],
    executables: &BTreeMap<ExecutableKey, PathBuf>,
    register: &QualityRegister,
    arguments: &Arguments,
    environment: &Environment,
) -> Result<ExitCode> {
    let mut findings = Vec::new();
    // A Valgrind benchmark plant does the same work whichever row it names, so
    // one run of a family's targets proves all its rows.
    let mut planted: BTreeMap<(&str, RowBucket), Vec<Cell>> = BTreeMap::new();
    for row in rows {
        let bucket = RowBucket::of(row);
        let key = (row.family, bucket);
        if !planted.contains_key(&key) || bucket != RowBucket::ValgrindBenchmark {
            let cells = bucket_cells(
                row.family,
                bucket,
                rows,
                executables,
                Some(row.name),
                arguments,
                environment,
            )?;
            planted.insert(key, cells);
        }
        let caught = verdict(&[row], &planted[&key], register, VerdictMode::Prove)?
            .iter()
            .any(|finding| finding.kind == "over-limit" && finding.subject == row.name);
        output::line(&format!(
            "{}: one planted unit {}",
            row.name,
            if caught { "fails" } else { "passes unseen" }
        ));
        if !caught {
            findings.push(Finding::new(
                "counter-blind",
                row.name,
                "one planted unit of its work did not fail it",
            ));
        }
    }
    Ok(check::report(&findings))
}

/// What `family`'s rows in `bucket` counted, each extra unit of `plant` done.
fn bucket_cells(
    family: &str,
    bucket: RowBucket,
    rows: &[&Row],
    executables: &BTreeMap<ExecutableKey, PathBuf>,
    plant: Option<&str>,
    arguments: &Arguments,
    environment: &Environment,
) -> Result<Vec<Cell>> {
    let at_once = arguments.callgrind_at_once(environment)?;
    let fast = arguments.mode() == RunMode::Fast;
    match bucket {
        RowBucket::Example => {
            let executable = &executables[&ExecutableKey {
                family: family_static(family)?,
                valgrind_example: false,
            }];
            cells(executable, plant, false, fast, at_once)
        }
        RowBucket::ValgrindExample => {
            let executable = &executables[&ExecutableKey {
                family: family_static(family)?,
                valgrind_example: true,
            }];
            cells(executable, plant, true, false, at_once)
        }
        RowBucket::ValgrindBenchmark => valgrind_cells(family, rows, plant, environment),
    }
}

fn family_static(family: &str) -> Result<&'static str> {
    FAMILIES
        .iter()
        .find(|of| of.name == family)
        .map(|of| of.name)
        .with_context(|| format!("no family {family}"))
}

/// Runs `family`'s Valgrind targets for `rows` and answers each cell's
/// figures, as a counted benchmark prints its own.
fn valgrind_cells(
    family: &str,
    rows: &[&Row],
    plant: Option<&str>,
    environment: &Environment,
) -> Result<Vec<Cell>> {
    let Some(of_family) = FAMILIES.iter().find(|of| of.name == family) else {
        bail!("no family {family}");
    };
    let Some(benchmark) = &of_family.valgrind else {
        bail!("the family {family} has no benchmark under Valgrind");
    };
    let figures: Vec<(&Row, ValgrindFigure)> = rows
        .iter()
        .filter(|row| row.family == family)
        .filter_map(|row| match row.valgrind {
            Some(UnderValgrind::Benchmark(figure)) => Some((*row, figure)),
            Some(UnderValgrind::Example) | None => None,
        })
        .collect();
    let mut targets: Vec<&str> = figures.iter().map(|(_, figure)| figure.target).collect();
    targets.sort_unstable();
    targets.dedup();
    let mut measured = Vec::new();
    for target in targets {
        measured.extend(run_valgrind_target(
            of_family,
            benchmark,
            target,
            plant,
            environment,
        )?);
    }
    let read = |target: &str, id: String, figure: Figure| {
        let end = format!("{}/{id}", benchmark.function);
        measured
            .iter()
            .find(|one: &&Measured| {
                one.figure == figure
                    && one.subject.ends_with(&end)
                    && one.subject.contains(&format!("/{target}::"))
            })
            .and_then(Measured::head_value)
    };
    Ok(benchmark
        .cells
        .iter()
        .map(|(name, suffix)| Cell {
            name: (*name).to_owned(),
            units: BTreeMap::from([("messages".to_owned(), benchmark.units)]),
            counts: figures
                .iter()
                .filter(|(_, figure)| figure.transport.matches_cell(name))
                .filter_map(|(row, figure)| {
                    let scenario = read(
                        figure.target,
                        format!("{}{suffix}", figure.scenario),
                        figure.figure,
                    )?;
                    let empty = read(
                        figure.target,
                        format!("{}{suffix}", benchmark.empty),
                        figure.figure,
                    )?;
                    Some((row.name.to_owned(), scenario.saturating_sub(empty)))
                })
                .collect(),
            baseline_units: BTreeMap::new(),
            baseline_counts: BTreeMap::new(),
            samples: BTreeMap::new(),
            vfs_files: Vec::new(),
            setup_syncs: 0,
        })
        .collect())
}

fn gungraun_home_dir(root: &Path) -> Result<PathBuf> {
    // Absolute: `cargo bench` runs the benchmark in its package's folder,
    // where a relative path would make a `target/` of the package's own.
    std::path::absolute(root.join(VALGRIND_OUT).join("gungraun"))
        .context("resolving gungraun's folder")
}

/// The merged `cargo bench --no-run` command that prebuilds all selected
/// Valgrind bench `targets` for `family` in one Cargo invocation after Build 2,
/// using the exact same package selection (`family.package` +
/// [`BENCH_FEATURE_UNIFIER_PACKAGE`]) and `bench` profile (`codegen-units = 1`,
/// `lto = "thin"`) as [`valgrind_bench_command`].
fn valgrind_bench_prebuild_command(
    family: &Family,
    targets: &[&str],
    gungraun_home: &Path,
    root: &Path,
    cargo: &OsStr,
) -> Command {
    let mut command = crate::child_cargo::command(cargo);
    command.args([
        "bench",
        "--locked",
        "--package",
        family.package,
        "--package",
        BENCH_FEATURE_UNIFIER_PACKAGE,
    ]);
    for target in targets {
        command.args(["--bench", target]);
    }
    command
        .arg("--no-run")
        .current_dir(root)
        .env("GUNGRAUN_HOME", gungraun_home)
        // Its rows are read in the build `just perf` measures, with the
        // wire's functions inlined, whatever the shell exports.
        .env_remove(CALLGRIND_NAMES_VARIABLE)
        .stderr(Stdio::inherit());
    command
}

/// Prebuilds all selected Valgrind bench `targets` for `family` in one merged
/// `cargo bench --no-run` invocation before Valgrind measurements start, so
/// `heap` and `instructions` compile and thin-LTO-link in parallel instead of
/// sequentially inside [`valgrind_cells`].
fn prebuild_valgrind_benches(
    family: &Family,
    targets: &[&str],
    environment: &Environment,
) -> Result<()> {
    if targets.is_empty() {
        return Ok(());
    }
    let gungraun_home = gungraun_home_dir(&environment.root)?;
    let label = targets.join(", ");
    let status = valgrind_bench_prebuild_command(
        family,
        targets,
        &gungraun_home,
        &environment.root,
        &environment.cargo,
    )
    .status()
    .with_context(|| {
        format!(
            "prebuilding {}'s Valgrind benchmarks ({label})",
            family.name
        )
    })?;
    if !status.success() {
        bail!(
            "prebuilding {}'s Valgrind benchmarks ({label}) failed",
            family.name
        );
    }
    Ok(())
}

/// The `cargo bench` command that runs one Valgrind target's benchmark for
/// `family`, unifying Cargo features with [`BENCH_FEATURE_UNIFIER_PACKAGE`]
/// so `sccache` shares compiled dependencies with B1/B4's `bench`-profile
/// example builds (#3411).
fn valgrind_bench_command(
    family: &Family,
    benchmark: &ValgrindBenchmark,
    target: &str,
    plant: Option<&str>,
    gungraun_home: &Path,
    root: &Path,
    cargo: &OsStr,
) -> Command {
    let mut command = crate::child_cargo::command(cargo);
    command
        .args([
            "bench",
            "--locked",
            "--package",
            family.package,
            "--package",
            BENCH_FEATURE_UNIFIER_PACKAGE,
        ])
        .args(["--bench", target, "--"])
        .arg(format!("*::{}::*", benchmark.function))
        .current_dir(root)
        .env("GUNGRAUN_HOME", gungraun_home)
        // Its rows are read in the build `just perf` measures, with the
        // wire's functions inlined, whatever the shell exports.
        .env_remove(CALLGRIND_NAMES_VARIABLE)
        .stderr(Stdio::inherit());
    if let Some(plant) = plant {
        command.env(PLANT_VARIABLE, plant);
    }
    command
}

/// Runs one Valgrind target's benchmark, each extra unit of `plant` done, and
/// answers its figures.
fn run_valgrind_target(
    family: &Family,
    benchmark: &ValgrindBenchmark,
    target: &str,
    plant: Option<&str>,
    environment: &Environment,
) -> Result<Vec<Measured>> {
    let out = environment.root.join(VALGRIND_OUT);
    std::fs::create_dir_all(&out).with_context(|| format!("creating {}", out.display()))?;
    let report = out.join(format!("{}-{target}.jsonl", family.name));
    std::fs::File::create(&report).with_context(|| format!("creating {}", report.display()))?;
    let gungraun_home = gungraun_home_dir(&environment.root)?;
    let mut command = valgrind_bench_command(
        family,
        benchmark,
        target,
        plant,
        &gungraun_home,
        &environment.root,
        &environment.cargo,
    );
    let status = perf::gungraun_output(&mut command, &report)?
        .status()
        .with_context(|| format!("running {}'s {target} benchmark", family.name))?;
    if !status.success() {
        bail!("{}'s {target} benchmark failed", family.name);
    }
    perf::read_gungraun_summaries(&[&report])
}

impl Arguments {
    fn resolve_prove(&self, environment: &Environment) -> Result<ProveDecision> {
        if self.prove {
            return Ok(ProveDecision::Run { prove: true });
        }
        let Some(base) = &self.prove_if_changed else {
            return Ok(ProveDecision::Run { prove: false });
        };
        let changed = changed_files_since(&environment.root, base)?;
        if changed.iter().any(|path| is_counter_infra_path(path)) {
            return Ok(ProveDecision::Run { prove: true });
        }
        output::line(&format!(
            "counts: skipping --prove (no counter-infrastructure inputs changed since {base})"
        ));
        Ok(ProveDecision::Skip)
    }

    fn should_run_deep_strace(&self, mode: RunMode) -> bool {
        cfg!(target_os = "linux")
            && mode == RunMode::Deep
            && self.executable.is_empty()
            && self.path.is_none()
            && self.row.is_none()
            && self.plant.is_none()
            && self
                .family
                .as_deref()
                .is_none_or(|family| family == "B1" || family == "B2")
    }

    fn mode(&self) -> RunMode {
        if self.fast {
            RunMode::Fast
        } else if self.deep {
            RunMode::Deep
        } else if self.valgrind {
            RunMode::Valgrind
        } else {
            RunMode::Default
        }
    }

    /// Whether this run selects `family` by `--executable` (any family when
    /// none is named) as well as `--family`, `--path` and `--row`.
    fn selects_row(&self, family: &str, name: &str) -> bool {
        (self.executable.is_empty() || self.executable.iter().any(|named| named.family == family))
            && self.asks_for(family, name)
    }

    /// Whether the family, path and row asked for hold the row `name` of
    /// `family`.
    fn asks_for(&self, family: &str, name: &str) -> bool {
        self.family.as_deref().is_none_or(|asked| asked == family)
            && self
                .path
                .as_deref()
                .is_none_or(|path| name.split('.').next() == Some(path))
            && self.row.as_deref().is_none_or(|asked| {
                asked == name
                    || name
                        .strip_prefix(asked)
                        .is_some_and(|kind| kind.starts_with('.'))
            })
    }

    /// The families that `--strace` runs for these arguments.
    fn strace_families(&self) -> Result<Vec<&'static Family>> {
        let families: Vec<&'static Family> = FAMILIES
            .iter()
            .filter(|family| !family.bypasses.is_empty())
            .filter(|family| {
                self.family
                    .as_deref()
                    .is_none_or(|asked| asked == family.name)
            })
            // A family named by its executable is what this run asks for.
            .filter(|family| {
                self.executable.is_empty()
                    || self
                        .executable
                        .iter()
                        .any(|named| named.family == family.name)
            })
            .collect();
        if families.is_empty() {
            bail!("no family the strace cell runs matches the family asked for");
        }
        Ok(families)
    }

    /// The executable for `family`: the one `--executable` names, else its
    /// built target.
    fn executable_for(
        &self,
        family: &Family,
        profile: BuildProfile,
        environment: &Environment,
    ) -> Result<PathBuf> {
        match self
            .executable
            .iter()
            .find(|named| named.family == family.name)
        {
            Some(named) => Ok(environment.path(&named.path)),
            None => build(family, profile, environment),
        }
    }

    /// Pure build plan for this run: pre-supplied `--executable` overrides,
    /// `Dev` examples, Build 1 (`BenchCallgrindNames`), Build 2 (unified
    /// `--profile bench`), and post-Build-2 merged Valgrind benchmark prebuilds.
    fn build_plan(&self, rows: &[&Row], mode: RunMode, register: &QualityRegister) -> BuildPlan {
        let mut plan = BuildPlan::default();
        for family in &FAMILIES {
            let needs_example = rows
                .iter()
                .any(|row| row.family == family.name && row.valgrind.is_none());
            if needs_example {
                let family_has_deep = rows.iter().any(|row| {
                    row.family == family.name
                        && row.valgrind.is_none()
                        && register
                            .resolve_counted(row.name)
                            .is_some_and(|(reg, _)| reg.is_runs_at(RunsAt::CountsDeep))
                });
                let profile = if mode == RunMode::Deep
                    || (mode == RunMode::Default && family.name == "B4" && family_has_deep)
                {
                    BuildProfile::Bench
                } else {
                    BuildProfile::Dev
                };
                if let Some(named) = self
                    .executable
                    .iter()
                    .find(|named| named.family == family.name)
                {
                    plan.supplied.insert(
                        ExecutableKey {
                            family: family.name,
                            valgrind_example: false,
                        },
                        named.path.clone(),
                    );
                } else if profile == BuildProfile::Bench {
                    plan.bench_families.push(family);
                } else {
                    plan.dev_families.push(family);
                }
            }
            let needs_valgrind_example = rows.iter().any(|row| {
                row.family == family.name && matches!(row.valgrind, Some(UnderValgrind::Example))
            });
            if needs_valgrind_example {
                if let Some(named) = self
                    .executable
                    .iter()
                    .find(|named| named.family == family.name)
                {
                    plan.supplied.insert(
                        ExecutableKey {
                            family: family.name,
                            valgrind_example: true,
                        },
                        named.path.clone(),
                    );
                } else {
                    plan.valgrind_example_families.push(family);
                }
            }
            if family.valgrind.is_some() {
                let mut targets: Vec<&'static str> = rows
                    .iter()
                    .filter(|row| row.family == family.name)
                    .filter(|row| self.plant.as_deref().is_none_or(|plant| plant == row.name))
                    .filter_map(|row| match row.valgrind {
                        Some(UnderValgrind::Benchmark(figure)) => Some(figure.target),
                        Some(UnderValgrind::Example) | None => None,
                    })
                    .collect();
                targets.sort_unstable();
                targets.dedup();
                if !targets.is_empty() {
                    plan.valgrind_bench_prebuilds.push((family, targets));
                }
            }
        }
        plan
    }

    /// Each family's executable that this run runs: the one `--executable`
    /// names, else its built target. In `--deep` (and for `B4`'s Callgrind
    /// rows), Build 1 (`BenchCallgrindNames` for `E1.handled_page_wire_share`
    /// in `target/goodfetch_callgrind_names`) and Build 2 (the unified
    /// `cargo build --profile bench` batch across families) run concurrently
    /// with split `CARGO_BUILD_JOBS` and fail-fast sibling cancellation; after
    /// they join, any selected `UnderValgrind::Benchmark` targets (such as
    /// `B3`'s `heap` and `instructions`) prebuild together in one merged
    /// `cargo bench --no-run` command before Valgrind measurements start.
    fn executables(
        &self,
        environment: &Environment,
        rows: &[&Row],
        mode: RunMode,
        register: &QualityRegister,
    ) -> Result<BTreeMap<ExecutableKey, PathBuf>> {
        let plan = self.build_plan(rows, mode, register);
        let mut executables: BTreeMap<ExecutableKey, PathBuf> = plan
            .supplied
            .into_iter()
            .map(|(key, path)| (key, environment.path(&path)))
            .collect();
        for family in &plan.dev_families {
            let executable = build(family, BuildProfile::Dev, environment)?;
            executables.insert(
                ExecutableKey {
                    family: family.name,
                    valgrind_example: false,
                },
                executable,
            );
        }
        let (valgrind_built, bench_built) = build_valgrind_and_bench_targets(
            &plan.valgrind_example_families,
            &plan.bench_families,
            environment,
        )?;
        for (family_name, executable) in valgrind_built {
            executables.insert(
                ExecutableKey {
                    family: family_name,
                    valgrind_example: true,
                },
                executable,
            );
        }
        for (family_name, executable) in bench_built {
            executables.insert(
                ExecutableKey {
                    family: family_name,
                    valgrind_example: false,
                },
                executable,
            );
        }
        for (family, targets) in &plan.valgrind_bench_prebuilds {
            prebuild_valgrind_benches(family, targets, environment)?;
        }
        Ok(executables)
    }

    /// The cap on the Callgrind processes a benchmark runs at once:
    /// `--callgrind-at-once`, else `GOODFETCH_COUNTS_CALLGRIND_AT_ONCE`, else
    /// none. Read before anything runs, so a value that is no whole number of 1
    /// or more fails the run before it starts.
    fn callgrind_at_once(&self, environment: &Environment) -> Result<Option<NonZeroUsize>> {
        if self.callgrind_at_once.is_some() {
            return Ok(self.callgrind_at_once);
        }
        let Some(value) = &environment.callgrind_at_once else {
            return Ok(None);
        };
        match value.to_str().and_then(|text| text.parse().ok()) {
            Some(cap) => Ok(Some(cap)),
            None => bail!(
                "{CALLGRIND_AT_ONCE_VARIABLE} is `{}`, not a whole number of 1 or more",
                value.to_string_lossy()
            ),
        }
    }
}

/// A finding when a cell did the work of `row`, which says it has not run: the
/// ticket that builds its path gives it its limit's verdict by moving it.
fn done_though_not_run(row: &NotRunYet, cells: &[Cell]) -> Option<Finding> {
    let (cell, count) = cells.iter().find_map(|cell| {
        let count = *cell.counts.get(row.name)?;
        (count > 0).then_some((cell, count))
    })?;
    Some(Finding::new(
        "row-listed-as-not-run",
        row.name,
        format!(
            "the cell `{}` counted {count} of its work: move it to `ROWS` in `xtask counts`",
            cell.name
        ),
    ))
}

/// Runs two independent build tasks concurrently with shared fail-fast
/// cancellation (`cancel`). If either fails, `cancel` is signalled immediately
/// so the sibling aborts and kills its child process group; when both return
/// errors, any non-cancellation (root) error takes precedence over a sibling's
/// cancellation error.
fn run_parallel_builds<T1, T2, F1, F2>(first: F1, second: F2) -> Result<(T1, T2)>
where
    T1: Send,
    T2: Send,
    F1: FnOnce(&AtomicBool) -> Result<T1> + Send,
    F2: FnOnce(&AtomicBool) -> Result<T2> + Send,
{
    let cancel = AtomicBool::new(false);
    let (res1, res2) = std::thread::scope(|scope| {
        let cancel_ref = &cancel;
        let first_handle =
            scope.spawn(move || child_cargo::record_cancel_on_err(cancel_ref, first(cancel_ref)));
        let second_handle =
            scope.spawn(move || child_cargo::record_cancel_on_err(cancel_ref, second(cancel_ref)));
        let first_result = first_handle
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let second_result = second_handle
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        (first_result, second_result)
    });
    match (res1, res2) {
        (Ok(v1), Ok(v2)) => Ok((v1, v2)),
        (Err(e1), Ok(_)) => Err(e1),
        (Ok(_), Err(e2)) => Err(e2),
        (Err(e1), Err(e2)) => {
            if child_cargo::is_cancelled_error(&e1) && !child_cargo::is_cancelled_error(&e2) {
                Err(e2)
            } else {
                Err(e1)
            }
        }
    }
}

/// Runs `command`, streaming its stdout on a reader thread while waiting with
/// fail-fast sibling cancellation (`cancel`). On Unix, each child runs in its
/// own process group so cancellation kills the entire process tree cleanly.
fn run_cancellable_stdout(
    command: &mut Command,
    cancel: &AtomicBool,
    what: &str,
) -> Result<(ExitStatus, Vec<u8>)> {
    if cancel.load(Ordering::Acquire) {
        return Err(anyhow::Error::new(child_cargo::CancelledError(
            what.to_owned(),
        )));
    }
    child_cargo::set_own_process_group(command);
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("{what}: starting"))?;
    let mut stdout = child.stdout.take().expect("invariant: stdout is piped");
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).map(|_| buf)
    });
    let status = match child_cargo::wait_cancellable(&mut child, cancel, what) {
        Ok(status) => status,
        Err(err) => {
            // On Unix, `wait_cancellable` already sent `SIGKILL` to the child's
            // entire process group so stdout hits EOF immediately and joining
            // finishes promptly. On non-Unix, a grandchild may still hold the
            // pipe open after `child.kill()`, so detach the reader to keep
            // fail-fast cancellation non-blocking.
            #[cfg(unix)]
            {
                let _ = reader.join();
            }
            #[cfg(not(unix))]
            drop(reader);
            return Err(err);
        }
    };
    let bytes = reader
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        .with_context(|| format!("{what}: reading stdout"))?;
    Ok((status, bytes))
}

/// Builds every `BuildProfile::BenchCallgrindNames` family in `families`
/// inside the pre-resolved `callgrind_names_dir` target directory.
fn build_valgrind_examples(
    families: &[&'static Family],
    callgrind_names_dir: &Path,
    cargo_build_jobs: Option<usize>,
    environment: &Environment,
    cancel: &AtomicBool,
) -> Result<Vec<(&'static str, PathBuf)>> {
    let mut results = Vec::with_capacity(families.len());
    for family in families {
        let executable = build_cancellable(
            family,
            BuildProfile::BenchCallgrindNames,
            Some(callgrind_names_dir),
            cargo_build_jobs,
            environment,
            cancel,
        )?;
        results.push((family.name, executable));
    }
    Ok(results)
}

/// Builds `family`'s target and answers its executable under `profile`.
fn build(family: &Family, profile: BuildProfile, environment: &Environment) -> Result<PathBuf> {
    let callgrind_names_dir = match profile {
        BuildProfile::BenchCallgrindNames => Some(
            crate::metadata::target_directory(&environment.cargo, &environment.root)?
                .join(CALLGRIND_NAMES_FOLDER),
        ),
        BuildProfile::Dev | BuildProfile::Bench => None,
    };
    let never_cancel = AtomicBool::new(false);
    build_cancellable(
        family,
        profile,
        callgrind_names_dir.as_deref(),
        None,
        environment,
        &never_cancel,
    )
}

/// Builds `family`'s target under `profile` with optional `CARGO_BUILD_JOBS`
/// splitting and fail-fast cancellation.
fn build_cancellable(
    family: &Family,
    profile: BuildProfile,
    callgrind_names_dir: Option<&Path>,
    cargo_build_jobs: Option<usize>,
    environment: &Environment,
    cancel: &AtomicBool,
) -> Result<PathBuf> {
    let mut command = build_command(family, profile, callgrind_names_dir, &environment.cargo);
    command.current_dir(&environment.root);
    if let Some(jobs) = cargo_build_jobs {
        command.env("CARGO_BUILD_JOBS", jobs.to_string());
    }
    let what = format!("building {}'s benchmark", family.name);
    let (status, stdout) = run_cancellable_stdout(&mut command, cancel, &what)?;
    if !status.success() {
        bail!("cargo build of {}'s benchmark failed", family.name);
    }
    let built = crate::child_cargo::messages(&stdout)?
        .into_iter()
        .find_map(|message| message.executable)
        .with_context(|| format!("cargo build reported no executable for {}", family.name))?;
    copy_built_executable(family, profile, &built, environment)
}

/// Copies a Cargo-built example executable to its stable per-family path under
/// [`EXECUTABLES_OUT`].
fn copy_built_executable(
    family: &Family,
    profile: BuildProfile,
    built: &Path,
    environment: &Environment,
) -> Result<PathBuf> {
    let suffix = match profile {
        BuildProfile::Dev => "",
        BuildProfile::Bench => "-bench",
        BuildProfile::BenchCallgrindNames => "-bench-names",
    };
    let own = environment
        .root
        .join(EXECUTABLES_OUT)
        .join(format!("{}-{}{suffix}", family.name, family.target));
    if let Some(folder) = own.parent() {
        std::fs::create_dir_all(folder)
            .with_context(|| format!("creating {}", folder.display()))?;
    }
    std::fs::copy(built, &own)
        .with_context(|| format!("copying {} to {}", built.display(), own.display()))?;
    Ok(own)
}

/// Builds every `BuildProfile::Bench` family in `families` in one unified
/// `cargo build --profile bench` invocation so Cargo resolves features once
/// across all families and links their distinct example targets in parallel.
fn build_bench_batch(
    families: &[&'static Family],
    cargo_build_jobs: Option<usize>,
    environment: &Environment,
    cancel: &AtomicBool,
) -> Result<Vec<(&'static str, PathBuf)>> {
    let names: Vec<&str> = families.iter().map(|family| family.name).collect();
    let label = names.join(", ");
    let mut command = build_bench_batch_command(families, &environment.cargo);
    command.current_dir(&environment.root);
    if let Some(jobs) = cargo_build_jobs {
        command.env("CARGO_BUILD_JOBS", jobs.to_string());
    }
    let what = format!("building bench benchmarks ({label})");
    let (status, stdout) = run_cancellable_stdout(&mut command, cancel, &what)?;
    if !status.success() {
        bail!("cargo build of bench benchmarks ({label}) failed");
    }
    let messages = crate::child_cargo::messages(&stdout)?;
    let mut results = Vec::with_capacity(families.len());
    for family in families {
        let built = messages
            .iter()
            .find_map(|message| {
                if message.reason != "compiler-artifact" {
                    return None;
                }
                let executable = message.executable.as_ref()?;
                let target = message.target.as_ref()?;
                (target.name == family.target && target.kind.iter().any(|kind| kind == "example"))
                    .then_some(executable)
            })
            .or_else(|| {
                (families.len() == 1)
                    .then(|| {
                        messages.iter().find_map(|message| {
                            (message.reason == "compiler-artifact")
                                .then_some(message.executable.as_ref())
                                .flatten()
                        })
                    })
                    .flatten()
            })
            .with_context(|| format!("cargo build reported no executable for {}", family.name))?;
        let own = copy_built_executable(family, BuildProfile::Bench, built, environment)?;
        results.push((family.name, own));
    }
    Ok(results)
}

/// The unified `cargo build --profile bench` command that builds all requested
/// `families` in one Cargo invocation alongside [`BENCH_FEATURE_UNIFIER_PACKAGE`].
fn build_bench_batch_command(families: &[&Family], cargo: &OsStr) -> Command {
    let mut command = crate::child_cargo::command(cargo);
    command.args(["build", "--message-format", "json-render-diagnostics"]);
    let mut seen_packages = BTreeSet::new();
    for family in families {
        if seen_packages.insert(family.package) {
            command.args(["-p", family.package]);
        }
    }
    if seen_packages.insert(BENCH_FEATURE_UNIFIER_PACKAGE) {
        command.args(["-p", BENCH_FEATURE_UNIFIER_PACKAGE]);
    }
    for family in families {
        command.args(["--example", family.target]);
    }
    command
        .args(["--profile", "bench"])
        .env_remove(CALLGRIND_NAMES_VARIABLE);
    command
}

/// The Cargo command that builds `family`'s example under `profile`.
///
/// [`BuildProfile::Bench`] compiles in the unified `--profile bench` profile
/// without `GOODFETCH_CALLGRIND_NAMES` (including `B4` `counts-extraction`).
/// [`BuildProfile::BenchCallgrindNames`] additionally builds in
/// `callgrind_names_dir` with [`CALLGRIND_NAMES_VARIABLE`] set so Callgrind
/// names wire functions in `E1.handled_page_wire_share` without invalidating
/// normal `bench` artifacts.
fn build_command(
    family: &Family,
    profile: BuildProfile,
    callgrind_names_dir: Option<&Path>,
    cargo: &OsStr,
) -> Command {
    if profile == BuildProfile::Bench {
        return build_bench_batch_command(&[family], cargo);
    }
    let mut command = crate::child_cargo::command(cargo);
    command
        .args(["build", "--message-format", "json-render-diagnostics"])
        .args(["-p", family.package, "--example", family.target]);
    match profile {
        BuildProfile::Dev => {
            command.env_remove(CALLGRIND_NAMES_VARIABLE);
        }
        BuildProfile::Bench => unreachable!("handled above"),
        BuildProfile::BenchCallgrindNames => {
            command.args(["-p", BENCH_FEATURE_UNIFIER_PACKAGE, "--profile", "bench"]);
            if let Some(folder) = callgrind_names_dir {
                command.args(["--target-dir"]).arg(folder);
            }
            command.env(CALLGRIND_NAMES_VARIABLE, "1");
        }
    }
    command
}

/// What `executable` counted, each extra unit of `plant` done: its rows
/// read under Valgrind when `valgrind`, fast in-memory rows when `fast`, else
/// its counted rows.
fn cells(
    executable: &Path,
    plant: Option<&str>,
    valgrind: bool,
    fast: bool,
    at_once: Option<NonZeroUsize>,
) -> Result<Vec<Cell>> {
    let mut command = Command::new(executable);
    if valgrind {
        command.arg("--valgrind");
    } else if fast {
        command.arg("--fast");
    }
    if let Some(plant) = plant {
        command.args(["--plant", plant]);
    }
    printed_cells(command, executable, at_once)
}

/// What `command`, which runs `executable` with at most `at_once` Callgrind
/// processes at once, printed of each cell.
fn printed_cells(
    mut command: Command,
    executable: &Path,
    at_once: Option<NonZeroUsize>,
) -> Result<Vec<Cell>> {
    if let Some(at_once) = at_once {
        command.env(CALLGRIND_AT_ONCE_VARIABLE, at_once.to_string());
    }
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("running {}", executable.display()))?;
    if !output.status.success() {
        bail!("the benchmark {} failed", executable.display());
    }
    let cells = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<Vec<Cell>, _>>()
        .with_context(|| format!("reading what {} printed", executable.display()))?;
    if cells.is_empty() {
        bail!("the benchmark {} printed no cell", executable.display());
    }
    Ok(cells)
}

/// One of the units `unit` names, as a figure's line says it.
fn one_of(unit: &str) -> &str {
    match unit {
        LINKS_BATCHES | HELD_LINKS_BATCHES => "links batch",
        "audit_entries" => "audit_entry",
        "later_audit_entries" => "later_audit_entry",
        "entries" => "entry",
        "batched_pages" | "full_pages" | CALLGRIND_PAGES => "page",
        "no_listener_pages" => "page with no listener",
        "observed_responses" => "observed response",
        "batches" => "batch",
        "closed_root_reads" => "closed-root read",
        "stored_responses" => "stored response",
        "recorded_responses" => "recorded response",
        ADDED_PAGES => "page added",
        ATTEMPTS_ENDED => "attempt",
        BATCHED_LEASES | SPILLED_LEASES => "lease",
        CALLGRIND_CRAWLS => "crawl",
        HANDLED_PAGE_HUNDREDTHS => "hundredth of a handled page",
        SECOND_COPIES => "second copy",
        "pdf_documents" => "PDF document",
        unit => unit.trim_end_matches('s'),
    }
}

/// Whether `verdict` runs in normal gate/check mode (where `tier = "telemetry"`
/// rows report non-blocking notes pre-`0.1.0`) or `--prove` mode (where every
/// counter must report `over-limit` on a planted unit of work).
#[derive(Clone, Copy, Eq, PartialEq)]
enum VerdictMode {
    Normal,
    Prove,
}

/// Prints each row's figure in each of `cells` and answers what fails.
fn verdict(
    rows: &[&Row],
    cells: &[Cell],
    register: &QualityRegister,
    mode: VerdictMode,
) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for row in rows {
        for cell in cells {
            if let Some(finding) = verdict_for_cell(row, cell, register, mode)? {
                findings.push(finding);
            }
        }
    }
    Ok(findings)
}

/// Demotes a finding on a `tier = "telemetry"` row to a non-blocking note in
/// normal runs while keeping it as a finding during `--prove` (ADR 0140, #4159).
fn tier_outcome(reg_row: &RegisterRow, mode: VerdictMode, finding: Finding) -> Option<Finding> {
    if mode == VerdictMode::Normal && reg_row.tier == Tier::Telemetry {
        check::note(&[finding]);
        None
    } else {
        Some(finding)
    }
}

/// Evaluates one `(row, cell)` pair against `register`, returning a finding if
/// the cell fails or is missing counted work.
#[expect(
    clippy::too_many_lines,
    reason = "single cell-row evaluation dispatch across Valgrind transport, affine slopes, zero-unit guards, and tier verdict demotion"
)]
fn verdict_for_cell(
    row: &Row,
    cell: &Cell,
    register: &QualityRegister,
    mode: VerdictMode,
) -> Result<Option<Finding>> {
    if let Some(UnderValgrind::Benchmark(figure)) = row.valgrind
        && !figure.transport.matches_cell(&cell.name)
    {
        return Ok(None);
    }
    let (reg_row, kind) = register
        .resolve_counted(row.name)
        .with_context(|| format!("the Quality register has no row {}", row.name))?;
    let limit = reg_row
        .limit_for(row.family, &cell.name, kind)
        .with_context(|| format!("the Quality register has no limit for {}", row.name))?;
    let sample_median = cell
        .samples
        .get(row.name)
        .and_then(|samples| median_u64(samples).map(|median| (median, samples.len())));
    let count_value = sample_median
        .map(|(median, _)| median)
        .or_else(|| cell.counts.get(row.name).copied());
    let (Some(count), Some(units)) = (count_value, cell.units.get(row.unit)) else {
        return Ok(tier_outcome(
            reg_row,
            mode,
            Finding::new(
                "row-not-counted",
                row.name,
                format!(
                    "the cell `{}` printed no count or no {}",
                    cell.name, row.unit
                ),
            ),
        ));
    };
    let affine_slope = affine_marginal_slope(reg_row, row, cell, count, *units);
    let (eval_count, eval_units) = match affine_slope {
        Some((delta_count, delta_units, _, _)) => (delta_count, delta_units),
        None => (count, *units),
    };
    if eval_units == 0 && !row.happens {
        if eval_count == 0 {
            output::line(&format!(
                "{} [{}]: no {} in this cell",
                row.name, cell.name, row.unit
            ));
            return Ok(None);
        }
        return Ok(tier_outcome(
            reg_row,
            mode,
            Finding::new(
                "over-limit",
                row.name,
                format!(
                    "{eval_count} with no {} in the cell `{}`, over its limit of {limit}",
                    row.unit, cell.name
                ),
            ),
        ));
    }
    // A feature off may take the whole outcome away, which is what its cell shows.
    if eval_units == 0 && cell.name != DEFAULT_CELL {
        output::line(&format!("{} [{}]: no {}", row.name, cell.name, row.unit));
        return Ok(None);
    }
    if eval_units == 0 || (row.happens && count == 0 && cell.name == DEFAULT_CELL) {
        return Ok(tier_outcome(
            reg_row,
            mode,
            Finding::new(
                "work-not-done",
                row.name,
                format!(
                    "the cell `{}` did none of the work it counts: {count} over {eval_units} {}",
                    cell.name, row.unit
                ),
            ),
        ));
    }
    let figure = Limit::figure(eval_count, eval_units);
    print_figure(
        row,
        &cell.name,
        figure,
        limit,
        count,
        *units,
        eval_count,
        eval_units,
        affine_slope,
        sample_median,
    );
    let limit_held = effective_limit(row, reg_row, limit);
    if limit_held.exceeded_by(eval_count, eval_units) {
        return Ok(tier_outcome(
            reg_row,
            mode,
            Finding::new(
                "over-limit",
                row.name,
                format!(
                    "{figure} per {} in the cell `{}`, over its limit of {limit}",
                    one_of(row.unit),
                    cell.name
                ),
            ),
        ));
    }
    Ok(None)
}

#[expect(
    clippy::too_many_arguments,
    reason = "formatting helper factoring figure output out of verdict_for_cell"
)]
fn print_figure(
    row: &Row,
    cell_name: &str,
    figure: Limit,
    limit: Limit,
    count: u64,
    units: u64,
    eval_count: u64,
    eval_units: u64,
    affine_slope: Option<(u64, u64, u64, u64)>,
    sample_median: Option<(u64, usize)>,
) {
    let unit = one_of(row.unit);
    match (affine_slope, sample_median) {
        (Some((delta_count, delta_units, base_count, base_units)), _) => {
            output::line(&format!(
                "{} [{cell_name}]: {figure} per {unit}, limit {limit} (marginal slope: {delta_count} over {delta_units}, from {base_count}/{base_units} to {count}/{units})",
                row.name,
            ));
        }
        (None, Some((_, trial_count))) => {
            output::line(&format!(
                "{} [{cell_name}]: {figure} per {unit}, limit {limit} (median of {trial_count} runs: {eval_count} over {eval_units})",
                row.name,
            ));
        }
        (None, None) => {
            output::line(&format!(
                "{} [{cell_name}]: {figure} per {unit}, limit {limit} ({eval_count} over {eval_units})",
                row.name,
            ));
        }
    }
}

/// Returns the exact integer median of `samples` (or `None` when empty).
pub(crate) fn median_u64(samples: &[u64]) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        Some(sorted[mid])
    } else {
        Some(sorted[mid - 1].midpoint(sorted[mid]))
    }
}

fn affine_marginal_slope(
    reg_row: &RegisterRow,
    row: &Row,
    cell: &Cell,
    count: u64,
    units: u64,
) -> Option<(u64, u64, u64, u64)> {
    if !reg_row.uses_marginal_slope() {
        return None;
    }
    let base_count = *cell.baseline_counts.get(row.name)?;
    let base_units = *cell.baseline_units.get(row.unit)?;
    (units > base_units).then_some((
        count.saturating_sub(base_count),
        units - base_units,
        base_count,
        base_units,
    ))
}

fn effective_limit(row: &Row, reg_row: &RegisterRow, limit: Limit) -> Limit {
    if reg_row.tolerance > 0.0 {
        limit.with_tolerance(reg_row.tolerance)
    } else if row.valgrind.is_some()
        || [
            CLEAN_UP_INSTRUCTIONS,
            SELECTOR_COMPILATION_INSTRUCTIONS,
            GENERIC_SET_INSTRUCTIONS,
        ]
        .contains(&row.name)
    {
        Limit::from_thousandths(perf::with_valgrind_tolerance(limit.thousandths()))
    } else {
        limit
    }
}

#[cfg(test)]
mod tests;
