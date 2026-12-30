//! B2 (ADR 0140): a Session against [`CertifiedFakeCdp`] counts each CDP
//! command's work, each intercepted request's and each guarded action's, and
//! a plant of one extra unit shows in the count. Its figures against the
//! register's limits are `xtask counts`', and `--prove` runs the plant
//! through it.

#[path = "../../benches/session.rs"]
pub(crate) mod session;

mod navigation_provenance;
mod payment_and_challenge;
mod settlement_parity;

use std::collections::BTreeMap;
use std::path::Path;

use goodfetch_counted_work::Row;
use goodfetch_engine::metrics::Metrics;
use goodfetch_protocol::home::RUN_TRACE_CDP_COMMANDS;
use goodfetch_protocol::page::BROWSER_CDP_COMMAND_LOG;
use goodfetch_test_client::HomeLayout;
use rstest::rstest;
use serde_json::{Map, Value, json};

use session::{
    Armed, Browsers, Counted, GATE_REFUSED_PAGE, READ_ROWS, RUN, Viewer, counted, counting,
    identified, page_check, proxied, two_proxied_runs_on_one_engine,
};

fn run(planted: Option<Row>) -> Counted {
    run_with(Map::new(), planted)
}

fn run_with(settings: Map<String, Value>, planted: Option<Row>) -> Counted {
    run_in(Browsers::Borrowed, settings, planted)
}

fn run_in(browsers: Browsers, settings: Map<String, Value>, planted: Option<Row>) -> Counted {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    run_at(home.path(), (browsers, Viewer::Off), settings, planted)
}

fn run_at(
    home: &Path,
    watched: (Browsers, Viewer),
    settings: Map<String, Value>,
    planted: Option<Row>,
) -> Counted {
    let metrics = Metrics::none();
    let plant = planted.map(|row| counting(metrics.counted_work(), row));
    let (browsers, viewer) = watched;
    counted(
        (browsers, Armed::Nothing, viewer),
        home,
        metrics,
        settings,
        plant,
    )
}

/// C6's rows a Live view frame's work counts on, each one's count.
fn live_view_frames(work: &goodfetch_counted_work::CountedWork) -> [u64; 5] {
    [
        Row::LiveViewFileOpens,
        Row::LiveViewCompilations,
        Row::LiveViewSpawns,
        Row::LiveViewAcknowledgements,
        Row::LiveViewSeals,
    ]
    .map(|row| work.read(row))
}

/// A person watching the Session through a Live view channel (C6) gets a
/// frame as the screencast starts and one per navigation, each of which the
/// engine acknowledges to the browser with one command, sent as any other
/// (C1): nothing is opened, compiled, spawned or sealed per frame. With no
/// viewer, none of it happens.
/// Covers: `story:12-38`
#[test]
fn a_viewer_gets_a_frame_per_navigation_each_acknowledged_with_one_command() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let watched = run_at(
        home.path(),
        (Browsers::Borrowed, Viewer::On),
        Map::new(),
        None,
    );
    let unwatched = run(None);

    assert_eq!(watched.frames, 1 + watched.navigations);
    assert_eq!(
        live_view_frames(&watched.work),
        [0, 0, 0, watched.frames, 0]
    );
    assert_eq!(watched.work.read(Row::CdpSends), watched.commands);
    assert_eq!(unwatched.frames, 0);
    assert_eq!(live_view_frames(&unwatched.work), [0; 5]);
}

/// The methods the Run trace's CDP command log of the Run in `home` holds,
/// in order; `None` when its file was never written.
#[expect(
    clippy::disallowed_methods,
    reason = "a Run trace file read once its engine ended"
)]
fn logged_methods(home: &Path) -> Option<Vec<String>> {
    let file = HomeLayout::of(home).run_trace(RUN, RUN_TRACE_CDP_COMMANDS);
    let text = std::fs::read_to_string(file).ok()?;
    Some(
        text.lines()
            .map(|line| {
                let line: Value = serde_json::from_str(line).expect("a line is JSON");
                line["method"]
                    .as_str()
                    .expect("a line names its method")
                    .to_owned()
            })
            .collect(),
    )
}

/// The rows of a navigation's judgement (C4), each one's count.
fn judged(work: &goodfetch_counted_work::CountedWork) -> [u64; 4] {
    [
        Row::NavigationDetectionReads,
        Row::NavigationCompilations,
        Row::NavigationScriptCompilations,
        Row::NavigationProvenanceEntries,
    ]
    .map(|row| work.read(row))
}

/// Every command costs one encode straight into its framed bytes, one send,
/// and one decode of its answer straight into its typed returns, and with the
/// CDP command log off, its default, nothing goes to the Run trace's writer;
/// the page a Borrowed browser opens walks no memory, as the pool never
/// measures it. The browser sends events, and no command is left in the
/// connection's pending map with no caller waiting for it.
#[test]
fn a_session_counts_each_commands_work() {
    let Counted {
        commands,
        events,
        pages_opened,
        work,
        ..
    } = run(None);

    assert!(commands > 0, "the Session sent no command");
    assert!(events > 0, "the browser sent no event");
    assert_eq!(work.read(Row::CdpPendingOrphans), 0);
    assert_eq!(work.read(Row::CdpEncodes), commands);
    assert_eq!(work.read(Row::CdpSends), commands);
    assert_eq!(work.read(Row::CdpDecodes), commands);
    assert_eq!(work.read(Row::CdpLogSendsOff), 0);
    assert_eq!((pages_opened, work.read(Row::PoolWalks)), (1, 0));
    assert_eq!(work.read(Row::CdpFileOpens), 0);
}

/// A Page reads its sessions' events through its one reader, whatever reads
/// them in the Page: with a Route and a `page.on` listener on it, beside the
/// Page's standing parts, each event the browser sent visits one reader of
/// the connection, the browser's own reader for its root session's.
#[test]
fn each_event_visits_one_reader_of_the_connection_with_a_route_and_a_listener_on_the_page() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let Counted { events, work, .. } = counted(
        (Browsers::Borrowed, Armed::RouteAndListener, Viewer::Off),
        home.path(),
        metrics,
        Map::new(),
        None,
    );

    assert!(events > 0, "the browser sent no event");
    assert_eq!(work.read(Row::CdpEventVisits), events);
}

/// On each of the three documents with actions, a click, two fills sent at
/// once, a press, a scroll collection and a discovery click-to-enqueue each
/// wait for one check, which sends one command on the document's kept guard
/// bundle handle (`objectId`) and sends no script source (`C3.script_sends == 0`,
/// #1893). The guard bundle is evaluated once per document (four times across
/// the four non-blocked documents), and neither `check.js`, `disarm.js`, nor
/// `set_value.js` is sent again. Each kind's commands: the click checks,
/// moves, presses and releases the pointer and disarms; each fill checks and
/// inserts its text, the second in its turn after the first, which costs it no
/// command more; the press checks, sends its key down and up, and waits for
/// the renderer; each scroll collection's scroll checks and scrolls the last
/// match in one command (#807); each discovery click-to-enqueue checks, moves,
/// presses and releases the pointer and disarms (#1475). With Run trace
/// Timeline capture active by default (#1026), each guarded action also sends
/// `Page.captureScreenshot` and `DOMSnapshot.captureSnapshot` inside the guard
/// (+2 commands per attempt); under `trace.keep: "never"` (`trace_off`), each
/// kind returns to its non-trace baseline `[15, 12, 12, 3, 15]`.
#[test]
fn a_sessions_actions_count_each_check_and_their_commands_by_kind() {
    let counted = run(None);
    let checks = counted.checks;

    assert_eq!(
        counted.attempts,
        BTreeMap::from([
            ("click", 3),
            ("click_to_enqueue", 3),
            ("fill", 6),
            ("press", 3),
            ("scroll_collect", 3),
        ])
    );
    assert_eq!(checks, 18);
    assert_eq!(counted.count(Row::ActionScriptSends), 0);
    assert_eq!(counted.count(Row::ActionCheckCommands), checks);
    assert_eq!(counted.guard_installs, counted.documents);
    assert_eq!(counted.guard_source_sends, counted.guard_installs);
    assert_eq!(
        [
            Row::ActionClickCommands,
            Row::ActionFillCommands,
            Row::ActionPressCommands,
            Row::ActionScrollCollectCommands,
            Row::ActionClickToEnqueueCommands,
        ]
        .map(|row| counted.count(row)),
        [21, 24, 18, 9, 21]
    );
    // Each attempt asks its Page's owner for its turn, once.
    assert_eq!(counted.count(Row::ActionOwnerRoundTrips), 18);

    let trace_off = run_with(
        Map::from_iter([("trace".to_owned(), json!({ "keep": "never" }))]),
        None,
    );
    assert_eq!(
        [
            Row::ActionClickCommands,
            Row::ActionFillCommands,
            Row::ActionPressCommands,
            Row::ActionScrollCollectCommands,
            Row::ActionClickToEnqueueCommands,
        ]
        .map(|row| trace_off.count(row)),
        [15, 12, 12, 3, 15]
    );
    assert_eq!(trace_off.count(Row::ActionOwnerRoundTrips), 18);
}

/// With a `page.add_locator_handler` registered on the page, every guarded
/// action's `Turn::check` checks the handler inline inside the kept guard
/// bundle handle (`PageWorlds`), keeping `C2.commands`, `C2.world_creations`,
/// `C3.script_sends`, `C3.check_commands`, `C3.commands.*`, and
/// `C3.owner_round_trips` identical to a page with no handler registered
/// (ADR 0140, #3283).
/// Covers: `story:5-54`, `operation:page.add_locator_handler`
#[test]
fn a_registered_locator_handler_keeps_c2_and_c3_counts_at_register_figures() {
    let _env = goodfetch_test_support::TestEnv::new();
    let without = run(None);
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let with_handler = counted(
        (Browsers::Borrowed, Armed::LocatorHandler, Viewer::Off),
        home.path(),
        metrics,
        Map::new(),
        None,
    );

    assert_eq!(without.locator_handler_checks, 0);
    assert_eq!(with_handler.locator_handler_checks, with_handler.checks);
    assert_eq!(with_handler.checks, without.checks);
    assert_eq!(with_handler.guard_installs, with_handler.documents);
    assert_eq!(with_handler.guard_source_sends, with_handler.guard_installs);
    assert_eq!(with_handler.count(Row::ActionScriptSends), 0);
    assert_eq!(with_handler.count(Row::PageReadWorldCreations), 0);
    assert_eq!(
        with_handler.count(Row::PageReadCommands),
        without.count(Row::PageReadCommands)
    );
    assert_eq!(
        with_handler.count(Row::ActionCheckCommands),
        without.count(Row::ActionCheckCommands)
    );
    assert_eq!(
        [
            Row::ActionClickCommands,
            Row::ActionFillCommands,
            Row::ActionPressCommands,
            Row::ActionScrollCollectCommands,
            Row::ActionOwnerRoundTrips,
        ]
        .map(|row| with_handler.count(row)),
        [
            Row::ActionClickCommands,
            Row::ActionFillCommands,
            Row::ActionPressCommands,
            Row::ActionScrollCollectCommands,
            Row::ActionOwnerRoundTrips,
        ]
        .map(|row| without.count(row))
    );
}

