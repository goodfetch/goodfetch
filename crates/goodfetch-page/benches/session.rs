//! B2 (ADR 0140): a Collie Session the whole engine drives, through the
//! protocol, against [`CertifiedFakeCdp`] (spec `#4190`) answering each
//! command at once over loopback WebSocket. The engine's Borrowed browser
//! path and `Launcher::CdpEndpoint` pool path reach it over real WebSocket
//! transport, so every line of a Session's code runs, its CDP connection and
//! its command log included, with no test-only pipe seam.
//!
//! Shared by the counts cell (`examples/counts.rs`) and its test
//! (`tests/it/session_counts.rs`). The browser counts each command by its ID,
//! from outside the connection, so a command's unit does not depend on what
//! the connection counts: the same command written twice is one unit and two
//! sends. Every count but one repeats exactly. The exception is `C1.file_opens`:
//! the command log's writer opens per batch, and how many commands a batch holds
//! follows the socket's timing, so its figure moves below the 2 per command
//! that one batch per command would cost, which is its limit.
//!
//! Each new outcome of a family's rows (a read, an action, a request) is a
//! step of [`program`]'s and, where it needs one, an answer of [`answered`].
//! The browser counts each guard's check, as a call of `check.js`'s source,
//! and the program each action it asked for and the engine answered, by
//! kind: C3's units. The actions on a page come after its reads, so no
//! gesture falls in a read's window.
//!
//! C2's reads are locator waits the browser answers as ready at once,
//! default-mode `page.aria_snapshot` reads (#2464), and isolated-world
//! `page.evaluate` calls running in the page-functions world kept per frame and
//! document with its walker installed once per context (C2-4), done once the
//! Session's work after each navigation ended: the rows of [`READ_ROWS`] are
//! what those reads counted, never the reads a navigation judges its document
//! with, which are C4's outcome. After them the program reads each document's formats once, a serialization of the page
//! (`DOM.getDocument`, `DOM.getOuterHTML`), its own outcome: the browser counts
//! each `DOM.getOuterHTML` and the commands sent meanwhile, and
//! [`SERIALIZATION_ROWS`] are what that read counted. Then it reads the
//! document's fields with `page.read` (ADR 0147), once at each of
//! [`FIELD_COUNTS`], its own outcome: the browser answers [`READ_FIELDS`]
//! with an element for each field, and [`FIELD_READ_ROWS`] are what each
//! of those reads counted, by its number of fields.
//!
//! Every request a page sends passes the interception (C5): the browser
//! pauses each navigation's document as it leaves and again at its
//! response, then, before its `load`, an image the egress policy refuses, a
//! Filter-list-blocked script, a stand-in script, a plain image (which the
//! `route_and_listener` cell routes through `page.route` and answers with
//! `route.fulfill`, #2064) and a cacheable script. It counts the requests
//! it paused, its pauses, the requests it was told to fail and the requests
//! fulfilled, each the unit of a C5 row. A document answers `304`, a status
//! the Collie page's robots.txt reading leaves alone: that reading fetches
//! through a page of its own, which this browser does not play.
//!
//! Each navigation reaches its document with a 200 response (403 on the
//! challenge page), in its `Network` events (its interception's response pause
//! keeps its `304`), so the Session judges it as it judges a real one (C4): its
//! Block markers (finding `BlockCause::Challenge` on the challenge page), its
//! document encoding (`Shift_JIS` on the `Shift_JIS` page, `UTF-8` elsewhere),
//! its Page check when the Run declares one, and the Consent prompt runner,
//! which the Consent page shows a prompt to. The browser plays the runner's
//! bundle in the guard's world: started in that page's document, it reports the
//! prompt found, hidden and its first pass settled, as the bundle reports
//! through its binding.
//!
//! The engine runs as a Daemon on the in-memory network, as a person's
//! Live view needs one (ADR 0031): the program speaks to it in lines, and
//! with [`Viewer::On`] a viewer opens a Live view channel to it at the same
//! address once the Session's page opened (C6). The browser plays the
//! page's screencast as Chromium does, a frame as it starts and one per
//! navigation, each sent once the one before was acknowledged; the viewer
//! acknowledges each frame it gets and counts it, the unit of C6's rows.
//! Each frame comes within its navigation's own work, before the program
//! reads, so no read's window holds a frame's work.
#![expect(
    clippy::disallowed_types,
    reason = "a benchmark's browser end listens on its own socket, and counts its commands on an atomic no behaviour reads (ADR 0071)"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures_util::stream::FuturesUnordered;
use futures_util::{SinkExt as _, StreamExt as _};
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::browser_cache::{BrowserCache, CacheLocation, PinnedArtifact};
use goodfetch_engine::clock::Clock;
use goodfetch_engine::daemon::{DaemonEnd, DaemonOptions, Drain, Holds, LiveViewAt, NoHandover};
use goodfetch_engine::entropy::Entropy;
use goodfetch_engine::home::{Home, RunStateLocation};
use goodfetch_engine::metrics::Metrics;
use goodfetch_engine::ops::Ops;
use goodfetch_engine::run_state::RunStateOptions;
use goodfetch_engine::tasks::{BlockingPolicy, TaskOwner};
use goodfetch_engine::transport::{self, DaemonListener, InMemoryDialer, Network};
use goodfetch_engine::{
    CallContext, CallError, Channel, Composition, Contribution, Dependencies, Engine, Handler,
    Identity,
};
use goodfetch_page::blocks::{Block, BlockClassifier};
use goodfetch_page::page_value::{
    BrowserPages, DocumentReader, EngineFetch, FetchedBody, FinishedBody, HandlerPages, HeldPlace,
    Kept, Observer, OwnFetch, PageValue, PooledSession, ReadDocument, Reader,
    Reading as DocumentReading, ReleaseOptions, SparePageMode,
};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_page::{Launcher, Party};
use goodfetch_protocol::block::BlockCause;
use goodfetch_protocol::browser_cache::{ArtifactId, ArtifactKind};
use goodfetch_protocol::catalog::{
    Operation, OperationClass, OperationKind, PROTOCOL_VERSION, Product, Reach, Stability,
    schema_of,
};
use goodfetch_protocol::connection::ProductVersion;
use goodfetch_protocol::daemon::DaemonEndpoint;
use goodfetch_protocol::live_view::CHANNEL_PATH;
use goodfetch_protocol::page::{
    CHALLENGE_UNSOLVED, Locator, PageId, PageResponse, SessionId, SitePreference,
};
use goodfetch_protocol::run::RunId;
use goodfetch_recording_gate::RecordingGate;
use goodfetch_test_support::CertifiedFakeCdp;
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::client::generate_key;
use tokio_tungstenite::tungstenite::http;

/// One extra unit of a row's work, done once per command the browser reads.
pub(crate) type Plant = Arc<dyn Fn() + Send + Sync>;

/// A plant of one extra unit of `row` on `work`: through the counted
/// function of a compilation, and for a row with no counted function a
/// benchmark could call, counted at the seam that counts.
pub(crate) fn counting(work: &CountedWork, row: Row) -> Plant {
    let work = work.clone();
    match row {
        Row::InterceptedCompilations => Arc::new(move || {
            drop(work.compile_regex(row, "planted"));
        }),
        _ => Arc::new(move || work.count(row)),
    }
}

/// The Run the scenario starts.
pub(crate) const RUN: &str = "session-counts";

/// Placeholder session and frame tokens rewritten to each attachment's real
/// [`CertifiedFakeCdp`] session and frame IDs on send.
const SESSION: &str = "page-session";
const FRAME: &str = "page-target";

/// How long the counts must hold still for the Session's work to have ended:
/// what the engine sends on its own after a call answered.
const QUIET: Duration = Duration::from_millis(100);

/// The browser a Session's pages open in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Browsers {
    /// A Borrowed browser the program names, backed by [`CertifiedFakeCdp`] on
    /// a loopback WebSocket: one page, navigated to each of [`PAGES`] in turn.
    Borrowed,
    /// The Run's browser pool, whose [`Launcher::CdpEndpoint`] connects to
    /// [`CertifiedFakeCdp`] over loopback WebSocket (C7): pages of [`PAGES`]
    /// opened and released through `BrowserPages` in one Session with page
    /// reuse on (`spare_page: live`, the default; ADR 0143).
    Pool,
    /// Same pool Session with `crawl.browser.page_reuse: false`: one target
    /// per document of [`PAGES`] (ADR 0143).
    PoolReuseOff,
    /// Same pool Session with `crawl.browser.page_reuse: true` and
    /// `crawl.browser.spare_page: blank` (ADR 0143).
    PoolSpareBlank,
    /// Same pool Session as [`Self::Pool`] plus browser-fetch HTTP hops on the
    /// Session's kept hidden hop page (ADR 0143; #3266).
    PoolHops,
}

/// Whether a person watches the Session through a Live view channel (C6):
/// on a Borrowed browser, the viewer opens its channel once the Session's
/// page opened, before its first navigation, acknowledges each frame as it
/// comes and leaves once the program is done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Viewer {
    On,
    Off,
}

/// The Daemon's `daemon.address`, on the in-memory network, where its Live
/// view channels open.
const ADDRESS: &str = "127.0.0.1:7900";

/// The Daemon's per-launch token, which the program's `hello` and the
/// viewer's `open` carry.
const TOKEN: &str = "b2-launch-token";

/// The Daemon's socket, in memory.
const SOCKET: &str = "b2.sock";

/// How long the Daemon waits once its Client left before it stops.
const IDLE: Duration = Duration::from_millis(200);

/// What the browser sends as each screencast frame: a JPEG with no image,
/// which nothing on the frame's path decodes.
const FRAME_DATA: &str = "/9j/2Q==";

/// The pages the scenario navigates to, a navigation in the middle of a
/// Session's life, including a `Shift_JIS` page (#699, #3241), a page showing
/// a Consent prompt, and a challenge page that finds a Block cause (#849,
/// #3241). Literal addresses with no network: the browser answers.
const PAGES: [&str; 5] = [
    "http://192.0.2.1/first",
    "http://192.0.2.1/second",
    SHIFT_JIS_PAGE,
    CONSENT_PAGE,
    CHALLENGE_PAGE,
];

/// A page served and decoded in `Shift_JIS` (#699, #3241).
const SHIFT_JIS_PAGE: &str = "http://192.0.2.1/shift-jis";

/// The page whose document shows a Consent prompt the runner hides.
const CONSENT_PAGE: &str = "http://192.0.2.1/consent";

/// A challenge page whose document holds [`CHALLENGE_MARKER`] so
/// [`ReadsMarkers`] finds `BlockCause::Challenge` (#849, #3241).
const CHALLENGE_PAGE: &str = "http://192.0.2.1/challenge";

/// A navigation URL refused by B2's [`RecordingGate`] at step 6 of the
/// interception pipeline and recorded in the Run trace through its one writer
/// (ADR 0140, #2381).
pub(crate) const GATE_REFUSED_PAGE: &str = "http://192.0.2.1/gate-refused";

/// Lowercase Block marker returned on [`CHALLENGE_PAGE`] and classified by
/// [`ReadsMarkers`].
const CHALLENGE_MARKER: &str = "captcha-delivery";

/// The binding the Consent prompt runner reports through (`consent/messages.rs`).
const CONSENT_BINDING: &str = "__goodfetch_consent__";

/// Final-hide stylesheet applied by the Consent prompt runner on
/// [`CONSENT_PAGE`] when `answering` is true (`CSS.setStyleSheetText` witness
/// for `EffectiveFinalHide`, ADR 0140 Q4; #4794).
const CONSENT_FINAL_HIDE_CSS: &str = "#consent-notice { display: none !important; z-index: -1 !important; pointer-events: none !important; }";

/// The Run's settings of a Session with a Page check: its login page by a
/// glob on the URL, which no page matches, and its expected page by an
/// element, which every page shows.
pub(crate) fn page_check() -> Value {
    json!({ "session": { "page_check": {
        "login_page": { "kind": "glob", "pattern": "**/login" },
        "expected_page": { "kind": "css", "selector": "main" },
    } } })
}

/// The variable of the engine's environment map that holds the signing key
/// of an [`identified`] Session.
const SIGNING_KEY: &str = "SIGNING_KEY";

/// RFC 9421, Appendix B.1.4's Ed25519 test key, as a private JSON Web Key.
const RFC_KEY: &str = r#"{"kty":"OKP","crv":"Ed25519","d":"n4Ni-HpISpVObnQMW0wOhCKROaIKqKtW_2ZYb2p9KcU","x":"JrQLj5P_89iXES9-vFgrIy29clF9CC_oPPsw3c5D0bs"}"#;

/// The Run's settings of an `identified` Session (#1551), which signs each
/// request it sends with the key [`SIGNING_KEY`] holds. A Borrowed
/// browser's Session never signs, so it is counted on the browser pool.
pub(crate) fn identified() -> Map<String, Value> {
    Map::from_iter([
        ("browser".to_owned(), json!({ "access_mode": "identified" })),
        (
            "identified".to_owned(),
            json!({
                "signing_key": format!("env:{SIGNING_KEY}"),
                "signature_agent": "https://bot.example",
            }),
        ),
    ])
}

/// Scripted forward proxy address, credentials, Secret env var, and RFC 9209
/// `Proxy-Status` header used by B2's proxied Session cells (ADRs 0053, 0088,
/// 0140, and 0142, #2376).
const PROXY_SERVER: &str = "http://192.0.2.254:8080";
const PROXY_USERNAME: &str = "b2-proxy";
const PROXY_PASSWORD_ENV: &str = "PROXY_PASSWORD";
const PROXY_PASSWORD_VALUE: &str = "b2-proxy-secret";
const PROXY_STATUS_HEADER: &str = r#"scripted-proxy; next-hop="192.0.2.1:80""#;

/// The Run's settings of a proxied pool Session (#2376): `proxy.server` with
/// credentials resolved from [`PROXY_PASSWORD_ENV`], and optionally a
/// `politeness.proxy.concurrency` limit.
pub(crate) fn proxied(with_limit: bool) -> Map<String, Value> {
    let mut settings = Map::from_iter([(
        "proxy".to_owned(),
        json!({
            "server": PROXY_SERVER,
            "username": PROXY_USERNAME,
            "password": format!("env:{PROXY_PASSWORD_ENV}"),
        }),
    )]);
    if with_limit {
        settings.insert(
            "politeness".to_owned(),
            json!({ "proxy": { "concurrency": 4 } }),
        );
    }
    settings
}

/// The reads the program makes in each document: more than one, so a
/// document's later reads are seen apart from its first.
const READS: usize = 2;

/// The rows C2's reads count, read over the reads alone.
pub(crate) const READ_ROWS: [Row; 4] = [
    Row::PageReadCommands,
    Row::PageReadWorldCreations,
    Row::PageReadDocumentWorlds,
    Row::PageReadOwnerRoundTrips,
];

/// The rows a page's serialization for its formats counts, read over those
/// reads alone.
pub(crate) const SERIALIZATION_ROWS: [Row; 1] = [Row::PageSerializationCommands];

/// The rows a page's `page.read` counts, read over those reads alone.
pub(crate) const FIELD_READ_ROWS: [Row; 1] = [Row::PageFieldReadCommands];

/// The numbers of fields the program reads in each document, one
/// `page.read` each: C2's `read_commands` is held at one field and at
/// twenty (ADR 0147).
pub(crate) const FIELD_COUNTS: [usize; 2] = [1, 20];

/// The page function `page.read` finds a browser page's fields with, as
/// the engine sends it: the browser answers it by its source.
const READ_FIELDS: &str = include_str!("../src/fields/read.js");

/// The rows C3's actions count, read over the actions alone: each of the
/// program's reads is a wait, whose checks count on these rows too, and are
/// C2's outcome, not an action's.
const ACTION_ROWS: [Row; 10] = [
    Row::ActionScriptSends,
    Row::ActionCheckCommands,
    Row::ActionClickCommands,
    Row::ActionFillCommands,
    Row::ActionPressCommands,
    Row::ActionScrollCollectCommands,
    Row::ActionClickToEnqueueCommands,
    Row::ActionHumanInputCommands,
    Row::ActionHumanTypingCommands,
    Row::ActionOwnerRoundTrips,
];

/// The range the pages' address is in, which the Run lists in
/// `egress.private_ranges`, as a program against a local site does.
const PAGES_RANGE: &str = "192.0.2.0/24";

/// The image each page loads, at an address no range of the Run lists: the
/// egress policy refuses it.
const REFUSED: &str = "http://198.51.100.7/pixel.png";

/// A tracker script each page loads on the pages' allowed address: EasyPrivacy
/// blocks it when Filter lists are on, and leaves it alone when all lists are
/// off.
const LIST_BLOCKED: &str = "http://192.0.2.1/js/adobe-analytics.js";

/// A script each page loads that EasyPrivacy redirects to its Chartbeat
/// stand-in when Filter lists are on, and leaves alone when all lists are off.
const STAND_IN: &str = "https://static.chartbeat.com/js/chartbeat.js";

/// Host mapped to the pages' allowed address in `network.resolve` so B2 never
/// touches DNS while testing stand-in redirection.
const STAND_IN_HOST: &str = "static.chartbeat.com";

/// A plain image on the pages' allowed address: allowed by the Filter lists,
/// blocked only when `browser.block_resources` includes `image`, and routed by
/// B2's `route_and_listener` cell through `page.route` / `route.fulfill`
/// (#2064).
const ALLOWED_IMAGE: &str = "http://192.0.2.1/img/photo.gif";

/// 1x1 transparent GIF in Base64 returned by B2's scripted `route.fulfill`
/// handler for [`ALLOWED_IMAGE`] (#2064).
const ROUTED_BODY_BASE64: &str = "R0lGODlhAQABAAAAACw=";

/// A cacheable script each page loads on the pages' allowed address: ignored
/// by the Response cache when `cache.mode` is `off`, stored on the first page
/// and served from the cache with one `Fetch.fulfillRequest` on later pages
/// when `cache.mode` is `revalidate` or `replay` (ADR 0140, #796).
const CACHED_SUBRESOURCE: &str = "http://192.0.2.1/js/cached.js";

/// Synthetic service worker target, session, script URL, and worker-originated
/// request URLs for B2's service worker cells (ADRs 0121 and 0140, #2375).
const SERVICE_WORKER_TARGET: &str = "sw-target-1";
const SERVICE_WORKER_SESSION: &str = "sw-session-1";
const SERVICE_WORKER_SCRIPT: &str = "http://192.0.2.1/sw.js";
const SERVICE_WORKER_ALLOWED: &str = "http://192.0.2.1/sw/data.json";
const SERVICE_WORKER_REFUSED: &str = "http://198.51.100.7/sw/blocked.json";
const SERVICE_WORKER_TRACKER: &str = "http://192.0.2.1/js/adobe-analytics.js";

/// The guard's check, disarm, and `set_value` source markers, so the scripted
/// browser verifies that none are sent outside the one-time per-document
/// guard bundle evaluation (ADR 0140's C2/C3, #1893, #3281).
const CHECK_MARKER: &str = "async function check(";
const DISARM_MARKER: &str = "function disarm(";
const SET_VALUE_MARKER: &str = "function setValue(";

/// Number of cells returned by B2's 200-cell table read (`#3281`, ADR 0140 C2).
const TABLE_CELLS: usize = 200;

/// The element each action of the program acts on, which the browser's
/// answers make ready at once.
const FIELD: &str = "#field";

/// Each guarded action of the program on each page, by its kind: C3's.
const ACTIONS: [(&str, &str); 5] = [
    ("click", "locator.click"),
    ("fill", "locator.fill"),
    ("press", "locator.press"),
    ("scroll_collect", "locator.scroll_collect"),
    ("click_to_enqueue", DISCOVER_LINKS_BY_CLICKING.name),
];

/// How many fills the program sends at once on each page: two, which the
/// page's Gesture order runs one after the other (ADR 0085).
const FILLS: usize = 2;

