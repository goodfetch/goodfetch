//! B2's counts cell (ADR 0140): runs `benches/session.rs`' Session once with
//! its default features on, a Live view viewer watching it (C6), once per
//! feature on its paths that can be switched off, once with no viewer
//! (C6's `no_viewer`; the other cells have none either), once with a Page
//! check, once with a Route and a `page.on` listener on its page, once on a
//! browser pool's pages (C7: a pool its loopback `CdpEndpoint` launcher
//! starts, its pages opened and closed through `BrowserPages`) and once on
//! the pool's pages of an `identified` Session, which signs each request it
//! sends (C5, #1551), and prints what each counted as one JSON line, which `xtask counts`
//! divides and holds to the Quality register's limits. An example and not a
//! `[[bench]]`, as `xtask perf` runs every bench target under gungraun: counts
//! need no Valgrind and no optimized build.
//!
//! Its units are the commands the browser read, the engine reads in a frame
//! the program made, and the documents and frames those reads ran in. C2's
//! rows count over those reads alone (`session::READ_ROWS`). C6's count per
//! Live view frame the viewer got, its unit `frames`.
//!
//! `--plant <row>` does one extra unit of that row's work per command the
//! browser reads, which is at least one per unit of every row: each request
//! paused, each pause and each refusal is answered by a command. The run
//! fails here if the work it counts did not happen, if a feature off did not
//! take its work away, or if the cell with no viewer did any of a Live view
//! frame's work.
//!
//! `--strace` runs the cells as `xtask counts --strace` watches them, under
//! `strace`; it runs nothing beside them either way. `--strace --bypass
//! <work>` has the default cell alone do one raw unit of that work per
//! command the browser reads beside the counted one: an `open` of a Run-trace
//! file or a `directory` of a Run trace created, which no counter sees and
//! `strace` does, so the cross-check proves it fails.
#![expect(
    clippy::disallowed_methods,
    reason = "benchmark harness: each cell on a thread of its own, none waiting on another (ADR 0071)"
)]
#![expect(
    clippy::print_stdout,
    reason = "the counts harness (ADR 0140): the benchmark's one output, which `xtask counts` reads"
)]

#[path = "../benches/session.rs"]
mod session;

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::Path;
use std::sync::Arc;