/// A page with no `page.on` listener formats no page event even when every
/// network, WebSocket, lifecycle, console, and uncaught-exception event fires;
/// a page with a `page.on("request")` listener formats only its 36 request
/// events across the 6 navigations (`C1.page_events_no_listener`, ADR 0140,
/// #2374).
/// Covers: `story:5-48`
#[test]
fn a_session_with_no_listener_formats_no_page_events_and_a_listener_counts_only_its_own() {
    let unheard = run(None);
    assert!(unheard.events > 0, "the browser sent no event");
    assert_eq!(unheard.work.read(Row::PageEventsNoListener), 0);

    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let listened = counted(
        (Browsers::Borrowed, Armed::RouteAndListener, Viewer::Off),
        home.path(),
        metrics,
        Map::new(),
        None,
    );
    assert_eq!(listened.requests, 36);
    assert_eq!(
        listened.work.read(Row::PageEventsNoListener),
        listened.requests
    );
}

/// A plant adds one unit of its row per command, which takes the row past
/// its limit.
#[rstest]
#[case::sends(Row::CdpSends, 2)]
#[case::decodes(Row::CdpDecodes, 2)]
#[case::log_sends(Row::CdpLogSendsOff, 1)]
#[case::file_opens(Row::CdpFileOpens, 1)]
#[case::page_events_no_listener(Row::PageEventsNoListener, 1)]
/// A page's walk is planted per command, at least one per page opened.
#[case::pool_walks(Row::PoolWalks, 1)]
fn a_planted_unit_adds_one_a_command(#[case] row: Row, #[case] per_command: u64) {
    let Counted { commands, work, .. } = run(Some(row));

    assert_eq!(work.read(row), per_command * commands, "{}", row.name());
}

/// With `browser.cdp_command_log` off, its default, no command's method goes
/// to the Run trace's writer and the log's file is never written, however
/// many browsers the Run launches and closes.
/// Covers: `setting:browser.cdp_command_log`
#[test]
fn the_command_log_off_writes_no_file() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");

    let Counted { commands, work, .. } =
        run_at(home.path(), (Browsers::Pool, Viewer::Off), Map::new(), None);

    assert!(commands > 0, "the Session sent no command");
    assert_eq!(
        (work.read(Row::CdpLogSendsOff), logged_methods(home.path())),
        (0, None)
    );
}

/// With `browser.cdp_command_log` on, every command the Run's browsers read
/// is on file by its method, each launched browser's `Browser.close`
/// included, as each is sent to its writer once.
/// Covers: `setting:browser.cdp_command_log`
#[test]
fn the_command_log_on_holds_every_commands_method() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let settings = Map::from_iter([(BROWSER_CDP_COMMAND_LOG.name.to_owned(), json!(true))]);

    let Counted { commands, work, .. } =
        run_at(home.path(), (Browsers::Pool, Viewer::Off), settings, None);

    let methods = logged_methods(home.path()).expect("the command log is written");
    assert_eq!(
        (
            work.read(Row::CdpLogSendsOff),
            u64::try_from(methods.len()).expect("invariant: a few lines"),
        ),
        (commands, commands)
    );
    assert!(
        methods.iter().any(|method| method == "Browser.close"),
        "{methods:?}"
    );
}

/// A planted encode adds one a command to the encodes the Session counts.
#[test]
fn a_planted_encode_adds_one_a_command() {
    let unplanted = run(None);
    let planted = run(Some(Row::CdpEncodes));

    assert_eq!(planted.commands, unplanted.commands);
    assert_eq!(
        planted.work.read(Row::CdpEncodes) - unplanted.work.read(Row::CdpEncodes),
        planted.commands
    );
}

/// Each engine read in a frame (locator wait, default-mode `page.aria_snapshot`,
/// 200-cell table `locator.all_text_contents`, or isolated-world page function)
/// sends one command in the kept isolated world of that frame's document, making
/// no world once the document's world was made, once its Page's owner answered
/// its one ask (ADR 0146): every command sent while the program read is a
/// read's, and six reads (two locator waits, one default-mode
/// `page.aria_snapshot`, one 200-cell `locator.all_text_contents`, and two
/// isolated evaluates) ran in each of the four non-blocked documents (#3281).
///
/// Covers: `story:5-32`, `story:5-33`
#[test]
fn each_read_counts_its_commands_its_world_and_its_ask() {
    let counted = run(None);

    assert_eq!((counted.reads, counted.documents), (24, 4));
    assert_eq!(counted.table_reads, 4);
    assert_eq!(
        READ_ROWS.map(|row| counted.count(row)),
        [counted.reads, 0, 0, counted.reads]
    );
    assert_eq!(counted.read_commands, counted.count(Row::PageReadCommands));
}

/// Isolated-world `page.evaluate` and `locator.scroll_collect` calls run in the
/// page-functions world kept per frame and document (`Page.createIsolatedWorld`
/// once per document, never per call) and install the result walker once per
/// context, calling it by remote-object handle on every evaluation without
/// resending `walk.js` or `collect.js` (ADR 0140's C2, case C2-4, #3238, #807).
#[test]
fn isolated_evaluate_creates_one_world_and_installs_walker_once_per_document() {
    let counted = run(None);

    assert_eq!(counted.documents, 4);
    assert_eq!(counted.isolated_evaluates, 18);
    assert_eq!(counted.isolated_world_creations, counted.documents);
    assert_eq!(counted.walker_installs, counted.documents);
    assert_eq!(counted.walker_source_sends, counted.walker_installs);
}

/// A formats read serializes the page with two commands, `DOM.getDocument`
/// and `DOM.getOuterHTML`, each counted on its row (ADR 0140): every command
/// sent while the program read formats is the serialization's, one in each of
/// the four non-blocked documents.
#[test]
fn each_serialization_counts_its_two_commands() {
    let counted = run(None);

    assert_eq!(counted.serializations, 4);
    assert_eq!(
        (
            counted.count(Row::PageSerializationCommands),
            counted.serialization_commands
        ),
        (2 * counted.serializations, 2 * counted.serializations)
    );
}

/// A `page.read` sends one command, its call in the kept isolated world,
/// whatever number of fields it holds (ADR 0147): the program reads one
/// field and twenty in each of the four non-blocked documents, and C2's
/// `read_commands` counts every command the browser read meanwhile.
#[test]
fn a_fields_read_sends_the_same_one_command_at_one_field_and_at_twenty() {
    let counted = run(None);

    assert_eq!(counted.field_reads, 8);
    assert_eq!(counted.field_rows, BTreeMap::from([(1, 4), (20, 4)]));
    assert_eq!(counted.field_read_commands, counted.field_rows);
    assert_eq!(
        counted.count(Row::PageFieldReadCommands),
        counted.field_reads
    );
}

/// A plant runs once per command the browser reads, one per `page.read`.
#[test]
fn a_planted_unit_adds_one_a_fields_read() {
    let counted = run(Some(Row::PageFieldReadCommands));

    assert_eq!(
        counted.count(Row::PageFieldReadCommands),
        2 * counted.field_reads
    );
}

/// A plant runs once per command the browser reads, two per serialization.
#[test]
fn a_planted_unit_adds_two_a_serialization() {
    let counted = run(Some(Row::PageSerializationCommands));

    assert_eq!(
        counted.count(Row::PageSerializationCommands),
        4 * counted.serializations
    );
}

/// A plant runs once per command the browser reads, one per read, so each of
/// C2's rows gains one unit a read.
#[rstest]
#[case::commands(Row::PageReadCommands, 1)]
#[case::world_creations(Row::PageReadWorldCreations, 0)]
#[case::document_worlds(Row::PageReadDocumentWorlds, 0)]
#[case::owner_round_trips(Row::PageReadOwnerRoundTrips, 1)]
fn a_planted_unit_adds_one_a_read(#[case] row: Row, #[case] per_read: u64) {
    let counted = run(Some(row));

    assert_eq!(
        counted.count(row),
        (per_read + 1) * counted.reads,
        "{}",
        row.name()
    );
}

/// An action's row counts per check or per attempt, each of which sends at
/// least one command, so a plant of one unit per command adds at least one
/// per check and per attempt, past each row's limit.
#[rstest]
#[case::script_sends(Row::ActionScriptSends)]
#[case::check_commands(Row::ActionCheckCommands)]
#[case::click_commands(Row::ActionClickCommands)]
#[case::fill_commands(Row::ActionFillCommands)]
#[case::press_commands(Row::ActionPressCommands)]
#[case::scroll_collect_commands(Row::ActionScrollCollectCommands)]
#[case::click_to_enqueue_commands(Row::ActionClickToEnqueueCommands)]
#[case::owner_round_trips(Row::ActionOwnerRoundTrips)]
fn a_planted_unit_adds_one_a_command_to_an_actions_row(#[case] row: Row) {
    let unplanted = run(None);

    let planted = run(Some(row));

    assert_eq!(planted.commands, unplanted.commands);
    assert_eq!(
        planted.work.read(row),
        unplanted.work.read(row) + planted.commands,
        "{}",
        row.name()
    );
}

/// Every request the page sends passes the interception (C5): each pause and
/// each answer to it is a `Fetch` message, as is the page's `Fetch.enable`;
/// each request leaving while Filter lists are on (5 of the 6 navigations, the
/// 6th being ADR 0047's blocking-off retry of the challenge page) is matched
/// once against the Filter lists; no pause waits for anything, so the page's
/// reader answers each one with no task started, and each refusal sends one
/// entry to the Run trace's writer, which opens no file for it; nothing is
/// compiled.
#[test]
fn a_session_counts_each_intercepted_requests_work() {
    let Counted {
        requests,
        paused,
        refused,
        fulfilled,
        work,
        ..
    } = run(None);

    assert!(
        refused == 11 && fulfilled == 5 && requests > refused && paused > requests,
        "{requests} requests, {paused} pauses, {refused} refused, {fulfilled} stand-ins"
    );
    assert_eq!(
        [
            Row::InterceptedFetchMessages,
            Row::InterceptedPausesAtDefaults,
            Row::InterceptedAnswers,
            Row::InterceptedMatches,
            Row::InterceptedSpawns,
            Row::InterceptedEntries,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
        ]
        .map(|row| work.read(row)),
        [
            2 * paused + 1,
            paused,
            paused,
            requests - 6,
            0,
            refused,
            0,
            0
        ]
    );
}