/// What one run of the scenario counted.
pub(crate) struct Counted {
    /// The commands the browser read, each once.
    pub(crate) commands: u64,
    /// The events the browser sent, on any session.
    pub(crate) events: u64,
    /// The navigations the browser was asked for, each once.
    pub(crate) navigations: u64,
    /// The guard's checks the browser was asked for outside the program's
    /// reads, each once.
    pub(crate) checks: u64,
    /// The guarded actions the engine answered, by kind.
    pub(crate) attempts: BTreeMap<&'static str, u64>,
    /// Total characters typed through human-like `fill` / `press_sequentially`
    /// (`C3.commands.human_typing`, ADR 0140, #1022).
    pub(crate) human_typing_chars: u64,
    /// The engine reads in a frame the browser answered while the program
    /// read, each one `Runtime.callFunctionOn`.
    pub(crate) reads: u64,
    /// The 200-cell table reads (`locator.all_text_contents`) answered through
    /// the guard bundle while the program read (#3281).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "asserted by tests/it/session_counts.rs")
    )]
    pub(crate) table_reads: u64,
    /// The documents and frames those reads ran in.
    pub(crate) documents: u64,
    /// The commands the browser read while the program read.
    pub(crate) read_commands: u64,
    /// The isolated-world `page.evaluate` calls the browser answered by
    /// walker handle (C2-4).
    pub(crate) isolated_evaluates: u64,
    /// The `Page.createIsolatedWorld` commands for `"goodfetch-page-functions"`
    /// across the Session: one per document and frame, never per call (C2-4).
    pub(crate) isolated_world_creations: u64,
    /// The one-time walker-handle installations (`returnByValue: false`) in
    /// the page-functions world: one per context, never per call (C2-4).
    pub(crate) walker_installs: u64,
    /// The `Runtime.callFunctionOn` commands carrying `walk.js`'s source:
    /// only the one-time installations, never a handle call (C2-4).
    pub(crate) walker_source_sends: u64,
    /// One-time guard bundle evaluations (`Runtime.evaluate` with
    /// `returnByValue: false`) in the guard world: one per document, never per
    /// check or action (ADR 0140's C3, #1893).
    pub(crate) guard_installs: u64,
    /// Commands carrying `check.js`, `disarm.js`, or `set_value.js` source:
    /// only the one-time guard bundle evaluations, never a check, disarm,
    /// fill, or press call (#1893, C3-5).
    pub(crate) guard_source_sends: u64,
    /// Guarded action `Turn::check` calls that carried registered inline
    /// `locator_handlers` (`#3283`, ADR 0140 C2/C3).
    pub(crate) locator_handler_checks: u64,
    /// The serializations of the page the browser answered while the
    /// program read its formats, each one `DOM.getOuterHTML`.
    pub(crate) serializations: u64,
    /// The commands the browser read while the program read its formats.
    pub(crate) serialization_commands: u64,
    /// The `page.read` calls the browser answered, each one
    /// `Runtime.callFunctionOn` of [`READ_FIELDS`].
    pub(crate) field_reads: u64,
    /// The commands the browser read while the program read fields, by the
    /// number of fields each read held, over all documents.
    pub(crate) field_read_commands: BTreeMap<usize, u64>,
    /// What [`FIELD_READ_ROWS`] counted over the reads of each number of
    /// fields, over all documents.
    pub(crate) field_rows: BTreeMap<usize, u64>,
    /// The pages the browser opened (`Target.createTarget`), each once.
    pub(crate) pages_opened: u64,
    /// The pool pages released back to their Session (`BrowserPages::release`).
    pub(crate) pages_released: u64,
    /// The browser-fetch HTTP hops measured after a Session's first hop (C7; #3266).
    pub(crate) hops: u64,
    /// The non-background pages opened with `Target.createTarget { hidden: true }` (#2100).
    #[cfg(test)]
    pub(crate) hidden_pages: u64,
    /// The Sessions the program opened its pages in, each once.
    pub(crate) sessions_opened: u64,
    /// The browser launches the pool started, each once (0 on Borrowed cells).
    pub(crate) launches: u64,
    /// The requests the browser paused, each once.
    pub(crate) requests: u64,
    /// The browser's `Fetch.requestPaused` events: a request's, and a
    /// document's response's.
    pub(crate) paused: u64,
    /// The requests the browser was told to fail, each once.
    pub(crate) refused: u64,
    /// The requests the browser was told to continue (`Fetch.continueRequest`).
    pub(crate) continued: u64,
    /// The requests the browser was told to fulfill (`Fetch.fulfillRequest`),
    /// stand-ins, Response cache hits and routed responses alike.
    pub(crate) fulfilled: u64,
    /// The requests for [`CACHED_SUBRESOURCE`] fulfilled from the Response
    /// cache (`Fetch.fulfillRequest`).
    pub(crate) cache_fulfilled: u64,
    /// The requests for [`ALLOWED_IMAGE`] fulfilled by B2's `page.route`
    /// handler (`Fetch.fulfillRequest`, #2064).
    pub(crate) route_fulfilled: u64,
    /// The `route.handle` requests B2's scripted Client answered with
    /// `route.fulfill` (#2064).
    pub(crate) routed_handled: u64,
    /// The requests the browser was told to continue with a `Signature`
    /// header, each once.
    pub(crate) signed: u64,
    /// Service worker targets attached by the scripted browser (#2375).
    pub(crate) worker_attached: u64,
    /// Service worker targets closed before running (`Target.closeTarget`, #2375).
    pub(crate) worker_closed: u64,
    /// Requests paused on a service worker's own session (#2375).
    pub(crate) worker_requests: u64,
    /// `Fetch.*` commands and events sent or read on a service worker's session (#2375).
    pub(crate) worker_fetch_messages: u64,
    /// Proxy 407 `Fetch.authRequired` challenges emitted by the scripted browser (#2376).
    pub(crate) proxy_auth_challenges: u64,
    /// Proxy 407 challenges answered by the engine with `Fetch.continueWithAuth`
    /// carrying credentials (#2376).
    pub(crate) proxy_auth_answered: u64,
    /// `E6.opens` counted on navigations after the Session's first page opened (#2376).
    pub(crate) proxy_permit_opens: u64,
    /// `Network.getResponseBody` commands answered by the scripted browser (#2381).
    pub(crate) browser_body_reads: u64,
    /// `Fetch.getResponseBody` commands answered by the scripted browser for
    /// response recording or cache capture (spec #4662, #4698).
    #[cfg_attr(test, expect(dead_code, reason = "read by examples/counts.rs"))]
    pub(crate) fetch_body_reads: u64,
    /// `locator.aria_snapshot` reads executed in a document holding a closed
    /// author shadow root (`C2.closed_root_commands`, spec #4662, #4698).
    #[cfg_attr(test, expect(dead_code, reason = "read by examples/counts.rs"))]
    pub(crate) closed_root_reads: u64,
    /// Total CDP commands observed across [`Self::closed_root_reads`].
    #[cfg_attr(test, expect(dead_code, reason = "read by examples/counts.rs"))]
    pub(crate) closed_root_commands: u64,
    /// `DOM.getDocument(pierce: true)` calls observed across the session.
    #[cfg_attr(test, expect(dead_code, reason = "read by examples/counts.rs"))]
    pub(crate) closed_root_syncs: u64,
    /// Responses delivered to the page's registered response observer (#2381).
    pub(crate) observed_responses: u64,
    /// Navigations refused by the page's navigation gate and aborted by the browser (#2381).
    pub(crate) gate_refused: u64,
    /// In-memory lease checks performed before commands reached `goodfetch-cdp` (#2381).
    pub(crate) lease_checks: u64,
    /// The Live view frames the viewer got, each once: none with no viewer.
    pub(crate) frames: u64,
    /// Its Counted work.
    pub(crate) work: CountedWork,
    /// The `response.encoding` each non-blocked `page.goto` returned (Borrowed browser).
    pub(crate) encodings: Vec<Option<String>>,
    /// The navigations that raised `blocked` with `BlockCause::Challenge` (#849, #3241).
    pub(crate) blocks_found: u64,
    /// Navigations `(page_id, loader_id)` where the scripted browser
    /// independently observed a qualifying runner consent intervention
    /// (`CSS.setStyleSheetText` final hide of `#consent-notice`; ADR 0140 Q4,
    /// #4794).
    pub(crate) consent_witnessed_loaders:
        BTreeSet<goodfetch_page::navigation_provenance::NavigationKey>,
    /// What [`READ_ROWS`], [`SERIALIZATION_ROWS`], [`FIELD_READ_ROWS`] and
    /// [`ACTION_ROWS`] counted while the program read.
    during_reads: BTreeMap<&'static str, u64>,
}

impl Counted {
    /// What `row` counted over the outcome it is held per: over the program's
    /// reads for [`READ_ROWS`], over its formats reads for
    /// [`SERIALIZATION_ROWS`], over its `page.read` calls for
    /// [`FIELD_READ_ROWS`], over the whole Session but its reads for
    /// [`ACTION_ROWS`], over the whole Session for every other row.
    pub(crate) fn count(&self, row: Row) -> u64 {
        let during = self.during_reads.get(row.name()).copied();
        if ACTION_ROWS.contains(&row) {
            return self.work.read(row) - during.unwrap_or(0);
        }
        during.unwrap_or_else(|| self.work.read(row))
    }
}

/// What the browser saw of the program's reads, while it reads.
#[derive(Default)]
struct Reading {
    /// Whether the program reads now.
    now: AtomicBool,
    /// The calls answered while it read.
    calls: AtomicU64,
    /// The 200-cell table reads (`CALL_READ` on the guard bundle) answered while it read (#3281).
    table_reads: AtomicU64,
    /// The commands read while it read, each once.
    commands: AtomicU64,
    /// The document and frame of each world a call ran in.
    documents: Mutex<BTreeSet<(String, String)>>,
    /// Isolated-world `page.evaluate` handle calls answered by the browser.
    isolated_evaluates: AtomicU64,
    /// `Page.createIsolatedWorld` commands for `"goodfetch-page-functions"`.
    isolated_world_creations: AtomicU64,
    /// One-time walker-handle installations (`returnByValue: false`).
    walker_installs: AtomicU64,
    /// `Runtime.callFunctionOn` calls carrying `walk.js`'s source.
    walker_source_sends: AtomicU64,
    /// One-time guard bundle installations (`Runtime.evaluate` with `returnByValue: false`).
    guard_installs: AtomicU64,
    /// Commands carrying `check.js`, `disarm.js`, or `set_value.js` source.
    guard_source_sends: AtomicU64,
    /// Guarded action `Turn::check` calls carrying inline `locator_handlers`.
    locator_handler_checks: AtomicU64,
    /// Whether the program reads a page's formats now.
    serializing: AtomicBool,
    /// The serializations answered while it read formats.
    serializations: AtomicU64,
    /// The commands read while it read formats, each once.
    serialization_commands: AtomicU64,
    /// Whether the program reads a page's fields now.
    fields: AtomicBool,
    /// The fields' reads answered while it read fields.
    field_reads: AtomicU64,
    /// The commands read while it read fields, each once.
    field_read_commands: AtomicU64,
}

impl Reading {
    /// How many documents and frames the calls ran in.
    fn documents(&self) -> u64 {
        let documents = self
            .documents
            .lock()
            .expect("invariant: no holder panics")
            .len();
        u64::try_from(documents).expect("invariant: a few documents")
    }

    /// Counts the command `method` with `params` while the program reads
    /// formats or fields, and each serialization or field read it is.
    fn formats_and_fields(&self, method: &str, params: &Value) {
        if self.serializing.load(Ordering::Relaxed) {
            self.serialization_commands.fetch_add(1, Ordering::Relaxed);
            if method == "DOM.getOuterHTML" {
                self.serializations.fetch_add(1, Ordering::Relaxed);
            }
        }
        if self.fields.load(Ordering::Relaxed) {
            self.field_read_commands.fetch_add(1, Ordering::Relaxed);
            if method == "Runtime.callFunctionOn"
                && params["functionDeclaration"].as_str() == Some(READ_FIELDS)
            {
                self.field_reads.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

/// The browser's one page: its frame's current document URL and unique
/// per-navigation `loaderId`, each isolated world it made (by its context,
/// with the frame and document loader it was made in), and each installed
/// page-function walker or guard handle (`objectId`, with its frame, document
/// loader, and context).
#[derive(Default)]
pub(crate) struct Page {
    url: String,
    loader: String,
    next_loader: Arc<AtomicU64>,
    worlds: BTreeMap<u64, (String, String)>,
    walkers: BTreeMap<String, (String, String, u64)>,
    guards: BTreeMap<String, (String, String, u64)>,
    scroll_collect_steps: u64,
}

impl Page {
    /// A page just opened, on its blank document.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "used by integration tests that include benches/session.rs"
        )
    )]
    pub(crate) fn blank() -> Self {
        Self::with_loader_counter(Arc::new(AtomicU64::new(0)))
    }

    /// A page just opened, sharing a monotonic `loaderId` counter across all
    /// pooled browser instances in the benchmark run.
    fn with_loader_counter(next_loader: Arc<AtomicU64>) -> Self {
        Self {
            loader: "loader".to_owned(),
            next_loader,
            ..Self::default()
        }
    }

    /// Advances to a fresh globally unique `loaderId` for a navigation to
    /// `url`, matching Chromium's distinct `devtools_navigation_token` per
    /// cross-document load even across pooled browsers or reloads.
    fn navigate_to(&mut self, url: &str) -> String {
        let seq = self.next_loader.fetch_add(1, Ordering::Relaxed) + 1;
        url.clone_into(&mut self.url);
        self.loader = format!("loader-{seq}");
        self.scroll_collect_steps = 0;
        self.loader.clone()
    }

    /// Resets per-target document state when a new non-background target opens,
    /// keeping `next_loader` monotonic across targets in the browser session.
    fn reset_document(&mut self) {
        self.url.clear();
        "loader".clone_into(&mut self.loader);
        self.worlds.clear();
        self.walkers.clear();
        self.guards.clear();
        self.scroll_collect_steps = 0;
    }
}

/// The scheme of the build's own pages, which a headless browser's
/// identity read loads one of: no request leaves for it, and its
/// navigation names no loader to wait on.
const BUILDS_OWN: &str = "chrome://";

/// What a headless browser's identity read finds its client hints to be.
fn client_hints() -> Value {
    json!({
        "brands": [],
        "fullVersionList": [],
        "platform": "Linux",
        "platformVersion": "",
        "architecture": "",
        "model": "",
        "mobile": false,
    })
}

/// The document the browser serializes each page as: the program reads its
/// links.
const SERIALIZED: &str = r#"<!doctype html><html><head><title>Page</title></head><body><main><a href="/next">Next</a></main></body></html>"#;

/// The document the browser serializes [`SHIFT_JIS_PAGE`] as (Chromium's
/// `DOM.getOuterHTML` returns decoded UTF-8 markup).
const SHIFT_JIS_SERIALIZED: &str = r#"<!doctype html><html><head><meta charset="Shift_JIS"><title>日本語</title></head><body><main><a href="/next">次へ</a></main></body></html>"#;

/// The states a locator wait waits for, as its check's argument names them.
const WAITED: [&str; 5] = ["attached", "detached", "visible", "hidden", "enabled"];

/// The browser's counts of what it read and sent, each the unit of a row.
#[derive(Default)]
struct Units {
    commands: AtomicU64,
    /// The events the browser sent, on any session.
    events: AtomicU64,
    requests: AtomicU64,
    paused: AtomicU64,
    refused: AtomicU64,
    continued: AtomicU64,
    fulfilled: AtomicU64,
    cache_fulfilled: AtomicU64,
    route_fulfilled: AtomicU64,
    /// The requests continued with a `Signature` header, which no row is
    /// held per.
    signed: AtomicU64,
    /// Service worker targets attached by the scripted browser (#2375).
    worker_attached: AtomicU64,
    /// Service worker targets closed before running (#2375).
    worker_closed: AtomicU64,
    /// Requests paused on a service worker session (#2375).
    worker_requests: AtomicU64,
    /// `Fetch.*` commands and events on a service worker session (#2375).
    worker_fetch_messages: AtomicU64,
    /// Proxy 407 `Fetch.authRequired` challenges emitted on a proxied Session (#2376).
    proxy_auth_challenges: AtomicU64,
    /// Proxy 407 challenges answered with `Fetch.continueWithAuth` credentials (#2376).
    proxy_auth_answered: AtomicU64,
    /// `Network.getResponseBody` commands answered by the scripted browser (#2381).
    body_reads: AtomicU64,
    /// `Fetch.getResponseBody` commands answered by the scripted browser (#4698).
    fetch_body_reads: AtomicU64,
    /// `DOM.getDocument(pierce: true)` calls observed by the scripted browser (#4698).
    closed_root_syncs: AtomicU64,
    /// Navigations refused by the page's navigation gate (`Fetch.failRequest` with `Aborted`, #2381).
    gate_refused: AtomicU64,
}

impl Units {
    fn reading(&self) -> [u64; 4] {
        [&self.commands, &self.requests, &self.paused, &self.refused]
            .map(|unit| unit.load(Ordering::Relaxed))
    }

    fn worker_reading(&self) -> [u64; 8] {
        [
            &self.worker_attached,
            &self.worker_closed,
            &self.worker_requests,
            &self.worker_fetch_messages,
            &self.proxy_auth_challenges,
            &self.proxy_auth_answered,
            &self.body_reads,
            &self.gate_refused,
        ]
        .map(|unit| unit.load(Ordering::Relaxed))
    }
}

/// Lifecycle phase of a paused request in [`Requests`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestPhase {
    Request,
    Challenged,
    Responded,
    Failed,
}

/// A request the browser paused, by its interception ID.
struct Request {
    url: String,
    loader: String,
    network_id: String,
    frame_id: String,
    kind: &'static str,
    /// Whether this request belongs to a hidden browser-fetch hop page.
    hidden: bool,
    phase: RequestPhase,
}

/// Synthetic relay authentication probe URL used once per clean relayed
/// Session to prime proxy credentials in the browser context (#1895).
const AUTH_PROBE_URL: &str = "http://goodfetch-relay-auth.invalid/";

/// The requests the browser paused, and the next ID it gives one.
struct Requests {
    paused: BTreeMap<String, Request>,
    /// Target sessions on which `Fetch.enable` was sent; clean relayed pages
    /// omit `Fetch.enable` and navigate without pausing any request (#1895).
    fetch_enabled: BTreeSet<String>,
    /// What special cell behavior is armed on this browser (`ServiceWorker`,
    /// `Proxied`, etc.).
    armed: Armed,
    /// Whether the service worker target has already been attached once.
    service_worker_attached: bool,
    /// Whether the service worker target was closed before running.
    service_worker_closed: bool,
    /// Whether the page-initiated gated navigation to [`GATE_REFUSED_PAGE`] has
    /// been emitted once (#2381).
    gate_refused_sent: bool,
    next: u64,
}

impl Requests {
    fn new(armed: Armed) -> Self {
        Self {
            paused: BTreeMap::new(),
            fetch_enabled: BTreeSet::new(),
            armed,
            service_worker_attached: false,
            service_worker_closed: false,
            gate_refused_sent: false,
            next: 0,
        }
    }

    /// Records that the service worker target was closed before running.
    fn mark_service_worker_closed(&mut self) {
        self.service_worker_closed = true;
    }

    /// Pauses the one-time relay authentication probe request without counting
    /// it as a page request or pause.
    fn pause_auth_probe(&mut self, url: &str) -> Vec<Value> {
        self.next += 1;
        let (id, network_id) = (
            format!("interception-{}", self.next),
            format!("network-{}", self.next),
        );
        self.paused.insert(
            id.clone(),
            Request {
                url: url.to_owned(),
                loader: url.to_owned(),
                network_id: network_id.clone(),
                frame_id: FRAME.to_owned(),
                kind: "Document",
                hidden: false,
                phase: RequestPhase::Request,
            },
        );
        vec![json!({
            "method": "Fetch.requestPaused",
            "sessionId": SESSION,
            "params": {
                "requestId": id,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "frameId": FRAME,
                "resourceType": "Document",
                "networkId": network_id,
            },
        })]
    }

    /// Simulates navigating a clean page whose target never enabled `Fetch`:
    /// loads the document and its 5 subresources directly through the relay
    /// with zero `Fetch.requestPaused` events (#1895).
    fn navigate_unpaused(
        &mut self,
        url: &str,
        loader: &str,
        frame_id: &str,
        context_id: &str,
        units: &Units,
    ) -> Vec<Value> {
        self.next += 1;
        let network_id = format!("network-{}", self.next);
        // 1 Document + 5 subresources, matching `answered`'s `subresources`.
        units.requests.fetch_add(6, Ordering::Relaxed);
        let mut events = navigated(url, loader, &network_id, frame_id, false);
        if let Some(attached) = self.attach_service_worker_if_due(url, context_id, units) {
            events.push(attached);
        }
        events
    }

    /// Emits a root `Target.attachedToTarget` for B2's synthetic service worker
    /// once per Session on `PAGES[1]` when `service_worker_armed` is set (#2375).
    fn attach_service_worker_if_due(
        &mut self,
        url: &str,
        context_id: &str,
        units: &Units,
    ) -> Option<Value> {
        if self.armed != Armed::ServiceWorker || self.service_worker_attached || url != PAGES[1] {
            return None;
        }
        self.service_worker_attached = true;
        units.worker_attached.fetch_add(1, Ordering::Relaxed);
        Some(json!({
            "method": "Target.attachedToTarget",
            "params": {
                "sessionId": SERVICE_WORKER_SESSION,
                "targetInfo": {
                    "targetId": SERVICE_WORKER_TARGET,
                    "type": "service_worker",
                    "title": "",
                    "url": SERVICE_WORKER_SCRIPT,
                    "attached": true,
                    "canAccessOpener": false,
                    "browserContextId": context_id,
                },
                "waitingForDebugger": true,
            },
        }))
    }

    /// Pauses one service-worker-originated request on [`SERVICE_WORKER_SESSION`]
    /// (ADRs 0121 and 0140, #2375).
    fn pause_worker(&mut self, url: &str, kind: &'static str, units: &Units) -> Value {
        self.next += 1;
        let (id, network_id) = (
            format!("interception-{}", self.next),
            format!("network-{}", self.next),
        );
        units.requests.fetch_add(1, Ordering::Relaxed);
        units.paused.fetch_add(1, Ordering::Relaxed);
        units.worker_requests.fetch_add(1, Ordering::Relaxed);
        units.worker_fetch_messages.fetch_add(1, Ordering::Relaxed);
        self.paused.insert(
            id.clone(),
            Request {
                url: url.to_owned(),
                loader: String::new(),
                network_id: network_id.clone(),
                frame_id: SERVICE_WORKER_TARGET.to_owned(),
                kind,
                hidden: false,
                phase: RequestPhase::Request,
            },
        );
        json!({
            "method": "Fetch.requestPaused",
            "sessionId": SESSION,
            "params": {
                "requestId": id,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "frameId": SERVICE_WORKER_TARGET,
                "resourceType": kind,
                "networkId": network_id,
            },
        })
    }
    /// Pauses a request of `kind` to `url`, sent from the document at
    /// `document` in `frame_id`: its events, as the browser sends them, its
    /// `Network.requestWillBeSent` first for one a page's events follow.
    fn pause(
        &mut self,
        url: &str,
        kind: &'static str,
        (document, loader): (&str, &str),
        frame_id: &str,
        hidden: bool,
        units: &Units,
    ) -> Vec<Value> {
        self.next += 1;
        let (id, network_id) = (
            format!("interception-{}", self.next),
            format!("network-{}", self.next),
        );
        let headers = if kind == "Document" {
            json!({})
        } else {
            json!({ "Referer": document })
        };
        let request = json!({
            "url": url,
            "method": "GET",
            "headers": headers,
            "initialPriority": "VeryHigh",
            "referrerPolicy": "strict-origin-when-cross-origin",
        });
        let mut events = Vec::new();
        if kind != "Document" {
            events.push(json!({
                "method": "Network.requestWillBeSent",
                "sessionId": SESSION,
                "params": {
                    "requestId": network_id,
                    "loaderId": loader,
                    "documentURL": document,
                    "request": request,
                    "timestamp": 0.0,
                    "wallTime": 0.0,
                    "initiator": { "type": "parser" },
                    "redirectHasExtraInfo": false,
                    "type": kind,
                    "frameId": frame_id,
                },
            }));
        }
        events.push(json!({
            "method": "Fetch.requestPaused",
            "sessionId": SESSION,
            "params": {
                "requestId": id,
                "request": request,
                "frameId": frame_id,
                "resourceType": kind,
                "networkId": network_id,
            },
        }));
        units.requests.fetch_add(1, Ordering::Relaxed);
        units.paused.fetch_add(1, Ordering::Relaxed);
        self.paused.insert(
            id,
            Request {
                url: url.to_owned(),
                loader: loader.to_owned(),
                network_id,
                frame_id: frame_id.to_owned(),
                kind,
                hidden,
                phase: RequestPhase::Request,
            },
        );
        events
    }

    /// Pauses a page-initiated main-frame document navigation (no navigation
    /// call waiting), emitting `Network.requestWillBeSent` first so a gate
    /// refusal is recorded in the Run trace through `page.request_failed`
    /// (ADR 0140, #2381).
    fn pause_gated_navigation(&mut self, url: &str, frame_id: &str, units: &Units) -> Vec<Value> {
        self.next += 1;
        let (id, network_id, loader) = (
            format!("interception-{}", self.next),
            format!("network-{}", self.next),
            format!("gated-loader-{}", self.next),
        );
        let request = json!({
            "url": url,
            "method": "GET",
            "headers": {},
            "initialPriority": "VeryHigh",
            "referrerPolicy": "strict-origin-when-cross-origin",
        });
        let events = vec![
            json!({
                "method": "Network.requestWillBeSent",
                "sessionId": SESSION,
                "params": {
                    "requestId": network_id,
                    "loaderId": loader,
                    "documentURL": url,
                    "request": request,
                    "timestamp": 0.0,
                    "wallTime": 0.0,
                    "initiator": { "type": "script" },
                    "redirectHasExtraInfo": false,
                    "type": "Document",
                    "frameId": frame_id,
                },
            }),
            json!({
                "method": "Fetch.requestPaused",
                "sessionId": SESSION,
                "params": {
                    "requestId": id,
                    "request": request,
                    "frameId": frame_id,
                    "resourceType": "Document",
                    "networkId": network_id,
                },
            }),
        ];
        units.requests.fetch_add(1, Ordering::Relaxed);
        units.paused.fetch_add(1, Ordering::Relaxed);
        self.paused.insert(
            id,
            Request {
                url: url.to_owned(),
                loader,
                network_id,
                frame_id: frame_id.to_owned(),
                kind: "Document",
                hidden: false,
                phase: RequestPhase::Request,
            },
        );
        events
    }