use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::home::Home;
use goodfetch_engine::metrics::Metrics;
use goodfetch_page::navigation_provenance::{
    ParsedProvenanceSummary, parse_provenance_entries, verify_records_q4,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::home::RUN_TRACE_PROVENANCE;
use serde_json::{Map, Value, json};

/// One cell: a name, the browsers its pages open in, whether a viewer
/// watches its Session, the settings it runs with, the rows it must count
/// fewer of than the default cell, as a feature's work goes with the
/// feature (ADR 0140), and the rows it must count none of.
struct Cell {
    name: &'static str,
    browsers: session::Browsers,
    viewer: session::Viewer,
    settings: Value,
    removes: &'static [Row],
    counts_none_of: &'static [Row],
}

/// A Live view frame's work: a Session with no viewer does none of it (ADR
/// 0140's C6).
const LIVE_VIEW_FRAME: &[Row] = &[
    Row::LiveViewFileOpens,
    Row::LiveViewCompilations,
    Row::LiveViewSpawns,
    Row::LiveViewAcknowledgements,
    Row::LiveViewSeals,
];

/// The cell of an `identified` Session, every request of which the browser
/// must have been told to continue with a signature.
const IDENTIFIED: &str = "identified";

/// The cell whose Borrowed page has a Route and a `page.on` listener armed
/// as it opens.
const ROUTED: &str = "route_and_listener";

/// The cell whose `browser.block_resources` blocks image loads alongside the
/// default Filter lists.
const BLOCK_RESOURCES: &str = "block_resources";

/// The cell with every Filter list and `browser.block_resources` off: nothing
/// is matched or answered with a stand-in.
const FILTER_LISTS_OFF: &str = "filter_lists_off";

/// The clean relayed pool cell: every Filter list and `browser.block_resources`
/// off on a launched pool browser whose egress relay enforces egress, so
/// clean pages skip `Fetch.enable` and pause nothing (#1895).
const CLEAN_POOL: &str = "clean_pool";

/// The Borrowed cell whose page registers a service worker that fetches
/// allowed, egress-refused, and Filter-list-blocked requests through the
/// interception pipeline and Run trace writer (ADRs 0121 and 0140, #2375).
const SERVICE_WORKER: &str = "service_worker";

/// The clean relayed pool cell with `browser.service_workers: block`: the
/// blocked service worker never runs and costs zero `Fetch` messages
/// (ADRs 0121 and 0140, #2375).
const SERVICE_WORKERS_BLOCK: &str = "service_workers_block";

/// A pool Session behind a scripted forward proxy with a `politeness.proxy.*`
/// limit, 407 `Fetch.authRequired` challenge, and RFC 9209 `Proxy-Status`
/// judgment (ADRs 0053, 0088, 0140, and 0142, #2376).
const PROXIED: &str = "proxied";

/// The same proxied pool Session with no `politeness.proxy.*` limit and no
/// learned ceiling (#2376).
const PROXIED_UNLIMITED: &str = "proxied_unlimited";

/// A pool Session whose pages carry a `RecordingGate` (refusing one navigation
/// at step 6, checking its in-memory lease, and observing document response
/// bodies; ADR 0140, #2381).
const GATED_OBSERVER: &str = "gated_observer";

/// A `stealth` pool Session with `stealth.human_input` on exercising guarded
/// clicks, typing, scrolling, and press-and-hold (ADR 0140, #4619).
const STEALTH_HUMAN_INPUT_ON: &str = "stealth_human_input_on";

/// A `stealth` pool Session with `stealth.human_input` off verifying zero
/// `C3.commands.human_input` counted work (ADR 0140, #4619).
const STEALTH_HUMAN_INPUT_OFF: &str = "stealth_human_input_off";

/// A `stealth` pool Session with `fingerprint_method: basic` and
/// `generated_identity: true`, measuring `C7.stealth_setup_commands`
/// (`emulate_opening` overrides) while keeping `C7.opening_commands` unchanged
/// (ADR 0140, #4621).
const STEALTH_POOL: &str = "stealth_pool";

/// A `stealth` pool Session with `fingerprint_method: js_injection` and
/// `generated_identity: true`, measuring `C7.stealth_setup_commands` (one
/// opening init-script registration; ADR 0140, #4621).
const STEALTH_POOL_JS_INJECTION: &str = "stealth_pool_js_injection";

/// A `stealth` pool Session with `fingerprint_method: none` and
/// `generated_identity: true`, verifying zero `C7.stealth_setup_commands`
/// (ADR 0140, #4621).
const STEALTH_POOL_NONE: &str = "stealth_pool_none";

/// A Borrowed cell whose document holds a closed author shadow root, verifying
/// navigation-generation closed-shadow caching (`C2.closed_root_commands <= 3`,
/// spec #4662, #4698).
const CLOSED_SHADOW: &str = "closed_shadow";

/// A Borrowed cell with `cache.mode: revalidate`, measuring `C5.cache_lookups`,
/// `C5.cache_file_opens`, and `C5.cache_body_writes` (spec #4662, #4698).
const CACHE_REVALIDATE: &str = "cache_revalidate";

/// A Borrowed cell with `recording.mode: record`, measuring `C5.body_reads`
/// (spec #4662, #4698).
const RECORDING: &str = "recording";

/// A Borrowed cell whose pages carry a document reader supplying a charset on
/// chunked 200 documents, measuring `C5.charset_refetches` (spec #4662, #4698).
const CHARSET_REFETCH: &str = "charset_refetch";

/// A Borrowed cell with `session.attended.enabled: true` proving C3 action counts and
/// E5 file opens equal the plain cell while `session.attended.enabled: false` cells
/// read no turn (`C3.turn_reads_off == 0`; ADR 0151, #1696).
const ATTENDED: &str = "attended";

fn cells() -> Vec<Cell> {
    let mut cells = vec![
        // The cell with a viewer: a person watches its Session through a
        // Live view channel (C6).
        Cell {
            name: "default",
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::On,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[],
        },
        // With `browser.block_classification` off on a fresh pool Session
        // with `consent.handling: "off"`, no navigation reads the document for
        // Block markers (#857, #3239): no detection read runs and its CDP
        // commands go on every navigation.
        Cell {
            name: "block_classification_off",
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({ "browser": { "block_classification": false }, "consent": { "handling": "off" } }),
            removes: &[Row::NavigationDetectionReads, Row::CdpSends],
            counts_none_of: &[Row::NavigationDetectionReads],
        },
        Cell {
            name: FILTER_LISTS_OFF,
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({
                "filter_lists": {
                    "ads": false, "trackers": false, "annoyances": false, "first_party_scripts": false,
                },
                "browser": { "block_resources": [] },
            }),
            removes: &[Row::CdpSends, Row::InterceptedMatches],
            counts_none_of: &[Row::InterceptedMatches, Row::InterceptedCompilations],
        },
        Cell {
            name: BLOCK_RESOURCES,
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({ "browser": { "block_resources": ["image"] } }),
            removes: &[],
            counts_none_of: &[Row::InterceptedCompilations],
        },
        Cell {
            name: "no_viewer",
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: LIVE_VIEW_FRAME,
        },
        // With `session.attended.enabled: true`, an Attended Session's turn adds zero
        // CDP commands, zero check commands, zero script sends, and zero Run
        // trace file opens beyond the plain cell (ADR 0151, #1696).
        Cell {
            name: ATTENDED,
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({ "session": { "attended": { "enabled": true } } }),
            removes: &[],
            counts_none_of: LIVE_VIEW_FRAME,
        },
        // With `trace.keep: "never"`, Timeline capture is disabled: no
        // `Console.enable`, `Page.captureScreenshot`, or
        // `DOMSnapshot.captureSnapshot` commands are sent and no Timeline
        // segment file is opened (ADRs 0031 and 0140; #1026).
        Cell {
            name: "trace_off",
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({ "trace": { "keep": "never" } }),
            removes: &[
                Row::CdpSends,
                Row::RunTraceRunFileOpens,
                Row::ActionClickCommands,
                Row::ActionFillCommands,
                Row::ActionPressCommands,
                Row::ActionScrollCollectCommands,
            ],
            counts_none_of: &[
                Row::RunTraceFileOpens,
                Row::RunTraceSpawns,
                Row::RunTraceFormattingOff,
            ],
        },
        // The Consent prompt runner still starts and looks with its handling
        // at `detect` (ADR 0048), so its detection reads stay, while passive
        // `Left` claims the ordinary C4 slot with zero extra consent entry
        // (ADR 0140 Q4; #4794).
        Cell {
            name: "consent_handling_detect",
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({ "consent": { "handling": "detect" } }),
            removes: &[Row::NavigationProvenanceEntries],
            counts_none_of: &[],
        },
        // With its handling `off`, nothing of the runner is registered or
        // started and no cosmetic rule acts (#2434): its detection reads and
        // its Provenance entry go, and with them, its registration and live
        // hiding's domains, commands to the browser, the page's opening
        // ones included.
        Cell {
            name: "consent_handling_off",
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({ "consent": { "handling": "off" } }),
            removes: &[
                Row::NavigationDetectionReads,
                Row::NavigationProvenanceEntries,
                Row::CdpSends,
                Row::PageOpeningCommands,
                Row::RunnerRegistrations,
            ],
            counts_none_of: &[Row::RunnerRegistrations],
        },
        // Navigations with a Page check: it compiles its glob and reads its
        // element, and the built-in detector's entry goes.
        Cell {
            name: "page_check",
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: session::page_check(),
            removes: &[Row::NavigationProvenanceEntries],
            counts_none_of: &[],
        },
        // A Route on `ALLOWED_IMAGE` (answered with `route.fulfill`, #2064)
        // and a `page.on` listener on the page: two more parts of the Page
        // read its events, through its one reader (#2265), while measuring C5
        // counts on a routed request.
        Cell {
            name: ROUTED,
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[],
        },
        service_worker_cell(),
    ];
    cells.extend(pool_cells());
    cells.extend(proxied_cells());
    cells.push(gated_observer_cell());
    cells.extend(stealth_human_input_cells());
    cells.extend(stealth_pool_cells());
    cells.extend(closed_ticket_cells());
    cells
}

/// Cells wiring the six closed-ticket Collie counted-work rows (`C2.closed_root_commands`,
/// `C5.cache_lookups`, `C5.cache_file_opens`, `C5.cache_body_writes`,
/// `C5.body_reads`, and `C5.charset_refetches`; spec #4662, #4698).
fn closed_ticket_cells() -> [Cell; 4] {
    [
        Cell {
            name: CLOSED_SHADOW,
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[
                Row::CacheLookups,
                Row::CacheFileOpens,
                Row::CacheBodyWrites,
                Row::CharsetRefetches,
            ],
        },
        Cell {
            name: CACHE_REVALIDATE,
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({ "cache": { "mode": "revalidate" } }),
            removes: &[],
            counts_none_of: &[
                Row::InterceptedSpawns,
                Row::InterceptedFileOpens,
                Row::InterceptedCompilations,
                Row::CharsetRefetches,
            ],
        },
        Cell {
            name: RECORDING,
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[
                Row::CacheLookups,
                Row::CacheFileOpens,
                Row::CacheBodyWrites,
                Row::CharsetRefetches,
            ],
        },
        Cell {
            name: CHARSET_REFETCH,
            browsers: session::Browsers::Borrowed,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[Row::CacheLookups, Row::CacheFileOpens, Row::CacheBodyWrites],
        },
    ]
}

/// A Borrowed page whose service worker fetches allowed, egress-refused, and
/// Filter-list-blocked requests through the interception pipeline and Run trace
/// writer (ADRs 0121 and 0140, #2375).
fn service_worker_cell() -> Cell {
    Cell {
        name: SERVICE_WORKER,
        browsers: session::Browsers::Borrowed,
        viewer: session::Viewer::Off,
        settings: json!({}),
        removes: &[],
        counts_none_of: &[
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
            Row::RunTraceFileOpens,
            Row::RunTraceSpawns,
            Row::RunTraceFormattingOff,
        ],
    }
}

fn pool_cells() -> [Cell; 7] {
    [
        // The same documents on pages of a browser pool (C7), as Foxhound's
        // crawl opens and releases them for its handlers with page reuse on
        // (`spare_page: live`, the default; ADR 0143).
        Cell {
            name: "pool",
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[
                Row::CacheDigests,
                Row::PageReleaseCommands,
                Row::StealthSetupCommands,
            ],
        },
        // Same pool Session with `crawl.browser.page_reuse: false`: one target
        // opened per request (ADR 0143).
        Cell {
            name: "pool_reuse_off",
            browsers: session::Browsers::PoolReuseOff,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[Row::CacheDigests, Row::PageReleaseCommands],
        },
        // Same pool Session with `crawl.browser.spare_page: blank`: each
        // release navigates to `about:blank` (`C7.release_commands` = 1;
        // ADR 0143).
        Cell {
            name: "pool_spare_blank",
            browsers: session::Browsers::PoolSpareBlank,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[Row::CacheDigests],
        },
        // Same pool Session plus browser-fetch HTTP hops on its kept hidden
        // hop page (ADR 0143; #3266).
        Cell {
            name: "pool_hops",
            browsers: session::Browsers::PoolHops,
            viewer: session::Viewer::Off,
            settings: json!({}),
            removes: &[],
            counts_none_of: &[Row::CacheDigests, Row::PageReleaseCommands],
        },
        // A clean relayed pool Session: all Filter lists and
        // `browser.block_resources` off, no route, placeholder, or gate, with
        // the egress relay enforcing egress (#1895).
        Cell {
            name: CLEAN_POOL,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({
                "filter_lists": {
                    "ads": false, "trackers": false, "annoyances": false, "first_party_scripts": false,
                },
                "browser": { "block_resources": [] },
            }),
            removes: &[
                Row::CdpSends,
                Row::InterceptedMatches,
                Row::InterceptedFetchMessages,
            ],
            counts_none_of: &[
                Row::InterceptedMatches,
                Row::InterceptedCompilations,
                Row::InterceptedFetchMessages,
            ],
        },
        // A clean relayed pool Session with `browser.service_workers: block`:
        // the blocked service worker is closed before running and costs zero
        // `Fetch` messages (ADRs 0121 and 0140, #2375).
        Cell {
            name: SERVICE_WORKERS_BLOCK,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({
                "filter_lists": {
                    "ads": false, "trackers": false, "annoyances": false, "first_party_scripts": false,
                },
                "browser": { "block_resources": [], "service_workers": "block" },
            }),
            removes: &[
                Row::CdpSends,
                Row::InterceptedMatches,
                Row::InterceptedFetchMessages,
            ],
            counts_none_of: &[
                Row::InterceptedMatches,
                Row::InterceptedCompilations,
                Row::InterceptedFetchMessages,
                Row::InterceptedSpawns,
                Row::InterceptedFileOpens,
                Row::RunTraceFileOpens,
                Row::RunTraceSpawns,
                Row::RunTraceFormattingOff,
            ],
        },
        // The pool's pages again, of an `identified` Session: its key was
        // resolved as it opened, so each request it signs is held to C5's
        // limits as any other (#1551).
        Cell {
            name: IDENTIFIED,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: Value::Object(session::identified()),
            removes: &[],
            counts_none_of: &[],
        },
    ]
}

/// Proxied pool Session cells (ADRs 0053, 0088, 0140, and 0142, #2376): one
/// with a `politeness.proxy.concurrency` limit and one unlimited with no
/// learned ceiling.
fn proxied_cells() -> [Cell; 2] {
    const PROXIED_ZERO: &[Row] = &[
        Row::CacheDigests,
        Row::PageReleaseCommands,
        Row::InterceptedSpawns,
        Row::InterceptedFileOpens,
        Row::InterceptedCompilations,
        Row::PolitenessTransactions,
    ];
    [
        Cell {
            name: PROXIED,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: Value::Object(session::proxied(true)),
            removes: &[],
            counts_none_of: PROXIED_ZERO,
        },
        Cell {
            name: PROXIED_UNLIMITED,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: Value::Object(session::proxied(false)),
            removes: &[],
            counts_none_of: PROXIED_ZERO,
        },
    ]
}

/// Pool Session whose pages carry a `RecordingGate` (navigation gate refusing
/// one navigation at step 6, in-memory lease check, and response observer
/// reading each observed document body; ADR 0140, #2381).
fn gated_observer_cell() -> Cell {
    Cell {
        name: GATED_OBSERVER,
        browsers: session::Browsers::Pool,
        viewer: session::Viewer::Off,
        settings: json!({}),
        removes: &[],
        counts_none_of: &[
            Row::CdpFileOpens,
            Row::CdpLogSendsOff,
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
            Row::RunTraceFileOpens,
            Row::RunTraceSpawns,
            Row::RunTraceFormattingOff,
            Row::CacheDigests,
            Row::PageReleaseCommands,
        ],
    }
}

/// Stealth pool Session cells measuring `C3.commands.human_input` with
/// `stealth.human_input` on and asserting zero counted work when off
/// (ADR 0140, #4619).
fn stealth_human_input_cells() -> [Cell; 2] {
    [
        Cell {
            name: STEALTH_HUMAN_INPUT_ON,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "human_input": true, "generated_identity": false },
                "egress": { "offline": true },
            }),
            removes: &[],
            counts_none_of: &[Row::CacheDigests, Row::PageReleaseCommands],
        },
        Cell {
            name: STEALTH_HUMAN_INPUT_OFF,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": { "human_input": false, "generated_identity": false },
                "egress": { "offline": true },
            }),
            removes: &[],
            counts_none_of: &[
                Row::CacheDigests,
                Row::PageReleaseCommands,
                Row::ActionHumanInputCommands,
            ],
        },
    ]
}