/// A clean relayed pool Session (all Filter lists and `browser.block_resources`
/// off, no route, placeholder, or gate) primes the egress relay's 407
/// credentials once per Session (`C7.relay_auth_pages == 1`) and opens its
/// pages without `Fetch.enable`, pausing zero requests and sending zero
/// per-request `Fetch` messages (`C5.fetch_messages_no_rule == 0`, #1895).
#[test]
fn a_clean_relayed_pool_session_primes_auth_once_and_pauses_nothing() {
    let settings = Map::from_iter([
        (
            "filter_lists".to_owned(),
            json!({
                "ads": false,
                "trackers": false,
                "annoyances": false,
                "first_party_scripts": false,
            }),
        ),
        ("browser".to_owned(), json!({ "block_resources": [] })),
    ]);
    let Counted {
        requests,
        paused,
        refused,
        fulfilled,
        sessions_opened,
        pages_opened,
        blocks_found,
        work,
        ..
    } = run_in(Browsers::Pool, settings, None);

    assert_eq!((sessions_opened, pages_opened, blocks_found), (1, 1, 1));
    assert_eq!((requests, paused, refused, fulfilled), (30, 0, 0, 0));
    assert_eq!(
        [
            Row::InterceptedFetchMessages,
            Row::InterceptedPausesAtDefaults,
            Row::InterceptedAnswers,
            Row::InterceptedMatches,
            Row::InterceptedSpawns,
            Row::InterceptedCompilations,
            Row::RelayAuthPages,
        ]
        .map(|row| work.read(row)),
        [0, 0, 0, 0, 0, 0, 1]
    );
    assert!(
        work.read(Row::PageOpeningCommands) <= pages_opened * 13,
        "clean pool opening commands should stay at or below 13 per page: {} over {pages_opened}",
        work.read(Row::PageOpeningCommands)
    );
}

/// A Session with `browser.block_resources: ["image"]` blocks every allowed
/// image beside the Filter lists' blocks and stand-ins, with zero spawns,
/// zero file opens and zero compilations per request (C5).
#[test]
fn a_session_with_block_resources_blocks_its_images_with_no_compilations_or_spawns() {
    let settings = Map::from_iter([(
        "browser".to_owned(),
        json!({ "block_resources": ["image"] }),
    )]);
    let Counted {
        requests,
        paused,
        refused,
        fulfilled,
        work,
        ..
    } = run_with(settings, None);

    assert_eq!((refused, fulfilled), (17, 5));
    assert_eq!(
        [
            Row::InterceptedFetchMessages,
            Row::InterceptedPausesAtDefaults,
            Row::InterceptedAnswers,
            Row::InterceptedMatches,
            Row::InterceptedSpawns,
            Row::InterceptedEntries,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
        ]
        .map(|row| work.read(row)),
        [
            2 * paused + 1,
            paused,
            paused,
            requests - 6,
            0,
            refused,
            0,
            0
        ]
    );
}

/// With every Filter list and `browser.block_resources` off, nothing is
/// matched against the lists, no stand-in is answered and zero compilations
/// happen (C5).
#[test]
fn an_all_off_session_counts_no_filter_list_matches_or_stand_ins() {
    let settings = Map::from_iter([
        (
            "filter_lists".to_owned(),
            json!({
                "ads": false,
                "trackers": false,
                "annoyances": false,
                "first_party_scripts": false,
            }),
        ),
        ("browser".to_owned(), json!({ "block_resources": [] })),
    ]);
    let Counted {
        paused,
        refused,
        fulfilled,
        work,
        ..
    } = run_with(settings, None);

    assert_eq!((refused, fulfilled), (5, 0));
    assert_eq!(
        [
            Row::InterceptedFetchMessages,
            Row::InterceptedAnswers,
            Row::InterceptedMatches,
            Row::InterceptedSpawns,
            Row::InterceptedEntries,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
        ]
        .map(|row| work.read(row)),
        [2 * paused + 1, paused, 0, 0, refused, 0, 0]
    );
}

/// An `identified` Session signs each request it continues (#1551): its key
/// was resolved as it opened, so signing compiles nothing and each pause is
/// still answered once (C5). A Session that is not identified signs none.
/// Covers: `setting:identified.signing_key`
#[test]
fn an_identified_session_signs_each_request_with_one_answer_and_nothing_compiled() {
    let standard = run_in(Browsers::Pool, Map::new(), None);

    let Counted {
        requests,
        paused,
        continued,
        fulfilled,
        signed,
        work,
        ..
    } = run_in(Browsers::Pool, identified(), None);

    assert!(
        requests > 0 && continued > 0 && fulfilled == 5,
        "requests={requests} continued={continued} fulfilled={fulfilled}"
    );
    assert_eq!(
        (
            standard.signed,
            signed,
            work.read(Row::InterceptedAnswers),
            work.read(Row::InterceptedCompilations),
        ),
        (0, continued, paused, 0)
    );
}

/// A plant adds one unit of its row per command, and every intercepted
/// request's unit is answered by a command, so the row passes its limit.
#[rstest]
#[case::fetch_messages(Row::InterceptedFetchMessages)]
#[case::pauses_at_defaults(Row::InterceptedPausesAtDefaults)]
#[case::relay_auth_pages(Row::RelayAuthPages)]
#[case::cache_digests(Row::CacheDigests)]
#[case::spawns(Row::InterceptedSpawns)]
#[case::file_opens(Row::InterceptedFileOpens)]
#[case::matches(Row::InterceptedMatches)]
#[case::answers(Row::InterceptedAnswers)]
#[case::compilations(Row::InterceptedCompilations)]
#[case::entries(Row::InterceptedEntries)]
#[case::observed_body_reads(Row::ObservedBodyReads)]
fn a_planted_unit_adds_one_to_an_intercepted_requests_row_a_command(#[case] row: Row) {
    let unplanted = run(None).work.read(row);

    let Counted { commands, work, .. } = run(Some(row));

    assert_eq!(work.read(row), unplanted + commands, "{}", row.name());
}

/// B2's navigations include a challenge page that finds a `BlockCause::Challenge`
/// through `recovery`'s one composed detection read on Borrowed (with and
/// without Filter lists and Page check) and Pool sessions, keeping
/// `C4.detection_reads <= 2` and `C4.compilations == 0` on a real Block-cause
/// navigation (ADR 0140's C4, #849, #3241).
#[test]
fn b2_navigations_include_a_challenge_page_that_finds_a_block_cause_within_c4_limits() {
    let default = run(None);
    assert_eq!(default.blocks_found, 1);
    assert_eq!(default.navigations, 6);
    assert_eq!(judged(&default.work), [2 * default.navigations, 0, 0, 6]);
    assert_eq!(default.consent_witnessed_loaders.len(), 1);

    let lists_off = run_with(
        Map::from_iter([
            (
                "filter_lists".to_owned(),
                json!({
                    "ads": false,
                    "trackers": false,
                    "annoyances": false,
                    "first_party_scripts": false,
                }),
            ),
            ("browser".to_owned(), json!({ "block_resources": [] })),
        ]),
        None,
    );
    assert_eq!(lists_off.blocks_found, 1);
    assert_eq!(lists_off.navigations, 5);
    assert_eq!(
        judged(&lists_off.work),
        [2 * lists_off.navigations, 0, 0, 5]
    );
    assert_eq!(lists_off.consent_witnessed_loaders.len(), 1);

    let checked_settings = match page_check() {
        Value::Object(settings) => settings,
        other => panic!("settings are an object, not {other}"),
    };
    let checked = run_with(checked_settings, None);
    assert_eq!(checked.blocks_found, 1);
    assert_eq!(checked.navigations, 6);
    assert_eq!(judged(&checked.work), [2 * checked.navigations, 0, 0, 1]);
    assert_eq!(checked.consent_witnessed_loaders.len(), 1);

    let pool = run_in(Browsers::Pool, Map::new(), None);
    assert_eq!(pool.blocks_found, 1);
    assert_eq!(pool.navigations, 6);
    assert_eq!(judged(&pool.work), [2 * pool.navigations, 0, 0, 6]);
    assert_eq!(pool.consent_witnessed_loaders.len(), 1);
}

/// With no Page check, each navigation runs at most two detection reads:
/// the Consent prompt runner's start per document, and one composed read
/// covering Block markers, the built-in detector, Consent first-pass
/// detection, and `document.characterSet` (ADR 0140's C4, #3239). It
/// compiles nothing, and under Q4 (#4794) the built-in detector writes one
/// ordinary Provenance entry on each non-challenged navigation (plus the
/// retried challenge navigation), the Consent page's witnessed final hide
/// adds its conditional `+1` entry, and the Filter-list retry is accounted
/// separately (`navigations == 6`).
#[test]
fn each_navigation_counts_its_judgements_reads_and_entries() {
    let Counted {
        navigations, work, ..
    } = run(None);

    assert_eq!(navigations, 6);
    assert_eq!(judged(&work), [2 * navigations, 0, 0, navigations]);
}

/// A Page check runs inside the same composed read in place of the built-in
/// detector, and its URL matchers compile once when its Session opens, so
/// each navigation compiles nothing (`C4.compilations == 0`, ADR 0140,
/// #3240); the built-in detector writes no entry and the challenge page's
/// Filter-list retry is accounted separately (#4794), so only the Consent
/// prompt's witnessed action entry is left (`1`).
#[test]
fn a_page_check_reads_in_the_detectors_place_and_compiles_once_at_session_open() {
    let settings = match page_check() {
        Value::Object(settings) => settings,
        other => panic!("settings are an object, not {other}"),
    };

    let Counted {
        navigations, work, ..
    } = run_with(settings, None);

    assert_eq!(judged(&work), [2 * navigations, 0, 0, 1]);
}

/// A Page check with a regex URL matcher compiles once when its Session
/// opens too (`C4.compilations == 0`, ADR 0140, #3240).
#[test]
fn a_regex_page_check_compiles_once_at_session_open() {
    let settings = Map::from_iter([(
        "session".to_owned(),
        json!({
            "page_check": {
                "login_page": { "kind": "regex", "pattern": "/login$" },
                "expected_page": { "kind": "css", "selector": "main" },
            }
        }),
    )]);

    let Counted {
        navigations, work, ..
    } = run_with(settings, None);

    assert_eq!(judged(&work), [2 * navigations, 0, 0, 1]);
}

/// A navigation reads `document.characterSet` inside its composed detection
/// read with no separate `Runtime.evaluate` call, covering both UTF-8 pages
/// and B2's `Shift_JIS` page (ADR 0140's C4, #699, #3239, #3241).
#[test]
fn a_navigation_reads_document_encoding_without_runtime_evaluate() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let settings = Map::from_iter([(BROWSER_CDP_COMMAND_LOG.name.to_owned(), json!(true))]);

    let Counted {
        navigations,
        documents,
        encodings,
        guard_installs,
        ..
    } = run_at(
        home.path(),
        (Browsers::Borrowed, Viewer::Off),
        settings,
        None,
    );

    assert_eq!(navigations, 6);
    assert_eq!(documents, 4);
    assert_eq!(guard_installs, documents);
    assert_eq!(
        encodings,
        vec![
            Some("UTF-8".to_owned()),
            Some("UTF-8".to_owned()),
            Some("Shift_JIS".to_owned()),
            Some("UTF-8".to_owned()),
        ]
    );
    let methods = logged_methods(home.path()).expect("the command log was written");
    let evaluates = methods
        .iter()
        .filter(|method| method.as_str() == "Runtime.evaluate")
        .count();
    assert_eq!(
        evaluates,
        usize::try_from(guard_installs).unwrap_or(0),
        "only the one-per-document guard bundle installations send Runtime.evaluate, never navigation encoding reads: {methods:?}"
    );
}