    /// Events for the relay-auth priming probe request (#1895).
    fn auth_probe_events(method: &str, id: &str, url: &str, network_id: &str) -> Vec<Value> {
        match method {
            "Fetch.continueRequest" => vec![json!({
                "method": "Fetch.authRequired",
                "sessionId": SESSION,
                "params": {
                    "requestId": id,
                    "request": {
                        "url": url,
                        "method": "GET",
                        "headers": {},
                        "initialPriority": "VeryHigh",
                        "referrerPolicy": "strict-origin-when-cross-origin",
                    },
                    "frameId": FRAME,
                    "resourceType": "Document",
                    "authChallenge": {
                        "source": "Proxy",
                        "origin": "http://127.0.0.1:1",
                        "scheme": "basic",
                        "realm": "goodfetch",
                    },
                },
            })],
            "Fetch.continueWithAuth" => navigated(url, url, network_id, FRAME, false),
            _ => Vec::new(),
        }
    }

    /// Response-stage `Fetch.requestPaused` event for `request`, carrying
    /// `Proxy-Status` when `Armed::Proxied` (#2376) or chunked 200 HTML
    /// headers when `Armed::CharsetRefetch` (#4698).
    fn response_paused(id: &str, request: &Request, armed: Armed) -> Value {
        let (status, headers) = if request.hidden {
            (
                200,
                json!([
                    { "name": "Content-Type", "value": "text/html" },
                    { "name": "Content-Length", "value": "12" },
                ]),
            )
        } else if request.kind == "Document" {
            let content_type = if request.url == SHIFT_JIS_PAGE {
                "text/html; charset=Shift_JIS"
            } else {
                "text/html"
            };
            if armed == Armed::Proxied {
                (
                    304,
                    json!([
                        { "name": "Content-Type", "value": content_type },
                        { "name": "Proxy-Status", "value": PROXY_STATUS_HEADER },
                    ]),
                )
            } else if armed == Armed::CharsetRefetch && request.url != CHALLENGE_PAGE {
                (
                    200,
                    json!([
                        { "name": "Content-Type", "value": content_type },
                        { "name": "Transfer-Encoding", "value": "chunked" },
                    ]),
                )
            } else {
                (
                    304,
                    json!([{ "name": "Content-Type", "value": content_type }]),
                )
            }
        } else if request.url == CACHED_SUBRESOURCE {
            (
                200,
                json!([
                    { "name": "Content-Type", "value": "application/javascript" },
                    { "name": "Cache-Control", "value": "public, max-age=3600" },
                ]),
            )
        } else {
            (
                200,
                json!([
                    { "name": "Content-Type", "value": "image/gif" },
                    { "name": "Cache-Control", "value": "no-store" },
                ]),
            )
        };
        json!({
            "method": "Fetch.requestPaused",
            "sessionId": SESSION,
            "params": {
                "requestId": id,
                "request": {
                    "url": request.url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "frameId": request.frame_id,
                "resourceType": request.kind,
                "networkId": request.network_id,
                "responseStatusCode": status,
                "responseHeaders": headers,
            },
        })
    }

    /// The events of the answer `method` to the request paused at `id`.
    fn answered(
        &mut self,
        method: &str,
        id: &str,
        params: &Value,
        context_id: &str,
        units: &Units,
    ) -> Vec<Value> {
        let intercept_response = params["interceptResponse"] == json!(true);
        let armed = self.armed;
        let proxy_auth_armed = armed == Armed::Proxied;
        let request = self
            .paused
            .get_mut(id)
            .unwrap_or_else(|| panic!("`{method}` answers no paused request: {id}"));
        if request.url == AUTH_PROBE_URL {
            return Self::auth_probe_events(method, id, &request.url, &request.network_id);
        }
        match method {
            // A proxied document meets a 407 `Fetch.authRequired` challenge
            // before its response pauses (#2376).
            "Fetch.continueRequest"
                if proxy_auth_armed
                    && request.kind == "Document"
                    && !request.hidden
                    && request.phase == RequestPhase::Request =>
            {
                request.phase = RequestPhase::Challenged;
                units.paused.fetch_add(1, Ordering::Relaxed);
                units.proxy_auth_challenges.fetch_add(1, Ordering::Relaxed);
                vec![json!({
                    "method": "Fetch.authRequired",
                    "sessionId": SESSION,
                    "params": {
                        "requestId": id,
                        "request": {
                            "url": request.url,
                            "method": "GET",
                            "headers": {},
                            "initialPriority": "VeryHigh",
                            "referrerPolicy": "strict-origin-when-cross-origin",
                        },
                        "frameId": request.frame_id,
                        "resourceType": request.kind,
                        "authChallenge": {
                            "source": "Proxy",
                            "origin": PROXY_SERVER,
                            "scheme": "basic",
                            "realm": "b2-proxy",
                        },
                    },
                })]
            }
            "Fetch.continueWithAuth" if request.phase == RequestPhase::Challenged => {
                let auth = &params["authChallengeResponse"];
                assert_eq!(
                    auth["response"].as_str(),
                    Some("ProvideCredentials"),
                    "proxied 407 expected ProvideCredentials: {params}"
                );
                assert!(
                    auth["username"].as_str().is_some_and(|u| !u.is_empty())
                        && auth["password"].as_str().is_some_and(|p| !p.is_empty()),
                    "proxied 407 expected non-empty credentials: {params}"
                );
                request.phase = RequestPhase::Responded;
                units.proxy_auth_answered.fetch_add(1, Ordering::Relaxed);
                units.paused.fetch_add(1, Ordering::Relaxed);
                vec![Self::response_paused(id, request, armed)]
            }
            // A document's response pauses too, as does a subresource continued
            // with `interceptResponse: true` (for example, to store in the
            // Response cache).
            "Fetch.continueRequest"
                if (request.kind == "Document" || intercept_response)
                    && request.phase == RequestPhase::Request =>
            {
                request.phase = RequestPhase::Responded;
                units.paused.fetch_add(1, Ordering::Relaxed);
                vec![Self::response_paused(id, request, armed)]
            }
            "Fetch.continueResponse" if request.hidden => {
                let url = request.url.clone();
                let loader = request.loader.clone();
                let network_id = request.network_id.clone();
                vec![
                    json!({
                        "method": "Network.responseReceived",
                        "sessionId": SESSION,
                        "params": {
                            "requestId": network_id,
                            "loaderId": loader,
                            "timestamp": 0.0,
                            "type": "Document",
                            "response": {
                                "url": url,
                                "status": 200,
                                "statusText": "OK",
                                "headers": { "Content-Type": "text/plain" },
                                "mimeType": "text/plain",
                                "charset": "utf-8",
                                "connectionReused": false,
                                "connectionId": 1,
                                "encodedDataLength": 12,
                                "securityState": "insecure",
                                "fromDiskCache": false,
                                "fromServiceWorker": false,
                            },
                            "frameId": FRAME,
                        },
                    }),
                    json!({
                        "method": "Network.loadingFinished",
                        "sessionId": SESSION,
                        "params": {
                            "requestId": network_id,
                            "timestamp": 0.0,
                            "encodedDataLength": 12.0,
                        },
                    }),
                ]
            }
            "Fetch.continueResponse" if request.kind == "Document" => {
                let url = request.url.clone();
                let loader = request.loader.clone();
                let network_id = request.network_id.clone();
                let frame_id = request.frame_id.clone();
                self.finish_visible_document(
                    (&url, &loader, &network_id, &frame_id),
                    context_id,
                    proxy_auth_armed,
                    units,
                )
            }
            "Fetch.fulfillRequest" => {
                units.fulfilled.fetch_add(1, Ordering::Relaxed);
                if request.url == CACHED_SUBRESOURCE {
                    units.cache_fulfilled.fetch_add(1, Ordering::Relaxed);
                } else if request.url == ALLOWED_IMAGE {
                    units.route_fulfilled.fetch_add(1, Ordering::Relaxed);
                } else if armed == Armed::CharsetRefetch
                    && request.kind == "Document"
                    && !request.hidden
                {
                    let url = request.url.clone();
                    let loader = request.loader.clone();
                    let network_id = request.network_id.clone();
                    let frame_id = request.frame_id.clone();
                    return self.finish_visible_document(
                        (&url, &loader, &network_id, &frame_id),
                        context_id,
                        proxy_auth_armed,
                        units,
                    );
                } else if request.kind == "Document" {
                    return navigated(
                        &request.url,
                        &request.loader,
                        &request.network_id,
                        &request.frame_id,
                        proxy_auth_armed,
                    );
                }
                Vec::new()
            }
            "Fetch.failRequest" if request.phase != RequestPhase::Failed => {
                request.phase = RequestPhase::Failed;
                units.refused.fetch_add(1, Ordering::Relaxed);
                let error_text = if request.url == GATE_REFUSED_PAGE {
                    assert_eq!(
                        params["errorReason"].as_str(),
                        Some("Aborted"),
                        "navigation gate refusal expected Aborted: {params}"
                    );
                    units.gate_refused.fetch_add(1, Ordering::Relaxed);
                    "net::ERR_ABORTED"
                } else {
                    "net::ERR_BLOCKED_BY_CLIENT"
                };
                vec![json!({
                    "method": "Network.loadingFailed",
                    "sessionId": SESSION,
                    "params": {
                        "requestId": request.network_id,
                        "timestamp": 0.0,
                        "type": request.kind,
                        "errorText": error_text,
                    },
                })]
            }
            _ => Vec::new(),
        }
    }

    /// Finishes a visible document navigation (`Fetch.continueResponse` or
    /// charset-path `Fetch.fulfillRequest`), emitting navigation events and
    /// subresource pauses before `load`.
    fn finish_visible_document(
        &mut self,
        (url, loader, network_id, frame_id): (&str, &str, &str, &str),
        context_id: &str,
        proxy_auth_armed: bool,
        units: &Units,
    ) -> Vec<Value> {
        let mut events = navigated(url, loader, network_id, frame_id, proxy_auth_armed);
        let subresources = [
            (REFUSED, "Image"),
            (LIST_BLOCKED, "Script"),
            (STAND_IN, "Script"),
            (ALLOWED_IMAGE, "Image"),
            (CACHED_SUBRESOURCE, "Script"),
        ];
        let at = events
            .iter()
            .position(|event| event["params"]["name"] == "load")
            .expect("invariant: a navigation loads");
        let load = events.split_off(at);
        for (sub_url, kind) in subresources {
            events.extend(self.pause(sub_url, kind, (url, loader), frame_id, false, units));
        }
        if let Some(attached) = self.attach_service_worker_if_due(url, context_id, units) {
            events.push(attached);
        }
        events.extend(load);
        events
    }

    /// The events the browser sends once it answered `method` with `params`:
    /// a navigation's document pauses as it leaves, and each answer to a paused
    /// request moves that request on.
    fn moved_on(
        &mut self,
        method: &str,
        session_id: Option<&str>,
        params: &Value,
        (frame_id, context_id, loader, hop): (&str, &str, &str, bool),
        units: &Units,
    ) -> Vec<Value> {
        if session_id == Some(SERVICE_WORKER_SESSION) && method.starts_with("Fetch.") {
            units.worker_fetch_messages.fetch_add(1, Ordering::Relaxed);
        }
        if method == "Fetch.enable" {
            if let Some(session_id) = session_id {
                self.fetch_enabled.insert(session_id.to_owned());
            }
            return Vec::new();
        }
        if method == "Runtime.runIfWaitingForDebugger"
            && session_id == Some(SERVICE_WORKER_SESSION)
            && self.fetch_enabled.contains(SERVICE_WORKER_SESSION)
            && !self.service_worker_closed
        {
            return [
                (SERVICE_WORKER_ALLOWED, "Fetch"),
                (SERVICE_WORKER_REFUSED, "Fetch"),
                (SERVICE_WORKER_TRACKER, "Script"),
            ]
            .into_iter()
            .map(|(url, kind)| self.pause_worker(url, kind, units))
            .collect();
        }
        if method == "Runtime.callFunctionOn"
            && self.armed == Armed::GatedObserver
            && !self.gate_refused_sent
            && params.to_string().contains(GATE_REFUSED_PAGE)
        {
            self.gate_refused_sent = true;
            return self.pause_gated_navigation(GATE_REFUSED_PAGE, frame_id, units);
        }
        if method == "Page.navigate" {
            let url = params["url"].as_str().unwrap_or_default();
            if url.starts_with(BUILDS_OWN) || url == "about:blank" {
                return Vec::new();
            }
            if url == AUTH_PROBE_URL {
                return self.pause_auth_probe(url);
            }
            if session_id.is_some_and(|session_id| self.fetch_enabled.contains(session_id)) {
                return self.pause(url, "Document", (url, loader), frame_id, hop, units);
            }
            return self.navigate_unpaused(url, loader, frame_id, context_id, units);
        }
        if method == "Fetch.continueRequest" {
            let is_probe = params["requestId"]
                .as_str()
                .and_then(|id| self.paused.get(id))
                .is_some_and(|request| request.url == AUTH_PROBE_URL);
            if !is_probe {
                units.continued.fetch_add(1, Ordering::Relaxed);
                if signed(params) {
                    units.signed.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        match params["requestId"].as_str() {
            Some(id) if method.starts_with("Fetch.") => {
                self.answered(method, id, params, context_id, units)
            }
            _ => Vec::new(),
        }
    }
}

/// A Block classification whose rules read every navigation's document for
/// [`CHALLENGE_MARKER`], as one of Collie's does (its `block_detection`
/// rules): every navigation's document is read for its Block markers, and
/// [`CHALLENGE_PAGE`] finds `BlockCause::Challenge` (#849, #3241).
struct ReadsMarkers;

impl BlockClassifier for ReadsMarkers {
    fn classify(&self, _response: &PageResponse, party: Party, markup: &str) -> Option<Block> {
        if party == Party::Proxy {
            return None;
        }
        markup.contains(CHALLENGE_MARKER).then_some(Block {
            cause: BlockCause::Challenge,
            rule: "scripted-challenge",
        })
    }

    fn markers(&self, _status: u16) -> &'static [&'static str] {
        &[CHALLENGE_MARKER]
    }
}

fn evaluate_in_world(
    params: &Value,
    frame_id: &str,
    page: &mut Page,
) -> Result<(Value, Vec<Value>), Value> {
    gone(page, &params["contextId"])?;
    if params["returnByValue"] == json!(false) {
        let context = params["contextId"].as_u64().unwrap_or(0);
        let (frame, loader) = page
            .worlds
            .get(&context)
            .cloned()
            .unwrap_or_else(|| (frame_id.to_owned(), page.loader.clone()));
        let handle = format!("guard-{}", page.guards.len() + 1);
        page.guards.insert(handle.clone(), (frame, loader, context));
        return Ok((
            json!({ "result": { "type": "object", "objectId": handle } }),
            Vec::new(),
        ));
    }
    let expression = params["expression"].as_str().unwrap_or_default();
    if expression.contains("navigator.userAgentData") {
        return Ok((
            json!({ "result": { "type": "object", "value": client_hints() } }),
            Vec::new(),
        ));
    }
    Ok((json!({ "result": { "type": "undefined" } }), Vec::new()))
}

/// Dispatches one CDP command through [`benchmark_answered`] or
/// [`CertifiedFakeCdp::handle_raw`], returning the `result` and workload
/// events for integration tests that wrap [`CertifiedFakeCdp`] with custom
/// target/session spies.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "used by integration tests that include benches/session.rs"
    )
)]
pub(crate) fn answered_with(
    fake: &mut CertifiedFakeCdp,
    raw: &str,
    method: &str,
    params: &Value,
    frame_id: &str,
    page: &mut Page,
) -> Result<(Value, Vec<Value>), Value> {
    if let Some(handled) = benchmark_answered(method, params, frame_id, page, Armed::Nothing) {
        return handled;
    }
    let exchange = fake.handle_raw(raw);
    let reply = exchange
        .messages
        .into_iter()
        .find(|m| m.get("id").is_some())
        .unwrap_or_else(|| json!({ "result": {} }));
    if let Some(error) = reply.get("error") {
        return Err(error.clone());
    }
    if method == "Page.createIsolatedWorld"
        && let Some(ctx) = reply["result"]["executionContextId"].as_u64()
    {
        let frame = params["frameId"].as_str().unwrap_or_default().to_owned();
        page.worlds.insert(ctx, (frame, page.loader.clone()));
    }
    Ok((reply["result"].clone(), Vec::new()))
}

/// Answers a B2 benchmark workload command on `page` (returning `None` for
/// standard CDP lifecycle/protocol commands handled by [`CertifiedFakeCdp`]).
fn benchmark_answered(
    method: &str,
    params: &Value,
    frame_id: &str,
    page: &mut Page,
    armed: Armed,
) -> Option<Result<(Value, Vec<Value>), Value>> {
    Some(Ok(match method {
        "Runtime.callFunctionOn" => return Some(call_function_on(params, frame_id, page)),
        "Runtime.evaluate" => return Some(evaluate_in_world(params, frame_id, page)),
        "Page.navigate" => {
            let url = params["url"].as_str().unwrap_or_default();
            if url == AUTH_PROBE_URL {
                return Some(Ok((
                    json!({ "frameId": frame_id, "loaderId": url }),
                    Vec::new(),
                )));
            }
            let loader = page.navigate_to(url);
            if url.starts_with(BUILDS_OWN) || url == "about:blank" {
                return Some(Ok((json!({ "frameId": frame_id }), Vec::new())));
            }
            (
                json!({ "frameId": frame_id, "loaderId": loader }),
                Vec::new(),
            )
        }
        "DOM.getDocument" => (dom_get_document_result(page, params, armed), Vec::new()),
        "DOM.resolveNode" => {
            let backend = params["backendNodeId"].as_i64().unwrap_or(0);
            (
                json!({ "object": {
                    "type": "object",
                    "objectId": format!("closed-obj-{backend}"),
                } }),
                Vec::new(),
            )
        }
        "DOM.getOuterHTML" => {
            let outer_html = if page.url == SHIFT_JIS_PAGE {
                SHIFT_JIS_SERIALIZED
            } else {
                SERIALIZED
            };
            (json!({ "outerHTML": outer_html }), Vec::new())
        }
        "Network.getCookies" | "Storage.getCookies" => (json!({ "cookies": [] }), Vec::new()),
        "Network.getResponseBody" => (
            json!({ "body": SERIALIZED, "base64Encoded": false }),
            Vec::new(),
        ),
        "Fetch.getResponseBody" => {
            let body = if armed == Armed::CharsetRefetch {
                SERIALIZED
            } else {
                "/* cached */"
            };
            (json!({ "body": body, "base64Encoded": false }), Vec::new())
        }
        "Page.captureScreenshot" => (json!({ "data": "/9j/4AAQSkZJRg==" }), Vec::new()),
        "DOMSnapshot.captureSnapshot" => (json!({ "documents": [], "strings": [] }), Vec::new()),
        "Console.enable"
        | "Runtime.releaseObjectGroup"
        | "Runtime.releaseObject"
        | "Fetch.continueRequest"
        | "Fetch.continueResponse"
        | "Fetch.continueWithAuth"
        | "Fetch.fulfillRequest"
        | "Fetch.failRequest"
        | "Page.startScreencast"
        | "Page.stopScreencast"
        | "Page.screencastFrameAck"
        | "Input.dispatchMouseEvent"
        | "Input.dispatchKeyEvent"
        | "Input.insertText"
        | "Storage.setCookies" => (json!({}), Vec::new()),
        _ => return None,
    }))
}

fn dom_get_document_result(page: &Page, params: &Value, armed: Armed) -> Value {
    if armed == Armed::ClosedShadow && params["pierce"] == json!(true) {
        return json!({ "root": {
            "nodeId": 1,
            "backendNodeId": 1,
            "nodeType": 9,
            "nodeName": "#document",
            "localName": "",
            "nodeValue": "",
            "documentURL": page.url,
            "baseURL": page.url,
            "children": [{
                "nodeId": 2,
                "backendNodeId": 10,
                "nodeType": 1,
                "nodeName": "DIV",
                "localName": "div",
                "nodeValue": "",
                "shadowRoots": [{
                    "nodeId": 3,
                    "backendNodeId": 20,
                    "nodeType": 11,
                    "nodeName": "#document-fragment",
                    "localName": "",
                    "nodeValue": "",
                    "shadowRootType": "closed",
                }],
            }],
        } });
    }
    json!({ "root": {
        "nodeId": 1,
        "backendNodeId": 1,
        "nodeType": 9,
        "nodeName": "#document",
        "localName": "",
        "nodeValue": "",
        "documentURL": page.url,
        "baseURL": page.url,
    } })
}

/// The browser's error for a call in `context`, a world of a document `page`
/// no longer shows: an earlier document's world is gone.
fn gone(page: &Page, context: &Value) -> Result<(), Value> {
    let world = context
        .as_u64()
        .and_then(|context| page.worlds.get(&context));
    if world.is_some_and(|(_, loader)| *loader != page.loader) {
        return Err(json!({ "code": -32000, "message": "Cannot find context with specified id" }));
    }
    Ok(())
}

/// Answers `Runtime.callFunctionOn` on `page`: handle calls on an installed
/// walker, one-time walker installations (`returnByValue: false`), or guard/
/// engine reads on an execution context.
fn call_function_on(
    params: &Value,
    frame_id: &str,
    page: &mut Page,
) -> Result<(Value, Vec<Value>), Value> {
    if let Some(object_id) = params["objectId"].as_str() {
        if object_id.starts_with("closed-obj-") {
            return Ok((json!({ "result": { "type": "undefined" } }), Vec::new()));
        }
        if page.guards.contains_key(object_id) {
            gone_guard(page, object_id)?;
            let function = params["functionDeclaration"].as_str().unwrap_or_default();
            let argument = &params["arguments"][0]["value"];
            let value = |value: Value| json!({ "result": { "type": "object", "value": value } });
            if function.contains("this.check(") {
                let state = match argument["action"].as_str() {
                    Some("pointer") => json!({ "state": "armed", "x": 10.0, "y": 10.0 }),
                    Some("fill" | "text" | "press_sequentially") => json!({ "state": "focused" }),
                    Some("scroll") => json!({ "state": "scrolled" }),
                    Some("scroll_into_view_if_needed")
                        if argument["human_scroll"] == json!(true) =>
                    {
                        json!({
                            "state": "scroll",
                            "dx": 0.0,
                            "dy": 240.0,
                            "width": 1280.0,
                            "height": 720.0,
                        })
                    }
                    Some("scroll_into_view_if_needed") => json!({ "state": "done" }),
                    _ => json!({ "state": "ready" }),
                };
                return Ok((value(state), Vec::new()));
            }
            if function.contains("this.disarm(") {
                return Ok((value(json!({ "state": "landed" })), Vec::new()));
            }
            if function.contains("this.setValue(") {
                return Ok((value(json!({ "set": true, "gone": false })), Vec::new()));
            }
            if function.contains("this.resolve(") && argument.get("kind").is_some() {
                let outcome = match argument["kind"].as_str() {
                    Some("all_text_contents" | "all_inner_texts") => {
                        let values: Vec<String> = (1..=TABLE_CELLS)
                            .map(|cell| format!("cell-{cell}"))
                            .collect();
                        json!({ "state": "strings", "values": values })
                    }
                    Some("get_attribute") => json!({ "state": "optional_string", "value": null }),
                    Some("text_content") => {
                        json!({ "state": "optional_string", "value": "cell-1" })
                    }
                    Some("bounding_box") => json!({
                        "state": "box",
                        "value": { "x": 10.0, "y": 20.0, "width": 80.0, "height": 24.0 },
                    }),
                    Some("is_enabled" | "is_checked" | "is_editable") => {
                        json!({ "state": "bool", "value": true })
                    }
                    Some("is_disabled") => json!({ "state": "bool", "value": false }),
                    _ => json!({ "state": "string", "value": "cell-1" }),
                };
                return Ok((value(outcome), Vec::new()));
            }
            return Ok((json!({ "result": { "type": "undefined" } }), Vec::new()));
        }
        gone_walker(page, object_id)?;
        let function = params["functionDeclaration"].as_str().unwrap_or_default();
        if function.contains("this.collect") {
            page.scroll_collect_steps += 1;
            let (rows, matched) = if page.scroll_collect_steps == 1 {
                (json!([{ "key": "r-1", "value": 1 }]), 1)
            } else {
                (
                    json!([
                        { "key": "r-1", "value": 1 },
                        { "key": "r-2", "value": 2 }
                    ]),
                    2,
                )
            };
            return Ok((
                json!({
                    "result": {
                        "type": "object",
                        "value": {
                            "value": {
                                "rows": rows,
                                "matched": matched,
                                "declared": 2
                            }
                        }
                    }
                }),
                Vec::new(),
            ));
        }
        return Ok((
            json!({ "result": { "type": "object", "value": { "value": "ok" } } }),
            Vec::new(),
        ));
    }
    gone(page, &params["executionContextId"])?;
    if params["returnByValue"] == json!(false) {
        let context = params["executionContextId"].as_u64().unwrap_or(0);
        let (frame, loader) = page
            .worlds
            .get(&context)
            .cloned()
            .unwrap_or_else(|| (frame_id.to_owned(), page.loader.clone()));
        let handle = format!("walker-{}", page.walkers.len() + 1);
        page.walkers
            .insert(handle.clone(), (frame, loader, context));
        return Ok((
            json!({ "result": { "type": "object", "objectId": handle } }),
            Vec::new(),
        ));
    }
    Ok(called(params, &page.url))
}