/// Stealth pool Session cells measuring `C7.stealth_setup_commands` across
/// every built Fingerprint method (`basic`, `js_injection`, and `none`) while
/// leaving `C7.opening_commands` unchanged (ADR 0140, #4621).
fn stealth_pool_cells() -> [Cell; 3] {
    [
        Cell {
            name: STEALTH_POOL,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": {
                    "fingerprint_method": "basic",
                    "generated_identity": true,
                    "human_input": false,
                },
                "egress": { "offline": true },
            }),
            removes: &[],
            counts_none_of: &[Row::CacheDigests, Row::PageReleaseCommands],
        },
        Cell {
            name: STEALTH_POOL_JS_INJECTION,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": {
                    "fingerprint_method": "js_injection",
                    "generated_identity": true,
                    "human_input": false,
                },
                "egress": { "offline": true },
            }),
            removes: &[],
            counts_none_of: &[Row::CacheDigests, Row::PageReleaseCommands],
        },
        Cell {
            name: STEALTH_POOL_NONE,
            browsers: session::Browsers::Pool,
            viewer: session::Viewer::Off,
            settings: json!({
                "browser": { "access_mode": "stealth", "headless": true },
                "stealth": {
                    "fingerprint_method": "none",
                    "generated_identity": true,
                    "human_input": false,
                },
                "egress": { "offline": true },
            }),
            removes: &[],
            counts_none_of: &[
                Row::CacheDigests,
                Row::PageReleaseCommands,
                Row::StealthSetupCommands,
            ],
        },
    ]
}

/// The plant of `bypass`: one raw unit of its work per command beside the
/// counted function, in a Run trace of its own under `home`, created first
/// through what counts.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140's strace cross-check: each bypass opens or creates beside the counted function on purpose, which no counter sees"
)]
fn bypass(bypass: &str, home: &Path, work: &CountedWork) -> session::Plant {
    let folder = home.join("bypass").join("trace");
    work.create_dir_all(Row::RunTraceRunFileOpens, &folder)
        .expect("invariant: the bypass's Run trace is created");
    match bypass {
        "open" => Arc::new(move || {
            drop(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(folder.join("bypass.jsonl"))
                    .expect("invariant: the bypass's file opens"),
            );
        }),
        "directory" => Arc::new(move || {
            std::fs::create_dir_all(&folder).expect("invariant: the bypass's folder is there");
        }),
        other => panic!("no bypass {other}: open or directory"),
    }
}