/// Across a navigation's Consent prompt runner start, composed detection read,
/// live hiding, and later guard reads, each document creates `GUARD_WORLD` at
/// most once (`PageWorlds` single-flight sharing, ADR 0140's C4, case C4-2,
/// #3240).
#[test]
fn each_navigation_creates_at_most_one_guard_world_across_consent_and_detection() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let settings = Map::from_iter([(BROWSER_CDP_COMMAND_LOG.name.to_owned(), json!(true))]);

    let Counted {
        navigations,
        isolated_world_creations,
        ..
    } = run_at(
        home.path(),
        (Browsers::Borrowed, Viewer::Off),
        settings,
        None,
    );

    assert_eq!(navigations, 6);
    let methods = logged_methods(home.path()).expect("the command log was written");
    let total_world_creations = u64::try_from(
        methods
            .iter()
            .filter(|method| method.as_str() == "Page.createIsolatedWorld")
            .count(),
    )
    .expect("invariant: a few world creations");
    assert!(
        total_world_creations >= isolated_world_creations,
        "command log recorded fewer Page.createIsolatedWorld calls ({total_world_creations}) than isolated page-function world creations ({isolated_world_creations})"
    );
    let guard_world_creations = total_world_creations - isolated_world_creations;
    assert_eq!(
        guard_world_creations, navigations,
        "expected 1 guard world creation per navigation ({navigations}), got {guard_world_creations} (total={total_world_creations}, page_functions={isolated_world_creations})"
    );
}

/// With `consent.handling: detect` the Consent prompt runner still starts and
/// looks (`2 * navigations` detection reads and its outcome Provenance entry),
/// whereas with `consent.handling: off` a navigation makes no start and no
/// read of the runner (ADR 0048, #2434, #3240).
#[test]
fn consent_handling_detect_starts_and_looks_while_off_makes_no_start_or_read() {
    let detect_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let detect_settings = Map::from_iter([
        (BROWSER_CDP_COMMAND_LOG.name.to_owned(), json!(true)),
        ("consent".to_owned(), json!({ "handling": "detect" })),
    ]);
    let detect = run_at(
        detect_home.path(),
        (Browsers::Borrowed, Viewer::Off),
        detect_settings,
        None,
    );
    let detect_methods = logged_methods(detect_home.path()).expect("detect command log");
    assert_eq!(
        judged(&detect.work),
        [2 * detect.navigations, 0, 0, detect.navigations - 1]
    );
    assert!(
        detect.consent_witnessed_loaders.is_empty(),
        "consent.handling: detect must not witness any consent action"
    );
    assert!(
        detect_methods
            .iter()
            .any(|method| method == "Runtime.addBinding"),
        "consent.handling: detect must still start the Consent prompt runner"
    );

    let off_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let off_settings = Map::from_iter([
        (BROWSER_CDP_COMMAND_LOG.name.to_owned(), json!(true)),
        ("consent".to_owned(), json!({ "handling": "off" })),
    ]);
    let off = run_at(
        off_home.path(),
        (Browsers::Borrowed, Viewer::Off),
        off_settings,
        None,
    );
    let off_methods = logged_methods(off_home.path()).expect("off command log");
    assert_eq!(
        judged(&off.work),
        [off.navigations, 0, 0, off.navigations - 1]
    );
    assert!(
        off.consent_witnessed_loaders.is_empty(),
        "consent.handling: off must not witness any consent action"
    );
    assert!(
        !off_methods
            .iter()
            .any(|method| method == "Runtime.addBinding"),
        "consent.handling: off must never start or bind the Consent prompt runner: {off_methods:?}"
    );
}

/// A plant adds one unit of its navigation row per command the browser reads.
#[rstest]
#[case::detection_reads(Row::NavigationDetectionReads)]
#[case::compilations(Row::NavigationCompilations)]
#[case::script_compilations(Row::NavigationScriptCompilations)]
#[case::provenance_entries(Row::NavigationProvenanceEntries)]
fn a_planted_unit_adds_one_to_a_navigation_row_a_command(#[case] row: Row) {
    let unplanted = run(None).work.read(row);

    let Counted { commands, work, .. } = run(Some(row));

    assert_eq!(work.read(row), unplanted + commands, "{}", row.name());
}

/// In the browser pool (C7), the five pages run in one Session of the pool
/// with page reuse on (`spare_page: live`), reusing one target across all five
/// requests (the 4 non-blocked pages released back to the Session and the
/// blocked challenge page closed on error): memory is judged on governor
/// samples, so opening a page walks no browser processes.
#[test]
fn a_pool_page_walks_no_browsers_memory_when_opening() {
    let Counted {
        pages_opened,
        pages_released,
        work,
        ..
    } = run_in(Browsers::Pool, Map::new(), None);

    assert_eq!(
        (
            pages_opened,
            pages_released,
            work.read(Row::PoolWalks),
            work.read(Row::RunnerRegistrations),
            work.read(Row::PageReleaseCommands),
        ),
        (1, 4, 0, 1, 0)
    );
}

/// A page's opening counts each of its commands (C7): its target's creation
/// and attachment, then its own pipelined set-up (its focus, `Page.enable`,
/// its lifecycle events, `Network.enable`), then the Session's (the
/// interception's `Fetch.enable`, pipelined `DOM.enable` and `CSS.enable` for
/// live hiding, the combined guard-world marker + Consent prompt runner
/// script, and its children's auto-attach). A Borrowed browser's page keeps
/// its own identity and device metrics (11 opening commands), and the
/// Session's browser context was found as it opened.
#[test]
fn a_borrowed_pages_opening_counts_each_command_it_awaits() {
    let Counted {
        pages_opened, work, ..
    } = run(None);

    assert_eq!(
        (
            pages_opened,
            work.read(Row::PageOpeningCommands),
            work.read(Row::RunnerRegistrations),
        ),
        (1, 11, 1)
    );
}

/// A pool page of the headless browser takes its window's identity
/// (`Emulation.setUserAgentOverride`) and exact viewport override
/// (`Emulation.setDeviceMetricsOverride`), two commands more than Borrowed
/// while staying at 13 opening commands because the guard-world marker and
/// Consent prompt runner share one `Page.addScriptToEvaluateOnNewDocument`
/// (#4054). With page reuse on, all five pages share one target (13 opening
/// commands, 1 runner registration, 0 release commands over 4 releases); with
/// reuse off, each opens its own target (5 * 13 opening commands, 5 runner
/// registrations); with `spare_page: blank`, each release sends one
/// `Page.navigate("about:blank")` (`C7.release_commands` = 4 over 4 releases).
#[test]
fn a_pool_pages_opening_counts_its_windows_identity_too() {
    let reused = run_in(Browsers::Pool, Map::new(), None);
    assert_eq!(
        (
            reused.pages_opened,
            reused.pages_released,
            reused.work.read(Row::PageOpeningCommands),
            reused.work.read(Row::RunnerRegistrations),
            reused.work.read(Row::PageReleaseCommands),
        ),
        (1, 4, 13, 1, 0)
    );

    let hops = run_in(Browsers::PoolHops, Map::new(), None);
    assert_eq!(
        (
            hops.pages_opened,
            hops.pages_released,
            hops.hops,
            hops.work.read(Row::PageOpeningCommands),
            hops.work.read(Row::RunnerRegistrations),
            hops.work.read(Row::PageReleaseCommands),
            hops.count(Row::HopPagesOpened),
            hops.count(Row::HopCommands),
            hops.count(Row::HopPauses),
        ),
        (1, 4, 4, 13, 1, 0, 0, 16, 8)
    );

    let off = run_in(Browsers::PoolReuseOff, Map::new(), None);
    assert_eq!(
        (
            off.pages_opened,
            off.pages_released,
            off.work.read(Row::PageOpeningCommands),
            off.work.read(Row::RunnerRegistrations),
            off.work.read(Row::PageReleaseCommands),
        ),
        (5, 4, 5 * 13, 5, 0)
    );

    let blank = run_in(Browsers::PoolSpareBlank, Map::new(), None);
    assert_eq!(
        (
            blank.pages_opened,
            blank.pages_released,
            blank.work.read(Row::PageOpeningCommands),
            blank.work.read(Row::RunnerRegistrations),
            blank.work.read(Row::PageReleaseCommands),
        ),
        (1, 4, 13, 1, 4)
    );
}

/// A plant adds one unit of `C7.runner_registrations` or `C7.release_commands`
/// per command the browser reads.
#[rstest]
#[case::runner_registrations(Row::RunnerRegistrations)]
#[case::release_commands(Row::PageReleaseCommands)]
#[case::hop_pages_opened(Row::HopPagesOpened)]
#[case::hop_commands(Row::HopCommands)]
#[case::hop_pauses(Row::HopPauses)]
fn a_planted_unit_adds_one_c7_reuse_row_a_command(#[case] row: Row) {
    let unplanted = run_in(Browsers::Pool, Map::new(), None);
    let planted = run_in(Browsers::Pool, Map::new(), Some(row));
    assert_eq!(
        planted.work.read(row),
        unplanted.work.read(row) + planted.commands
    );
}

/// A Session of the browser pool makes its browser context once, as it
/// opens, whatever the pages it opens; a Borrowed browser's Session finds
/// the browser's default one and makes none (C7).
#[rstest]
#[case::pool(Browsers::Pool, 1)]
#[case::borrowed(Browsers::Borrowed, 0)]
fn a_session_makes_its_browser_context_once(#[case] browsers: Browsers, #[case] made: u64) {
    let Counted {
        sessions_opened,
        work,
        ..
    } = run_in(browsers, Map::new(), None);

    assert_eq!(
        (sessions_opened, work.read(Row::ContextsCreated)),
        (1, made)
    );
}

/// A pool browser launch with a matching digest record skips content digesting
/// (`C7.cache_digests == 0`), and `browser_cache.verify = "every_launch"` in
/// user configuration digests once per launch (`C7.cache_digests == 1`)
/// (#2180).
///
/// Covers: `setting:browser_cache.verify`
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous test setup writes configuration.toml before the engine runtime starts"
)]
#[test]
fn pool_launch_counts_zero_cache_digests_with_matching_record_and_one_under_every_launch() {
    let Counted { launches, work, .. } = run_in(Browsers::Pool, Map::new(), None);
    assert_eq!((launches, work.read(Row::CacheDigests)), (1, 0));

    // With `browser_cache.verify = "every_launch"` in user configuration, the
    // pool launch digests the seeded fixture build once.
    let home = tempfile::tempdir().expect("invariant: temp folder");
    let config_dir = home.path().join("0.0");
    std::fs::create_dir_all(&config_dir).expect("invariant: config dir");
    std::fs::write(
        config_dir.join("configuration.toml"),
        "version = \"0.1\"\n\n[settings]\nbrowser_cache.verify = \"every_launch\"\n",
    )
    .expect("invariant: config file");
    let Counted { launches, work, .. } = session::counted(
        (Browsers::Pool, Armed::Nothing, Viewer::Off),
        home.path(),
        Metrics::none(),
        Map::new(),
        None,
    );
    assert_eq!((launches, work.read(Row::CacheDigests)), (1, 1));
}