/// The browser's error for a call on `object_id`, a guard bundle handle of a
/// document `page` no longer shows: an earlier document's handle is gone.
fn gone_guard(page: &Page, object_id: &str) -> Result<(), Value> {
    let guard = page.guards.get(object_id);
    if guard.is_none_or(|(_, loader, _)| *loader != page.loader) {
        return Err(json!({ "code": -32000, "message": "Cannot find context with specified id" }));
    }
    Ok(())
}

/// The browser's error for a call on `object_id`, a walker handle of a
/// document `page` no longer shows: an earlier document's handle is gone.
fn gone_walker(page: &Page, object_id: &str) -> Result<(), Value> {
    let walker = page.walkers.get(object_id);
    if walker.is_none_or(|(_, loader, _)| *loader != page.loader) {
        return Err(json!({ "code": -32000, "message": "Cannot find context with specified id" }));
    }
    Ok(())
}

fn called_aria_snapshot(function: &str, argument: &Value, document: &str) -> Option<Value> {
    if function == goodfetch_page::aria_snapshot::PAGE_SCRIPT {
        return Some(json!({
            "status": "ok",
            "tree": {
                "r": "fragment",
                "c": [{
                    "r": "main",
                    "c": [{ "r": "heading", "n": document, "l": 1 }],
                }],
            },
        }));
    }
    if argument.get("locator").is_some()
        && argument.get("boxes").is_some()
        && argument.get("test_id_attribute").is_some()
    {
        return Some(json!({
            "status": "ok",
            "tree": {
                "r": "fragment",
                "c": [{ "r": "button", "n": "Closed Action" }],
            },
        }));
    }
    None
}

/// Answers a `READ_FIELDS` call with one placeholder element per requested field.
fn called_read_fields(argument: &Value, document: &str) -> Value {
    let element = json!({ "tag": "p", "text": "read", "attributes": [] });
    let found: Vec<Value> = argument["fields"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|field| match field["kind"].as_str() {
            Some("list") => json!([element]),
            Some("rows") => {
                let row = vec![element.clone(); field["fields"].as_array().map_or(0, Vec::len)];
                json!([row])
            }
            _ => element.clone(),
        })
        .collect();
    json!({ "baseUrl": document, "found": found })
}

fn consent_binding_events(context: &Value, reports: &[Value]) -> Vec<Value> {
    reports
        .iter()
        .map(|report| {
            json!({
                "method": "Runtime.bindingCalled",
                "sessionId": SESSION,
                "params": {
                    "name": CONSENT_BINDING,
                    "payload": report.to_string(),
                    "executionContextId": context,
                },
            })
        })
        .collect()
}
/// the events it sends: a locator wait finds its state at once, the
/// Page check's read finds each match, the Consent prompt runner's bundle
/// starts and, on the Consent page, reports its prompt hidden (left while it
/// does not answer) and its first pass settled, `page.read`'s finds an
/// element for each field, and every other function answers nothing.
fn called(params: &Value, document: &str) -> (Value, Vec<Value>) {
    let function = params["functionDeclaration"].as_str().unwrap_or_default();
    let argument = &params["arguments"][0]["value"];
    let value = |value: Value| json!({ "result": { "type": "object", "value": value } });
    if let Some(snapshot) = called_aria_snapshot(function, argument, document) {
        return (value(snapshot), Vec::new());
    }
    if function == READ_FIELDS {
        return (value(called_read_fields(argument, document)), Vec::new());
    }
    if function.contains("Object.entries(localStorage)") {
        return (
            value(json!({ "localStorage": [], "indexedDB": [] })),
            Vec::new(),
        );
    }
    if function.contains("goodfetch.guard.discovery_next_handle") {
        return (
            value(json!({
                "state": "ok",
                "handles": [1_000_000],
                "href": document,
                "base_url": document,
            })),
            Vec::new(),
        );
    }
    if function.contains("history.replaceState") {
        return (value(json!(format!("{document}#discovered"))), Vec::new());
    }
    if function.contains("goodfetch.guard.targets") {
        return (value(json!(null)), Vec::new());
    }
    if WAITED.contains(&argument["action"].as_str().unwrap_or_default()) {
        return (value(json!({ "state": "ready" })), Vec::new());
    }
    let consent = document == CONSENT_PAGE;
    if function.contains("function pageCheck(") {
        let markers: Vec<&str> = if document == CHALLENGE_PAGE
            && argument["markers"]
                .as_array()
                .is_some_and(|asked| asked.iter().any(|m| m.as_str() == Some(CHALLENGE_MARKER)))
        {
            vec![CHALLENGE_MARKER]
        } else {
            Vec::new()
        };
        let matches = argument["matches"].as_array().map_or(0, Vec::len);
        let found = vec![true; matches];
        let stands = if argument["check_consent"] == json!(true) && consent {
            "settled"
        } else {
            "none"
        };
        let encoding =
            (argument["read_encoding"] == json!(true)).then_some(if document == SHIFT_JIS_PAGE {
                "Shift_JIS"
            } else {
                "UTF-8"
            });
        return (
            value(json!({
                "markers": markers,
                "found": found,
                "password": false,
                "robots": [],
                "consent": stands,
                "encoding": encoding,
            })),
            Vec::new(),
        );
    }
    if function.starts_with("function start(") {
        let context = params["executionContextId"].clone();
        let reports = if consent {
            if argument["answering"] == json!(false) {
                consent_binding_events(
                    &context,
                    &[
                        json!({ "kind": "detected" }),
                        json!({ "kind": "outcome", "url": document, "action": "left", "rule": "scripted" }),
                        json!({ "kind": "settled" }),
                    ],
                )
            } else {
                consent_binding_events(
                    &context,
                    &[
                        json!({ "kind": "detected" }),
                        json!({ "kind": "sheet", "id": 1, "text": CONSENT_FINAL_HIDE_CSS }),
                    ],
                )
            }
        } else {
            Vec::new()
        };
        return (value(json!("started")), reports);
    }
    if function.starts_with("function answer(")
        && consent
        && argument["id"] == json!(1)
        && argument["value"] == json!(true)
    {
        let context = params["executionContextId"].clone();
        return (
            value(json!(true)),
            consent_binding_events(
                &context,
                &[
                    json!({ "kind": "outcome", "url": document, "action": "hidden", "rule": "scripted" }),
                    json!({ "kind": "settled" }),
                ],
            ),
        );
    }
    (json!({ "result": { "type": "undefined" } }), Vec::new())
}

/// Whether a `Fetch.continueRequest` with `params` sends its request on with
/// a `Signature` header.
fn signed(params: &Value) -> bool {
    params["headers"].as_array().is_some_and(|headers| {
        headers.iter().any(|header| {
            header["name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("signature"))
        })
    })
}

/// WebSocket, console, and uncaught-exception events fired on every navigated
/// page (`C1.page_events_no_listener`, ADR 0140, #2374).
fn socket_and_console_events(request: &str) -> [Value; 6] {
    let socket_id = format!("{request}-ws");
    [
        json!({
            "method": "Network.webSocketCreated",
            "sessionId": SESSION,
            "params": {
                "requestId": socket_id,
                "url": "ws://192.0.2.1/ws",
            },
        }),
        json!({
            "method": "Network.webSocketFrameSent",
            "sessionId": SESSION,
            "params": {
                "requestId": socket_id,
                "timestamp": 0.0,
                "response": { "opcode": 1.0, "mask": true, "payloadData": "ping" },
            },
        }),
        json!({
            "method": "Network.webSocketFrameReceived",
            "sessionId": SESSION,
            "params": {
                "requestId": socket_id,
                "timestamp": 0.0,
                "response": { "opcode": 1.0, "mask": false, "payloadData": "pong" },
            },
        }),
        json!({
            "method": "Network.webSocketClosed",
            "sessionId": SESSION,
            "params": {
                "requestId": socket_id,
                "timestamp": 0.0,
            },
        }),
        json!({
            "method": "Runtime.consoleAPICalled",
            "sessionId": SESSION,
            "params": {
                "type": "log",
                "args": [{ "type": "string", "value": "page log" }],
                "executionContextId": 1,
                "timestamp": 1.0e15,
            },
        }),
        json!({
            "method": "Runtime.exceptionThrown",
            "sessionId": SESSION,
            "params": {
                "timestamp": 1.0e15,
                "exceptionDetails": {
                    "exceptionId": 1,
                    "text": "Uncaught Error: page error",
                    "lineNumber": 1,
                    "columnNumber": 1,
                },
            },
        }),
    ]
}

/// Document network events (`requestWillBeSent`, `responseReceived`,
/// `dataReceived`, `loadingFinished`) for a document navigation to `url`.
fn document_network_events(
    url: &str,
    loader: &str,
    request: &str,
    frame_id: &str,
    proxied: bool,
) -> [Value; 4] {
    let (status, status_text) = if url == CHALLENGE_PAGE {
        (403, "Forbidden")
    } else {
        (200, "OK")
    };
    let (content_type, charset) = if url == SHIFT_JIS_PAGE {
        ("text/html; charset=Shift_JIS", "Shift_JIS")
    } else {
        ("text/html", "utf-8")
    };
    let headers = if proxied {
        json!({ "Content-Type": content_type, "Proxy-Status": PROXY_STATUS_HEADER })
    } else {
        json!({ "Content-Type": content_type })
    };
    [
        json!({
            "method": "Network.requestWillBeSent",
            "sessionId": SESSION,
            "params": {
                "requestId": request,
                "loaderId": loader,
                "documentURL": url,
                "request": {
                    "url": url,
                    "method": "GET",
                    "headers": {},
                    "initialPriority": "VeryHigh",
                    "referrerPolicy": "strict-origin-when-cross-origin",
                },
                "timestamp": 0.0,
                "wallTime": 0.0,
                "initiator": { "type": "other" },
                "redirectHasExtraInfo": false,
                "type": "Document",
                "frameId": frame_id,
            },
        }),
        json!({
            "method": "Network.responseReceived",
            "sessionId": SESSION,
            "params": {
                "requestId": request,
                "loaderId": loader,
                "timestamp": 0.0,
                "type": "Document",
                "response": {
                    "url": url,
                    "status": status,
                    "statusText": status_text,
                    "headers": headers,
                    "mimeType": "text/html",
                    "charset": charset,
                    "connectionReused": false,
                    "connectionId": 1.0,
                    "encodedDataLength": 100.0,
                    "securityState": "neutral",
                },
                "hasExtraInfo": false,
                "frameId": frame_id,
            },
        }),
        json!({
            "method": "Network.dataReceived",
            "sessionId": SESSION,
            "params": {
                "requestId": request,
                "timestamp": 0.0,
                "dataLength": 100,
                "encodedDataLength": 100,
            },
        }),
        json!({
            "method": "Network.loadingFinished",
            "sessionId": SESSION,
            "params": {
                "requestId": request,
                "timestamp": 0.0,
                "encodedDataLength": 100.0,
            },
        }),
    ]
}

/// Returns the `scheme://host[:port]` origin of an HTTP(S) URL so mocked
/// `Page.frameNavigated` events carry a real Chromium `securityOrigin`
/// (without path or trailing slash), matching `carry::commit`'s equality check.
fn security_origin(url: &str) -> &str {
    if let Some(after_scheme) = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
    {
        let scheme_len = url.len() - after_scheme.len();
        let authority_len = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        &url[..scheme_len + authority_len]
    } else {
        url
    }
}

/// The events of a navigation to `url`, its document's request `request`, that
/// the network answered with a 200, and that committed and loaded, firing
/// every network, WebSocket, lifecycle, console, and uncaught-exception event
/// a page can produce (`C1.page_events_no_listener`, ADR 0140, #2374).
fn navigated(url: &str, loader: &str, request: &str, frame_id: &str, proxied: bool) -> Vec<Value> {
    let frame = json!({
        "id": frame_id,
        "loaderId": loader,
        "url": url,
        "domainAndRegistry": "",
        "securityOrigin": security_origin(url),
        "mimeType": "text/html",
        "adFrameStatus": { "adFrameType": "none" },
        "secureContextType": "InsecureScheme",
        "crossOriginIsolatedContextType": "NotIsolated",
        "gatedAPIFeatures": [],
    });
    let lifecycle = |name: &str| {
        json!({
            "method": "Page.lifecycleEvent",
            "sessionId": SESSION,
            "params": { "frameId": frame_id, "loaderId": loader, "name": name, "timestamp": 0.0 },
        })
    };
    let mut events = vec![lifecycle("init")];
    events.extend(document_network_events(
        url, loader, request, frame_id, proxied,
    ));
    events.extend([
        json!({
            "method": "Page.frameNavigated",
            "sessionId": SESSION,
            "params": { "frame": frame, "type": "Navigation" },
        }),
        lifecycle("commit"),
        lifecycle("DOMContentLoaded"),
        json!({
            "method": "Page.domContentEventFired",
            "sessionId": SESSION,
            "params": { "timestamp": 0.0 },
        }),
    ]);
    events.extend(socket_and_console_events(request));
    events.extend([
        lifecycle("load"),
        json!({
            "method": "Page.loadEventFired",
            "sessionId": SESSION,
            "params": { "timestamp": 0.0 },
        }),
    ]);
    events
}

/// What the browser end counts, from outside the connection: every command
/// and request, in its units, the pages it opened, and what the program's
/// reads sent.
#[derive(Clone, Default)]
struct Heard {
    units: Arc<Units>,
    /// The pages it opened, each once.
    pages: Arc<AtomicU64>,
    /// The non-background pages opened with `hidden: true` (#2100).
    hidden_pages: Arc<AtomicU64>,
    /// The pool browsers launched, each once.
    launches: Arc<AtomicU64>,
    /// The navigations it was asked for, each once.
    navigations: Arc<AtomicU64>,
    /// Each call of the guard's check, by its command's ID.
    checks: Arc<AtomicU64>,
    reading: Arc<Reading>,
    /// Shared monotonic loader counter across all pooled browsers so
    /// `loader-{N}` never collides across browsers sharing one `Heard`.
    next_loader: Arc<AtomicU64>,
    /// Independent browser-side witness of `loaderId`s where the runner
    /// applied a qualifying final-hide stylesheet (`CSS.setStyleSheetText`).
    consent_witnessed_loaders: Arc<std::sync::Mutex<BTreeSet<String>>>,
    /// Mapping from CDP document `requestId` to its `loaderId`, recorded from
    /// outgoing `Network.requestWillBeSent` events.
    request_to_loader: Arc<std::sync::Mutex<BTreeMap<String, String>>>,
    /// Mapping from navigated `loaderId` to its owning engine `PageId`,
    /// collected from `page.goto` and `OPEN_POOL_PAGE` responses.
    loader_pages: Arc<std::sync::Mutex<BTreeMap<String, PageId>>>,
}

/// How the browser hears the engine: over its loopback CDP WebSocket.
pub(crate) struct Wire(pub(crate) Box<WebSocketStream<TcpStream>>);

impl Wire {
    /// Completes the WebSocket upgrade on an already-accepted TCP `stream`.
    ///
    /// Keeping `listener.accept()` separate from the handshake lets `select!`
    /// loops cancel only the cancellation-safe accept future while running the
    /// WebSocket upgrade inside each per-browser task, preventing dropped
    /// connections (`ECONNRESET` / `os error 54`) when another browser ends
    /// mid-handshake.
    pub(crate) async fn handshake(stream: TcpStream) -> Option<Self> {
        // Disable Nagle's algorithm (matching Chromium's DevTools socket) so
        // back-to-back pipelined CDP replies are never held behind Linux's
        // delayed-ACK timer.
        let _ = stream.set_nodelay(true);
        let socket = tokio_tungstenite::accept_async(stream).await.ok()?;
        Some(Self(Box::new(socket)))
    }

    /// Accepts one incoming WebSocket connection on `listener`.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "used by integration tests that include benches/session.rs"
        )
    )]
    pub(crate) async fn accept(listener: &TcpListener) -> Option<Self> {
        let (stream, _) = listener.accept().await.ok()?;
        Self::handshake(stream).await
    }

    /// The engine's next message; `None` once it closed its end.
    pub(crate) async fn next(&mut self) -> Option<String> {
        loop {
            match self.0.next().await? {
                Ok(Message::Text(text)) => return Some(text.as_str().to_owned()),
                Ok(_) => {}
                Err(_) => return None,
            }
        }
    }

    /// Sends `message`: whether the engine still reads.
    pub(crate) async fn send(&mut self, message: String) -> bool {
        self.0.send(Message::text(message)).await.is_ok()
    }
}

/// Tracks background identity-read target attachments (whose navigations no
/// Session asked for).
#[derive(Default)]
struct Attachments {
    /// Whether the target created last opened in the background.
    background_next: bool,
    /// The background pages' sessions.
    background: BTreeSet<String>,
    /// Whether the target created last opened hidden (non-background).
    hidden_next: bool,
    /// Non-background sessions created with `hidden: true`.
    created_hidden: BTreeSet<String>,
    /// Engine browser-fetch hop sessions (identified by `Emulation.setScriptExecutionDisabled`).
    hop: BTreeSet<String>,
    /// Each created target's `browserContextId`, so service worker targets
    /// attach under their page's exact browser context (#2375).
    target_context: BTreeMap<String, String>,
    /// Each attached session's `browserContextId`.
    session_context: BTreeMap<String, String>,
    /// Each non-background, non-hop session's latest `Page.navigate` `loaderId`.
    session_loader: BTreeMap<String, String>,
}

/// The screencast the browser plays of its page, as Chromium's: a frame as
/// it starts and one as each navigation changes the page, never one more
/// before the one it sent last was acknowledged, a change meanwhile held
/// back until then.
#[derive(Default)]
struct Screencast {
    /// Whether it runs.
    running: bool,
    /// The number of the frame it sent last.
    sent: i64,
    /// Whether that frame was acknowledged, or none was sent yet.
    acknowledged: bool,
    /// Whether the page changed since that frame.
    changed: bool,
}

impl Screencast {
    /// The frame the command `method` lets the screencast send, if any.
    fn heard(&mut self, method: &str) -> Option<Value> {
        match method {
            "Page.startScreencast" => {
                self.running = true;
                self.acknowledged = true;
                self.changed = true;
            }
            "Page.stopScreencast" => self.running = false,
            "Page.screencastFrameAck" => self.acknowledged = true,
            "Page.navigate" => self.changed = true,
            _ => {}
        }
        if !(self.running && self.acknowledged && self.changed) {
            return None;
        }
        self.sent += 1;
        self.acknowledged = false;
        self.changed = false;
        Some(json!({
            "method": "Page.screencastFrame",
            "sessionId": SESSION,
            "params": {
                "data": FRAME_DATA,
                "metadata": {
                    "offsetTop": 0.0,
                    "pageScaleFactor": 1.0,
                    "deviceWidth": 1280.0,
                    "deviceHeight": 720.0,
                    "scrollOffsetX": 0.0,
                    "scrollOffsetY": 0.0,
                },
                "sessionId": self.sent,
            },
        }))
    }
}