/// What one cell counted.
struct Counted {
    name: &'static str,
    browsers: session::Browsers,
    viewer: session::Viewer,
    session: session::Counted,
    /// Written WARC `WARC-Type: response` records on disk for `RECORDING`
    /// (counted independently of `Fetch.getResponseBody`).
    recorded_responses: u64,
    /// Stored response body files on disk for `CACHE_REVALIDATE`
    /// (counted independently of `Fetch.getResponseBody`).
    stored_responses: u64,
    /// Per-navigation Provenance summary parsed from `trace/provenance.jsonl`
    /// for independent ADR 0140 Q4 verification (#4794).
    provenance: ParsedProvenanceSummary,
    removes: &'static [Row],
    counts_none_of: &'static [Row],
}

/// Parses `trace/provenance.jsonl` written under `home` for `session::RUN`
/// into per-navigation Q4 and Filter-list retry accounting (#4794).
fn read_provenance_summary(home: &Path) -> ParsedProvenanceSummary {
    let version = ProductVersion::parse("0.0.0").expect("invariant: literal version");
    let path = Home::new(home.to_path_buf())
        .runs(&version)
        .join(session::RUN)
        .join(RUN_TRACE_PROVENANCE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return ParsedProvenanceSummary::default();
    };
    let entries: Vec<Value> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("invariant: provenance line is valid JSON"))
        .collect();
    parse_provenance_entries(&entries)
}

/// Counts committed recorded responses in the Run's SQLite state
/// (`recorded_responses` table), independently of `Fetch.getResponseBody`.
fn count_recorded_responses(home: &Path) -> u64 {
    let version = ProductVersion::parse("0.0.0").expect("invariant: literal version");
    let db_path = Home::new(home.to_path_buf())
        .runs(&version)
        .join(session::RUN)
        .join(goodfetch_protocol::home::RUN_FILE);
    let connection = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("invariant: recording cell wrote run state SQLite database");
    let count: i64 = connection
        .query_row("SELECT COUNT(*) FROM recorded_responses", [], |row| {
            row.get(0)
        })
        .expect("invariant: recorded_responses table exists");
    u64::try_from(count).expect("invariant: non-negative recorded_responses count")
}

/// Counts committed response-cache body files written under `home`'s
/// per-major response cache `bodies/` folder.
fn count_stored_cache_responses(home: &Path) -> u64 {
    let version = ProductVersion::parse("0.0.0").expect("invariant: literal version");
    let bodies = Home::new(home.to_path_buf())
        .response_cache(&version)
        .join("bodies");
    let Ok(entries) = std::fs::read_dir(&bodies) else {
        return 0;
    };
    let mut count = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.extension().and_then(|ext| ext.to_str()) != Some("partial") {
            count += 1;
        }
    }
    count
}

/// Runs `cell`, on an engine and in a home of its own, with the row `planted`
/// or the bypass `bypassed` planted.
fn run(cell: Cell, planted: Option<&str>, bypassed: Option<&str>) -> Counted {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let plant = planted
        .and_then(|name| {
            // `C2.closed_root_commands` and `C5.body_reads` are browser-observed
            // command counters rather than `CountedWork` rows; their plant bump
            // is applied in `cell_counts` so `--prove` catches them directly.
            if matches!(name, "C2.closed_root_commands" | "C5.body_reads") {
                return None;
            }
            let row = Row::ALL
                .into_iter()
                .find(|row| row.name() == name)
                .unwrap_or_else(|| panic!("no plant for the row {name}"));
            Some(session::counting(metrics.counted_work(), row))
        })
        .or_else(|| bypassed.map(|name| bypass(name, home.path(), metrics.counted_work())));
    let mut settings: Map<String, Value> = match cell.settings {
        Value::Object(settings) => settings,
        other => panic!("a cell's settings are an object, not {other}"),
    };
    let warc_path = home.path().join("session.warc");
    if cell.name == RECORDING {
        settings.insert(
            "recording".to_owned(),
            json!({
                "mode": "record",
                "path": warc_path.to_string_lossy().into_owned(),
            }),
        );
    }
    let armed = match cell.name {
        ROUTED => session::Armed::RouteAndListener,
        SERVICE_WORKER | SERVICE_WORKERS_BLOCK => session::Armed::ServiceWorker,
        PROXIED | PROXIED_UNLIMITED => session::Armed::Proxied,
        GATED_OBSERVER => session::Armed::GatedObserver,
        STEALTH_HUMAN_INPUT_ON => session::Armed::HumanInputOn,
        STEALTH_HUMAN_INPUT_OFF => session::Armed::HumanInputOff,
        CLOSED_SHADOW => session::Armed::ClosedShadow,
        CHARSET_REFETCH => session::Armed::CharsetRefetch,
        _ => session::Armed::Nothing,
    };
    let session = session::counted(
        (cell.browsers, armed, cell.viewer),
        home.path(),
        metrics,
        settings,
        plant,
    );
    let recorded_responses = if cell.name == RECORDING {
        count_recorded_responses(home.path())
    } else {
        0
    };
    let stored_responses = if cell.name == CACHE_REVALIDATE {
        count_stored_cache_responses(home.path())
    } else {
        0
    };
    let provenance = read_provenance_summary(home.path());
    Counted {
        name: cell.name,
        browsers: cell.browsers,
        viewer: cell.viewer,
        session,
        recorded_responses,
        stored_responses,
        provenance,
        removes: cell.removes,
        counts_none_of: cell.counts_none_of,
    }
}

/// The units the browser and the program counted of `cell`, by name.
fn units(cell: &Counted) -> Map<String, Value> {
    let name = cell.name;
    let session = &cell.session;
    let is_clean_pool = name == CLEAN_POOL || name == SERVICE_WORKERS_BLOCK;
    let is_defaults = name == "default" || name == "pool";
    let no_listener_pages = if name == ROUTED {
        0
    } else {
        session.pages_opened
    };
    let mut units = Map::from_iter([
        ("commands".to_owned(), json!(session.commands)),
        ("events".to_owned(), json!(session.events)),
        ("reads".to_owned(), json!(session.reads)),
        ("documents".to_owned(), json!(session.documents)),
        ("serializations".to_owned(), json!(session.serializations)),
        ("field_reads".to_owned(), json!(session.field_reads)),
        ("pages_opened".to_owned(), json!(session.pages_opened)),
        ("pages_released".to_owned(), json!(session.pages_released)),
        ("hops".to_owned(), json!(session.hops)),
        ("no_listener_pages".to_owned(), json!(no_listener_pages)),
        ("sessions_opened".to_owned(), json!(session.sessions_opened)),
        ("launches".to_owned(), json!(session.launches)),
        ("requests".to_owned(), json!(session.requests)),
        (
            "no_rule_requests".to_owned(),
            json!(if is_clean_pool { session.requests } else { 0 }),
        ),
        (
            "default_requests".to_owned(),
            json!(if is_defaults { session.requests } else { 0 }),
        ),
        ("pauses".to_owned(), json!(session.paused)),
        ("refusals".to_owned(), json!(session.refused)),
        (
            "observed_responses".to_owned(),
            json!(session.observed_responses),
        ),
        ("checks".to_owned(), json!(session.checks)),
        ("navigations".to_owned(), json!(session.navigations)),
        ("frames".to_owned(), json!(session.frames)),
        (
            "closed_root_reads".to_owned(),
            json!(session.closed_root_reads),
        ),
        ("hits".to_owned(), json!(session.cache_fulfilled)),
        ("stored_responses".to_owned(), json!(cell.stored_responses)),
        (
            "recorded_responses".to_owned(),
            json!(cell.recorded_responses),
        ),
        (
            "attempts".to_owned(),
            json!(session.attempts.values().sum::<u64>()),
        ),
    ]);
    for kind in ["click", "fill", "press", "scroll_collect", "human_input"] {
        units.insert(
            format!("{kind}_attempts"),
            json!(session.attempts.get(kind).copied().unwrap_or(0)),
        );
    }
    units.extend(
        session
            .attempts
            .iter()
            .map(|(kind, count)| (format!("{kind}_attempts"), json!(count))),
    );
    units
}