/// Foxhound browser-tier pool pages open visible (`Target.createTarget` without
/// `hidden: true`) across headless, headful, stealth, identified, and
/// interactive Borrowed modes so `window.innerHeight` and `IntersectionObserver`
/// remain functional; `/favicon.ico` suppression happens in the interception
/// pipeline instead (#2100).
#[rstest]
#[case::pool_headless_standard(Browsers::Pool, Map::new(), 1)]
#[case::pool_headless_reuse_off(Browsers::PoolReuseOff, Map::new(), 5)]
#[case::pool_headless_identified(Browsers::Pool, session::identified(), 1)]
#[case::pool_headful(
    Browsers::Pool,
    Map::from_iter([("browser".to_owned(), json!({ "headless": false }))]),
    1
)]
#[case::pool_stealth_headless(
    Browsers::Pool,
    Map::from_iter([
        (
            "browser".to_owned(),
            json!({ "access_mode": "stealth", "headless": true }),
        ),
        (
            "stealth".to_owned(),
            json!({ "human_input": false, "generated_identity": false }),
        ),
        ("egress".to_owned(), json!({ "offline": true })),
    ]),
    1
)]
#[case::interactive_borrowed(Browsers::Borrowed, Map::new(), 1)]
fn pool_pages_open_visible_across_modes(
    #[case] browsers: Browsers,
    #[case] settings: Map<String, Value>,
    #[case] expected_pages: u64,
) {
    let Counted {
        pages_opened,
        hidden_pages,
        ..
    } = run_in(browsers, settings, None);
    assert_eq!((pages_opened, hidden_pages), (expected_pages, 0));
}

/// A plant adds one browser context per command the browser reads.
#[test]
fn a_planted_unit_adds_one_context_a_command() {
    let unplanted = run_in(Browsers::Pool, Map::new(), None);

    let planted = run_in(Browsers::Pool, Map::new(), Some(Row::ContextsCreated));

    assert_eq!(
        planted.work.read(Row::ContextsCreated),
        unplanted.work.read(Row::ContextsCreated) + planted.commands
    );
}

/// A plant adds one unit of C7's row per command the browser reads.
#[test]
fn a_planted_unit_adds_one_an_opening_command_a_command() {
    let unplanted = run_in(Browsers::Pool, Map::new(), None);

    let planted = run_in(Browsers::Pool, Map::new(), Some(Row::PageOpeningCommands));

    assert_eq!(
        planted.work.read(Row::PageOpeningCommands),
        unplanted.work.read(Row::PageOpeningCommands) + planted.commands
    );
}

/// `C7.stealth_setup_commands` counts `stealth` Fingerprint method setup
/// commands (`emulate_opening` for `basic`, init-script registration for
/// `js_injection`, and `0` for `none` or `standard`) while leaving
/// `C7.opening_commands` unchanged at `13` per opened page (ADR 0140, #4621).
#[test]
fn stealth_setup_commands_count_per_fingerprint_method_without_changing_opening_commands() {
    let standard = run_in(Browsers::Pool, Map::new(), None);
    assert_eq!(standard.work.read(Row::StealthSetupCommands), 0);
    assert_eq!(
        standard.work.read(Row::PageOpeningCommands),
        13 * standard.pages_opened
    );

    let stealth_settings = |method: &str| {
        Map::from_iter([
            (
                "browser".to_owned(),
                json!({ "access_mode": "stealth", "headless": true }),
            ),
            (
                "stealth".to_owned(),
                json!({
                    "fingerprint_method": method,
                    "generated_identity": true,
                    "human_input": false,
                }),
            ),
            ("egress".to_owned(), json!({ "offline": true })),
        ])
    };

    for (method, expected_setup) in [("basic", 4u64), ("js_injection", 1), ("none", 0)] {
        let counted = run_in(Browsers::Pool, stealth_settings(method), None);
        assert_eq!(
            counted.work.read(Row::StealthSetupCommands),
            expected_setup * counted.pages_opened,
            "method={method}"
        );
        assert_eq!(
            counted.work.read(Row::PageOpeningCommands),
            13 * counted.pages_opened,
            "method={method} must not change C7.opening_commands"
        );
    }
}

/// A plant adds one unit of `C7.stealth_setup_commands` per command the
/// browser reads (ADR 0140, #4621).
#[test]
fn a_planted_unit_adds_one_stealth_setup_command_a_command() {
    let unplanted = run_in(Browsers::Pool, Map::new(), None);

    let planted = run_in(Browsers::Pool, Map::new(), Some(Row::StealthSetupCommands));

    assert_eq!(
        planted.work.read(Row::StealthSetupCommands),
        unplanted.work.read(Row::StealthSetupCommands) + planted.commands
    );
}

/// In a `stealth` Session with `stealth.human_input` off, `C3.commands`'
/// standard click, fill and press figures are unchanged and human-like
/// input counts zero commands (ADR 0140, #1018).
///
/// Covers: `story:8-42`, `setting:stealth.human_input`
#[test]
fn stealth_with_human_input_off_keeps_standard_c3_action_figures() {
    let settings = Map::from_iter([
        (
            "browser".to_owned(),
            json!({ "access_mode": "stealth", "headless": true }),
        ),
        (
            "stealth".to_owned(),
            json!({ "human_input": false, "generated_identity": false }),
        ),
        ("egress".to_owned(), json!({ "offline": true })),
    ]);

    let counted = run_in(Browsers::Pool, settings, None);

    assert_eq!(
        [
            Row::ActionClickCommands,
            Row::ActionFillCommands,
            Row::ActionPressCommands,
            Row::ActionHumanInputCommands,
            Row::ActionHumanTypingCommands,
        ]
        .map(|row| counted.count(row)),
        [21, 24, 18, 0, 0]
    );
}

/// In a `stealth` Session with `stealth.human_input` on, the engine's
/// human-like clicks and scrolls count on `C3.commands.human_input`, human-like
/// typing (`fill` / `press_sequentially`) counts on `C3.commands.human_typing`
/// bounded per character, and direct `Action::Press` keeps its standard
/// `C3.commands.press` row (ADR 0140, #1018, #1022).
///
/// Covers: `story:8-42`, `story:8-44`, `setting:stealth.human_input`
#[test]
fn stealth_with_human_input_on_counts_on_its_own_c3_action_kind() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let settings = Map::from_iter([
        (
            "browser".to_owned(),
            json!({ "access_mode": "stealth", "headless": true }),
        ),
        (
            "stealth".to_owned(),
            json!({ "human_input": true, "generated_identity": false }),
        ),
        ("egress".to_owned(), json!({ "offline": true })),
    ]);

    let counted = run_at(home.path(), (Browsers::Pool, Viewer::Off), settings, None);

    assert_eq!(
        [
            Row::ActionClickCommands,
            Row::ActionFillCommands,
            Row::ActionPressCommands,
        ]
        .map(|row| counted.count(row)),
        [0, 0, 18]
    );
    let human = counted.count(Row::ActionHumanInputCommands);
    let typing = counted.count(Row::ActionHumanTypingCommands);
    // Three clicks (<= 100 moves + press/release + check + disarm + 2 trace capture each) plus
    // three scroll-collect attempts.
    assert!(
        human > 6 && human <= 3 * 107 + 3 * 107,
        "unexpected human-like input C3.commands.human_input count: {human}"
    );
    // Six 5-char fills (30 chars; <= 3 keystrokes * 2 events per char + check + verify + 2 trace capture per fill).
    assert_eq!(counted.human_typing_chars, 30);
    assert!(
        typing >= counted.human_typing_chars * 2 && typing <= 6 * 38,
        "unexpected human-like typing C3.commands.human_typing count: {typing} for {} chars",
        counted.human_typing_chars
    );
    #[expect(
        clippy::disallowed_methods,
        reason = "a Run trace file read once its engine ended"
    )]
    let provenance = std::fs::read_to_string(
        HomeLayout::of(home.path()).run_trace(RUN, goodfetch_protocol::home::RUN_TRACE_PROVENANCE),
    )
    .unwrap_or_default();
    let human_marks: Vec<Value> = provenance
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["action"] == json!("human_input"))
        .collect();
    assert_eq!(human_marks.len(), 1, "{human_marks:?}");
    assert_eq!(human_marks[0]["scope"], json!("engine_actions_only"));
}

/// With `browser.block_classification` off, no navigation reads its document
/// for Block markers: `C4.detection_reads` counts zero on a fresh pool Session
/// with `consent.handling: "off"` (against one per navigation when on), while
/// a Borrowed browser Session still runs its composed read for the built-in
/// detector and Consent first-pass (`2 * navigations`) (ADR 0138, ADR 0140,
/// #857, #3239).
///
/// Covers: `setting:browser.block_classification`
#[test]
fn browser_block_classification_off_makes_no_block_detection_reads() {
    let pool_on = run_in(
        Browsers::Pool,
        Map::from_iter([("consent".to_owned(), json!({ "handling": "off" }))]),
        None,
    );
    let pool_off = run_in(
        Browsers::Pool,
        Map::from_iter([
            ("consent".to_owned(), json!({ "handling": "off" })),
            (
                "browser".to_owned(),
                json!({ "block_classification": false }),
            ),
        ]),
        None,
    );
    let borrowed_off = run_with(
        Map::from_iter([(
            "browser".to_owned(),
            json!({ "block_classification": false }),
        )]),
        None,
    );

    assert_eq!(pool_on.blocks_found, 1);
    assert_eq!(pool_off.blocks_found, 0);
    assert_eq!(borrowed_off.blocks_found, 0);
    assert_eq!(
        pool_on.work.read(Row::NavigationDetectionReads),
        pool_on.navigations
    );
    assert_eq!(pool_off.work.read(Row::NavigationDetectionReads), 0);
    assert_eq!(
        judged(&borrowed_off.work),
        [
            2 * borrowed_off.navigations,
            0,
            0,
            borrowed_off.navigations + 1
        ]
    );
}

/// With `cache.mode: off` (the default), the Response cache arms no
/// interception and does zero lookups, body-file opens or body writes, while
/// `C5.fetch_messages_no_rule`, `C5.file_opens` and `C5.spawns` stay at their
/// register figures even with a cacheable subresource on every page
/// (ADR 0140, #796).
///
/// Covers: `story:6-41`, `setting:cache.mode`
#[test]
fn cache_off_does_no_cache_work_and_keeps_c5_figures() {
    let Counted {
        requests,
        paused,
        refused,
        fulfilled,
        cache_fulfilled,
        work,
        ..
    } = run(None);

    assert_eq!((refused, fulfilled, cache_fulfilled), (11, 5, 0));
    assert_eq!(
        [
            Row::CacheLookups,
            Row::CacheFileOpens,
            Row::CacheBodyWrites,
            Row::InterceptedFetchMessages,
            Row::InterceptedAnswers,
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
        ]
        .map(|row| work.read(row)),
        [0, 0, 0, 2 * paused + 1, paused, 0, 0, 0]
    );
    assert!(
        work.read(Row::InterceptedFetchMessages) * 2 <= requests * 7,
        "C5.fetch_messages_no_rule exceeded register figure 3.5: {} over {requests}",
        work.read(Row::InterceptedFetchMessages)
    );
}