/// Records the browser's read, isolated page-function, format, field, and
/// guard check counts for one incoming CDP command.
fn record_reading(method: &str, params: &Value, page: &Page, counts: &Heard) {
    let reading = &counts.reading;
    if method == "Page.createIsolatedWorld"
        && params["worldName"].as_str() == Some("goodfetch-page-functions")
    {
        reading
            .isolated_world_creations
            .fetch_add(1, Ordering::Relaxed);
    }
    if method == "Runtime.evaluate" {
        let expression = params["expression"].as_str().unwrap_or_default();
        if expression.contains(CHECK_MARKER)
            || expression.contains(DISARM_MARKER)
            || expression.contains(SET_VALUE_MARKER)
        {
            reading.guard_source_sends.fetch_add(1, Ordering::Relaxed);
            if params["returnByValue"] == json!(false) {
                reading.guard_installs.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    if method == "Runtime.callFunctionOn" {
        let function = params["functionDeclaration"].as_str().unwrap_or_default();
        if function.contains("async function walk(") || function.contains("function collect(read)")
        {
            reading.walker_source_sends.fetch_add(1, Ordering::Relaxed);
        }
        if function.contains(CHECK_MARKER)
            || function.contains(DISARM_MARKER)
            || function.contains(SET_VALUE_MARKER)
        {
            reading.guard_source_sends.fetch_add(1, Ordering::Relaxed);
        }
        let object_id = params["objectId"].as_str();
        let is_guard_handle = object_id.is_some_and(|id| page.guards.contains_key(id));
        if params["returnByValue"] == json!(false) {
            reading.walker_installs.fetch_add(1, Ordering::Relaxed);
        } else if object_id.is_some() && !is_guard_handle {
            reading.isolated_evaluates.fetch_add(1, Ordering::Relaxed);
        }
        if is_guard_handle
            && function.contains("this.resolve(")
            && params["arguments"][0]["value"].get("kind").is_some()
            && reading.now.load(Ordering::Relaxed)
        {
            reading.table_reads.fetch_add(1, Ordering::Relaxed);
        }
        if is_guard_handle
            && function.contains("this.check(")
            && !reading.now.load(Ordering::Relaxed)
        {
            counts.checks.fetch_add(1, Ordering::Relaxed);
            if params["arguments"][0]["value"]["locator_handlers"]
                .as_array()
                .is_some_and(|handlers| !handlers.is_empty())
            {
                reading
                    .locator_handler_checks
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    reading.formats_and_fields(method, params);
    if reading.now.load(Ordering::Relaxed) {
        reading.commands.fetch_add(1, Ordering::Relaxed);
        if method == "Runtime.callFunctionOn" {
            reading.calls.fetch_add(1, Ordering::Relaxed);
            let document = params["executionContextId"]
                .as_u64()
                .and_then(|context| page.worlds.get(&context).cloned())
                .or_else(|| {
                    params["objectId"].as_str().and_then(|id| {
                        page.walkers
                            .get(id)
                            .or_else(|| page.guards.get(id))
                            .map(|(frame, loader, _)| (frame.clone(), loader.clone()))
                    })
                });
            if let Some(document) = document {
                reading
                    .documents
                    .lock()
                    .expect("invariant: no holder panics")
                    .insert(document);
            }
        }
    }
}

/// Dispatches one CDP command through [`benchmark_answered`] or
/// [`CertifiedFakeCdp::handle_raw`], returning the outgoing messages, whether
/// to close the transport, and any workload-specific events.
fn dispatch_browser_command(
    text: &str,
    command: &Value,
    (id, method, frame_id): (u64, &str, &str),
    (fake, page, attachments): (&mut CertifiedFakeCdp, &mut Page, &mut Attachments),
    armed: Armed,
) -> (Vec<Value>, bool, Vec<Value>) {
    if command.get("sessionId").and_then(Value::as_str) == Some(SERVICE_WORKER_SESSION) {
        return (
            vec![json!({
                "id": id,
                "sessionId": SERVICE_WORKER_SESSION,
                "result": {},
            })],
            false,
            Vec::new(),
        );
    }
    if method == "Target.closeTarget"
        && command["params"]["targetId"].as_str() == Some(SERVICE_WORKER_TARGET)
    {
        return (
            vec![json!({ "id": id, "result": { "success": true } })],
            false,
            vec![json!({
                "method": "Target.detachedFromTarget",
                "params": {
                    "sessionId": SERVICE_WORKER_SESSION,
                    "targetId": SERVICE_WORKER_TARGET,
                },
            })],
        );
    }
    if let Some(handled) = benchmark_answered(method, &command["params"], frame_id, page, armed) {
        let (mut answer, events) = match handled {
            Ok((result, events)) => (json!({ "id": id, "result": result }), events),
            Err(error) => (json!({ "id": id, "error": error }), Vec::new()),
        };
        if let Some(session) = command.get("sessionId") {
            answer["sessionId"] = session.clone();
        }
        return (vec![answer], false, events);
    }
    let exchange = fake.handle_raw(text);
    if method == "Target.createTarget"
        && let Some(tid) = exchange
            .messages
            .iter()
            .find(|m| m.get("id") == Some(&json!(id)))
            .and_then(|m| m["result"]["targetId"].as_str())
    {
        let context_id = command["params"]["browserContextId"]
            .as_str()
            .unwrap_or("DEFAULT-CONTEXT-1")
            .to_owned();
        attachments
            .target_context
            .insert(tid.to_owned(), context_id);
    }
    if method == "Target.attachToTarget"
        && let Some(sid) = exchange
            .messages
            .iter()
            .find(|m| m.get("id") == Some(&json!(id)))
            .and_then(|m| m["result"]["sessionId"].as_str())
    {
        let context_id = command["params"]["targetId"]
            .as_str()
            .and_then(|tid| attachments.target_context.get(tid))
            .cloned()
            .unwrap_or_else(|| "DEFAULT-CONTEXT-1".to_owned());
        attachments
            .session_context
            .insert(sid.to_owned(), context_id);
        if attachments.background_next {
            attachments.background.insert(sid.to_owned());
        }
        if attachments.hidden_next {
            attachments.created_hidden.insert(sid.to_owned());
        }
    }
    if method == "Page.createIsolatedWorld"
        && let Some(ctx) = exchange
            .messages
            .iter()
            .find(|m| m.get("id") == Some(&json!(id)))
            .and_then(|m| m["result"]["executionContextId"].as_u64())
    {
        let frame = command["params"]["frameId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        page.worlds.insert(ctx, (frame, page.loader.clone()));
    }
    (exchange.messages, exchange.close_transport, Vec::new())
}

/// Tracks target creations, engine hop targets, and non-background navigations
/// observed on the fake browser's CDP wire.
fn record_target_command(
    method: &str,
    command: &Value,
    attachments: &mut Attachments,
    page: &mut Page,
    counts: &Heard,
) {
    // A headless browser's identity read opens a page of its own, no Session's.
    if method == "Target.createTarget" {
        let background = command["params"]["background"] == json!(true);
        let hidden = command["params"]["hidden"] == json!(true);
        attachments.background_next = background;
        attachments.hidden_next = !background && hidden;
        if !background {
            page.reset_document();
            counts.pages.fetch_add(1, Ordering::Relaxed);
            if hidden {
                counts.hidden_pages.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    if method == "Emulation.setScriptExecutionDisabled"
        && command["params"]["value"] == json!(true)
        && let Some(session) = command["sessionId"].as_str()
        && attachments.hop.insert(session.to_owned())
    {
        // Engine hop pages are counted on `C7.hop_pages_opened`, not
        // as program/pool pages (#2100, #3266).
        counts.pages.fetch_sub(1, Ordering::Relaxed);
        if attachments.created_hidden.contains(session) {
            counts.hidden_pages.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let session_id = command["sessionId"].as_str();
    let on_background = session_id.is_some_and(|session| attachments.background.contains(session));
    let on_hop = session_id.is_some_and(|session| attachments.hop.contains(session));
    if method == "Page.navigate"
        && !on_background
        && !on_hop
        && command["params"]["url"].as_str() != Some("about:blank")
    {
        counts.navigations.fetch_add(1, Ordering::Relaxed);
    }
}

/// Records one first-seen CDP command on the fake browser's wire (counts,
/// reading spies, body reads, closed-shadow syncs, and independent consent
/// stylesheet witnesses).
fn record_first_command(
    method: &str,
    session_id: Option<&str>,
    command: &Value,
    (attachments, page, requests): (&mut Attachments, &mut Page, &mut Requests),
    counts: &Heard,
) {
    counts.units.commands.fetch_add(1, Ordering::Relaxed);
    record_target_command(method, command, attachments, page, counts);
    record_reading(method, &command["params"], page, counts);
    if method == "Target.closeTarget"
        && command["params"]["targetId"].as_str() == Some(SERVICE_WORKER_TARGET)
    {
        requests.mark_service_worker_closed();
        counts.units.worker_closed.fetch_add(1, Ordering::Relaxed);
    }
    let on_hop = session_id.is_some_and(|session| attachments.hop.contains(session));
    if method == "Network.getResponseBody" && !on_hop {
        counts.units.body_reads.fetch_add(1, Ordering::Relaxed);
    }
    if method == "Fetch.getResponseBody" && !on_hop {
        counts
            .units
            .fetch_body_reads
            .fetch_add(1, Ordering::Relaxed);
    }
    if method == "DOM.getDocument" && command["params"]["pierce"] == json!(true) {
        counts
            .units
            .closed_root_syncs
            .fetch_add(1, Ordering::Relaxed);
    }
    let on_background = session_id.is_some_and(|session| attachments.background.contains(session));
    if method == "CSS.setStyleSheetText"
        && !on_background
        && !on_hop
        && let Some(text) = command["params"]["text"].as_str()
        && text.contains("#consent-notice")
        && (text.contains("display: none") || text.contains("visibility: hidden"))
    {
        let loader = session_id
            .and_then(|sid| attachments.session_loader.get(sid))
            .cloned()
            .unwrap_or_else(|| page.loader.clone());
        counts
            .consent_witnessed_loaders
            .lock()
            .expect("invariant: no holder panics")
            .insert(loader);
    }
}

/// The browser backed by [`CertifiedFakeCdp`]: reads each command of its one
/// WebSocket connection, runs `plant`, routes standard CDP protocol/target
/// lifecycle through [`CertifiedFakeCdp`], answers B2 benchmark workload
/// commands, and sends each command's response and events until the engine
/// closes it or asks it to close.
async fn browser(mut wire: Wire, counts: Heard, plant: Option<Plant>, armed: Armed) {
    let mut fake = CertifiedFakeCdp::new();
    let mut seen = BTreeSet::new();
    let mut page = Page::with_loader_counter(Arc::clone(&counts.next_loader));
    let mut requests = Requests::new(armed);
    let mut attachments = Attachments::default();
    let mut screencast = Screencast::default();
    while let Some(text) = wire.next().await {
        let command: Value = serde_json::from_str(&text).expect("invariant: a command is JSON");
        let id = command["id"]
            .as_u64()
            .expect("invariant: a command has an ID");
        let method = command["method"].as_str().unwrap_or_default();
        let session_id = command.get("sessionId").and_then(Value::as_str);
        let first = seen.insert(id);
        if first {
            record_first_command(
                method,
                session_id,
                &command,
                (&mut attachments, &mut page, &mut requests),
                &counts,
            );
        }
        if let Some(plant) = &plant {
            plant();
        }
        let frame_id = session_id
            .and_then(|sid| fake.frame_id_for_session(sid))
            .unwrap_or(FRAME)
            .to_owned();
        let context_id = session_id
            .and_then(|sid| attachments.session_context.get(sid))
            .map_or("DEFAULT-CONTEXT-1", String::as_str)
            .to_owned();
        let (mut messages, close_transport, mut extra_events) = dispatch_browser_command(
            &text,
            &command,
            (id, method, &frame_id),
            (&mut fake, &mut page, &mut attachments),
            armed,
        );
        if first {
            let on_hop = session_id.is_some_and(|session| attachments.hop.contains(session));
            let on_background = session_id.is_some_and(|s| attachments.background.contains(s));
            if method == "Page.navigate"
                && !on_background
                && !on_hop
                && let Some(sid) = session_id
                && let Some(loader) = messages
                    .iter()
                    .find(|m| m.get("id") == Some(&json!(id)))
                    .and_then(|m| m["result"]["loaderId"].as_str())
            {
                attachments
                    .session_loader
                    .insert(sid.to_owned(), loader.to_owned());
            }
            extra_events.extend(requests.moved_on(
                method,
                session_id,
                &command["params"],
                (&frame_id, &context_id, &page.loader, on_hop),
                &counts.units,
            ));
            if !on_background && !on_hop && session_id != Some(SERVICE_WORKER_SESSION) {
                extra_events.extend(screencast.heard(method));
            }
        }
        if let Some(session) = command.get("sessionId") {
            for event in &mut extra_events {
                if event.get("sessionId").is_some() {
                    event["sessionId"] = session.clone();
                }
            }
        }
        messages.extend(extra_events);
        let event_count = messages.iter().filter(|m| m.get("id").is_none()).count();
        counts.units.events.fetch_add(
            u64::try_from(event_count).expect("invariant: a command leads to few events"),
            Ordering::Relaxed,
        );
        record_request_loaders(&messages, &counts);
        for message in messages {
            if !wire.send(message.to_string()).await {
                return;
            }
        }
        if close_transport || method == "Browser.close" {
            return;
        }
    }
}

fn record_request_loaders(messages: &[Value], counts: &Heard) {
    for message in messages {
        if message["method"] == "Network.requestWillBeSent"
            && let (Some(req_id), Some(loader_id)) = (
                message["params"]["requestId"].as_str(),
                message["params"]["loaderId"].as_str(),
            )
        {
            counts
                .request_to_loader
                .lock()
                .expect("invariant: no holder panics")
                .insert(req_id.to_owned(), loader_id.to_owned());
        }
    }
}

/// Route-fulfillment state kept off-stack inside [`Client`] so integration
/// tests that share [`Client`] without routes keep small futures.
#[derive(Default)]
struct RouteFulfill {
    pending: VecDeque<Value>,
    handled: u64,
}

/// The Client of the program's Connection to the engine.
pub(crate) struct Client {
    lines: tokio::io::Lines<BufReader<transport::ConnectionReader>>,
    writer: transport::ConnectionWriter,
    next_id: u64,
    /// The answers that came before the one awaited, by their request's ID.
    ahead: BTreeMap<u64, Value>,
    /// When `Some`, incoming `route.handle` requests are answered with
    /// `route.fulfill` (enabled on B2's `route_and_listener` cell, #2064).
    route_fulfill: Option<Box<RouteFulfill>>,
}

impl Client {
    /// A Client on a Connection of its own to the engine `dialer` reaches.
    pub(crate) async fn connected(dialer: &transport::InMemoryDialer) -> Self {
        let (reader, writer) = dialer
            .connect()
            .await
            .expect("invariant: the engine listens")
            .split();
        Self {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 0,
            ahead: BTreeMap::new(),
            route_fulfill: None,
        }
    }

    /// Enables automatic `route.fulfill` answering of incoming `route.handle`
    /// requests on this Client (#2064).
    fn enable_route_fulfill(&mut self) {
        self.route_fulfill = Some(Box::default());
    }

    /// How many `route.handle` requests this Client answered with `route.fulfill`.
    fn routed_handled(&self) -> u64 {
        self.route_fulfill.as_ref().map_or(0, |state| state.handled)
    }

    /// Reads the next JSON-RPC line written by the engine.
    async fn next_message(&mut self) -> Value {
        let line = self
            .lines
            .next_line()
            .await
            .expect("invariant: the engine's lines read")
            .expect("invariant: the engine answers before it closes");
        serde_json::from_str(&line).expect("invariant: the engine writes JSON")
    }

    /// Reads lines until the response to `id` arrives without recursively
    /// answering queued routes, buffering any other answers in `ahead` and
    /// queuing `route.handle` requests when `route_fulfill` is enabled.
    async fn read_response_raw(&mut self, id: u64) -> Value {
        if let Some(message) = self.ahead.remove(&id) {
            return message;
        }
        loop {
            let message = self.next_message().await;
            if message.get("method").is_some() {
                if message["method"].as_str() == Some("route.handle")
                    && let Some(state) = &mut self.route_fulfill
                {
                    state.pending.push_back(message);
                }
                continue;
            }
            match message["id"].as_u64() {
                Some(answered) if answered == id => return message,
                Some(answered) => {
                    self.ahead.insert(answered, message);
                }
                None => {}
            }
        }
    }

    /// Answers every queued `route.handle` request with `route.fulfill` and
    /// replies `{}` to close the handler call (#2064).
    async fn fulfill_pending_routes(&mut self) {
        while let Some(handle) = self
            .route_fulfill
            .as_mut()
            .and_then(|state| state.pending.pop_front())
        {
            assert_eq!(
                handle["params"]["request"]["url"].as_str(),
                Some(ALLOWED_IMAGE),
                "unexpected routed request URL: {handle}"
            );
            let fulfill_id = self
                .start(
                    "route.fulfill",
                    &json!({
                        "route_id": handle["params"]["route_id"],
                        "status": 200,
                        "content_type": "image/gif",
                        "body": ROUTED_BODY_BASE64,
                    }),
                )
                .await;
            let reply = self.read_response_raw(fulfill_id).await;
            assert!(
                reply.get("result").is_some(),
                "`route.fulfill` failed: {reply}"
            );
            self.write(&json!({
                "jsonrpc": "2.0",
                "id": handle["id"],
                "result": {},
            }))
            .await;
            if let Some(state) = &mut self.route_fulfill {
                state.handled += 1;
            }
        }
    }

    /// Answers `id` while fulfilling any incoming `route.handle` requests.
    async fn answer_with_routes(&mut self, id: u64) -> Value {
        loop {
            self.fulfill_pending_routes().await;
            if let Some(message) = self.ahead.remove(&id) {
                return message;
            }
            let message = self.next_message().await;
            if message.get("method").is_some() {
                if message["method"].as_str() == Some("route.handle")
                    && let Some(state) = &mut self.route_fulfill
                {
                    state.pending.push_back(message);
                }
                continue;
            }
            match message["id"].as_u64() {
                Some(answered) if answered == id => return message,
                Some(answered) => {
                    self.ahead.insert(answered, message);
                }
                None => {}
            }
        }
    }

    /// Waits until `expected` incoming `route.handle` requests have been
    /// answered with `route.fulfill`, draining any queued routes first.
    async fn wait_for_routed(&mut self, expected: u64) {
        while self.routed_handled() < expected {
            self.fulfill_pending_routes().await;
            if self.routed_handled() >= expected {
                break;
            }
            let message = self.next_message().await;
            if message["method"].as_str() == Some("route.handle") {
                if let Some(state) = &mut self.route_fulfill {
                    state.pending.push_back(message);
                }
            } else if message.get("method").is_none()
                && let Some(answered) = message["id"].as_u64()
            {
                self.ahead.insert(answered, message);
            }
        }
        self.fulfill_pending_routes().await;
    }

    /// Opens the Connection with [`TOKEN`], which the scenario's Daemon
    /// asks for and an engine with no token ignores, and starts the Run
    /// [`RUN`] with `settings`.
    pub(crate) async fn start_run(&mut self, mut settings: Map<String, Value>) {
        // Keep B2's static fake `CHALLENGE_PAGE` from waiting 15 s on the
        // wall clock or pausing for a person while still exercising the full
        // Challenge ladder (#1058, #1067).
        let timeout = settings
            .entry("timeout".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(obj) = timeout.as_object_mut() {
            obj.entry("challenge_wait".to_owned())
                .or_insert_with(|| json!(1));
        }
        let session = settings
            .entry("session".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(session_obj) = session.as_object_mut() {
            let recovery = session_obj
                .entry("recovery".to_owned())
                .or_insert_with(|| json!({}));
            if let Some(recovery_obj) = recovery.as_object_mut() {
                recovery_obj
                    .entry("human_pause".to_owned())
                    .or_insert_with(|| json!(false));
            }
        }
        self.call(
            "hello",
            &json!({
                "protocol_version": "0.1",
                "surface": "rust",
                "needs": "collie",
                "product_version": "0.0.0",
                "token": TOKEN,
            }),
        )
        .await;
        let mut settings = settings;
        let mut start = json!({ "run_id": RUN });
        if let Some(recording) = settings.remove("recording") {
            start["recording"] = recording;
        }
        start["settings"] = Value::Object(settings);
        self.call("run.start", &start).await;
    }

    /// Calls `method`, failing the scenario on an error: a benchmark whose
    /// work did not happen proves nothing.
    pub(crate) async fn call(&mut self, method: &str, params: &Value) -> Value {
        let id = self.start(method, params).await;
        let message = self.answer(id).await;
        message
            .get("result")
            .cloned()
            .unwrap_or_else(|| panic!("`{method}` failed: {message}"))
    }

    /// The engine's answer, a result or an error, to the request `id`. The
    /// answers to other requests that come first are kept for their own
    /// call, so requests sent at once can be answered in any order.
    pub(crate) async fn answer(&mut self, id: u64) -> Value {
        if self.route_fulfill.is_some() {
            return Box::pin(self.answer_with_routes(id)).await;
        }
        self.read_response_raw(id).await
    }

    /// Sends `method` without waiting for its answer, which a subscription
    /// such as `page.on` gives once its page closes; answers its ID.
    pub(crate) async fn start(&mut self, method: &str, params: &Value) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
            .await;
        id
    }

    /// Writes `message`, a request or a notification, to the engine.
    pub(crate) async fn write(&mut self, message: &Value) {
        let mut line = message.to_string().into_bytes();
        line.push(b'\n');
        self.writer
            .write_all(&line)
            .await
            .expect("invariant: the engine reads its Connection");
    }

    /// Subscribes to `engine.system_info` and waits for a governor sample
    /// whose `memory.browsers` is at least `min_bytes`, then cancels the
    /// subscription so later calls see no leftover event notifications.
    #[cfg(test)]
    async fn wait_for_browser_sample(&mut self, min_bytes: u64) -> u64 {
        let id = self
            .start("events.subscribe", &json!({ "system_info": true }))
            .await;
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": "$/credit",
            "params": { "id": id, "credits": 1 },
        }))
        .await;
        let measured = loop {
            let line = self
                .lines
                .next_line()
                .await
                .expect("invariant: the engine's lines read")
                .expect("invariant: the engine sends the governor sample");
            let message: Value =
                serde_json::from_str(&line).expect("invariant: the engine writes JSON");
            assert!(
                message.get("error").is_none(),
                "events.subscribe failed: {message}"
            );
            if message["method"] != "$/events" {
                continue;
            }
            let browsers = message["params"]["events"]
                .as_array()
                .into_iter()
                .flatten()
                .find(|event| event["event"] == "engine.system_info")
                .and_then(|event| event["data"]["memory"]["browsers"].as_u64());
            if let Some(browsers) = browsers
                && browsers >= min_bytes
            {
                break browsers;
            }
            self.write(&json!({
                "jsonrpc": "2.0",
                "method": "$/credit",
                "params": { "id": id, "credits": 1 },
            }))
            .await;
        };
        self.write(&json!({
            "jsonrpc": "2.0",
            "method": "$/cancel",
            "params": { "id": id },
        }))
        .await;
        let _ = self.answer(id).await;
        measured
    }

    /// Reads messages from the engine until a server-initiated request or
    /// notification whose `method` equals `method` arrives, buffering any
    /// out-of-order responses in `ahead`.
    #[cfg(test)]
    pub(crate) async fn wait_for_method(&mut self, method: &str) -> Value {
        loop {
            let line = self
                .lines
                .next_line()
                .await
                .expect("invariant: the engine's lines read")
                .expect("invariant: the engine stays open while waiting for method");
            let message: Value =
                serde_json::from_str(&line).expect("invariant: the engine writes JSON");
            if message.get("method").and_then(Value::as_str) == Some(method) {
                return message;
            }
            if message.get("method").is_none()
                && let Some(answered) = message["id"].as_u64()
            {
                self.ahead.insert(answered, message);
            }
        }
    }

    /// Closes its end and waits for the engine to close its own.
    pub(crate) async fn close(&mut self) {
        self.writer.shutdown().await.expect("invariant: in memory");
        while let Ok(Some(_)) = self.lines.next_line().await {}
    }
}

/// What the program arms on a Borrowed or Pool browser's page before it navigates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Armed {
    /// Nothing.
    Nothing,
    /// A Route on [`ALLOWED_IMAGE`] answered by the scripted Client with
    /// `route.fulfill` (#2064), and a `page.on` listener of the page's
    /// requests: two more parts of the Page that read its events.
    RouteAndListener,
    /// Attaches a synthetic service worker target on `PAGES[1]` so its own
    /// requests pass interception under `allow` or the worker is closed with
    /// zero `Fetch` messages under `block` (ADRs 0121 and 0140, #2375).
    ServiceWorker,
    /// Challenges each proxied document request with a 407 `Fetch.authRequired`
    /// and attaches an RFC 9209 `Proxy-Status` header to each document response
    /// (ADRs 0053, 0088, 0140, and 0142, #2376).
    Proxied,
    /// Equips each pool page with a [`RecordingGate`] that refuses
    /// [`GATE_REFUSED_PAGE`] at step 6, checks its in-memory lease, and
    /// observes document responses via a registered response observer
    /// (ADR 0140, #2381).
    GatedObserver,
    /// Exercises guarded human-like clicks, typing (`fill` and
    /// `press_sequentially`), scrolling (`scroll_into_view_if_needed`), and
    /// press-and-hold (`click` with `delay`) on a `stealth` Session with
    /// `stealth.human_input` on (ADR 0140, #4619).
    HumanInputOn,
    /// Exercises guarded clicks, typing (`fill` and `press_sequentially`),
    /// and delayed clicks on a `stealth` Session with `stealth.human_input`
    /// off, verifying zero `C3.commands.human_input` and
    /// `C3.commands.human_typing` work (ADR 0140, #4619, #1022).
    HumanInputOff,
    /// Simulates a document holding an author closed shadow root and performs
    /// repeated `locator.aria_snapshot` reads to verify navigation-generation
    /// closed-shadow caching (`C2.closed_root_commands <= 3`, spec #4662, #4698).
    ClosedShadow,
    /// Equips pages with a [`DocumentReader`] that supplies a charset on chunked
    /// 200 documents, exercising `sessions/charset_refetch.rs` (`C5.charset_refetches`,
    /// spec #4662, #4698).
    CharsetRefetch,
    /// Registers a `page.add_locator_handler` on the Borrowed page verifying
    /// inline handler checks through `Turn::check` keep C2/C3 counts at their
    /// Quality register figures (ADR 0140, #3283).
    LocatorHandler,
}

/// What the program hands the viewer once its Session's page opened: the
/// Session to watch, and where to say its first frame came.
type Watch = (Value, oneshot::Sender<()>);

/// A viewer: once `watch` names a Session, opens a Live view channel to
/// the Daemon, as a person's browser opens one from the Daemon's own origin,
/// on a screen of 1280 by 720, acknowledges each frame as it comes, says
/// when the first came, and leaves once `leave` says so. Answers the frames
/// it got; none when no Session was named.
async fn view(
    dialer: &InMemoryDialer,
    watch: oneshot::Receiver<Watch>,
    leave: oneshot::Receiver<()>,
) -> u64 {
    let Ok((session, first)) = watch.await else {
        return 0;
    };
    let (reader, writer) = dialer
        .connect()
        .await
        .expect("invariant: the Daemon listens")
        .split();
    let request = http::Request::builder()
        .uri(format!("ws://{ADDRESS}{CHANNEL_PATH}"))
        .header("Host", ADDRESS)
        .header("Origin", format!("http://{ADDRESS}"))
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", generate_key())
        .body(())
        .expect("invariant: a literal handshake");
    let (mut socket, _) = tokio_tungstenite::client_async(request, tokio::io::join(reader, writer))
        .await
        .expect("invariant: the Daemon opens a Live view channel from its own origin");
    let open = json!({
        "kind": "open",
        "token": TOKEN,
        "session": session,
        "screen": { "width": 1280, "height": 720, "device_pixel_ratio": 1.0 },
    });
    socket
        .send(Message::text(open.to_string()))
        .await
        .expect("invariant: the channel is open");
    let mut first = Some(first);
    let mut frames = 0;
    tokio::pin!(leave);
    loop {
        let message = tokio::select! {
            _ = &mut leave => break,
            message = socket.next() => message,
        };
        let Some(Ok(message)) = message else {
            panic!("the Live view channel closed while its viewer watched");
        };
        let Message::Text(text) = message else {
            continue;
        };
        let message: Value =
            serde_json::from_str(text.as_str()).expect("invariant: the engine writes JSON");
        match message["kind"].as_str() {
            Some("frame") => {
                frames += 1;
                if let Some(first) = first.take() {
                    let _ = first.send(());
                }
                let acknowledged = json!({ "kind": "acknowledge", "frame": message["frame"] });
                socket
                    .send(Message::text(acknowledged.to_string()))
                    .await
                    .expect("invariant: the channel is open");
            }
            Some("error") => panic!("the Live view refused its viewer: {message}"),
            _ => {}
        }
    }
    let _ = socket.close(None).await;
    while let Some(Ok(_)) = socket.next().await {}
    frames
}

/// The machine's Daemon the scenario's engine runs as, on `listener`, its
/// Live view channels on `live_view`, its `daemon.address` at [`ADDRESS`],
/// which stops once idle for [`IDLE`] after its Client left. Its Clients
/// are the machine's own, so a borrowed browser at loopback is theirs to
/// reach (ADR 0056), as it is not an Exposed Daemon's.
async fn daemon(
    engine: &Engine,
    (listener, live_view): (DaemonListener, DaemonListener),
    dependencies: Dependencies,
    holds: Holds,
) {
    let address: SocketAddr = ADDRESS.parse().expect("invariant: a literal address");
    let options = DaemonOptions {
        token: TOKEN.to_owned(),
        endpoint: DaemonEndpoint::Unix(SOCKET.into()),
        pid: 1,
        idle_timeout: IDLE,
        keep_alive: false,
        holds,
        succession: Arc::new(NoHandover),
        drain: Drain {
            asked: None,
            grace: IDLE,
        },
        install: None,
        ops: Ops::default(),
        websocket: None,
        accounts: None,
        live_view: Some(LiveViewAt::Address(live_view, address)),
        http_listener: None,
    };
    let end = engine.run_daemon(listener, dependencies, options).await;
    assert!(
        matches!(end, DaemonEnd::Idle),
        "the Daemon stopped idle, not {end:?}"
    );
}

/// Verifies that `reply` is a `challenge_unsolved` JSON-RPC error carrying
/// `BlockCause::Challenge` for [`CHALLENGE_PAGE`] (#1058).
fn assert_challenge_blocked(method: &str, reply: &Value) {
    let data = &reply["error"]["data"];
    assert_eq!(
        data["code"].as_str(),
        Some(CHALLENGE_UNSOLVED.name),
        "`{method}` on {CHALLENGE_PAGE} expected `challenge_unsolved`, got: {reply}"
    );
    assert_eq!(
        data["block_cause"].as_str(),
        Some(BlockCause::Challenge.as_str()),
        "`{method}` on {CHALLENGE_PAGE} expected `challenge` cause, got: {reply}"
    );
    assert_eq!(
        data["status"].as_u64(),
        Some(403),
        "`{method}` on {CHALLENGE_PAGE} expected status 403, got: {reply}"
    );
    assert_eq!(
        data["url"].as_str(),
        Some(CHALLENGE_PAGE),
        "`{method}` on {CHALLENGE_PAGE} expected url {CHALLENGE_PAGE}, got: {reply}"
    );
    assert!(
        data["steps"]
            .as_array()
            .is_some_and(|steps| !steps.is_empty()),
        "`{method}` on {CHALLENGE_PAGE} expected non-empty steps, got: {reply}"
    );
}

/// Whether `run_actions` runs discovery clicks on this cell: clean relayed
/// pool cells skip `click_to_enqueue` because `discovery::click_one` calls
/// `ensure_fetch()` (`Fetch.enable`), which would violate
/// `C5.fetch_messages_no_rule == 0` (#1475, #1895).
#[derive(Clone, Copy, PartialEq, Eq)]
enum ClickToEnqueue {
    Run,
    Skip,
}

/// Whether `browsers`, `armed`, and `settings` form a clean relayed pool cell
/// that must keep `Fetch.enable` off (`C5.fetch_messages_no_rule == 0`).
fn is_clean_pool(browsers: Browsers, armed: Armed, settings: &Map<String, Value>) -> bool {
    if !matches!(
        browsers,
        Browsers::Pool | Browsers::PoolReuseOff | Browsers::PoolSpareBlank | Browsers::PoolHops
    ) {
        return false;
    }
    if matches!(
        armed,
        Armed::RouteAndListener | Armed::GatedObserver | Armed::Proxied
    ) {
        return false;
    }
    let lists_off = settings.get("filter_lists").is_some_and(|lists| {
        ["ads", "trackers", "annoyances", "first_party_scripts"]
            .into_iter()
            .all(|key| lists.get(key) == Some(&json!(false)))
    });
    let block_resources_empty = settings
        .get("browser")
        .and_then(|browser| browser.get("block_resources"))
        .and_then(Value::as_array)
        .is_some_and(Vec::is_empty);
    lists_off && block_resources_empty
}

/// What a program does on a Session: on a Borrowed browser, opens a page and
/// navigates it to each of [`PAGES`], so a navigation sits in the middle; in
/// the browser pool, opens a page at each and releases it after. On each
/// non-challenge document, it does [`on_page`]'s work; on [`CHALLENGE_PAGE`],
/// it verifies `blocked` with `BlockCause::Challenge` (when Block
/// classification is on) and skips [`on_page`]. Answers once the browser heard
/// all of it, with the actions the engine answered, by kind, and the Sessions
/// it opened. On a Borrowed browser, `armed` is armed on the page once it
/// opens, and it hands its Session to `watch`, when given, once its page
/// opened, and goes on once the viewer got its first frame and that frame's
/// work ended.
async fn program(
    client: &mut Client,
    (browsers, armed, cdp_url, settings): (Browsers, Armed, &str, Map<String, Value>),
    (heard, work): (&Heard, &CountedWork),
    (during_reads, by_fields): (&mut BTreeMap<&'static str, u64>, &mut ByFields),
    watch: Option<oneshot::Sender<Watch>>,
) -> Programmed {
    let human_input_on = settings
        .get("browser")
        .and_then(|browser| browser.get("access_mode"))
        .and_then(Value::as_str)
        == Some("stealth")
        && settings
            .get("stealth")
            .and_then(|stealth| stealth.get("human_input"))
            .and_then(Value::as_bool)
            != Some(false);
    let click_to_enqueue = if is_clean_pool(browsers, armed, &settings) {
        ClickToEnqueue::Skip
    } else {
        ClickToEnqueue::Run
    };
    client.start_run(settings).await;
    let mut attempts = BTreeMap::new();
    let mut human_typing_chars = 0_u64;
    let mut encodings = Vec::new();
    let mut blocks_found = 0_u64;
    if matches!(
        browsers,
        Browsers::Pool | Browsers::PoolReuseOff | Browsers::PoolSpareBlank | Browsers::PoolHops
    ) {
        let reuse = browsers != Browsers::PoolReuseOff;
        let spare_page = if browsers == Browsers::PoolSpareBlank {
            "blank"
        } else {
            "live"
        };
        // Every page opens in the one Session `pooled` names.
        let mut released = 0_u64;
        let mut opens_after_first = None;
        for url in PAGES {
            let id = client
                .start(
                    OPEN_POOL_PAGE.name,
                    &json!({ "run_id": RUN, "url": url, "page_reuse": reuse }),
                )
                .await;
            let reply = client.answer(id).await;
            if url == CHALLENGE_PAGE {
                quiet(&heard.units, work).await;
                if let Some(opened) = reply.get("result") {
                    // With `browser.block_classification` off, the challenge
                    // page loads without raising `blocked`; release it without
                    // running `on_page` so `block_classification_off` keeps
                    // the same document workload as `pool`.
                    client
                        .call(
                            RELEASE_POOL_PAGE.name,
                            &json!({
                                "page_id": opened["page_id"],
                                "reuse": reuse,
                                "spare_page": spare_page,
                            }),
                        )
                        .await;
                    released += 1;
                    quiet(&heard.units, work).await;
                } else {
                    assert_challenge_blocked(OPEN_POOL_PAGE.name, &reply);
                    blocks_found += 1;
                }
                continue;
            }
            let opened = reply
                .get("result")
                .unwrap_or_else(|| panic!("`{}` failed: {reply}", OPEN_POOL_PAGE.name));
            if let (Some(page_id), Some(req_id)) =
                (opened["page_id"].as_str(), opened["loader_id"].as_str())
            {
                let loader_id = heard
                    .request_to_loader
                    .lock()
                    .expect("invariant: no holder panics")
                    .get(req_id)
                    .cloned()
                    .unwrap_or_else(|| req_id.to_owned());
                heard
                    .loader_pages
                    .lock()
                    .expect("invariant: no holder panics")
                    .insert(loader_id, PageId(page_id.to_owned()));
            }
            quiet(&heard.units, work).await;
            if opens_after_first.is_none() {
                opens_after_first = Some(work.read(Row::PolitenessOpens));
            }
            on_page(
                client,
                (
                    &opened["page_id"],
                    url,
                    armed,
                    human_input_on,
                    click_to_enqueue,
                ),
                (heard, work),
                (
                    during_reads,
                    by_fields,
                    &mut attempts,
                    &mut human_typing_chars,
                ),
            )
            .await;
            if armed == Armed::GatedObserver && url == PAGES[0] {
                client
                    .call(
                        "page.evaluate",
                        &json!({
                            "page_id": opened["page_id"],
                            "function": format!("() => {{ location.href = {GATE_REFUSED_PAGE:?}; }}"),
                            "world": "isolated",
                        }),
                    )
                    .await;
                quiet(&heard.units, work).await;
            }
            client
                .call(
                    RELEASE_POOL_PAGE.name,
                    &json!({
                        "page_id": opened["page_id"],
                        "reuse": reuse,
                        "spare_page": spare_page,
                    }),
                )
                .await;
            released += 1;
            quiet(&heard.units, work).await;
        }
        let proxy_permit_opens = opens_after_first.map_or(0, |before| {
            work.read(Row::PolitenessOpens).saturating_sub(before)
        });
        // On the pool-hops cell (`Browsers::PoolHops`), measure browser-fetch
        // HTTP hops after the Session's first hop (ADR 0143; #3266): 1 warm-up
        // hop opens and sets up the Session's kept hidden hop page, then
        // `PAGES[1..]` run on that kept page (0 pages opened, 4 CDP commands,
        // 2 pauses per hop).
        let mut hops = 0_u64;
        if browsers == Browsers::PoolHops {
            const HOP_ROWS: [Row; 3] = [Row::HopPagesOpened, Row::HopCommands, Row::HopPauses];
            client
                .call(
                    FETCH_POOL_HOP.name,
                    &json!({ "run_id": RUN, "url": PAGES[0], "page_reuse": true }),
                )
                .await;
            quiet(&heard.units, work).await;
            let before: [u64; 3] = HOP_ROWS.map(|row| work.read(row));
            for url in &PAGES[1..] {
                client
                    .call(
                        FETCH_POOL_HOP.name,
                        &json!({ "run_id": RUN, "url": url, "page_reuse": true }),
                    )
                    .await;
                hops += 1;
                quiet(&heard.units, work).await;
            }
            for (row, start) in HOP_ROWS.into_iter().zip(before) {
                during_reads.insert(row.name(), work.read(row) - start);
            }
        }
        return Programmed {
            attempts,
            human_typing_chars,
            sessions_opened: 1,
            pages_released: released,
            hops,
            frames: 0,
            encodings,
            blocks_found,
            routed_handled: 0,
            proxy_permit_opens,
            closed_root_reads: 0,
            closed_root_commands: 0,
        };
    }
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
    if armed == Armed::RouteAndListener {
        client.enable_route_fulfill();
        // Each is armed before the Client's next call on the page acts.
        client
            .start(
                "page.route",
                &json!({
                    "page_id": opened["page_id"],
                    "url": { "kind": "glob", "pattern": ALLOWED_IMAGE },
                }),
            )
            .await;
        client
            .start(
                "page.on",
                &json!({ "page_id": opened["page_id"], "event": "request" }),
            )
            .await;
    }
    if armed == Armed::LocatorHandler {
        client
            .start(
                "page.add_locator_handler",
                &json!({
                    "page_id": opened["page_id"],
                    "locator": { "page_id": opened["page_id"], "selector": "#overlay" },
                }),
            )
            .await;
    }
    if let Some(watch) = watch {
        quiet(&heard.units, work).await;
        let (first, came) = oneshot::channel();
        watch
            .send((session["session_id"].clone(), first))
            .expect("invariant: the viewer waits for its Session");
        came.await
            .expect("invariant: the viewer gets the Session's first frame");
        quiet(&heard.units, work).await;
    }
    let mut closed_root_reads = 0u64;
    let mut closed_root_commands = 0u64;
    for url in PAGES {
        let id = client
            .start(
                "page.goto",
                &json!({ "page_id": opened["page_id"], "url": url }),
            )
            .await;
        let reply = client.answer(id).await;
        if armed == Armed::RouteAndListener {
            client
                .wait_for_routed(heard.navigations.load(Ordering::Relaxed))
                .await;
        }
        if url == CHALLENGE_PAGE {
            quiet(&heard.units, work).await;
            if reply.get("result").is_none() {
                assert_challenge_blocked("page.goto", &reply);
                blocks_found += 1;
            }
            continue;
        }
        let navigated = reply
            .get("result")
            .unwrap_or_else(|| panic!("`page.goto` failed: {reply}"));
        if let (Some(page_id), Some(req_id)) = (
            opened["page_id"].as_str(),
            navigated["response"]["request_id"].as_str(),
        ) {
            let loader_id = heard
                .request_to_loader
                .lock()
                .expect("invariant: no holder panics")
                .get(req_id)
                .cloned()
                .unwrap_or_else(|| req_id.to_owned());
            heard
                .loader_pages
                .lock()
                .expect("invariant: no holder panics")
                .insert(loader_id, PageId(page_id.to_owned()));
        }
        encodings.push(
            navigated["response"]["encoding"]
                .as_str()
                .map(str::to_owned),
        );
        quiet(&heard.units, work).await;
        on_page(
            client,
            (
                &opened["page_id"],
                url,
                armed,
                human_input_on,
                click_to_enqueue,
            ),
            (heard, work),
            (
                during_reads,
                by_fields,
                &mut attempts,
                &mut human_typing_chars,
            ),
        )
        .await;
        if armed == Armed::ClosedShadow && url == PAGES[0] {
            const CLOSED_READS: u64 = 5;
            quiet(&heard.units, work).await;
            let commands_before = heard.units.commands.load(Ordering::Relaxed);
            for _ in 0..CLOSED_READS {
                let snap = client
                    .call(
                        "locator.aria_snapshot",
                        &json!({
                            "locator": {
                                "page_id": opened["page_id"],
                                "selector": "#closed-btn"
                            }
                        }),
                    )
                    .await;
                let text = snap["snapshot"].as_str().unwrap_or_default();
                assert!(
                    text.contains("Closed Action"),
                    "closed-shadow locator.aria_snapshot missed expected node: {snap}"
                );
            }
            quiet(&heard.units, work).await;
            closed_root_reads += CLOSED_READS;
            closed_root_commands += heard
                .units
                .commands
                .load(Ordering::Relaxed)
                .saturating_sub(commands_before);
        }
    }
    Programmed {
        attempts,
        human_typing_chars,
        sessions_opened: 1,
        pages_released: 0,
        hops: 0,
        frames: 0,
        encodings,
        blocks_found,
        routed_handled: client.routed_handled(),
        proxy_permit_opens: 0,
        closed_root_reads,
        closed_root_commands,
    }
}

/// What [`FIELD_READ_ROWS`] counted and the commands the browser read over
/// the `page.read` calls of each number of fields, over all documents.
type ByFields = BTreeMap<usize, (u64, u64)>;

/// What the program does on the page `page_id` once it shows `url`: runs one
/// warmup isolated `page.evaluate` to create the document's page-functions
/// world and install its walker handle, then reads its document [`READS`]
/// times via `locator.wait_for` and [`READS`] times via isolated
/// `page.evaluate` once the navigation's own work ended, adding what
/// [`READ_ROWS`] counted meanwhile to `during_reads`, then its formats once,
/// adding what [`SERIALIZATION_ROWS`] counted, then its fields once at each
/// of [`FIELD_COUNTS`], adding what [`FIELD_READ_ROWS`] counted to
async fn warmup_worlds(
    client: &mut Client,
    page_id: &Value,
    (heard, work): (&Heard, &CountedWork),
    during_reads: &mut BTreeMap<&'static str, u64>,
) {
    evaluate_isolated(client, page_id).await;
    let warmup_actions_before = ACTION_ROWS.map(|row| work.read(row));
    let warmup_checks_before = heard.checks.load(Ordering::Relaxed);
    client
        .call(
            "locator.wait_for",
            &json!({
                "locator": { "page_id": page_id, "selector": "body" },
                "state": "attached",
            }),
        )
        .await;
    quiet(&heard.units, work).await;
    for (row, before) in ACTION_ROWS.into_iter().zip(warmup_actions_before) {
        *during_reads.entry(row.name()).or_default() += work.read(row) - before;
    }
    heard.checks.store(warmup_checks_before, Ordering::Relaxed);
}

/// Reads `page_id`'s document, its formats and its fields, adding what each
/// counted to `during_reads` and, by the number of fields, to `by_fields`,
/// then, on each page but the Consent prompt's, clicks, fills, presses,
/// scroll-collects, and (except on clean relayed pool cells) clicks to enqueue
/// links, adding each to `attempts`: the prompt's page is C4's, and its
/// runner's work no action's.
async fn on_page(
    client: &mut Client,
    (page_id, url, armed, human_input_on, click_to_enqueue): (
        &Value,
        &str,
        Armed,
        bool,
        ClickToEnqueue,
    ),
    (heard, work): (&Heard, &CountedWork),
    (during_reads, by_fields, attempts, human_typing_chars): (
        &mut BTreeMap<&'static str, u64>,
        &mut ByFields,
        &mut BTreeMap<&'static str, u64>,
        &mut u64,
    ),
) {
    warmup_worlds(client, page_id, (heard, work), during_reads).await;
    let locator = json!({ "page_id": page_id, "selector": FIELD });
    let before = READ_ROWS.map(|row| work.read(row));
    let actions_before = ACTION_ROWS.map(|row| work.read(row));
    heard.reading.now.store(true, Ordering::Relaxed);
    for _ in 0..READS {
        client
            .call(
                "locator.wait_for",
                &json!({
                    "locator": { "page_id": page_id, "selector": "body" },
                    "state": "attached",
                }),
            )
            .await;
    }
    for _ in 0..READS {
        evaluate_isolated(client, page_id).await;
    }
    let aria = client
        .call("page.aria_snapshot", &json!({ "page_id": page_id }))
        .await;
    let aria_text = aria["snapshot"]
        .as_str()
        .expect("page.aria_snapshot answers with a snapshot string");
    assert!(
        !aria_text.is_empty() && !aria_text.contains("[ref="),
        "default-mode page.aria_snapshot must return plain text without refs: {aria_text:?}"
    );
    let table_cells = client
        .call(
            "locator.all_text_contents",
            &json!({ "locator": { "page_id": page_id, "selector": "#table-200 td" } }),
        )
        .await;
    let table_values = table_cells["values"]
        .as_array()
        .expect("locator.all_text_contents answers with a string array");
    assert_eq!(
        table_values.len(),
        TABLE_CELLS,
        "B2 200-cell table read must return all {TABLE_CELLS} cells"
    );
    quiet(&heard.units, work).await;
    heard.reading.now.store(false, Ordering::Relaxed);
    let read_rows = READ_ROWS.into_iter().zip(before);
    for (row, before) in read_rows.chain(ACTION_ROWS.into_iter().zip(actions_before)) {
        *during_reads.entry(row.name()).or_default() += work.read(row) - before;
    }
    let before = SERIALIZATION_ROWS.map(|row| work.read(row));
    let actions_before = ACTION_ROWS.map(|row| work.read(row));
    heard.reading.serializing.store(true, Ordering::Relaxed);
    client
        .call(
            "page.formats",
            &json!({ "page_id": page_id, "formats": { "links": true } }),
        )
        .await;
    quiet(&heard.units, work).await;
    heard.reading.serializing.store(false, Ordering::Relaxed);
    let serialization_rows = SERIALIZATION_ROWS.into_iter().zip(before);
    for (row, before) in serialization_rows.chain(ACTION_ROWS.into_iter().zip(actions_before)) {
        *during_reads.entry(row.name()).or_default() += work.read(row) - before;
    }
    for count in FIELD_COUNTS {
        let before = FIELD_READ_ROWS.map(|row| work.read(row));
        let actions_before = ACTION_ROWS.map(|row| work.read(row));
        let commands_before = heard.reading.field_read_commands.load(Ordering::Relaxed);
        heard.reading.fields.store(true, Ordering::Relaxed);
        client
            .call(
                "page.read",
                &json!({ "page_id": page_id, "fields": declared(count) }),
            )
            .await;
        quiet(&heard.units, work).await;
        heard.reading.fields.store(false, Ordering::Relaxed);
        let commands = heard.reading.field_read_commands.load(Ordering::Relaxed) - commands_before;
        let counted = by_fields.entry(count).or_default();
        for (row, before) in FIELD_READ_ROWS.into_iter().zip(before) {
            let read = work.read(row) - before;
            *during_reads.entry(row.name()).or_default() += read;
            counted.0 += read;
        }
        counted.1 += commands;
        for (row, before) in ACTION_ROWS.into_iter().zip(actions_before) {
            *during_reads.entry(row.name()).or_default() += work.read(row) - before;
        }
    }
    if url == CONSENT_PAGE {
        return;
    }
    run_actions(
        client,
        &locator,
        (armed, human_input_on, click_to_enqueue),
        attempts,
        human_typing_chars,
    )
    .await;
}

/// Runs each guarded action of [`ACTIONS`] on `locator`, recording each
/// attempt under its counted action kind and characters typed under human-like
/// typing.
async fn run_actions(
    client: &mut Client,
    locator: &Value,
    (armed, human_input_on, click_to_enqueue): (Armed, bool, ClickToEnqueue),
    attempts: &mut BTreeMap<&'static str, u64>,
    human_typing_chars: &mut u64,
) {
    const FILL_VALUE: &str = "typed";
    for (kind, operation) in ACTIONS {
        if kind == "click_to_enqueue" && click_to_enqueue == ClickToEnqueue::Skip {
            continue;
        }
        let params = match kind {
            "fill" => json!({ "locator": locator, "value": FILL_VALUE }),
            "press" => json!({ "locator": locator, "key": "Enter" }),
            "scroll_collect" => json!({
                "locator": locator,
                "function": "(row) => ({ key: row.id, value: row.id })",
                "max_rows": 2,
                "idle_steps": 1,
                "step_wait": 1,
            }),
            _ => json!({ "locator": locator }),
        };
        let attempt_kind = if human_input_on && kind == "fill" {
            "human_typing"
        } else if human_input_on && matches!(kind, "click" | "scroll_collect") {
            "human_input"
        } else {
            kind
        };
        // The fills go two at once, so the page's Gesture order takes the
        // second in turn after the first.
        let sent = if kind == "fill" { FILLS } else { 1 };
        let mut started = Vec::with_capacity(sent);
        for _ in 0..sent {
            started.push(client.start(operation, &params).await);
        }
        for id in started {
            let message = client.answer(id).await;
            assert!(
                message.get("result").is_some(),
                "`{operation}` failed: {message}"
            );
            if kind == "scroll_collect" {
                assert_eq!(
                    message["result"],
                    json!({ "rows": [1, 2], "ended": "max_rows", "declared": 2 }),
                    "`locator.scroll_collect` returned unexpected rows: {message}"
                );
            }
            if kind == "click_to_enqueue" {
                assert!(
                    message["result"]["urls"]
                        .as_array()
                        .is_some_and(|urls| urls.len() == 1)
                        && message["result"]["refused"]
                            .as_array()
                            .is_some_and(Vec::is_empty),
                    "`{operation}` returned unexpected discovery result: {message}"
                );
            }
            *attempts.entry(attempt_kind).or_insert(0) += 1;
            if attempt_kind == "human_typing" {
                *human_typing_chars +=
                    u64::try_from(FILL_VALUE.chars().count()).expect("invariant: literal len");
            }
        }
    }
    if armed == Armed::HumanInputOn {
        const SEQ_TEXT: &str = "ok";
        for (attempt_kind, typed_chars, operation, params) in [
            (
                "human_typing",
                u64::try_from(SEQ_TEXT.chars().count()).expect("invariant: literal len"),
                "locator.press_sequentially",
                json!({ "locator": locator, "text": SEQ_TEXT }),
            ),
            (
                "human_input",
                0,
                "locator.scroll_into_view_if_needed",
                json!({ "locator": locator }),
            ),
            (
                "human_input",
                0,
                "locator.click",
                json!({ "locator": locator, "delay": 250 }),
            ),
        ] {
            let id = client.start(operation, &params).await;
            let message = client.answer(id).await;
            assert!(
                message.get("result").is_some(),
                "`{operation}` failed: {message}"
            );
            *attempts.entry(attempt_kind).or_insert(0) += 1;
            *human_typing_chars += typed_chars;
        }
    } else if armed == Armed::HumanInputOff {
        for (attempt_kind, operation, params) in [
            (
                "press",
                "locator.press_sequentially",
                json!({ "locator": locator, "text": "a" }),
            ),
            (
                "click",
                "locator.click",
                json!({ "locator": locator, "delay": 250 }),
            ),
        ] {
            let id = client.start(operation, &params).await;
            let message = client.answer(id).await;
            assert!(
                message.get("result").is_some(),
                "`{operation}` failed: {message}"
            );
            *attempts.entry(attempt_kind).or_insert(0) += 1;
        }
    }
}

/// Runs one isolated-world `page.evaluate` on `page_id` (C2-4).
async fn evaluate_isolated(client: &mut Client, page_id: &Value) {
    client
        .call(
            "page.evaluate",
            &json!({
                "page_id": page_id,
                "function": "() => 'ok'",
                "world": "isolated",
            }),
        )
        .await;
}

/// `count` fields as `page.read` takes them: a heading, then for twenty
/// one of each kind past the value field, a list and rows of two fields,
/// and value fields for the rest, by CSS and by `XPath` in turn.
fn declared(count: usize) -> Value {
    let mut fields = Map::new();
    fields.insert(
        "title".to_owned(),
        json!({ "locator": { "kind": "css", "selector": "h1" } }),
    );
    if count > 1 {
        fields.insert(
            "links".to_owned(),
            json!({ "list": { "locator": { "kind": "css", "selector": "a" }, "attribute": "href" } }),
        );
        fields.insert(
            "products".to_owned(),
            json!({
                "rows": { "kind": "css", "selector": "li.product" },
                "fields": {
                    "name": { "locator": { "kind": "css", "selector": "h2" } },
                    "price": { "locator": { "kind": "xpath", "selector": ".//span" } },
                },
            }),
        );
    }
    for index in fields.len()..count {
        let locator = if index % 2 == 0 {
            json!({ "kind": "css", "selector": format!("#field-{index}") })
        } else {
            json!({ "kind": "xpath", "selector": format!("//*[@id='field-{index}']") })
        };
        fields.insert(format!("field_{index:02}"), json!({ "locator": locator }));
    }
    Value::Object(fields)
}

/// Waits until nothing is counted or sent any more, as the engine still sends
/// what no call waits for.
async fn quiet(units: &Units, work: &CountedWork) {
    let reading = || {
        let counts: Vec<u64> = Row::ALL.iter().map(|row| work.read(*row)).collect();
        (units.reading(), units.worker_reading(), counts)
    };
    let mut last = reading();
    loop {
        tokio::time::sleep(QUIET).await;
        let now = reading();
        if now == last {
            return;
        }
        last = now;
    }
}

/// The program's way to a page of the Run's browser pool, as Foxhound's
/// crawl opens one for a handler: `{ run_id, url }`, answered with the page's
/// `page_id`, which the program then drives as its own. Its Session is the
/// one the pool names `pooled` when the call gives one, else [`POOLED`].
const OPEN_POOL_PAGE: Operation = Operation {
    name: "test.open_pool_page",
    description: "Opens a page of the Run's browser pool through BrowserPages, navigated to a URL.",
    class: OperationClass::Effect,
    kind: OperationKind::RoundTrip,
    reach: Reach::AllSurfaces,
    params: schema_of::<Value>,
    result: schema_of::<Value>,
    events: &[],
    cancellable: true,
    input: None,
    bound: None,
    stability: Stability::Experimental,
    deprecated: None,
    arrived_in: PROTOCOL_VERSION,
};

/// Closes a page [`OPEN_POOL_PAGE`] opened: `{ page_id }`.
const CLOSE_POOL_PAGE: Operation = Operation {
    name: "test.close_pool_page",
    description: "Closes a page of the Run's browser pool through BrowserPages.",
    ..OPEN_POOL_PAGE
};

/// Releases a page [`OPEN_POOL_PAGE`] opened back to its Session as a Spare
/// page: `{ page_id, reuse, healthy, spare_page, idle_ms }`.
const RELEASE_POOL_PAGE: Operation = Operation {
    name: "test.release_pool_page",
    description: "Releases a page of the Run's browser pool through BrowserPages.",
    ..OPEN_POOL_PAGE
};

/// Sends a browser-fetch HTTP hop through `BrowserPages::fetch` on a pool
/// Session: `{ run_id, url, pooled, page_reuse, spare_page, idle_ms, abort, drop_unread }`.
const FETCH_POOL_HOP: Operation = Operation {
    name: "test.fetch_pool_hop",
    description: "Sends a browser-fetch HTTP hop on a pool Session through BrowserPages.",
    ..OPEN_POOL_PAGE
};

/// Retires a Session of the pool, `{ run_id, pooled }`, as the crawl's
/// Session pool retires one, and answers the runtime's alive tasks once the
/// retirement returned, before anything else runs: `{ alive }`.
const RETIRE_POOL_SESSION: Operation = Operation {
    name: "test.retire_pool_session",
    description: "Retires a Session of the Run's browser pool and answers the alive tasks after.",
    ..OPEN_POOL_PAGE
};

/// The runtime's alive tasks: `{ alive }`.
const ALIVE_TASKS: Operation = Operation {
    name: "test.alive_tasks",
    description: "Answers the runtime's alive tasks.",
    ..OPEN_POOL_PAGE
};

/// Runs discovery clicks (`BrowserPages::discover_links_by_clicking`) on a
/// page's locator: `{ locator }`, answered with `{ base_url, urls, aborted, refused }`.
const DISCOVER_LINKS_BY_CLICKING: Operation = Operation {
    name: "test.discover_links_by_clicking",
    description: "Runs discovery clicks on a page through BrowserPages.",
    ..OPEN_POOL_PAGE
};

/// The name of the pool's Session a program opens its pages in.
const POOLED: &str = "pooled";

/// The pool's Session `name`, a fresh one, as the crawl's Session pool
/// names it.
fn pooled(name: &str) -> PooledSession {
    PooledSession {
        id: SessionId(name.to_owned()),
        source: Some(None),
        source_origin: None,
        address_ordinal: None,
        proxy_kind: None,
        place: HeldPlace::default(),
        local_cdp: None,
    }
}

/// Document reader used by B2's `charset_refetch` cell to supply a charset on
/// chunked 200 documents and trigger `sessions/charset_refetch.rs` (#4698).
#[derive(Debug)]
struct CharsetDocReader;

impl DocumentReader for CharsetDocReader {
    fn read(&self, document: &ReadDocument<'_>, body: Option<&[u8]>) -> DocumentReading {
        let is_chunked = document.status == 200
            && document.headers.iter().any(|(name, value)| {
                name.eq_ignore_ascii_case("transfer-encoding")
                    && value.to_ascii_lowercase().contains("chunked")
            });
        if is_chunked {
            if body.is_none() {
                return DocumentReading::Body;
            }
            let charset = if document.url == SHIFT_JIS_PAGE {
                "shift_jis"
            } else {
                "utf-8"
            };
            DocumentReading::Charset(charset.to_owned())
        } else {
            DocumentReading::AsItCame
        }
    }
}

/// The pages a program opens — with an empty value and no observer by default
/// (as Collie's), backed by a [`RecordingGate`] on B2's `gated_observer`
/// cell (#2381), or equipped with [`CharsetDocReader`] on B2's
/// `charset_refetch` cell (#4698) — and the handle through which the engine
/// opens pool pages once composed.
#[derive(Clone, Default)]
struct PoolPages {
    pages: Arc<OnceLock<Arc<dyn BrowserPages>>>,
    gate: Option<RecordingGate>,
    charset_reader: bool,
}

impl PoolPages {
    fn configured(gate: Option<RecordingGate>, charset_reader: bool) -> Self {
        Self {
            pages: Arc::new(OnceLock::new()),
            gate,
            charset_reader,
        }
    }

    fn pages(&self) -> Arc<dyn BrowserPages> {
        Arc::clone(self.pages.get().expect("invariant: the engine is composed"))
    }
}

impl HandlerPages for PoolPages {
    fn value(
        &self,
        run: &RunId,
        session: &SessionId,
        opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> PageValue {
        match &self.gate {
            Some(gate) => gate.value(run, session, opening),
            None => PageValue::empty(),
        }
    }

    fn observer(
        &self,
        run: &RunId,
        session: &SessionId,
        opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> Option<Observer> {
        self.gate
            .as_ref()
            .and_then(|gate| gate.observer(run, session, opening))
    }

    fn reader(
        &self,
        _run: &RunId,
        _session: &SessionId,
        _opening: goodfetch_page::page_value::PageOpening<'_>,
    ) -> Option<Reader> {
        self.charset_reader.then(|| Reader::new(CharsetDocReader))
    }

    fn opened(&self, pages: Arc<dyn BrowserPages>) {
        let _ = self.pages.set(pages);
    }
}

/// The program's operations on the browser pool's pages.
fn pool_pages(pages: &PoolPages) -> Contribution {
    let (opening, closing, releasing, fetching, retiring, discovering) = (
        pages.clone(),
        pages.clone(),
        pages.clone(),
        pages.clone(),
        pages.clone(),
        pages.clone(),
    );
    Contribution::new("test")
        .with_handler(Handler::new(
            &OPEN_POOL_PAGE,
            move |params: Value, context: CallContext| {
                let pages = opening.pages();
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap_or_default())
                        .expect("invariant: the program names its Run");
                    let url = params["url"].as_str().unwrap_or_default();
                    let own = OwnFetch {
                        url,
                        method: "GET",
                        headers: None,
                        body: None,
                        bypass_cache: false,
                        filter_lists_off: false,
                        page_reuse: params["page_reuse"].as_bool().unwrap_or(true),
                        attempt: None,
                    };
                    let pooled = pooled(params["pooled"].as_str().unwrap_or(POOLED));
                    let (page_id, navigated) = pages.open(&run_id, &pooled, own, &context).await?;
                    let loader_id = navigated.response.as_ref().map(|r| r.request_id.clone());
                    Ok::<_, CallError>(json!({ "page_id": page_id, "loader_id": loader_id }))
                }
            },
        ))
        .with_handler(Handler::new(
            &CLOSE_POOL_PAGE,
            move |params: Value, _context: CallContext| {
                let pages = closing.pages();
                async move {
                    let page_id = PageId(params["page_id"].as_str().unwrap_or_default().to_owned());
                    pages.close(&page_id).await;
                    Ok::<_, CallError>(json!({}))
                }
            },
        ))
        .with_handler(Handler::new(
            &RELEASE_POOL_PAGE,
            move |params: Value, _context: CallContext| {
                let pages = releasing.pages();
                async move {
                    let page_id = PageId(params["page_id"].as_str().unwrap_or_default().to_owned());
                    let reuse = params["reuse"].as_bool().unwrap_or(true);
                    let healthy = params["healthy"].as_bool().unwrap_or(true);
                    let spare_page = match params["spare_page"].as_str() {
                        Some("blank") => SparePageMode::Blank,
                        _ => SparePageMode::Live,
                    };
                    let idle_timeout = match params.get("idle_ms") {
                        Some(Value::Null) => None,
                        Some(value) => value.as_u64().map(Duration::from_millis),
                        None => Some(Duration::from_secs(30)),
                    };
                    pages
                        .release(
                            &page_id,
                            ReleaseOptions {
                                reuse,
                                healthy,
                                spare_page,
                                idle_timeout,
                            },
                        )
                        .await;
                    Ok::<_, CallError>(json!({}))
                }
            },
        ))
        .with_handler(Handler::new(
            &FETCH_POOL_HOP,
            move |params: Value, context: CallContext| {
                let pages = fetching.pages();
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap_or_default())
                        .expect("invariant: the program names its Run");
                    let url = params["url"].as_str().unwrap_or_default().to_owned();
                    let pooled = pooled(params["pooled"].as_str().unwrap_or(POOLED));
                    let reuse = params["page_reuse"].as_bool().unwrap_or(true);
                    let spare_page = match params["spare_page"].as_str() {
                        Some("blank") => SparePageMode::Blank,
                        _ => SparePageMode::Live,
                    };
                    let idle_timeout = match params.get("idle_ms") {
                        Some(Value::Null) => None,
                        Some(value) => value.as_u64().map(Duration::from_millis),
                        None => Some(Duration::from_secs(30)),
                    };
                    let abort = params["abort"].as_bool().unwrap_or(false);
                    let drop_unread = params["drop_unread"].as_bool().unwrap_or(false);
                    let request = EngineFetch {
                        url,
                        method: "GET".to_owned(),
                        headers: Vec::new(),
                        body: None,
                        reuse: ReleaseOptions {
                            reuse,
                            healthy: true,
                            spare_page,
                            idle_timeout,
                        },
                        attempt: None,
                    };
                    let fetched = pages
                        .fetch(&run_id, &pooled, PageValue::empty(), &request, &context)
                        .await?;
                    let body_len = match fetched.body {
                        FetchedBody::Whole(bytes) => bytes.len(),
                        FetchedBody::Cut { received, .. } => {
                            usize::try_from(received).unwrap_or(usize::MAX)
                        }
                        FetchedBody::Pending(pending) => {
                            if abort {
                                pending.abort().await;
                                0
                            } else if drop_unread {
                                drop(pending);
                                0
                            } else {
                                match pending.read().await? {
                                    FinishedBody::Whole(bytes) => bytes.len(),
                                    FinishedBody::Cut { received, .. } => {
                                        usize::try_from(received).unwrap_or(usize::MAX)
                                    }
                                }
                            }
                        }
                    };
                    Ok::<_, CallError>(json!({
                        "status": fetched.status,
                        "body_len": body_len,
                    }))
                }
            },
        ))
        .with_handler(Handler::new(
            &RETIRE_POOL_SESSION,
            move |params: Value, context: CallContext| {
                let pages = retiring.pages();
                async move {
                    let run_id = RunId::parse(params["run_id"].as_str().unwrap_or_default())
                        .expect("invariant: the program names its Run");
                    let pooled = SessionId(params["pooled"].as_str().unwrap_or(POOLED).to_owned());
                    pages.retire(&run_id, &pooled, &context).await?;
                    Ok::<_, CallError>(json!({ "alive": alive_tasks() }))
                }
            },
        ))
        .with_handler(Handler::new(
            &ALIVE_TASKS,
            move |_params: Value, _context: CallContext| async move {
                Ok::<_, CallError>(json!({ "alive": alive_tasks() }))
            },
        ))
        .with_handler(Handler::new(
            &DISCOVER_LINKS_BY_CLICKING,
            move |params: Value, context: CallContext| {
                let pages = discovering.pages();
                async move {
                    let locator: Locator = serde_json::from_value(params["locator"].clone())
                        .map_err(|error| {
                            CallError::protocol(
                                goodfetch_protocol::jsonrpc::ProtocolFailure::InvalidParams,
                                format!("invalid discovery locator: {error}"),
                            )
                        })?;
                    let discovered = pages.discover_links_by_clicking(&locator, &context).await?;
                    Ok::<_, CallError>(json!({
                        "base_url": discovered.base_url,
                        "urls": discovered.urls,
                        "aborted": discovered.aborted,
                        "refused": discovered.refused,
                    }))
                }
            },
        ))
}

/// The tasks alive on the runtime the engine runs on.
fn alive_tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

/// The Collie engine the scenario drives, counting on `metrics`, its pages
/// judged by [`ReadsMarkers`], its Runs' browsers started by `launcher`, and
/// the program's operations on the pool's pages beside its own.
#[cfg(test)]
pub(crate) fn engine(metrics: Metrics, launcher: Launcher) -> Engine {
    engine_with_pins(metrics, launcher, Vec::new())
}

/// Like [`engine`], pinning `pins` in the Browser cache so a scripted pool
/// launch exercises [`BrowserCache::prepare`] against a held build (#2180).
#[cfg(test)]
pub(crate) fn engine_with_pins(
    metrics: Metrics,
    launcher: Launcher,
    pins: Vec<PinnedArtifact>,
) -> Engine {
    engine_with_pins_and_gate(metrics, launcher, pins, None, false)
}

/// Like [`engine_with_pins`], optionally equipping pool pages with `gate`
/// (navigation gate, lease check, and response observer; #2381) or
/// [`CharsetDocReader`] (#4698).
fn engine_with_pins_and_gate(
    metrics: Metrics,
    launcher: Launcher,
    pins: Vec<PinnedArtifact>,
    gate: Option<RecordingGate>,
    charset_reader: bool,
) -> Engine {
    let identity = Identity {
        product: Product::Collie,
        product_version: ProductVersion::parse("0.0.0").expect("invariant: a literal version"),
        channel: Channel::CratesIo,
    };
    let pages = PoolPages::configured(gate, charset_reader);
    let composition = Composition::default()
        .with(goodfetch_engine::contribution())
        .with(goodfetch_page::contribution_with(
            (pins, launcher),
            pages.clone(),
            Arc::new(ReadsMarkers),
        ))
        .with(pool_pages(&pages));
    Engine::new(identity, &composition)
        .expect("invariant: one handler each")
        .with_metrics(metrics)
}

/// Installs a tiny fixture browser build into `home`'s Browser cache with its
/// matching digest record so B2's pool cells launch through
/// [`BrowserCache::prepare`] with zero content digests (`C7.cache_digests`,
/// #2180).
pub(crate) fn seed_browser_cache(home: &Path) -> PinnedArtifact {
    let cache = BrowserCache::new(
        &CacheLocation::new(home, None),
        TaskOwner::root(BlockingPolicy::Inline).blocking_threads(),
    );
    let (digest, held) = cache
        .keep(
            ArtifactKind::Browser,
            "b2-scripted",
            &[("chrome".to_owned(), b"#!/bin/sh\n".to_vec())],
            jiff::Timestamp::UNIX_EPOCH,
        )
        .expect("invariant: the fixture build installs into the temp cache");
    drop(held);
    PinnedArtifact {
        id: ArtifactId {
            kind: ArtifactKind::Browser,
            name: "b2-scripted".to_owned(),
            build: digest.hex(),
        },
        platform: None,
        url: "https://builds.goodfetch.test/b2-scripted.zip".to_owned(),
        archive_digest: None,
        digest,
        application_settings: BTreeMap::new(),
    }
}

/// An in-memory listener at `path` the engine serves at as a Daemon, and
/// the dialer that connects to it.
fn in_memory_daemon(path: &str) -> (DaemonListener, InMemoryDialer) {
    let (network, dialer) = transport::in_memory();
    let (listener, _) = Network::InMemory(network)
        .listen(Path::new(path))
        .expect("invariant: an in-memory listener");
    (listener, dialer)
}

/// A loopback listener for the browser's `DevTools`, and the URL a Run
/// connects to it by.
pub(crate) async fn devtools_listener() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("invariant: loopback binds");
    let address = listener.local_addr().expect("invariant: it is bound");
    (
        listener,
        format!("ws://{address}/devtools/browser/certified-fake"),
    )
}

/// Keeps Timeline recording active (action/navigation frames, DOM snapshots,
/// console, network, and segments) while turning off the wall-clock periodic
/// frame ticker unless explicitly requested so `Clock::system()` timing cannot
/// inject extra `Page.captureScreenshot` commands into B2's C2 read windows or
/// planted-vs-unplanted command totals.
fn disable_periodic_trace_frames(settings: &mut Map<String, Value>) {
    let trace = settings
        .entry("trace".to_owned())
        .or_insert_with(|| json!({}));
    if let Some(map) = trace.as_object_mut() {
        map.entry("frame_interval".to_owned())
            .or_insert_with(|| json!(0));
    }
}

/// Runs the scenario on `browsers`, with `armed` on a Borrowed browser's
/// page, watched by `viewer`, in the home `home`, with `settings` on its
/// Run, doing `plant` once per command the browser reads, and answers what
/// it counted.
///
/// `metrics` is the engine's, whose [`CountedWork`] counts it all.
pub(crate) fn counted(
    (browsers, armed, viewer): (Browsers, Armed, Viewer),
    home: &Path,
    metrics: Metrics,
    mut settings: Map<String, Value>,
    plant: Option<Plant>,
) -> Counted {
    settings.insert(
        "egress".to_owned(),
        json!({ "private_ranges": [PAGES_RANGE] }),
    );
    settings.insert(
        "network".to_owned(),
        json!({ "resolve": { STAND_IN_HOST: ["192.0.2.1"] } }),
    );
    disable_periodic_trace_frames(&mut settings);
    let work = metrics.counted_work().clone();
    let pins = if matches!(
        browsers,
        Browsers::Pool | Browsers::PoolReuseOff | Browsers::PoolSpareBlank | Browsers::PoolHops
    ) {
        vec![seed_browser_cache(home)]
    } else {
        Vec::new()
    };
    let heard = Heard::default();
    let (mut during_reads, mut by_fields) = (BTreeMap::new(), ByFields::new());
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    let gate = recording_gate(armed);
    let programmed = runtime.block_on(async {
        let (listener, cdp_url) = devtools_listener().await;
        // The pool reads its loopback CDP endpoint's memory from this process's.
        let launcher = Launcher::cdp_endpoint(&cdp_url, Some(std::process::id()));
        let engine = engine_with_pins_and_gate(
            metrics,
            launcher,
            pins,
            gate.clone(),
            armed == Armed::CharsetRefetch,
        );
        let (daemon_listener, dialer) = in_memory_daemon(SOCKET);
        let (live_view_listener, live_view_dialer) = in_memory_daemon("b2-daemon-address");
        let served: std::pin::Pin<Box<dyn Future<Output = ()>>> = match browsers {
            Browsers::Borrowed => Box::pin(browser_end(listener, heard.clone(), plant, armed)),
            Browsers::Pool
            | Browsers::PoolReuseOff
            | Browsers::PoolSpareBlank
            | Browsers::PoolHops => {
                Box::pin(pool_ends(listener, heard.clone(), plant, None, armed))
            }
        };
        let (watch, watched) = oneshot::channel();
        let watch = (viewer == Viewer::On).then_some(watch);
        let (leave, left) = oneshot::channel();
        let holds = Holds::new();
        // Hold off the 200 ms idle timer until the benchmark client finishes and
        // closes, so ptrace contention (e.g. `strace -f`) cannot let the Daemon
        // exit idle before `hello` registers client presence.
        let client_hold = holds.hold();
        let client = async {
            let mut client = Client::connected(&dialer).await;
            let driven = async {
                let programmed = program(
                    &mut client,
                    (browsers, armed, &cdp_url, settings),
                    (&heard, &work),
                    (&mut during_reads, &mut by_fields),
                    watch,
                )
                .await;
                quiet(&heard.units, &work).await;
                let _ = leave.send(());
                programmed
            };
            let watching = view(&live_view_dialer, watched, left);
            let (mut programmed, frames) = tokio::join!(driven, watching);
            programmed.frames = frames;
            // The screencast stops once its viewer left.
            quiet(&heard.units, &work).await;
            client.close().await;
            drop(client_hold);
            programmed
        };
        let dependencies = dependencies(home);
        let ran = async {
            tokio::join!(
                daemon(
                    &engine,
                    (daemon_listener, live_view_listener),
                    dependencies,
                    holds,
                ),
                client
            )
        };
        tokio::pin!(ran);
        // The pool's browsers are played until the engine is done with them.
        let ((), programmed) = tokio::select! {
            ran = &mut ran => ran,
            () = served => ran.await,
        };
        programmed
    });
    let (observed_responses, lease_checks) = gate.as_ref().map_or((0, 0), verify_gate_records);
    build_counted(
        &heard,
        work,
        programmed,
        (observed_responses, lease_checks),
        (during_reads, by_fields),
    )
}

/// Builds the [`RecordingGate`] configured for B2's `gated_observer` cell (#2381).
fn recording_gate(armed: Armed) -> Option<RecordingGate> {
    (armed == Armed::GatedObserver).then(|| {
        let gate = RecordingGate::new();
        gate.refuse(GATE_REFUSED_PAGE, SitePreference::RobotsTxt);
        gate.observe(Kept {
            urls: PAGES[..4]
                .iter()
                .map(|url| UrlPattern::glob(url).expect("invariant: literal URL glob"))
                .collect(),
            byte_cap: 1024,
        });
        gate
    })
}

/// Verifies the [`RecordingGate`]'s recorded admissions, permit releases,
/// lease checks, and observed response bodies on B2's `gated_observer` cell
/// (#2381), returning `(observed_responses, lease_checks)`.
fn verify_gate_records(gate: &RecordingGate) -> (u64, u64) {
    let admitted = gate.admitted();
    assert!(
        admitted
            .iter()
            .any(|navigation| navigation.url == GATE_REFUSED_PAGE),
        "navigation gate was never asked to admit {GATE_REFUSED_PAGE}: {admitted:?}"
    );
    for url in PAGES {
        assert!(
            admitted.iter().any(|navigation| navigation.url == url),
            "navigation gate was never asked to admit {url}: {admitted:?}"
        );
    }
    let released = gate.released();
    assert!(
        !released.iter().any(|url| url == GATE_REFUSED_PAGE),
        "refused navigation {GATE_REFUSED_PAGE} must not obtain or release a permit: {released:?}"
    );
    let lease_checks = gate.lease_checks();
    assert!(
        lease_checks > 0,
        "gated page never ran its in-memory lease check"
    );
    let observed = gate.observed();
    assert_eq!(
        observed.len(),
        4,
        "expected 4 observed document responses across PAGES[..4], got: {observed:?}"
    );
    for response in &observed {
        assert_eq!(
            response.body.as_deref(),
            Some(SERIALIZED.as_bytes()),
            "observed response {} missed expected body",
            response.url
        );
        assert_eq!(
            response.body_length,
            SERIALIZED.len(),
            "observed response {} reported wrong body length",
            response.url
        );
    }
    let observed_responses =
        u64::try_from(observed.len()).expect("invariant: a few observed responses");
    (observed_responses, lease_checks)
}

struct Programmed {
    attempts: BTreeMap<&'static str, u64>,
    human_typing_chars: u64,
    sessions_opened: u64,
    pages_released: u64,
    hops: u64,
    frames: u64,
    encodings: Vec<Option<String>>,
    blocks_found: u64,
    routed_handled: u64,
    proxy_permit_opens: u64,
    closed_root_reads: u64,
    closed_root_commands: u64,
}

fn build_counted(
    heard: &Heard,
    work: CountedWork,
    programmed: Programmed,
    (observed_responses, lease_checks): (u64, u64),
    (during_reads, by_fields): (BTreeMap<&'static str, u64>, ByFields),
) -> Counted {
    let Programmed {
        attempts,
        human_typing_chars,
        sessions_opened,
        pages_released,
        hops,
        frames,
        encodings,
        blocks_found,
        routed_handled,
        proxy_permit_opens,
        closed_root_reads,
        closed_root_commands,
    } = programmed;
    let reading = &heard.reading;
    let [commands, requests, paused, refused] = heard.units.reading();
    Counted {
        commands,
        events: heard.units.events.load(Ordering::Relaxed),
        navigations: heard.navigations.load(Ordering::Relaxed),
        checks: heard.checks.load(Ordering::Relaxed),
        attempts,
        human_typing_chars,
        reads: reading.calls.load(Ordering::Relaxed),
        table_reads: reading.table_reads.load(Ordering::Relaxed),
        documents: reading.documents(),
        read_commands: reading.commands.load(Ordering::Relaxed),
        isolated_evaluates: reading.isolated_evaluates.load(Ordering::Relaxed),
        isolated_world_creations: reading.isolated_world_creations.load(Ordering::Relaxed),
        walker_installs: reading.walker_installs.load(Ordering::Relaxed),
        walker_source_sends: reading.walker_source_sends.load(Ordering::Relaxed),
        guard_installs: reading.guard_installs.load(Ordering::Relaxed),
        guard_source_sends: reading.guard_source_sends.load(Ordering::Relaxed),
        locator_handler_checks: reading.locator_handler_checks.load(Ordering::Relaxed),
        serializations: reading.serializations.load(Ordering::Relaxed),
        serialization_commands: reading.serialization_commands.load(Ordering::Relaxed),
        field_reads: reading.field_reads.load(Ordering::Relaxed),
        field_read_commands: by_fields.iter().map(|(c, (_, n))| (*c, *n)).collect(),
        field_rows: by_fields.into_iter().map(|(c, (r, _))| (c, r)).collect(),
        pages_opened: heard.pages.load(Ordering::Relaxed),
        pages_released,
        hops,
        #[cfg(test)]
        hidden_pages: heard.hidden_pages.load(Ordering::Relaxed),
        sessions_opened,
        launches: heard.launches.load(Ordering::Relaxed),
        requests,
        paused,
        refused,
        continued: heard.units.continued.load(Ordering::Relaxed),
        fulfilled: heard.units.fulfilled.load(Ordering::Relaxed),
        cache_fulfilled: heard.units.cache_fulfilled.load(Ordering::Relaxed),
        route_fulfilled: heard.units.route_fulfilled.load(Ordering::Relaxed),
        routed_handled,
        signed: heard.units.signed.load(Ordering::Relaxed),
        worker_attached: heard.units.worker_attached.load(Ordering::Relaxed),
        worker_closed: heard.units.worker_closed.load(Ordering::Relaxed),
        worker_requests: heard.units.worker_requests.load(Ordering::Relaxed),
        worker_fetch_messages: heard.units.worker_fetch_messages.load(Ordering::Relaxed),
        proxy_auth_challenges: heard.units.proxy_auth_challenges.load(Ordering::Relaxed),
        proxy_auth_answered: heard.units.proxy_auth_answered.load(Ordering::Relaxed),
        proxy_permit_opens,
        browser_body_reads: heard.units.body_reads.load(Ordering::Relaxed),
        fetch_body_reads: heard.units.fetch_body_reads.load(Ordering::Relaxed),
        closed_root_reads,
        closed_root_commands,
        closed_root_syncs: heard.units.closed_root_syncs.load(Ordering::Relaxed),
        observed_responses,
        gate_refused: heard.units.gate_refused.load(Ordering::Relaxed),
        lease_checks,
        frames,
        work,
        encodings,
        blocks_found,
        consent_witnessed_loaders: {
            let loaders = heard
                .consent_witnessed_loaders
                .lock()
                .expect("invariant: no holder panics");
            let pages_by_loader = heard
                .loader_pages
                .lock()
                .expect("invariant: no holder panics");
            loaders
                .iter()
                .map(|loader| {
                    let page_id = pages_by_loader
                        .get(loader)
                        .cloned()
                        .unwrap_or_else(|| PageId(String::new()));
                    goodfetch_page::navigation_provenance::NavigationKey::new(
                        page_id,
                        loader.clone(),
                    )
                })
                .collect()
        },
        during_reads,
    }
}

/// The tasks alive on the engine's runtime around a browser's recycle, in
/// the browser pool, whose browsers each open one page: once a page of the
/// pool's Session opened (which launches the first browser) and the browser
/// went quiet, and once that page closed, a second page of the Session
/// opened (which recycles the first browser and launches the second) and
/// both browsers went quiet. A recycled browser stops and waits for every
/// task it started, so the two are equal.
#[cfg(test)]
pub(crate) fn alive_around_a_recycle(home: &Path, metrics: Metrics) -> (u64, u64) {
    let settings = Map::from_iter([
        (
            "egress".to_owned(),
            json!({ "private_ranges": [PAGES_RANGE] }),
        ),
        (
            "governor".to_owned(),
            json!({ "browser": { "recycle_pages": 1 } }),
        ),
    ]);
    let work = metrics.counted_work().clone();
    let heard = Heard::default();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    runtime.block_on(async {
        let (listener, cdp_url) = devtools_listener().await;
        let launcher = Launcher::cdp_endpoint(&cdp_url, Some(std::process::id()));
        let engine = engine(metrics, launcher);
        let (network, dialer) = transport::in_memory();
        let served = pool_ends(listener, heard.clone(), None, None, Armed::Nothing);
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let open = |url: &str| json!({ "run_id": RUN, "url": url });
            let alive = |answer: Value| {
                answer["alive"]
                    .as_u64()
                    .expect("invariant: the program's operations answer a count")
            };
            let first = client.call(OPEN_POOL_PAGE.name, &open(PAGES[0])).await;
            quiet(&heard.units, &work).await;
            let before = alive(client.call(ALIVE_TASKS.name, &json!({})).await);
            client
                .call(
                    CLOSE_POOL_PAGE.name,
                    &json!({ "page_id": first["page_id"] }),
                )
                .await;
            client.call(OPEN_POOL_PAGE.name, &open(PAGES[1])).await;
            quiet(&heard.units, &work).await;
            let after = alive(client.call(ALIVE_TASKS.name, &json!({})).await);
            client.close().await;
            (before, after)
        };
        let dependencies = dependencies(home);
        let ran = async {
            tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                client,
            )
        };
        tokio::pin!(ran);
        let (engine_ended, alive) = tokio::select! {
            ran = &mut ran => ran,
            () = served => ran.await,
        };
        engine_ended.expect("invariant: the engine got its Connection");
        alive
    })
}

/// Runs a browser pool against a governor reading `proc`, a stand-in `/proc`
/// directory, for a scripted browser process `browser_pid` (not in the real
/// `/proc`), with `memory_cap`: opens page 1, waits for a sample below the
/// cap, opens page 2 (staying in browser 1), calls `grow_memory` to raise
/// the browser's footprint in the stand-in `/proc` above `memory_cap`, waits
/// for the governor sample to read at least `min_grown_bytes`, then opens
/// page 3 (moving to browser 2). Returns `(browsers_before_growth,
/// browsers_after_growth, pool_walks)`.
#[cfg(test)]
pub(crate) fn recycle_on_governor_sample(
    home: &Path,
    proc: std::path::PathBuf,
    browser_pid: u32,
    memory_cap: u64,
    min_grown_bytes: u64,
    grow_memory: impl FnOnce(),
) -> (usize, usize, u64) {
    let metrics = Metrics::none();
    let work = metrics.counted_work().clone();
    let settings = Map::from_iter([
        (
            "egress".to_owned(),
            json!({ "private_ranges": [PAGES_RANGE] }),
        ),
        (
            "governor".to_owned(),
            json!({ "browser": { "memory_cap": memory_cap } }),
        ),
    ]);
    let heard = Heard::default();
    let launched_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    runtime.block_on(async {
        let (listener, cdp_url) = devtools_listener().await;
        let launcher = Launcher::cdp_endpoint(&cdp_url, Some(browser_pid));
        let engine = engine(metrics, launcher)
            .with_governor(goodfetch_engine::governor::System::linux_files(proc));
        let (network, dialer) = transport::in_memory();
        let served = pool_ends(
            listener,
            heard.clone(),
            None,
            Some(Arc::clone(&launched_count)),
            Armed::Nothing,
        );
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let open = |url: &str| json!({ "run_id": RUN, "url": url });
            client.call(OPEN_POOL_PAGE.name, &open(PAGES[0])).await;
            // Wait for a governor sample measuring the browser below the cap.
            client.wait_for_browser_sample(1).await;
            client.call(OPEN_POOL_PAGE.name, &open(PAGES[1])).await;
            let before_growth = launched_count.load(Ordering::SeqCst);

            // Raise the stand-in /proc footprint past memory_cap and wait for
            // the governor sample to observe it.
            grow_memory();
            client.wait_for_browser_sample(min_grown_bytes).await;
            client.call(OPEN_POOL_PAGE.name, &open(PAGES[2])).await;
            let after_growth = launched_count.load(Ordering::SeqCst);
            let walks = work.read(Row::PoolWalks);
            client.close().await;
            (before_growth, after_growth, walks)
        };
        let dependencies = dependencies(home);
        let ran = async {
            tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                client,
            )
        };
        tokio::pin!(ran);
        let (engine_ended, result) = tokio::select! {
            ran = &mut ran => ran,
            () = served => ran.await,
        };
        engine_ended.expect("invariant: the engine got its Connection");
        result
    })
}

/// The tasks alive on the engine's runtime around a Session's end, in the
/// browser pool: once a page of the pool's Session `kept` opened (which
/// launches the browser) and the browser went quiet, and right after a page
/// of a second Session opened, the browser went quiet again and that Session
/// retired. A Session's end stops and waits for every task it and its pages
/// started, so the two are equal.
#[cfg(test)]
pub(crate) fn alive_around_a_retirement(home: &Path, metrics: Metrics) -> (u64, u64) {
    let settings = Map::from_iter([(
        "egress".to_owned(),
        json!({ "private_ranges": [PAGES_RANGE] }),
    )]);
    let work = metrics.counted_work().clone();
    let heard = Heard::default();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    runtime.block_on(async {
        let (listener, cdp_url) = devtools_listener().await;
        let launcher = Launcher::cdp_endpoint(&cdp_url, Some(std::process::id()));
        let engine = engine(metrics, launcher);
        let (network, dialer) = transport::in_memory();
        let served = pool_ends(listener, heard.clone(), None, None, Armed::Nothing);
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings).await;
            let open = |pooled: &str| json!({ "run_id": RUN, "url": PAGES[0], "pooled": pooled });
            let alive = |answer: Value| {
                answer["alive"]
                    .as_u64()
                    .expect("invariant: the program's operations answer a count")
            };
            client.call(OPEN_POOL_PAGE.name, &open("kept")).await;
            quiet(&heard.units, &work).await;
            let before = alive(client.call(ALIVE_TASKS.name, &json!({})).await);
            client.call(OPEN_POOL_PAGE.name, &open("retired")).await;
            quiet(&heard.units, &work).await;
            let retired = json!({ "run_id": RUN, "pooled": "retired" });
            let after = alive(client.call(RETIRE_POOL_SESSION.name, &retired).await);
            client.close().await;
            (before, after)
        };
        let dependencies = dependencies(home);
        let ran = async {
            tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                client,
            )
        };
        tokio::pin!(ran);
        let (engine_ended, alive) = tokio::select! {
            ran = &mut ran => ran,
            () = served => ran.await,
        };
        engine_ended.expect("invariant: the engine got its Connection");
        alive
    })
}

/// Runs two proxied Runs concurrently on ONE engine sharing the same proxy
/// key (`PROXY_SERVER` + `PROXY_USERNAME`), navigating two pages in each Run,
/// and returns `(auth_answered, politeness_transactions, politeness_opens,
/// politeness_delegations)` (ADR 0142, #2376).
#[cfg(test)]
pub(crate) fn two_proxied_runs_on_one_engine(
    home: &Path,
    metrics: Metrics,
) -> (u64, u64, u64, u64) {
    let mut settings = proxied(true);
    settings.insert(
        "egress".to_owned(),
        json!({ "private_ranges": [PAGES_RANGE] }),
    );
    settings.insert(
        "network".to_owned(),
        json!({ "resolve": { STAND_IN_HOST: ["192.0.2.1"] } }),
    );
    disable_periodic_trace_frames(&mut settings);
    let work = metrics.counted_work().clone();
    let pins = vec![seed_browser_cache(home)];
    let heard = Heard::default();
    let runtime = goodfetch_runtime::current_thread()
        .enable_all()
        .build()
        .expect("invariant: the runtime starts");
    runtime.block_on(async {
        let (listener, cdp_url) = devtools_listener().await;
        let launcher = Launcher::cdp_endpoint(&cdp_url, Some(std::process::id()));
        let engine = engine_with_pins(metrics, launcher, pins);
        let (network, dialer) = transport::in_memory();
        let served = pool_ends(listener, heard.clone(), None, None, Armed::Proxied);
        let client = async {
            let mut client = Client::connected(&dialer).await;
            client.start_run(settings.clone()).await;
            client
                .call(
                    "run.start",
                    &json!({ "run_id": "session-counts-peer", "settings": settings }),
                )
                .await;
            for (run_id, url) in [
                (RUN, PAGES[0]),
                ("session-counts-peer", PAGES[0]),
                (RUN, PAGES[1]),
                ("session-counts-peer", PAGES[1]),
            ] {
                let opened = client
                    .call(
                        OPEN_POOL_PAGE.name,
                        &json!({ "run_id": run_id, "url": url, "page_reuse": true }),
                    )
                    .await;
                quiet(&heard.units, &work).await;
                client
                    .call(
                        RELEASE_POOL_PAGE.name,
                        &json!({
                            "page_id": opened["page_id"],
                            "reuse": true,
                            "spare_page": "live",
                        }),
                    )
                    .await;
                quiet(&heard.units, &work).await;
            }
            let summary = (
                heard.units.proxy_auth_answered.load(Ordering::Relaxed),
                work.read(Row::PolitenessTransactions),
                work.read(Row::PolitenessOpens),
                work.read(Row::PolitenessDelegations),
            );
            client.close().await;
            summary
        };
        let dependencies = dependencies(home);
        let ran = async {
            tokio::join!(
                engine.run_attached(Network::InMemory(network), dependencies),
                client,
            )
        };
        tokio::pin!(ran);
        let (engine_ended, summary) = tokio::select! {
            ran = &mut ran => ran,
            () = served => ran.await,
        };
        engine_ended.expect("invariant: the engine got its Connection");
        summary
    })
}

/// What the engine runs on: its home in `home`, an environment map holding
/// [`SIGNING_KEY`] and [`PROXY_PASSWORD_ENV`], the system's clock, seeded
/// entropy and every blocking task inline.
#[expect(
    clippy::disallowed_methods,
    reason = "a benchmark's engine draws seeded entropy, the Entropy's test version (ADR 0059)"
)]
pub(crate) fn dependencies(home: &Path) -> Dependencies {
    Dependencies {
        environment: std::collections::BTreeMap::from([
            (SIGNING_KEY.into(), RFC_KEY.into()),
            (PROXY_PASSWORD_ENV.into(), PROXY_PASSWORD_VALUE.into()),
        ]),
        keychain: goodfetch_engine::secrets::Keychain::absent(),
        home: Home::new(home.to_owned()),
        clock: Clock::system(),
        entropy: Entropy::seeded(1861),
        blocking: BlockingPolicy::Inline,
        run_state_location: RunStateLocation::PerMajor,
        run_state: RunStateOptions::default(),
        politeness: goodfetch_engine::politeness::PolitenessOptions::default(),
    }
}