/// Fails unless `cell` read fields, each read with a command at least, and
/// counted on `C2.read_commands` the commands the browser read meanwhile,
/// and as many again when that row is `planted`: its plant does one extra
/// unit per command the browser reads.
fn fields_read(cell: &Counted, planted: Option<&str>) {
    let session = &cell.session;
    let field_read_commands: u64 = session.field_read_commands.values().sum();
    assert!(
        session.field_reads > 0 && field_read_commands >= session.field_reads,
        "the cell {} read fields {} times with {} commands",
        cell.name,
        session.field_reads,
        field_read_commands
    );
    let per_command = if session::FIELD_READ_ROWS
        .iter()
        .any(|row| Some(row.name()) == planted)
    {
        2
    } else {
        1
    };
    let expected: BTreeMap<usize, u64> = session
        .field_read_commands
        .iter()
        .map(|(fields, commands)| (*fields, commands * per_command))
        .collect();
    assert_eq!(
        session.field_rows, expected,
        "the cell {} counted other field-read commands than the browser read",
        cell.name
    );
}

/// Fails unless `cell`'s service worker attachment, closure, request, and
/// `Fetch` message counts match its configuration (ADRs 0121 and 0140, #2375).
fn service_worker_checked(cell: &Counted) {
    let session = &cell.session;
    let expected = match cell.name {
        SERVICE_WORKER => (1, 0, 3, 7),
        SERVICE_WORKERS_BLOCK => (1, 1, 0, 0),
        _ => (0, 0, 0, 0),
    };
    assert_eq!(
        (
            session.worker_attached,
            session.worker_closed,
            session.worker_requests,
            session.worker_fetch_messages,
        ),
        expected,
        "the cell {} observed unexpected service worker counts",
        cell.name
    );
}

/// Fails unless `cell`'s proxy 407 auth challenges and proxy Permit Politeness
/// work match ADR 0142's contract (#2376).
fn proxied_checked(cell: &Counted, planted: Option<&str>) {
    let session = &cell.session;
    let is_proxied = cell.name == PROXIED || cell.name == PROXIED_UNLIMITED;
    if !is_proxied {
        assert_eq!(
            (session.proxy_auth_challenges, session.proxy_auth_answered),
            (0, 0),
            "the non-proxied cell {} observed proxy 407 auth activity",
            cell.name
        );
        return;
    }
    assert_eq!(
        (session.proxy_auth_challenges, session.proxy_auth_answered),
        (session.navigations, session.navigations),
        "the cell {} challenged {} and answered {} proxy 407s over {} navigations",
        cell.name,
        session.proxy_auth_challenges,
        session.proxy_auth_answered,
        session.navigations
    );
    if planted != Some(Row::PolitenessOpens.name()) {
        assert_eq!(
            (
                session.proxy_permit_opens,
                session.work.read(Row::PolitenessOpens),
            ),
            (0, 1),
            "the cell {} opened Politeness {} times per permit ({} total)",
            cell.name,
            session.proxy_permit_opens,
            session.work.read(Row::PolitenessOpens)
        );
    }
    if planted != Some(Row::PolitenessDelegations.name()) {
        assert_eq!(
            session.work.read(Row::PolitenessDelegations),
            1,
            "the cell {} took {} proxy Delegations (expected 1)",
            cell.name,
            session.work.read(Row::PolitenessDelegations)
        );
    }
    if planted != Some(Row::PolitenessDelegationTransactions.name()) {
        assert_eq!(
            session.work.read(Row::PolitenessDelegationTransactions),
            1,
            "the cell {} ran {} proxy Delegation transactions (expected 1)",
            cell.name,
            session.work.read(Row::PolitenessDelegationTransactions)
        );
    }
    if planted != Some(Row::InterceptedAnswers.name()) {
        assert_eq!(
            session.work.read(Row::InterceptedAnswers),
            session.paused,
            "the cell {} counted {} C5.answers over {} pauses",
            cell.name,
            session.work.read(Row::InterceptedAnswers),
            session.paused
        );
    }
}

/// Fails unless `cell`'s navigation gate refusal, in-memory lease checks, and
/// response observer body reads match ADR 0140's contract (#2381): on
/// `gated_observer`, one navigation is refused at step 6, lease checks run in
/// memory, and each observed response reads its body once; on every cell
/// without an observer, zero bodies are read.
fn gated_observer_checked(cell: &Counted, planted: Option<&str>) {
    let session = &cell.session;
    if cell.name == GATED_OBSERVER {
        assert_eq!(
            session.gate_refused, 1,
            "the cell {} refused {} gated navigations (expected 1)",
            cell.name, session.gate_refused
        );
        assert!(
            session.lease_checks > 0,
            "the cell {} ran zero in-memory lease checks",
            cell.name
        );
        assert!(
            session.observed_responses > 0
                && session.browser_body_reads == session.observed_responses,
            "the cell {} read {} browser bodies over {} observed responses",
            cell.name,
            session.browser_body_reads,
            session.observed_responses
        );
        if planted != Some(Row::ObservedBodyReads.name()) {
            assert_eq!(
                session.work.read(Row::ObservedBodyReads),
                session.observed_responses,
                "the cell {} counted {} C5.observed_body_reads over {} observed responses",
                cell.name,
                session.work.read(Row::ObservedBodyReads),
                session.observed_responses
            );
        }
        return;
    }
    assert_eq!(
        (
            session.gate_refused,
            session.lease_checks,
            session.observed_responses,
            session.browser_body_reads,
        ),
        (0, 0, 0, 0),
        "the cell {} without a gate or observer ran gated/observer work",
        cell.name
    );
    if planted != Some(Row::ObservedBodyReads.name()) {
        assert_eq!(
            session.work.read(Row::ObservedBodyReads),
            0,
            "the cell {} without an observer counted C5.observed_body_reads",
            cell.name
        );
    }
}