/// Under `cache.mode: revalidate`, B2's cacheable subresource is stored once
/// on the first page and answered from the Response cache with one
/// `Fetch.fulfillRequest` on each later navigation, with zero spawns
/// (`C5.spawns`), zero refusal file opens (`C5.file_opens`), zero compilations,
/// one lookup per consulted request (`C5.cache_lookups`) and one body-file
/// open per hit (`C5.cache_file_opens`) (ADR 0140, #796).
///
/// Covers: `story:6-41`, `setting:cache.mode`
#[test]
fn a_cached_subresource_hit_fulfills_once_with_no_spawns_or_extra_opens() {
    let settings = Map::from_iter([("cache".to_owned(), json!({ "mode": "revalidate" }))]);
    let Counted {
        requests,
        paused,
        refused,
        fulfilled,
        cache_fulfilled,
        work,
        ..
    } = run_with(settings, None);

    // Six navigations (5 pages + 1 challenge retry with lists off): 5 stand-ins
    // + 5 cache hits on the cached subresource (navigations 2 through 6).
    assert_eq!((refused, fulfilled, cache_fulfilled), (11, 10, 5));
    assert_eq!(
        [
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
            Row::InterceptedAnswers,
            Row::CacheLookups,
            Row::CacheFileOpens,
            Row::CacheBodyWrites,
        ]
        .map(|row| work.read(row)),
        [
            0,      // C5.spawns: cache lookup, store and hit start zero tasks
            0,      // C5.file_opens: zero files opened per refused request
            0,      // C5.compilations: zero compilations per paused request
            paused, // C5.answers: 1 CDP answer per pause (1 Fetch.fulfillRequest per hit)
            17, // C5.cache_lookups: 0 before index exists on page 1, 3 per lists-on nav (4) + 5 on lists-off retry
            5,  // C5.cache_file_opens: 1 body-file open per cache hit, 0 per miss
            2,  // C5.cache_body_writes: bodies dir + 1 body file for the 1 stored response
        ]
    );
    assert!(
        work.read(Row::InterceptedFetchMessages) * 2 <= requests * 7,
        "C5.fetch_messages_no_rule exceeded register figure 3.5: {} over {requests}",
        work.read(Row::InterceptedFetchMessages)
    );
}

/// With a page route armed on B2's allowed image request, the scripted Client
/// answers each `route.handle` with `route.fulfill`: the browser receives
/// `Fetch.fulfillRequest` for every routed request, `C5.answers` counts each
/// routed request's answer (1 per pause), `C5.fetch_messages_no_rule` counts
/// each routed request's pause and answer (`2 * paused + 1`), `C5.spawns`,
/// `C5.compilations` and `C5.file_opens` stay zero, and `C5.matches` skips the
/// routed requests settled before Filter lists (ADR 0140's C5, #2064).
///
/// Covers: `operation:page.route`, `operation:route.fulfill`
#[test]
fn a_page_route_fulfills_its_request_and_counts_on_c5_answers_and_fetch_messages() {
    let _env = goodfetch_test_support::TestEnv::new();
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let Counted {
        navigations,
        requests,
        paused,
        refused,
        continued,
        fulfilled,
        route_fulfilled,
        routed_handled,
        work,
        ..
    } = counted(
        (Browsers::Borrowed, Armed::RouteAndListener, Viewer::Off),
        home.path(),
        metrics,
        Map::new(),
        None,
    );

    assert_eq!(navigations, 6);
    assert_eq!((requests, paused, refused), (36, 42, 11));
    assert_eq!(
        (route_fulfilled, routed_handled),
        (navigations, navigations)
    );
    // 5 Filter-list stand-ins + 6 route-fulfilled allowed-image requests.
    assert_eq!(fulfilled, 5 + route_fulfilled);
    assert_eq!(continued, 14);
    assert_eq!(
        [
            Row::InterceptedFetchMessages,
            Row::InterceptedAnswers,
            Row::InterceptedMatches,
            Row::InterceptedSpawns,
            Row::InterceptedEntries,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
        ]
        .map(|row| work.read(row)),
        [2 * paused + 1, paused, requests - 6 - 5, 0, refused, 0, 0]
    );
}

/// On the routed Borrowed cell (`Armed::RouteAndListener`), planting one extra
/// unit of `C5.answers` or `C5.fetch_messages_no_rule` per command adds one
/// per command over the routed baseline (#2064).
#[rstest]
#[case::answers(Row::InterceptedAnswers)]
#[case::fetch_messages(Row::InterceptedFetchMessages)]
fn a_planted_unit_on_the_routed_cell_adds_one_a_command(#[case] row: Row) {
    let unplanted_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let unplanted = counted(
        (Browsers::Borrowed, Armed::RouteAndListener, Viewer::Off),
        unplanted_home.path(),
        Metrics::none(),
        Map::new(),
        None,
    );

    let planted_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let plant = Some(counting(metrics.counted_work(), row));
    let planted = counted(
        (Browsers::Borrowed, Armed::RouteAndListener, Viewer::Off),
        planted_home.path(),
        metrics,
        Map::new(),
        plant,
    );

    assert_eq!(planted.route_fulfilled, unplanted.route_fulfilled);
    assert_eq!(
        planted.work.read(row),
        unplanted.work.read(row) + planted.commands,
        "{}",
        row.name()
    );
}

/// On the service-worker cell (`Armed::ServiceWorker`), the worker's own
/// requests (allowed, egress-refused, and Filter-list-blocked) pass the
/// interception pipeline and the Run trace's one writer with zero spawns, zero
/// file opens, zero compilations, zero off-kind formatting, and one CDP answer
/// per pause (ADRs 0121 and 0140, #2375).
///
/// Covers: `setting:browser.service_workers`
#[expect(
    clippy::disallowed_methods,
    reason = "reads the Run trace request log once its engine ended"
)]
#[test]
fn a_service_workers_requests_pass_interception_and_run_trace_within_c5_and_e5_limits() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let Counted {
        requests,
        paused,
        refused,
        worker_attached,
        worker_closed,
        worker_requests,
        worker_fetch_messages,
        work,
        ..
    } = counted(
        (Browsers::Borrowed, Armed::ServiceWorker, Viewer::Off),
        home.path(),
        metrics,
        Map::new(),
        None,
    );

    assert_eq!((worker_attached, worker_closed, worker_requests), (1, 0, 3));
    assert_eq!(worker_fetch_messages, 7);
    assert_eq!((requests, paused, refused), (39, 45, 13));
    assert_eq!(
        [
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
            Row::InterceptedAnswers,
            Row::RunTraceFileOpens,
            Row::RunTraceSpawns,
            Row::RunTraceFormattingOff,
        ]
        .map(|row| work.read(row)),
        [0, 0, 0, paused, 0, 0, 0]
    );
    let trace = std::fs::read_to_string(
        HomeLayout::of(home.path()).run_trace(RUN, goodfetch_protocol::home::RUN_TRACE_REQUESTS),
    )
    .expect("Run trace request log was written");
    let worker_entries: Vec<Value> = trace
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["event"] == json!("service_worker.request"))
        .collect();
    assert_eq!(worker_entries.len(), 3, "{worker_entries:?}");
}

/// With `browser.service_workers: block` on a clean relayed pool Session, the
/// blocked service worker is closed before running, emits zero requests and
/// zero `Fetch` messages (`C5.fetch_messages_no_rule == 0`), and planting a
/// unit of `C5.fetch_messages_no_rule` adds one per command (ADRs 0121 and
/// 0140, #2375).
///
/// Covers: `setting:browser.service_workers`
#[test]
fn a_blocked_service_worker_costs_zero_fetch_messages_and_a_plant_fails_it() {
    let settings = Map::from_iter([
        (
            "filter_lists".to_owned(),
            json!({
                "ads": false,
                "trackers": false,
                "annoyances": false,
                "first_party_scripts": false,
            }),
        ),
        (
            "browser".to_owned(),
            json!({ "block_resources": [], "service_workers": "block" }),
        ),
    ]);
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let unplanted = counted(
        (Browsers::Pool, Armed::ServiceWorker, Viewer::Off),
        home.path(),
        Metrics::none(),
        settings.clone(),
        None,
    );

    assert_eq!(
        (
            unplanted.worker_attached,
            unplanted.worker_closed,
            unplanted.worker_requests,
            unplanted.worker_fetch_messages,
        ),
        (1, 1, 0, 0)
    );
    assert_eq!(
        [
            Row::InterceptedFetchMessages,
            Row::InterceptedPausesAtDefaults,
            Row::InterceptedAnswers,
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::RunTraceFileOpens,
            Row::RunTraceSpawns,
            Row::RunTraceFormattingOff,
        ]
        .map(|row| unplanted.work.read(row)),
        [0, 0, 0, 0, 0, 0, 0, 0]
    );

    let planted_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let plant = Some(counting(
        metrics.counted_work(),
        Row::InterceptedFetchMessages,
    ));
    let planted = counted(
        (Browsers::Pool, Armed::ServiceWorker, Viewer::Off),
        planted_home.path(),
        metrics,
        settings,
        plant,
    );
    assert_eq!(
        planted.work.read(Row::InterceptedFetchMessages),
        planted.commands
    );
}

/// On the proxied pool cell (`Armed::Proxied`, `proxy.server` + credentials +
/// `politeness.proxy.concurrency`), every document hop takes a proxy Permit
/// through Politeness, answers its 407 `Fetch.authRequired` through the
/// interception pipeline's one handler, judges each document response's
/// `Proxy-Status` header in place without adding a task, file, or CDP command,
/// and holds `C5.spawns`, `C5.file_opens`, `E6.transactions`, and per-permit
/// `E6.opens` to zero (ADRs 0053, 0088, 0140, and 0142, #2376).
///
/// Covers: `setting:proxy.server`, `setting:politeness.proxy.concurrency`
#[test]
fn a_proxied_session_answers_407_and_holds_interception_and_proxy_permits_to_their_rows() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let Counted {
        navigations,
        requests,
        paused,
        refused,
        blocks_found,
        proxy_auth_challenges,
        proxy_auth_answered,
        proxy_permit_opens,
        work,
        ..
    } = counted(
        (Browsers::Pool, Armed::Proxied, Viewer::Off),
        home.path(),
        Metrics::none(),
        proxied(true),
        None,
    );

    assert_eq!(navigations, 6);
    assert_eq!((proxy_auth_challenges, proxy_auth_answered), (6, 6));
    // Pool Sessions enforce egress via `EgressRelay`, so CDP `Fetch.failRequest`
    // refuses the 5 Filter-list-blocked scripts across the 5 lists-on navigations.
    assert_eq!((requests, paused, refused, blocks_found), (36, 48, 5, 1));
    assert_eq!(proxy_permit_opens, 0);
    assert_eq!(
        [
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
            Row::InterceptedAnswers,
            Row::InterceptedEntries,
            Row::PolitenessTransactions,
            Row::PolitenessOpens,
            Row::PolitenessDelegations,
            Row::PolitenessDelegationTransactions,
        ]
        .map(|row| work.read(row)),
        [0, 0, 0, paused, refused, 0, 1, 1, 1]
    );
}