/// Accepts the engine's one connection and plays the browser on it.
async fn browser_end(listener: TcpListener, heard: Heard, plant: Option<Plant>, armed: Armed) {
    let (stream, _) = listener
        .accept()
        .await
        .expect("invariant: the engine connects");
    let wire = Wire::handshake(stream)
        .await
        .expect("invariant: the engine speaks WebSocket");
    browser(wire, heard, plant, armed).await;
}

/// Accepts every loopback WebSocket connection the browser pool launches and
/// plays each browser concurrently until the engine ends.
async fn pool_ends(
    listener: TcpListener,
    heard: Heard,
    plant: Option<Plant>,
    accepted: Option<Arc<std::sync::atomic::AtomicUsize>>,
    armed: Armed,
) {
    let mut browsers = FuturesUnordered::new();
    loop {
        tokio::select! {
            incoming = listener.accept() => match incoming {
                Ok((stream, _)) => {
                    heard.launches.fetch_add(1, Ordering::Relaxed);
                    if let Some(count) = &accepted {
                        count.fetch_add(1, Ordering::SeqCst);
                    }
                    let heard = heard.clone();
                    let plant = plant.clone();
                    browsers.push(async move {
                        let wire = Wire::handshake(stream)
                            .await
                            .expect("invariant: the engine speaks WebSocket");
                        browser(wire, heard, plant, armed).await;
                    });
                }
                Err(_) => break,
            },
            Some(()) = browsers.next(), if !browsers.is_empty() => {}
        }
    }
    while browsers.next().await.is_some() {}
}