/// Fails unless `cell`'s browser paused requests, answered stand-ins when
/// Filter lists are on (and none when all lists are off), fulfilled its routed
/// requests through `route.handle` / `route.fulfill` only in the
/// `route_and_listener` cell (#2064), refused more requests under
/// `browser.block_resources`, and signed each continued request only in the
/// `identified` cell.
fn requests_sent(cell: &Counted, default_refused: u64, planted: Option<&str>) {
    service_worker_checked(cell);
    proxied_checked(cell, planted);
    gated_observer_checked(cell, planted);
    let session = &cell.session;
    if cell.name == CLEAN_POOL || cell.name == SERVICE_WORKERS_BLOCK {
        assert!(
            session.requests > 0
                && session.paused == 0
                && session.refused == 0
                && session.fulfilled == 0
                && session.route_fulfilled == 0
                && session.routed_handled == 0,
            "the cell {} sent {} requests with {} pauses, {} refusals, {} fulfilled ({} routed / {} handled)",
            cell.name,
            session.requests,
            session.paused,
            session.refused,
            session.fulfilled,
            session.route_fulfilled,
            session.routed_handled
        );
        return;
    }
    assert!(
        session.requests > 0 && session.refused > 0,
        "the cell {} paused {} requests and refused {}",
        cell.name,
        session.requests,
        session.refused
    );
    let lists_on = cell.name != FILTER_LISTS_OFF;
    assert_eq!(
        session.fulfilled > 0,
        lists_on,
        "the cell {} answered {} stand-ins (lists_on={lists_on})",
        cell.name,
        session.fulfilled
    );
    assert_eq!(
        session.cache_fulfilled > 0,
        cell.name == CACHE_REVALIDATE,
        "the cell {} fulfilled {} cached subresources (cache_revalidate={})",
        cell.name,
        session.cache_fulfilled,
        cell.name == CACHE_REVALIDATE
    );
    let expected_routed = if cell.name == ROUTED {
        session.navigations
    } else {
        0
    };
    assert_eq!(
        (session.route_fulfilled, session.routed_handled),
        (expected_routed, expected_routed),
        "the cell {} fulfilled {} routed requests and handled {} route.handle calls (expected {expected_routed})",
        cell.name,
        session.route_fulfilled,
        session.routed_handled
    );
    if cell.name == ROUTED {
        if planted != Some(Row::InterceptedAnswers.name()) {
            assert_eq!(
                session.work.read(Row::InterceptedAnswers),
                session.paused,
                "the cell {} counted {} C5.answers over {} pauses",
                cell.name,
                session.work.read(Row::InterceptedAnswers),
                session.paused
            );
        }
        if planted != Some(Row::InterceptedFetchMessages.name()) {
            assert_eq!(
                session.work.read(Row::InterceptedFetchMessages),
                2 * session.paused + 1,
                "the cell {} counted {} C5.fetch_messages_no_rule over {} pauses",
                cell.name,
                session.work.read(Row::InterceptedFetchMessages),
                session.paused
            );
        }
    }
    if cell.name == BLOCK_RESOURCES {
        assert!(
            session.refused > default_refused,
            "the cell {} refused {} requests against default's {default_refused}",
            cell.name,
            session.refused
        );
    }
    let signs = cell.name == IDENTIFIED;
    assert_eq!(
        session.signed,
        if signs { session.continued } else { 0 },
        "the cell {} signed {} of its {} continued requests",
        cell.name,
        session.signed,
        session.continued
    );
}

/// Every non-blocked `page.goto` on a Borrowed browser cell returns the
/// document encoding read inside the composed detection read, covering both
/// `UTF-8` pages and B2's `Shift_JIS` page (#699, #3239, #3241).
fn encodings_read(cell: &Counted) {
    let session = &cell.session;
    if cell.browsers != session::Browsers::Borrowed {
        return;
    }
    let has_shift_jis = session
        .encodings
        .iter()
        .any(|encoding| encoding.as_deref() == Some("Shift_JIS"));
    let has_utf8 = session
        .encodings
        .iter()
        .any(|encoding| encoding.as_deref() == Some("UTF-8"));
    let all_known = session
        .encodings
        .iter()
        .all(|encoding| matches!(encoding.as_deref(), Some("UTF-8" | "Shift_JIS")));
    assert!(
        has_shift_jis && has_utf8 && all_known,
        "the cell {} missed UTF-8 or Shift_JIS document encoding: {:?}",
        cell.name,
        session.encodings
    );
}

/// Every cell with `browser.block_classification` on finds B2's challenge
/// page Block cause once; `block_classification_off` finds none (#849, #3241).
fn blocks_classified(cell: &Counted) {
    let expected = u64::from(cell.name != "block_classification_off");
    assert_eq!(
        cell.session.blocks_found, expected,
        "the cell {} found {} Block causes (expected {expected})",
        cell.name, cell.session.blocks_found
    );
}

fn parse_args<'a>(arguments: &[&'a str]) -> (Option<&'a str>, Option<&'a str>) {
    match arguments {
        [] | ["--fast" | "--strace"] => (None, None),
        ["--plant", row] | ["--fast", "--plant", row] | ["--plant", row, "--fast"] => {
            (Some(*row), None)
        }
        ["--strace", "--bypass", bypass] => (None, Some(*bypass)),
        other => {
            panic!(
                "usage: counts [--fast] [--plant <row>] | --strace [--bypass <work>], not {other:?}"
            )
        }
    }
}

/// Isolated-world `page.evaluate` calls create one isolated world per
/// document, install the walker once per context, and never resend `walk.js`
/// on subsequent handle calls (C2-4, #3238). Likewise, the guard bundle is
/// evaluated once per document via `Runtime.evaluate` and invoked by handle
/// on every wait check and action without resending `check.js`, `disarm.js`,
/// or `set_value.js` (C3, #1893).
fn isolated_evaluated(name: &str, session: &session::Counted) {
    assert!(
        session.isolated_evaluates > session.documents
            && session.isolated_world_creations == session.documents
            && session.walker_installs == session.documents
            && session.walker_source_sends == session.walker_installs
            && session.guard_installs == session.documents
            && session.guard_source_sends == session.guard_installs,
        "the cell {name} ran {} isolated evaluates with {} world creations, {} walker installs, {} walker source sends, {} guard installs and {} guard source sends over {} documents",
        session.isolated_evaluates,
        session.isolated_world_creations,
        session.walker_installs,
        session.walker_source_sends,
        session.guard_installs,
        session.guard_source_sends,
        session.documents
    );
}

/// A page with no `page.on` listener formats no page event, while a page with
/// an armed `page.on` listener counts its listened events
/// (`C1.page_events_no_listener`, ADR 0140, #2374).
fn page_events_counted(cell: &Counted, planted: Option<&str>) {
    if planted == Some(Row::PageEventsNoListener.name()) {
        return;
    }
    let formatted = cell.session.work.read(Row::PageEventsNoListener);
    if cell.name == ROUTED {
        assert!(
            formatted > 0,
            "the cell {} armed a page.on listener yet formatted no page event",
            cell.name
        );
    } else {
        assert_eq!(
            formatted, 0,
            "the cell {} has no page.on listener yet formatted {formatted} page events",
            cell.name
        );
    }
}