/// A proxied pool Session with no `politeness.proxy.*` limit and no learned
/// ceiling counts no Politeness work per hop beyond ADR 0142's contract (0
/// `E6.transactions`, 0 per-permit `E6.opens`, 1 Delegation), and under
/// `politeness.sharing: "run"` opens no Politeness file and uses 2 in-memory
/// actor round trips per proxy Permit (1 `take` + 1 `give_back`, within ADR
/// 0142's `<= 2` `F3.politeness_read_round_trips` cap; #2376).
///
/// Covers: `setting:proxy.server`, `setting:politeness.sharing`
#[test]
fn a_proxied_session_with_no_proxy_limit_or_run_sharing_keeps_politeness_within_contract() {
    let unlimited_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let unlimited = counted(
        (Browsers::Pool, Armed::Proxied, Viewer::Off),
        unlimited_home.path(),
        Metrics::none(),
        proxied(false),
        None,
    );
    assert_eq!(
        (
            unlimited.proxy_auth_challenges,
            unlimited.proxy_auth_answered,
            unlimited.proxy_permit_opens,
        ),
        (6, 6, 0)
    );
    assert_eq!(
        [
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::PolitenessTransactions,
            Row::PolitenessOpens,
            Row::PolitenessDelegations,
            Row::PolitenessDelegationTransactions,
        ]
        .map(|row| unlimited.work.read(row)),
        [0, 0, 0, 1, 1, 1]
    );

    let private_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let mut private_settings = proxied(false);
    private_settings.insert("politeness".to_owned(), json!({ "sharing": "run" }));
    let private = counted(
        (Browsers::Pool, Armed::Proxied, Viewer::Off),
        private_home.path(),
        Metrics::none(),
        private_settings,
        None,
    );
    // Under `politeness.sharing: "run"`, each proxy Permit does 0 file opens,
    // 0 SQLite transactions, and 2 in-memory actor round trips (1 take + 1
    // give_back).
    assert_eq!(
        [
            Row::PolitenessTransactions,
            Row::PolitenessOpens,
            Row::PolitenessDelegations,
            Row::PolitenessDelegationTransactions,
            Row::PolitenessReadRoundTrips,
        ]
        .map(|row| private.work.read(row)),
        [0, 0, 0, 0, 2 * private.navigations]
    );
}

/// Two proxied Runs on one engine sharing the same proxy key share the
/// engine's one Delegation in memory with zero `E6.transactions` and a single
/// `E6.opens` (ADR 0142, #2376).
///
/// Covers: `setting:proxy.server`, `setting:politeness.proxy.concurrency`
#[test]
fn two_proxied_runs_on_one_engine_share_one_delegation_with_zero_transactions() {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let (auth_answered, transactions, opens, delegations) =
        two_proxied_runs_on_one_engine(home.path(), Metrics::none());

    assert_eq!(auth_answered, 4);
    assert_eq!((transactions, opens, delegations), (0, 1, 1));
}

/// On the proxied pool cell (`Armed::Proxied`), planting one extra unit of
/// `C5.spawns`, `C5.file_opens`, `C5.answers`, `E6.transactions`, or
/// `E6.opens` per command adds one per command over the unplanted baseline
/// (#2376).
#[rstest]
#[case::spawns(Row::InterceptedSpawns)]
#[case::file_opens(Row::InterceptedFileOpens)]
#[case::answers(Row::InterceptedAnswers)]
#[case::politeness_transactions(Row::PolitenessTransactions)]
#[case::politeness_opens(Row::PolitenessOpens)]
fn a_planted_unit_on_the_proxied_cell_adds_one_a_command(#[case] row: Row) {
    let unplanted_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let unplanted = counted(
        (Browsers::Pool, Armed::Proxied, Viewer::Off),
        unplanted_home.path(),
        Metrics::none(),
        proxied(true),
        None,
    );

    let planted_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let plant = Some(counting(metrics.counted_work(), row));
    let planted = counted(
        (Browsers::Pool, Armed::Proxied, Viewer::Off),
        planted_home.path(),
        metrics,
        proxied(true),
        plant,
    );

    assert_eq!(planted.proxy_auth_answered, unplanted.proxy_auth_answered);
    assert_eq!(
        planted.work.read(row),
        unplanted.work.read(row) + planted.commands,
        "{}",
        row.name()
    );
}

/// On the gated-observer pool cell (`Armed::GatedObserver`), the page's
/// `RecordingGate` refuses one navigation at step 6, records it in the Run
/// trace through `run_trace`'s one writer, runs in-memory lease checks before
/// commands reach CDP, reads each observed document's body once on
/// `C5.observed_body_reads`, and holds C1/C4/C5/E5 to their register figures;
/// a pool Session with no observer reads zero bodies (ADR 0140, #2381).
#[expect(
    clippy::disallowed_methods,
    reason = "reads the Run trace request log once its engine ended"
)]
#[test]
fn a_gated_observer_session_refuses_one_navigation_records_it_and_reads_observed_bodies_within_limits()
 {
    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let Counted {
        navigations,
        refused,
        blocks_found,
        gate_refused,
        lease_checks,
        observed_responses,
        browser_body_reads,
        work,
        ..
    } = counted(
        (Browsers::Pool, Armed::GatedObserver, Viewer::Off),
        home.path(),
        Metrics::none(),
        Map::new(),
        None,
    );

    assert_eq!(
        (gate_refused, observed_responses, browser_body_reads),
        (1, 4, 4)
    );
    assert!(lease_checks > 0, "expected in-memory lease checks");
    assert_eq!((navigations, blocks_found), (6, 1));
    assert_eq!(
        [
            Row::CdpFileOpens,
            Row::CdpLogSendsOff,
            Row::NavigationDetectionReads,
            Row::InterceptedSpawns,
            Row::InterceptedFileOpens,
            Row::InterceptedCompilations,
            Row::InterceptedEntries,
            Row::ObservedBodyReads,
            Row::RunTraceFileOpens,
            Row::RunTraceSpawns,
            Row::RunTraceFormattingOff,
        ]
        .map(|row| work.read(row)),
        [
            0,
            0,
            2 * navigations,
            0,
            0,
            0,
            refused,
            observed_responses,
            0,
            0,
            0,
        ]
    );
    let trace = std::fs::read_to_string(
        HomeLayout::of(home.path()).run_trace(RUN, goodfetch_protocol::home::RUN_TRACE_REQUESTS),
    )
    .expect("Run trace request log was written");
    let refused_entries: Vec<Value> = trace
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| {
            entry["event"] == json!("page.request_failed")
                && entry["data"]["url"] == json!(GATE_REFUSED_PAGE)
        })
        .collect();
    assert_eq!(refused_entries.len(), 1, "{refused_entries:?}");
    assert_eq!(
        refused_entries[0]["data"]["failure"]["error"]["code"],
        json!("site_preferences_refused")
    );
    assert_eq!(
        refused_entries[0]["data"]["failure"]["error"]["reason"],
        json!("robots_txt")
    );

    // Without an observer, zero response bodies are read.
    let plain = run_in(Browsers::Pool, Map::new(), None);
    assert_eq!(
        (
            plain.gate_refused,
            plain.lease_checks,
            plain.observed_responses,
            plain.browser_body_reads,
            plain.work.read(Row::ObservedBodyReads),
        ),
        (0, 0, 0, 0, 0)
    );
}

/// On the gated-observer cell (`Armed::GatedObserver`), planting one extra unit
/// of `C5.observed_body_reads` per command adds one per command over the
/// unplanted baseline (#2381).
#[test]
fn a_planted_unit_on_observed_body_reads_adds_one_a_command() {
    let unplanted_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let unplanted = counted(
        (Browsers::Pool, Armed::GatedObserver, Viewer::Off),
        unplanted_home.path(),
        Metrics::none(),
        Map::new(),
        None,
    );

    let planted_home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let metrics = Metrics::none();
    let plant = Some(counting(metrics.counted_work(), Row::ObservedBodyReads));
    let planted = counted(
        (Browsers::Pool, Armed::GatedObserver, Viewer::Off),
        planted_home.path(),
        metrics,
        Map::new(),
        plant,
    );

    assert_eq!(planted.observed_responses, unplanted.observed_responses);
    assert_eq!(
        planted.work.read(Row::ObservedBodyReads),
        unplanted.work.read(Row::ObservedBodyReads) + planted.commands
    );
}

struct TurnWatchBrowserPages(
    std::sync::Arc<
        std::sync::OnceLock<std::sync::Arc<dyn goodfetch_page::page_value::BrowserPages>>,
    >,
);