/// Formats `cell`'s per-row counts as the JSON object printed to stdout.
fn cell_counts(cell: &Counted, planted: Option<&str>) -> Map<String, Value> {
    let mut counts: Map<String, Value> = Row::ALL
        .iter()
        .map(|row| (row.name().to_owned(), json!(cell.session.count(*row))))
        .collect();
    // `route_and_listener` arms a `page.on` listener (`no_listener_pages == 0`),
    // so its listened events do not count as un-listened work.
    if cell.name == ROUTED {
        counts.insert(Row::PageEventsNoListener.name().to_owned(), json!(0));
    }
    // `attended` has `session.attended.enabled: true` (so its own turn reads are
    // expected and checked in `attended_cell_checked`); every other cell has
    // `session.attended.enabled: false` and must keep `C3.turn_reads_off == 0`.
    if cell.name == ATTENDED && planted != Some(Row::ActionTurnReadsOff.name()) {
        counts.insert(Row::ActionTurnReadsOff.name().to_owned(), json!(0));
    }
    // Promoted `#4662`/`#4729` browser-observed counters:
    // - `C2.closed_root_commands`: CDP commands across closed-shadow reads in `closed_shadow`.
    // - `C5.body_reads`: `Fetch.getResponseBody` calls per recorded response in `recording`
    //   (`cache_revalidate` reads bodies for cache storage, not recording).
    let closed_root_commands = if cell.name == CLOSED_SHADOW {
        cell.session.closed_root_commands
            + if planted == Some("C2.closed_root_commands") {
                cell.session.commands
            } else {
                0
            }
    } else {
        0
    };
    let recorded_body_reads = if cell.name == RECORDING {
        cell.session.fetch_body_reads
            + if planted == Some("C5.body_reads") {
                cell.session.commands
            } else {
                0
            }
    } else {
        0
    };
    counts.insert(
        "C2.closed_root_commands".to_owned(),
        json!(closed_root_commands),
    );
    counts.insert("C5.body_reads".to_owned(), json!(recorded_body_reads));
    counts
}

/// Verifies the six closed-ticket Collie counted-work rows (`C2.closed_root_commands`,
/// `C5.cache_lookups`, `C5.cache_file_opens`, `C5.cache_body_writes`,
/// `C5.body_reads`, `C5.charset_refetches`; spec #4662, #4698).
fn closed_ticket_rows_checked(cell: &Counted, planted: Option<&str>) {
    let session = &cell.session;
    if cell.name == CLOSED_SHADOW {
        assert_eq!(
            (session.closed_root_reads, session.closed_root_syncs),
            (5, 1),
            "closed_shadow cell expected 5 reads with 1 cached DOM.getDocument sync, got ({}, {})",
            session.closed_root_reads,
            session.closed_root_syncs
        );
        assert!(
            session.closed_root_commands <= 3 * session.closed_root_reads,
            "C2.closed_root_commands exceeded <= 3 contract: {} over {} reads",
            session.closed_root_commands,
            session.closed_root_reads
        );
    } else {
        assert_eq!(
            (
                session.closed_root_reads,
                session.closed_root_commands,
                session.closed_root_syncs,
            ),
            (0, 0, 0),
            "non-closed-shadow cell {} ran closed-shadow sync work",
            cell.name
        );
    }

    if cell.name == CACHE_REVALIDATE {
        if planted != Some(Row::CacheLookups.name()) {
            let lookups = session.work.read(Row::CacheLookups);
            assert!(
                lookups > 0 && lookups <= session.requests,
                "C5.cache_lookups out of contract on {}: {lookups} over {} requests",
                cell.name,
                session.requests
            );
        }
        if planted != Some(Row::CacheFileOpens.name()) {
            assert_eq!(
                session.work.read(Row::CacheFileOpens),
                session.cache_fulfilled,
                "C5.cache_file_opens expected 1 per cache hit on {}",
                cell.name
            );
        }
        if planted != Some(Row::CacheBodyWrites.name()) {
            let writes = session.work.read(Row::CacheBodyWrites);
            assert!(
                cell.stored_responses > 0 && writes > 0 && writes <= cell.stored_responses + 1,
                "C5.cache_body_writes out of contract on {}: {writes} over {} stored responses",
                cell.name,
                cell.stored_responses
            );
        }
    } else {
        for row in [Row::CacheLookups, Row::CacheFileOpens, Row::CacheBodyWrites] {
            if planted != Some(row.name()) {
                assert_eq!(
                    session.work.read(row),
                    0,
                    "cell {} with cache off counted {}",
                    cell.name,
                    row.name()
                );
            }
        }
    }

    if cell.name == RECORDING {
        assert!(
            cell.recorded_responses > 0
                && session.fetch_body_reads > 0
                && session.fetch_body_reads <= cell.recorded_responses,
            "C5.body_reads out of contract on {}: {} Fetch.getResponseBody reads over {} recorded WARC responses",
            cell.name,
            session.fetch_body_reads,
            cell.recorded_responses
        );
    } else if cell.name == CHARSET_REFETCH {
        assert!(
            session.fetch_body_reads > 0 && session.fetch_body_reads <= cell.session.documents,
            "C5.body_reads out of contract on {}: {} Fetch.getResponseBody reads over {} documents",
            cell.name,
            session.fetch_body_reads,
            cell.session.documents
        );
    } else if cell.name != CACHE_REVALIDATE {
        assert_eq!(
            session.fetch_body_reads, 0,
            "cell {} with recording and cache off called Fetch.getResponseBody {} times",
            cell.name, session.fetch_body_reads
        );
    }

    charset_refetch_checked(cell, planted);
}

fn charset_refetch_checked(cell: &Counted, planted: Option<&str>) {
    if planted == Some(Row::CharsetRefetches.name()) {
        return;
    }
    let refetches = cell.session.work.read(Row::CharsetRefetches);
    if cell.name == CHARSET_REFETCH {
        assert!(
            refetches > 0 && refetches <= cell.session.documents,
            "C5.charset_refetches out of contract on {}: {refetches} over {} documents",
            cell.name,
            cell.session.documents
        );
    } else {
        assert_eq!(
            refetches, 0,
            "cell {} outside chunked charset path counted C5.charset_refetches",
            cell.name
        );
    }
}
fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let (planted, bypassed) = parse_args(&arguments);
    let counted: Vec<Counted> = std::thread::scope(|scope| {
        let cells: Vec<_> = cells()
            .into_iter()
            // A bypass needs the default cell alone, the one that proves the
            // cross-check.
            .filter(|cell| bypassed.is_none() || cell.name == "default")
            .map(|cell| scope.spawn(move || run(cell, planted, bypassed)))
            .collect();
        cells
            .into_iter()
            .map(|cell| cell.join().expect("invariant: a cell's checks passed"))
            .collect()
    });
    let default = &counted[0].session;
    let no_viewer = &counted
        .iter()
        .find(|cell| cell.name == "no_viewer")
        .map_or(default, |cell| &cell.session);
    let pool = &counted
        .iter()
        .find(|cell| cell.name == "pool")
        .map_or(default, |cell| &cell.session);
    for cell in &counted {
        let baseline = if matches!(
            cell.browsers,
            session::Browsers::Pool
                | session::Browsers::PoolReuseOff
                | session::Browsers::PoolSpareBlank
                | session::Browsers::PoolHops
        ) {
            pool
        } else {
            default
        };
        attended_cell_checked(cell, no_viewer, planted);
        check_and_print_cell(cell, baseline, planted);
    }
}

/// Verifies ADR 0151's attended cell matches the plain (`no_viewer`) cell on
/// C3 action rows and E5 file opens while exercising its turn, and that every
/// unattended cell reads zero turns (`C3.turn_reads_off == 0`; #1696).
fn attended_cell_checked(cell: &Counted, plain: &session::Counted, planted: Option<&str>) {
    let session = &cell.session;
    if cell.name == ATTENDED {
        if planted.is_none() {
            const MATCHING: [Row; 8] = [
                Row::ActionClickCommands,
                Row::ActionFillCommands,
                Row::ActionPressCommands,
                Row::ActionScrollCollectCommands,
                Row::ActionCheckCommands,
                Row::ActionScriptSends,
                Row::ActionOwnerRoundTrips,
                Row::RunTraceFileOpens,
            ];
            for row in MATCHING {
                assert_eq!(
                    session.count(row),
                    plain.count(row),
                    "attended cell diverged from plain cell on {}",
                    row.name()
                );
            }
            assert!(
                session.work.read(Row::ActionTurnReadsOff) > 0,
                "attended cell expected non-zero turn reads across actions and navigations"
            );
        }
    } else if planted != Some(Row::ActionTurnReadsOff.name()) {
        assert_eq!(
            session.work.read(Row::ActionTurnReadsOff),
            0,
            "unattended cell {} read an Attended Session turn ({} times)",
            cell.name,
            session.work.read(Row::ActionTurnReadsOff)
        );
    }
}

/// Enforces ADR 0140 Q4 per-navigation Provenance bounds on `cell` against the
/// scripted browser's independent intervention witnesses (`CSS.setStyleSheetText`
/// final hide), reconciles total C4 entries with `Row::NavigationProvenanceEntries`,
/// and checks Filter-list retries separately (#4794).
fn provenance_q4_checked(cell: &Counted, planted: Option<&str>) {
    let session = &cell.session;
    let summary = &cell.provenance;
    let witnessed = &session.consent_witnessed_loaders;
    let expects_consent_action = !matches!(
        cell.name,
        "consent_handling_off" | "consent_handling_detect" | "block_classification_off"
    );
    assert_eq!(
        witnessed.len(),
        usize::from(expects_consent_action),
        "the cell {} witnessed {} independent consent interventions (expected {}, loaders={witnessed:?})",
        cell.name,
        witnessed.len(),
        usize::from(expects_consent_action),
    );
    verify_records_q4(&summary.by_navigation, |key, _| witnessed.contains(key)).unwrap_or_else(
        |violations| {
            panic!(
                "the cell {} violated ADR 0140 Q4 per-navigation Provenance bounds: {violations:?}",
                cell.name
            )
        },
    );
    let writes_provenance_file = cell.name != "trace_off";
    if writes_provenance_file {
        if planted != Some(Row::NavigationProvenanceEntries.name()) {
            let counted = session.work.read(Row::NavigationProvenanceEntries);
            assert_eq!(
                summary.total_c4_entries, counted,
                "the cell {} wrote {} C4 Provenance entries to trace/provenance.jsonl vs {} counted on C4.provenance_entries",
                cell.name, summary.total_c4_entries, counted
            );
        }
    } else {
        assert_eq!(
            summary.total_c4_entries, 0,
            "the cell {} wrote {} C4 Provenance entries despite trace.keep=never",
            cell.name, summary.total_c4_entries
        );
    }
    let expects_filter_list_retry = writes_provenance_file
        && !matches!(
            cell.name,
            FILTER_LISTS_OFF | CLEAN_POOL | SERVICE_WORKERS_BLOCK | "block_classification_off"
        );
    assert_eq!(
        summary.total_filter_list_retries,
        u64::from(expects_filter_list_retry),
        "the cell {} recorded {} Filter-list retries separately from C4 (expected {})",
        cell.name,
        summary.total_filter_list_retries,
        u64::from(expects_filter_list_retry),
    );
}

fn check_and_print_cell(cell: &Counted, baseline: &session::Counted, planted: Option<&str>) {
    let session = &cell.session;
    assert!(
        session.commands > 0,
        "the cell {} sent no command",
        cell.name
    );
    assert!(
        session.reads > 0 && session.documents > 0,
        "the cell {} read no document",
        cell.name
    );
    assert!(
        session.read_commands >= session.reads,
        "the cell {} read without a command",
        cell.name
    );
    isolated_evaluated(cell.name, session);
    assert!(
        session.serializations > 0 && session.serialization_commands >= session.serializations,
        "the cell {} serialized {} pages with {} commands",
        cell.name,
        session.serializations,
        session.serialization_commands
    );
    fields_read(cell, planted);
    assert!(
        session.pages_opened > 0,
        "the cell {} opened no page",
        cell.name
    );
    requests_sent(cell, baseline.refused, planted);
    assert!(
        session.navigations > 0,
        "the cell {} navigated nowhere",
        cell.name
    );
    encodings_read(cell);
    blocks_classified(cell);
    provenance_q4_checked(cell, planted);
    page_events_counted(cell, planted);
    if cell.name == STEALTH_HUMAN_INPUT_ON {
        let human_attempts = session.attempts.get("human_input").copied().unwrap_or(0);
        let human_commands = session.count(Row::ActionHumanInputCommands);
        assert!(
            human_attempts > 0 && human_commands > 0,
            "the cell {} ran {human_attempts} human-like input attempts with {human_commands} commands",
            cell.name
        );
    }
    if matches!(cell.name, STEALTH_POOL | STEALTH_POOL_JS_INJECTION) {
        let stealth_setup = session.work.read(Row::StealthSetupCommands);
        assert!(
            stealth_setup > 0,
            "the cell {} ran zero C7.stealth_setup_commands",
            cell.name
        );
    }
    closed_ticket_rows_checked(cell, planted);
    assert_eq!(
        session.frames > 0,
        cell.viewer == session::Viewer::On,
        "the cell {} sent its viewer {} frames",
        cell.name,
        session.frames
    );
    for row in cell.removes {
        assert!(
            session.count(*row) < baseline.count(*row),
            "the cell {} leaves {} as it is ({} vs baseline {})",
            cell.name,
            row.name(),
            session.count(*row),
            baseline.count(*row),
        );
    }
    // A planted row is counted in every cell, by its plant.
    for row in cell
        .counts_none_of
        .iter()
        .filter(|row| Some(row.name()) != planted)
    {
        assert_eq!(
            session.work.read(*row),
            0,
            "the cell {} counts {}",
            cell.name,
            row.name()
        );
    }
    print_cell_json(cell, planted);
}

fn print_cell_json(cell: &Counted, planted: Option<&str>) {
    let mut counts = cell_counts(cell, planted);
    // `C5.fetch_messages_no_rule` applies to the clean relayed cell alone;
    // `C5.pauses_at_defaults` applies to the default-settings cells alone
    // (#1895). A planted run still reports the planted count in every cell.
    if cell.name != CLEAN_POOL
        && cell.name != SERVICE_WORKERS_BLOCK
        && planted != Some(Row::InterceptedFetchMessages.name())
    {
        counts.insert(Row::InterceptedFetchMessages.name().to_owned(), json!(0));
    }
    if cell.name != "default"
        && cell.name != "pool"
        && planted != Some(Row::InterceptedPausesAtDefaults.name())
    {
        counts.insert(Row::InterceptedPausesAtDefaults.name().to_owned(), json!(0));
    }
    let units = units(cell);
    // `C5.cache_body_writes` follows ADR 0140's affine model `C(N) = 1 + 1*N`:
    // one one-time `bodies/` directory creation plus one body file write per
    // stored response. Provide the fixed intercept as `baseline_counts` so
    // `marginal_slope` checks the per-stored-response slope (`<= 1`) directly.
    let (baseline_units, baseline_counts) = if cell.name == CACHE_REVALIDATE {
        (
            json!({ "stored_responses": 0 }),
            json!({ Row::CacheBodyWrites.name(): 1 }),
        )
    } else {
        (json!({}), json!({}))
    };
    println!(
        "{}",
        json!({
            "cell": cell.name,
            "units": units,
            "counts": counts,
            "baseline_units": baseline_units,
            "baseline_counts": baseline_counts,
        })
    );
}