impl goodfetch_page::page_value::HandlerPages for TurnWatchBrowserPages {
    fn value(
        &self,
        _run: &goodfetch_protocol::run::RunId,
        _session: &goodfetch_protocol::page::SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> goodfetch_page::page_value::PageValue {
        goodfetch_page::page_value::PageValue::empty()
    }

    fn observer(
        &self,
        _run: &goodfetch_protocol::run::RunId,
        _session: &goodfetch_protocol::page::SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> Option<goodfetch_page::page_value::Observer> {
        None
    }

    fn opened(&self, pages: std::sync::Arc<dyn goodfetch_page::page_value::BrowserPages>) {
        let _ = self.0.set(pages);
    }
}

fn turn_watch_burst_messages(id: Option<u64>, session: Option<&str>, frame_id: &str) -> Vec<Value> {
    let mut messages = vec![
        json!({
            "method": "Page.navigatedWithinDocument",
            "sessionId": session,
            "params": {
                "frameId": frame_id,
                "url": "https://a.test/#same",
                "navigationType": "fragment",
            },
        }),
        json!({
            "method": "Page.frameNavigated",
            "sessionId": session,
            "params": {
                "frame": {
                    "id": "SUBFRAME-1",
                    "parentId": frame_id,
                    "loaderId": "LOADER-SUB",
                    "url": "https://a.test/embed",
                    "domainAndRegistry": "a.test",
                    "securityOrigin": "https://a.test",
                    "mimeType": "text/html",
                    "secureContextType": "Secure",
                    "crossOriginIsolatedContextType": "NotIsolated",
                    "gatedAPIFeatures": [],
                },
                "type": "Navigation",
            },
        }),
    ];
    for idx in 0..3 {
        messages.push(json!({
            "method": "Animation.animationCanceled",
            "sessionId": session,
            "params": { "id": format!("anim-{idx}") },
        }));
    }
    messages.push(json!({
        "method": "Page.frameNavigated",
        "sessionId": session,
        "params": {
            "frame": {
                "id": frame_id,
                "loaderId": "LOADER-B",
                "url": "https://b.test/",
                "domainAndRegistry": "b.test",
                "securityOrigin": "https://b.test",
                "mimeType": "text/html",
                "secureContextType": "Secure",
                "crossOriginIsolatedContextType": "NotIsolated",
                "gatedAPIFeatures": [],
            },
            "type": "Navigation",
        },
    }));
    let mut reply = Map::new();
    if let Some(id) = id {
        reply.insert("id".to_owned(), json!(id));
    }
    if let Some(session) = session {
        reply.insert("sessionId".to_owned(), json!(session));
    }
    reply.insert(
        "result".to_owned(),
        json!({ "result": { "type": "object", "value": { "value": 1 } } }),
    );
    messages.push(Value::Object(reply));
    messages
}

fn turn_watch_flood_messages(session: Option<&str>) -> Vec<Value> {
    vec![
        json!({
            "method": "Animation.animationCanceled",
            "sessionId": session,
            "params": { "id": "flood" },
        });
        20_000
    ]
}

async fn assert_turn_watch_reports_events_lost(
    watch: &mut goodfetch_page::turns::TurnWatch,
    page_id: &goodfetch_protocol::page::PageId,
    trace_dir: &Path,
) {
    let trace_owner = std::sync::Arc::new(goodfetch_engine::tasks::TaskOwner::root(
        goodfetch_engine::tasks::BlockingPolicy::Inline,
    ));
    let run_trace = goodfetch_engine::run_trace::RunTrace::new(
        std::sync::Arc::clone(&trace_owner),
        trace_dir,
        goodfetch_engine::mask::Masks::new().for_run(goodfetch_engine::mask::Redaction::On),
        goodfetch_counted_work::CountedWork::default(),
        true,
    );
    let expected_page_id = json!(page_id.0);

    let check_err = watch
        .check(&run_trace, "page.extract")
        .await
        .expect_err("lost watch must fail check with page_events_lost");
    assert_eq!(check_err.code(), "page_events_lost");
    assert_eq!(
        check_err.details().and_then(|d| d.get("page_id")),
        Some(&expected_page_id)
    );

    let live_err = watch
        .check_agent_step(&run_trace, false)
        .await
        .expect_err("lost watch must fail live check_agent_step with page_events_lost");
    assert_eq!(live_err.code(), "page_events_lost");
    assert_eq!(
        live_err.details().and_then(|d| d.get("page_id")),
        Some(&expected_page_id)
    );

    let frozen_err = watch
        .check_agent_step(&run_trace, true)
        .await
        .expect_err("lost watch must fail frozen check_agent_step with page_events_lost");
    assert_eq!(frozen_err.code(), "page_events_lost");
    assert_eq!(
        frozen_err.details().and_then(|d| d.get("page_id")),
        Some(&expected_page_id)
    );

    trace_owner.stop().await;
}

fn build_turn_watch_engine(
    fake_url: &str,
    metrics: Metrics,
) -> (
    goodfetch_engine::Engine,
    std::sync::Arc<
        std::sync::OnceLock<std::sync::Arc<dyn goodfetch_page::page_value::BrowserPages>>,
    >,
) {
    use std::sync::{Arc, OnceLock};

    use goodfetch_engine::{Channel, Composition, Engine, Identity};
    use goodfetch_page::Launcher;
    use goodfetch_protocol::catalog::Product;
    use goodfetch_protocol::connection::ProductVersion;

    use crate::handler_page::NoBlocks;

    let captured = Arc::new(OnceLock::new());
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: literal version"),
        channel: Channel::CratesIo,
    };
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (Vec::new(), Launcher::cdp_endpoint(fake_url, None)),
            TurnWatchBrowserPages(Arc::clone(&captured)),
            Arc::new(NoBlocks),
        ));
    let engine = Engine::new(identity, &composition)
        .expect("invariant: one handler each")
        .with_metrics(metrics);
    (engine, captured)
}

/// An active [`TurnWatch`](goodfetch_page::turns::TurnWatch) on a shared
/// Borrowed browser reads through the page's single `PageReader` / `PageEvents`
/// path without adding a second `Connection` subscription or extra JSON
/// decodes (`C1.event_visits` stays 1 per event, `C1.event_decodes` stays 1
/// per decoded navigation event and 0 for undecoded events), and surfaces
/// `page_events_lost` on `check` and `check_agent_step` when `PageReader`
/// falls behind (ADR 0140, ADR 0146; `#5214`).
/// Covers: `story:5-107`, `error:page_events_lost`
#[test]
fn active_turn_watch_keeps_single_event_visit_and_decode_and_surfaces_page_events_lost() {
    let _env = goodfetch_test_support::TestEnv::new();
    assert_active_turn_watch_single_visit_and_decode();
    assert_active_turn_watch_surfaces_page_events_lost();
}

fn assert_active_turn_watch_single_visit_and_decode() {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::transport::{self, Network};
    use goodfetch_page::turns::NavigatedDuringCall;
    use goodfetch_protocol::page::PageId;
    use goodfetch_test_support::{CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs};

    use session::{Client, dependencies};

    const URL_A: &str = "https://a.test/";
    const URL_B: &str = "https://b.test/";

    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let fake = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(|cmd, cdp| {
            let expression = cmd.params["expression"].as_str().unwrap_or_default();
            if cmd.method != "Runtime.evaluate" || !expression.contains("trigger-burst") {
                return CdpPipeAction::Forward;
            }
            let frame_id = cmd
                .session_id
                .as_deref()
                .and_then(|sid| cdp.frame_id_for_session(sid))
                .unwrap_or("TARGET-2")
                .to_owned();
            CdpPipeAction::Respond {
                messages: turn_watch_burst_messages(cmd.id, cmd.session_id.as_deref(), &frame_id),
                close_transport: false,
            }
        }),
    )
    .expect("CertifiedFakeCdp WebSocket starts");

    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let (engine, captured) = build_turn_watch_engine(fake.url(), metrics);
    let cdp_url = fake.url().to_owned();

    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let client_fut = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(Map::new()).await;
            let session = client
                .call(
                    "run.new_session",
                    &json!({ "run_id": RUN, "source": { "kind": "cdp_url", "url": cdp_url } }),
                )
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = PageId(
                opened["page_id"]
                    .as_str()
                    .expect("session.new_page returns page_id")
                    .to_owned(),
            );
            let browser_pages = Arc::clone(
                captured
                    .get()
                    .expect("HandlerPages::opened supplies BrowserPages"),
            );

            // Active TurnWatch on a shared Borrowed browser (no raw CDP
            // session opened, so PageReader is the sole Connection reader)
            // keeps single event visit and single event decode across 6 events.
            let mut watch = browser_pages
                .start_turn_watch(&page_id, URL_A)
                .await
                .expect("start_turn_watch succeeds");
            assert!(
                watch.is_active(),
                "TurnWatch must be active on a shared Borrowed browser"
            );

            let visits_before = work.read(Row::CdpEventVisits);
            let decodes_before = work.read(Row::CdpEventDecodes);
            let burst_id = client
                .start(
                    "page.evaluate",
                    &json!({
                        "page_id": page_id.0,
                        "function": "() => 'trigger-burst'",
                        "world": "main",
                    }),
                )
                .await;
            let burst_reply = client.answer(burst_id).await;
            assert!(
                burst_reply.get("result").is_some(),
                "burst evaluate failed: {burst_reply}"
            );

            let nav = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let Some(nav) = watch.take_navigation() {
                        return nav;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("TurnWatch must detect cross-document main-frame navigation");
            assert_eq!(
                nav,
                NavigatedDuringCall {
                    url: URL_A.to_owned(),
                    navigated_to: URL_B.to_owned(),
                }
            );
            assert_eq!(
                work.read(Row::CdpEventVisits) - visits_before,
                6,
                "each of the 6 events must visit PageReader exactly once"
            );
            assert_eq!(
                work.read(Row::CdpEventDecodes) - decodes_before,
                3,
                "only the 3 navigation events decode once each; undecoded Animation events decode zero times"
            );
            client.close().await;
        };
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies(home.path())),
            client_fut,
        );
        ended.expect("the engine got its Connection");
    });
    fake.shutdown();
}

fn assert_active_turn_watch_surfaces_page_events_lost() {
    use std::sync::Arc;
    use std::time::Duration;

    use goodfetch_engine::transport::{self, Network};
    use goodfetch_protocol::page::PageId;
    use goodfetch_test_support::{CdpPipeAction, CertifiedFakeCdp, CertifiedFakeCdpWs};

    use session::{Client, dependencies};

    const URL_FLOOD: &str = "https://b.test/";

    let home = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let trace_dir = tempfile::tempdir().expect("invariant: the OS gives a temporary folder");
    let fake = CertifiedFakeCdpWs::start_with_hook(
        CertifiedFakeCdp::new(),
        Box::new(|cmd, _cdp| {
            if cmd.method == "Page.navigate" && cmd.params["url"] == URL_FLOOD {
                return CdpPipeAction::Respond {
                    messages: turn_watch_flood_messages(cmd.session_id.as_deref()),
                    close_transport: false,
                };
            }
            CdpPipeAction::Forward
        }),
    )
    .expect("CertifiedFakeCdp WebSocket starts");

    let (engine, captured) = build_turn_watch_engine(fake.url(), Metrics::none());
    let rt = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: runtime starts");
    rt.block_on(async {
        let (network, dialer) = transport::in_memory();
        let client_fut = async {
            let mut client = Client::connected(&dialer).await;
            let settings = Map::from_iter([("browser".to_owned(), json!({ "headless": false }))]);
            client.start_run(settings).await;
            let session = client
                .call("run.new_session", &json!({ "run_id": RUN }))
                .await;
            let opened = client
                .call(
                    "session.new_page",
                    &json!({ "session_id": session["session_id"] }),
                )
                .await;
            let page_id = PageId(
                opened["page_id"]
                    .as_str()
                    .expect("session.new_page returns page_id")
                    .to_owned(),
            );
            // Open a raw CDP session so `other_code_may_read == true` and
            // TurnWatch activates on the page.
            let _cdp = client
                .call("page.new_cdp_session", &json!({ "page_id": page_id.0 }))
                .await;
            let browser_pages = Arc::clone(
                captured
                    .get()
                    .expect("HandlerPages::opened supplies BrowserPages"),
            );

            let mut watch = browser_pages
                .start_turn_watch(&page_id, URL_FLOOD)
                .await
                .expect("start active TurnWatch");
            assert!(watch.is_active());
            assert!(!watch.is_events_lost());

            let goto_id = client
                .start(
                    "page.goto",
                    &json!({ "page_id": page_id.0, "url": URL_FLOOD }),
                )
                .await;
            let flood_reply = tokio::time::timeout(Duration::from_secs(10), client.answer(goto_id))
                .await
                .expect("flood page.goto timed out");
            assert_eq!(
                flood_reply["error"]["data"]["code"],
                json!("page_events_lost"),
                "{flood_reply}"
            );

            tokio::time::timeout(Duration::from_secs(5), async {
                while !watch.is_events_lost() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("TurnWatch must observe FellBehind via PageEvents lost stream");
            assert!(watch.is_events_lost());
            assert!(watch.take_navigation().is_none());
            assert_turn_watch_reports_events_lost(&mut watch, &page_id, trace_dir.path()).await;
            client.close().await;
        };
        let (ended, ()) = tokio::join!(
            engine.run_attached(Network::InMemory(network), dependencies(home.path())),
            client_fut,
        );
        ended.expect("the engine got its Connection");
    });
    fake.shutdown();
}
