//! What Foxhound sets on the pages it hands to handlers (spec #577; ADRs
//! 0087, 0089, 0093, 0110, 0118 and 0121), through interfaces this crate
//! defines and Foxhound's crates fill, so neither reaches into the other.
//!
//! - **The page's value** ([`PageValue`]) holds four parts (ADR 0087):
//!   its [`NavigationGate`], which admits each main-frame navigation, each
//!   redirect or refresh hop, a service worker's request carrying a
//!   navigation and each `page.request` before it leaves; its
//!   [`LeaseCheck`], asked before each outgoing browser or network command
//!   of the page; the [`PageCheck`] its crawl request's Label declares,
//!   which judges the page in place of its Session's (ADR 0093); and the
//!   main-content step its Label's `content.extractor` chooses, which
//!   `page.formats` reads with (ADR 0007). All four are empty on every page
//!   a program opens: nothing a Collie program does is refused, delayed or
//!   counted by the first two (its Session's proxy's limits alone hold its
//!   navigation, ADR 0088), and its Session's and its Run's settings choose
//!   its Page check and its main-content step.
//! - **The response observer** ([`ResponseObserver`]), no part of the
//!   value, receives the responses the engine observes on a page, those a
//!   service worker answered included, whose URLs its patterns match, each
//!   body up to its byte cap (ADR 0110). A page that registers none keeps
//!   nothing.
//! - **The document reader** ([`DocumentReader`]), no part of the value
//!   either: the interception settings of ADR 0119. It reads each
//!   main-frame document's response before the browser renders it, and
//!   has it read as it came, in a charset it names, or not at all, the
//!   page then left on a blank document so nothing downloads; the
//!   navigation's response keeps the site's headers. A page with none, as
//!   every page a program opens, is read as the browser reads it.
//!
//! Size: one concern, the handler-page boundary contract (`PageValue`,
//! `BrowserPages`, `HandlerPages`, `NavigationGate`, `ResponseObserver`,
//! `DocumentReader`) kept together so Collie and Foxhound share one seam.
//!
//! [`HandlerPages`] is the seam that gives a page both when it opens; a
//! Collie engine's gives every page none. The pages opened in a page's
//! Session, the engine's own page that sends its `page.request` among
//! them, take the value its Session's pages take.
//!
//! A page a fetch tier serves from a document ([`ServedDocument`]) is no
//! browser page: the seam answers each call on it that it answers itself
//! ([`HandlerPages::call`]), serving it, escalating it or refusing it (ADR
//! 0093), and the Product opens its handlers' browser pages through the
//! [`BrowserPages`] it is handed once.

use std::collections::BTreeMap;
use std::fmt::Debug;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use bytestring::ByteString;
use goodfetch_counted_work::{CountedWork, ParsedHtml};
use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::egress::Refused as EgressRefused;
use goodfetch_engine::governor;
pub use goodfetch_engine::lease::{LeaseCheck, LeaseEnded, PermitWait};
use goodfetch_engine::response_limits::LimitExceeded;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Values;
use goodfetch_engine::{CallContext, CallError, GuardAnswer, ParsedUrl, ReadParams};
use goodfetch_extractor::BuiltIn;
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::page::{
    FormatsRequest, HtmlKind, Locator, Navigated, PageAttempt, PageFormats, PageId, PageResponse,
    SessionId, SitePreference,
};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::SettingsLayer;
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::settings::session_source::SessionSource;
use serde_json::Value;

use crate::blocks::Block;
use crate::browser_run::BrowserRun;
use crate::document_request::{DocumentRequest, Unread};
pub use crate::kept_tree::{KeptFrom, KeptTree};
use crate::url_pattern::UrlPattern;

/// Whether [`BrowserPages::read`] attaches the main frame's active
/// live-hiding cosmetic selectors to its `argument` object as `"cosmetic"`
/// (ADR 0047).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CosmeticSelectors {
    /// Do not read or attach cosmetic selectors.
    Omit,
    /// Attach the main frame's applied cosmetic selectors as
    /// `argument.cosmetic` (empty array without live hiding).
    Include,
}

/// A boxed future of [`BrowserPages`]'s.
pub type Opening<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Poll only after binding the endpoint. Dropping this reservation before
/// then cancels it. A write already submitted can still commit on cancellation.
pub type LendCommit = Opening<'static, Result<(), goodfetch_engine::run_state::RunStateError>>;

/// Who is opening a page or Session in `goodfetch-page` (ADR 0087; #2288).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PageOpening<'a> {
    /// A program's own call (`run.new_page` / `session.new_page` with no attempt).
    Program,
    /// A crawl handler's call (`run.new_page` / `session.new_page` naming its attempt).
    Handler(&'a PageAttempt),
    /// A crawl attempt opening its own crawl page or pooled Session
    /// (`BrowserPages::open` / `BrowserPages::open_session`).
    Own(&'a PageAttempt),
}

impl<'a> PageOpening<'a> {
    /// `Handler` when a program/handler call names an attempt, else `Program`.
    #[must_use]
    pub fn from_attempt(attempt: Option<&'a PageAttempt>) -> Self {
        match attempt {
            Some(attempt) => Self::Handler(attempt),
            None => Self::Program,
        }
    }

    /// `Own` when opening a crawl attempt's own page or Session, else `Program`.
    #[must_use]
    pub fn own(attempt: Option<&'a PageAttempt>) -> Self {
        match attempt {
            Some(attempt) => Self::Own(attempt),
            None => Self::Program,
        }
    }
}

/// A crawl request's own document fetch, which the first navigation of
/// its browser page sends (ADR 0093): its URL, and the method, headers and
/// body its main-frame request carries in place of the browser's bodiless `GET`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnFetch<'a> {
    /// Its URL.
    pub url: &'a str,
    /// Its method, as the Frontier admitted it: one of the six standard
    /// methods upper-case, any other as written.
    pub method: &'a str,
    /// Extra request headers carried from its seed or enqueue, if any.
    pub headers: Option<&'a BTreeMap<String, String>>,
    /// Its body, if it has one.
    pub body: Option<&'a [u8]>,
    /// Whether this navigation bypasses the Session's HTTP cache while loading
    /// its document (`Network.setCacheDisabled` around `Page.navigate`), so a
    /// tier race's navigation does not wait in Chrome's HTTP cache lock behind
    /// its in-flight browser-fetch for the same URL (ADR 0040; issue 1630).
    pub bypass_cache: bool,
    /// Whether this browser page disables Filter-list blocking for its
    /// lifetime: a sample comparison's blocking-off browser sample, or a
    /// Label that learned blocking off (ADR 0047; issue 1637). The
    /// never-block list and `browser.block_resources` stay.
    pub filter_lists_off: bool,
    /// Whether this opening may reuse a Spare page held by its Session
    /// (`crawl.browser.page_reuse`, ADR 0143; #2182). When `false`, a fresh
    /// page target is opened.
    pub page_reuse: bool,
    /// The crawl attempt opening this page, when driven by Foxhound (#2288).
    pub attempt: Option<&'a PageAttempt>,
}

/// What a Spare page holds while waiting for its Session's next request
/// (`crawl.browser.spare_page`, ADR 0143).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SparePageMode {
    /// Keep the last document loaded and close the page if that document
    /// starts a main-frame navigation on its own.
    #[default]
    Live,
    /// Navigate the page to `about:blank` at release.
    Blank,
}

/// Options Foxhound passes through [`BrowserPages::release`] from the Run's
/// `crawl.browser.*` settings and attempt outcome (ADRs 0087 and 0143; #2182).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReleaseOptions {
    /// `crawl.browser.page_reuse`: when `false`, the page closes instead of
    /// becoming a Spare page.
    pub reuse: bool,
    /// Whether the attempt ended cleanly (no error, deadline, Block, or failed
    /// handler). When `false`, the page closes.
    pub healthy: bool,
    /// `crawl.browser.spare_page`: `live` (default) or `blank`.
    pub spare_page: SparePageMode,
    /// `crawl.browser.spare_page_idle`: idle close timeout (30 s by default;
    /// `None` keeps the Spare page until Session retirement or another close).
    pub idle_timeout: Option<std::time::Duration>,
}

impl Default for ReleaseOptions {
    fn default() -> Self {
        Self {
            reuse: true,
            healthy: true,
            spare_page: SparePageMode::Live,
            idle_timeout: Some(std::time::Duration::from_secs(30)),
        }
    }
}

/// The `page.formats` fields ADR 0047's extraction-side removal took content
/// out of during an attempt's reads, stored as a zero-allocation bitmask so
/// Foxhound's sample comparison feeds them to `weighing::weigh` without
/// cloning Records (issue 1637).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RemovedFields(u16);

impl RemovedFields {
    const MAIN_CONTENT: u16 = 1 << 0;
    const MARKDOWN: u16 = 1 << 1;
    const HTML: u16 = 1 << 2;
    const TEXT: u16 = 1 << 3;
    const IMAGES: u16 = 1 << 4;
    const MEDIA: u16 = 1 << 5;
    const TABLES: u16 = 1 << 6;
    const METADATA: u16 = 1 << 7;
    const CONTACTS: u16 = 1 << 8;
    const PASSAGES: u16 = 1 << 9;

    /// No field removed.
    pub const EMPTY: Self = Self(0);

    /// The fields of `PageFormats` that `request` read from the cleaned
    /// document (excluding `url`, `base_url`, `links` and `html.raw`).
    #[must_use]
    pub fn of_request(request: &FormatsRequest) -> Self {
        let mut bits = 0_u16;
        if request.reads_main_content() {
            bits |= Self::MAIN_CONTENT;
        }
        if request.markdown.is_some() {
            bits |= Self::MARKDOWN;
        }
        if request
            .html
            .is_some_and(|format| format.kind() != HtmlKind::Raw)
        {
            bits |= Self::HTML;
        }
        if request.text.is_some() {
            bits |= Self::TEXT;
        }
        if request.images.is_some() {
            bits |= Self::IMAGES;
        }
        if request.media.is_some() {
            bits |= Self::MEDIA;
        }
        if request.tables.is_some() {
            bits |= Self::TABLES;
        }
        if request.metadata.is_some() {
            bits |= Self::METADATA;
        }
        if request.contacts.is_some() {
            bits |= Self::CONTACTS;
        }
        if request.passages.is_some() {
            bits |= Self::PASSAGES;
        }
        Self(bits)
    }

    /// Reconstructs the mask from its raw bits.
    #[must_use]
    pub const fn from_bits(bits: u16) -> Self {
        Self(bits)
    }

    /// Its raw bits, for atomic accumulation across reads of one page.
    #[must_use]
    pub const fn bits(self) -> u16 {
        self.0
    }

    /// Whether no field was affected by removal.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The union of `self` and `other`.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// The field names marked in this report, in fixed order.
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        const ALL: [(u16, &str); 10] = [
            (RemovedFields::MAIN_CONTENT, "main_content"),
            (RemovedFields::MARKDOWN, "markdown"),
            (RemovedFields::HTML, "html"),
            (RemovedFields::TEXT, "text"),
            (RemovedFields::IMAGES, "images"),
            (RemovedFields::MEDIA, "media"),
            (RemovedFields::TABLES, "tables"),
            (RemovedFields::METADATA, "metadata"),
            (RemovedFields::CONTACTS, "contacts"),
            (RemovedFields::PASSAGES, "passages"),
        ];
        ALL.into_iter()
            .filter(move |(bit, _)| self.0 & bit != 0)
            .map(|(_, name)| name)
    }
}

/// Lock-free accumulator of [`RemovedFields`] across all `page.formats` reads
/// of one served document (issue 1637).
#[derive(Default)]
pub struct RemovedFieldsSlot(
    #[expect(
        clippy::disallowed_types,
        reason = "single lock-free bitmask accumulated monotonically via fetch_or, never paired with any lock (ADR 0060)"
    )]
    std::sync::atomic::AtomicU16,
);

impl RemovedFieldsSlot {
    /// Creates an empty slot.
    #[must_use]
    #[expect(
        clippy::disallowed_types,
        reason = "single lock-free bitmask accumulated monotonically via fetch_or, never paired with any lock (ADR 0060)"
    )]
    pub const fn new() -> Self {
        Self(std::sync::atomic::AtomicU16::new(0))
    }

    /// Accumulates `fields` into the slot.
    pub fn record(&self, fields: RemovedFields) {
        if !fields.is_empty() {
            self.0
                .fetch_or(fields.bits(), std::sync::atomic::Ordering::AcqRel);
        }
    }

    /// Returns all fields accumulated so far.
    #[must_use]
    pub fn load(&self) -> RemovedFields {
        RemovedFields::from_bits(self.0.load(std::sync::atomic::Ordering::Acquire))
    }
}

/// Filter-list and extraction-removal facts recorded on a browser page for a
/// sample comparison (ADRs 0047 and 0052; issue 1637).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BrowserSampleFacts {
    /// How many requests of the page the Filter lists blocked or redirected
    /// to a stand-in.
    pub lists_blocked: u64,
    /// How many of those blocked requests were known Wall vendor scripts
    /// (ignored on `wall_domains`, ADR 0052).
    pub lists_blocked_wall: u64,
    /// The `page.formats` fields ADR 0047's extraction-side removal took
    /// elements out of during this page's reads.
    pub removed_fields: RemovedFields,
}

impl OwnFetch<'_> {
    /// Whether it is a `GET` with no body (or an empty one) and no extra
    /// headers, as the browser's own navigation sends it.
    #[must_use]
    pub fn is_bodiless_get(&self) -> bool {
        self.method == "GET"
            && self.body.is_none_or(<[u8]>::is_empty)
            && self.headers.is_none_or(BTreeMap::is_empty)
    }
}

/// What discovery clicks found on a browser page (issue 1087): every URL
/// recorded from main-frame navigations, popups and History API changes, any
/// unsafe request (`method` not `GET`/`HEAD`/`OPTIONS`) aborted unsent, and
/// any matched element whose click the guard refused.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiscoveredByClicking {
    /// The document's base URL before the clicks ran.
    pub base_url: String,
    /// Discovered URLs in click order.
    pub urls: Vec<String>,
    /// Unsafe requests aborted unsent: `(method, url)`.
    pub aborted: Vec<(String, String)>,
    /// Matched elements refused by the guard: `(index, error_code, message)`.
    pub refused: Vec<(u64, String, String)>,
}

/// Callback invoked inside [`BrowserPages::open_with_before_navigation`] after
/// settings-named `before_navigation` Hooks and before the browser navigates
/// (ADR 0104).
pub type BeforeNavigate<'a> =
    &'a (dyn Fn(PageId) -> Opening<'a, Result<(), CallError>> + Send + Sync);

/// The browser pages a Product opens for its handlers itself (ADR 0093's
/// browser tier), which [`HandlerPages::opened`] hands it once.
pub trait BrowserPages: Send + Sync {
    /// Opens a page in the Session of the live Run `run_id` that the
    /// Product's Session pool names `pooled.id`, its own browser context,
    /// opened at its first page from `pooled.source` (ADRs 0088 and 0093),
    /// for the call `context`, whose Connection's Client then reaches it,
    /// taking the value [`HandlerPages::value`] gives as it opens, and
    /// navigates it to `own`'s URL as `page.goto` does, through its
    /// navigation gate; answers its ID and the navigation's answer. A page
    /// whose navigation failed is closed again.
    ///
    /// Each main-frame request for that URL the navigation sends, the
    /// load once more with blocking off included, carries `own`'s method
    /// and body, which every route then sees; a redirect's hop is sent as
    /// the browser sends it, as HTTP says.
    ///
    /// # Errors
    ///
    /// Those of `run.new_session`, `run.new_page` and `page.goto`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future once the page opened closes it, its navigation
    /// with it; dropped before, the Session may stay open until its Run
    /// closes.
    fn open<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>>;

    /// As [`BrowserPages::open`], invoking `before_navigate` with the newly
    /// opened [`PageId`] after settings-named `before_navigation` Hooks and
    /// before the browser navigates (ADR 0104).
    fn open_with_before_navigation<'a, 'b: 'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        before_navigate: Option<BeforeNavigate<'b>>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        let _ = before_navigate;
        self.open(run_id, pooled, own, context)
    }

    /// Whether the Session `pooled` names in `run_id` has already opened its
    /// browser context (spec #600; ADR 0102).
    fn is_session_open<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
    ) -> Opening<'a, bool> {
        Box::pin(std::future::ready(true))
    }

    /// Opens the browser context of the Session `pooled` names in `run_id`
    /// without opening a page yet, so a crawl can report waiting reason
    /// `session` while a new or replacement Session opens (spec #600;
    /// ADR 0102).
    ///
    /// # Errors
    ///
    /// Those of `run.new_session`.
    fn open_session<'a>(
        &'a self,
        _run_id: &'a RunId,
        _pooled: &'a PooledSession,
        _attempt: Option<&'a PageAttempt>,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        Box::pin(std::future::ready(Ok(())))
    }

    /// Closes the page `page_id`, unless it is closed already. The target's
    /// close runs off the caller's path on a task of the Session's owner,
    /// which the Session's retirement and the Run's end wait for (ADR 0143).
    fn close<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, ()>;

    /// Releases the page `page_id` back to its Session as a Spare page when
    /// `options.reuse` and `options.healthy` hold and the page is in a healthy
    /// state, otherwise closes it (ADR 0143; #2182). Release work runs off
    /// the caller's path on a child task of the Page's owner.
    fn release<'a>(&'a self, page_id: &'a PageId, _options: ReleaseOptions) -> Opening<'a, ()> {
        self.close(page_id)
    }

    /// The request a Session's browser sends for a document (ADR 0021),
    /// for a tier of `run` that sends a Session's HTTP without one: read
    /// from the pinned build it would launch, or from the version the
    /// installed browser's executable prints, never from a launched
    /// browser. None where no pinned build tells it; [`Unread`] where the
    /// installed browser's version could not be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future kills the version read's processes.
    fn document_request<'a>(
        &'a self,
        run: &'a RunIdentity,
    ) -> Opening<'a, Result<Option<DocumentRequest>, Unread>>;

    /// The invalid-certificate exception the browser page `page_id`
    /// reached `host` through: the one its Session's egress relay
    /// terminated the host's connections under (ADR 0042), for the
    /// Provenance of what the page fetched; none for a host reached without
    /// one, or once the page closed.
    fn certificate_exception<'a>(
        &'a self,
        page_id: &'a PageId,
        host: &'a str,
    ) -> Opening<'a, Option<goodfetch_engine::tls::ExceptionUsed>>;

    /// Retires the Session of the Run `run_id` that the Product's Session
    /// pool names `pooled` (spec #594's `Retire`): its pages and browser
    /// context close, and the pool's next Session is a new one. One the
    /// pool never opened a page in, or one closing or closed already,
    /// changes nothing.
    ///
    /// # Errors
    ///
    /// `internal`, for a Session its table does not let the pool retire.
    fn retire<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a SessionId,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>>;

    /// Sends `request` from inside the Session of the live Run `run_id`
    /// that the Product's Session pool names `pooled`, opened as
    /// [`BrowserPages::open`] opens it, through the browser-fetch tier
    /// (ADR 0020): from a page of its browser context the engine opens for
    /// it and closes after, so its TLS and HTTP/2 fingerprint and its
    /// cookies are the Session's own, as `page.request` sends one, but
    /// following no redirect: a 3xx is answered as it came. That page
    /// takes `value`, whose navigation gate the Product sets: one that
    /// gates each hop itself admits it at once.
    ///
    /// # Errors
    ///
    /// Those of `run.new_session` and of `page.request`'s browser-fetch
    /// tier: `egress_refused`, `navigation_failed` with the browser's
    /// network error, `deadline_exceeded` naming `timeout.navigation`, the
    /// Session's proxy's codes and `response_limit_exceeded`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the page it was sent from.
    fn fetch<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        value: PageValue,
        request: &'a EngineFetch,
        context: &'a CallContext,
    ) -> Opening<'a, Result<EngineFetched, CallError>>;

    /// Calls the page function `function`, a JavaScript function's source,
    /// in the guard's isolated world of the main frame of the page
    /// `page_id` (ADR 0019), with `argument`; when `cosmetic` is
    /// [`CosmeticSelectors::Include`] and `argument` is an object, the engine
    /// sets `cosmetic` to the selectors of the cosmetic rules the page's live
    /// hiding applies now (ADR 0047), empty without live hiding, and supplies
    /// `test_id_attribute` from the page's `locator.test_id_attribute` when
    /// non-default and not already set in `argument`; when
    /// [`CosmeticSelectors::Omit`] no cosmetic selectors are read or attached.
    /// Answers its value, none when its document went or the function threw.
    /// A failure raises the code of the operation `operation`.
    ///
    /// # Errors
    ///
    /// `closed` for a page closed, and the browser's failures.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads.
    fn read<'a>(
        &'a self,
        page_id: &'a PageId,
        function: &'static str,
        argument: serde_json::Value,
        cosmetic: CosmeticSelectors,
        operation: &'static str,
    ) -> Opening<'a, Result<Option<serde_json::Value>, CallError>>;

    /// The original observation time of `page_id`'s current document, if
    /// known (for localized date/date-time field evidence; ADR 0123); `None`
    /// when unavailable or once the page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads.
    fn observed_at<'a>(
        &'a self,
        _page_id: &'a PageId,
    ) -> Opening<'a, Option<std::time::SystemTime>> {
        Box::pin(std::future::ready(None))
    }

    /// The formats `request` names of the page `page_id`, as `page.formats`
    /// answers them: a browser page's, or a page a fetch tier serves from a
    /// document ([`HandlerPages::document`]); what a code-free crawl reads
    /// of each page it fetches (ADR 0103).
    ///
    /// # Errors
    ///
    /// Those of `page.formats`, such as `closed` for a page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads.
    fn formats<'a>(
        &'a self,
        page_id: &'a PageId,
        request: FormatsRequest,
    ) -> Opening<'a, Result<PageFormats, CallError>>;

    /// The reader of the formats `request` names of `run`'s served
    /// documents, read with `label`, their Label's `content.extractor`, in
    /// each document's one hand-off to the analysis pool, before its tree
    /// goes to its Page signature (issue 2189): [`BrowserPages::formats`]
    /// then answers from what it read. None when the Product reads its
    /// served documents' formats only when asked.
    fn served_formats<'a>(
        &'a self,
        run: &'a BrowserRun,
        request: FormatsRequest,
        label: Option<BuiltIn>,
    ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>>;

    /// Starts reading, on one of `run`'s tasks, what the readers
    /// [`BrowserPages::served_formats`] answers for `run` take beside each
    /// document, its Filter lists' cosmetic rules, so that its first
    /// document finds them read or being read (#2688). A crawl calls it as
    /// it starts when its pages read a format; the lists of a crawl whose
    /// pages read none are never loaded for them (#2573).
    fn prepare_served_formats(&self, run: &BrowserRun);

    /// The Block cause of a document a fetch tier served, which `response`
    /// answered with the markup `markup`, as the Product's Block
    /// classification tells it (ADR 0035): the rules a browser page's
    /// navigation is judged by, so a crawl's HTTP tiers meet the same
    /// blocks as its browser (spec #600). None for a document no rule
    /// classifies.
    fn classify(&self, response: &PageResponse, markup: &str) -> Option<Block>;

    /// Clicks every element matching `locator` on its browser page in document
    /// order through the guard while aborting navigations, popups and unsafe
    /// requests at interception (issue 1087).
    fn discover_links_by_clicking<'a>(
        &'a self,
        _locator: &'a Locator,
        _context: &'a CallContext,
    ) -> Opening<'a, Result<DiscoveredByClicking, CallError>> {
        Box::pin(async {
            Err(CallError::protocol(
                goodfetch_protocol::jsonrpc::ProtocolFailure::InternalError,
                "this browser pages implementation does not support discovery clicks",
            ))
        })
    }

    /// Whether the browser page `page_id` sent a request to `url` directly
    /// through an HTTP or HTTPS forward proxy (an `http:` URL not sent around
    /// the proxy by `proxy.bypass` and not through a SOCKS proxy; ADR 0053).
    fn forwarded<'a>(&'a self, _page_id: &'a PageId, _url: &'a str) -> Opening<'a, bool> {
        Box::pin(async { false })
    }

    /// Filter-list blocking counts and extraction removal fields recorded on
    /// the browser page `page_id` so far (ADRs 0047 and 0052; issue 1637).
    fn sample_facts<'a>(&'a self, _page_id: &'a PageId) -> Opening<'a, BrowserSampleFacts> {
        Box::pin(std::future::ready(BrowserSampleFacts::default()))
    }

    /// Whether a browser can be started for `run` without downloading a
    /// missing build into the Browser cache (ADR 0048; issue 1638).
    fn browser_available<'a>(
        &'a self,
        _run: &'a BrowserRun,
        _context: &'a CallContext,
    ) -> Opening<'a, bool> {
        Box::pin(std::future::ready(true))
    }

    /// Starts a main-frame turn-taking navigation watch on `page_id` if other
    /// code may read or drive the page (Lent page, open CDP session, or shared
    /// Borrowed browser), returning an inactive watch for engine-only pages
    /// (ADR 0114; ticket #752).
    fn start_turn_watch<'a>(
        &'a self,
        _page_id: &'a PageId,
        initial_url: &'a str,
    ) -> Opening<'a, Result<crate::turns::TurnWatch, CallError>> {
        let url = initial_url.to_owned();
        Box::pin(std::future::ready(Ok(crate::turns::TurnWatch::detached(
            url, false,
        ))))
    }
}

/// A request a Product sends from inside a Session's browser through
/// [`BrowserPages::fetch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineFetch {
    /// Its URL.
    pub url: String,
    /// Its method; the browser's own `GET` when it is `GET`.
    pub method: String,
    /// Headers set over the browser's own, by name without regard to case.
    pub headers: Vec<(String, String)>,
    /// Its body, if any.
    pub body: Option<bytes::Bytes>,
    /// How the Session's kept hop page is reused and released (`crawl.browser.*`;
    /// ADR 0143; #3266).
    pub reuse: ReleaseOptions,
    /// The Label attempt whose settings layer applies if this fetch opens the
    /// Session's browser context for the first time (ADR 0092; #689).
    pub attempt: Option<PageAttempt>,
}

/// When a [`BrowserPages::fetch`] response was originally observed (ADR 0123):
/// live (captured from the Run's clock), preserved from a Response recording,
/// or explicitly unknown (e.g. a WARC entry lacking a date).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FetchObservation {
    #[default]
    Live,
    At(std::time::SystemTime),
    Unknown,
}

/// What [`BrowserPages::fetch`] answers: the response head and its body,
/// its content codings decoded by the browser.
#[derive(Debug)]
pub struct EngineFetched {
    /// The URL that answered.
    pub url: String,
    /// Its status.
    pub status: u16,
    /// Its headers, their names lower-cased; a repeated one once per value.
    pub headers: Vec<(String, String)>,
    /// Its body.
    pub body: FetchedBody,
    /// Whether an HTTP or HTTPS forward proxy forwarded this response itself
    /// (an `http:` URL not bypassed by `proxy.bypass` and not over SOCKS).
    pub forwarded: bool,
    /// When the response was originally observed (ADR 0123).
    pub observation: FetchObservation,
}

/// A finished browser-fetch body whose transfer has ended, either whole or cut
/// before completion (ADR 0118). Returned by [`PendingBody::read`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinishedBody {
    /// Whole: its bytes after any content coding.
    Whole(Vec<u8>),
    /// Broken off after `received` bytes of the `expected` its
    /// `Content-Length` declared (ADR 0118).
    Cut {
        /// The bytes that arrived.
        received: u64,
        /// What its `Content-Length` declared, if it declared one.
        expected: Option<u64>,
    },
}

impl From<FinishedBody> for FetchedBody {
    fn from(body: FinishedBody) -> Self {
        match body {
            FinishedBody::Whole(bytes) => Self::Whole(bytes),
            FinishedBody::Cut { received, expected } => Self::Cut { received, expected },
        }
    }
}

/// Driver backing a [`PendingBody`], implemented by `pages` so `page_value`
/// stays decoupled from `browser_fetch` and `sessions` (ADR 0126).
pub(crate) trait PendingBodyDriver: Send {
    /// Reads the paused response's body to a terminal [`FinishedBody`] and
    /// disposes of its engine page.
    fn read(self: Box<Self>) -> Opening<'static, Result<FinishedBody, CallError>>;

    /// Fails the paused response unread and closes its engine page.
    fn abort(self: Box<Self>) -> Opening<'static, ()>;
}

/// A response body still paused at the browser's response stage: reading it
/// reads the whole body and releases or closes the page; aborting or dropping
/// it fails the paused response unread and closes the page (issue 1632).
pub struct PendingBody(Box<dyn PendingBodyDriver>);

impl PendingBody {
    /// Wraps `driver` as a paused [`PendingBody`].
    pub(crate) fn new(driver: Box<dyn PendingBodyDriver>) -> Self {
        Self(driver)
    }

    /// Reads the paused response's body to a terminal [`FinishedBody`] and
    /// disposes of its page.
    ///
    /// # Errors
    ///
    /// `navigation_failed` when the browser fails to decode the body or loses
    /// the page, or `response_limit_exceeded` when the body passes the Run's
    /// limits.
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe: dropping the future mid-await leaves the paused
    /// response unread and its engine page open until the driver or Run drops.
    pub async fn read(self) -> Result<FinishedBody, CallError> {
        self.0.read().await
    }

    /// Fails the paused response unread and closes its page.
    ///
    /// # Cancel safety
    ///
    /// Not cancel safe: dropping the future mid-await may leave the paused
    /// response or engine page open until the driver or Run drops.
    pub async fn abort(self) {
        self.0.abort().await;
    }
}

impl std::fmt::Debug for PendingBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingBody").finish_non_exhaustive()
    }
}

/// A body [`BrowserPages::fetch`] hands over: either already read (a
/// redirect, replay or scripted stand-in) or still paused in the browser
/// until read or aborted.
#[derive(Debug)]
pub enum FetchedBody {
    /// Whole: its bytes after any content coding.
    Whole(Vec<u8>),
    /// Broken off after `received` bytes of the `expected` its
    /// `Content-Length` declared (ADR 0118).
    Cut {
        /// The bytes that arrived.
        received: u64,
        /// What its `Content-Length` declared, if it declared one.
        expected: Option<u64>,
    },
    /// Still paused at the browser's response stage until read or aborted
    /// (issue 1632).
    Pending(PendingBody),
}

/// Who supplied a pooled Session's source: the settings layer that set it and
/// whether a Client acting for a model supplied it (ADR 0056).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PooledSourceOrigin {
    /// The settings layer that named the source.
    pub layer: SettingsLayer,
    /// Whether a Client acting for a model supplied the setting value.
    pub for_model: bool,
}

/// A Session of a Product's Session pool, as a browser page opens in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PooledSession {
    /// The pool's ID for it.
    pub id: SessionId,
    /// The Session source it opens from: `None` for the Run's
    /// `session.source`, `Some(None)` for a fresh Session (ADR 0083).
    pub source: Option<Option<SessionSource>>,
    /// The layer and model-origin of `source` when it came from Run-level
    /// `session.pool.sources`: `None` defaults to `(SettingsLayer::Run, false)`
    /// for Label-level sources.
    pub source_origin: Option<PooledSourceOrigin>,
    /// The position of the Run's `egress.local_addresses` rotation the pool
    /// gave it, which its browser context's egress relay binds, so its
    /// browser requests leave from the address its HTTP requests do (ADR
    /// 0044): `None` without local addresses.
    pub address_ordinal: Option<u64>,
    /// The proxy kind the crawl's Session pool chose for this Session
    /// (spec #600; ADR 0021): `None` when no proxy provider is configured
    /// or the Run's own `proxy.kind` stands.
    pub proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
    /// The browser-page place the pool's draw took for its first page
    /// (#2178), which that page takes instead of waiting for a second one.
    pub place: HeldPlace,
    /// An engine-managed loopback CDP WebSocket URL (such as `lightpanda
    /// serve` for the `light_browser` tier, issue 1653): when set, the
    /// Session connects to this local CDP server through `goodfetch-cdp` and
    /// `goodfetch-page`'s driver and interception without launching Chrome or
    /// opening a Chromium egress relay.
    pub local_cdp: Option<String>,
}

/// A browser-page place a crawl took from its Run's share of the Resource
/// governor before its Session pool opened a Session for it, held for that
/// Session's first page (#2178); given back if no page takes it. Its
/// copies share it: the first page to open takes it. Two are equal when
/// they are copies of one, or both hold none.
#[derive(Clone, Debug, Default)]
pub struct HeldPlace(Option<Arc<crate::sync::Mutex<Option<governor::Permit>>>>);

impl HeldPlace {
    /// `permit`, held for a Session's first page.
    pub fn holding(permit: governor::Permit) -> Self {
        Self(Some(Arc::new(crate::sync::Mutex::new(Some(permit)))))
    }

    /// The place, once: `None` when it held none or a page took it.
    pub fn take(&self) -> Option<governor::Permit> {
        self.0.as_ref()?.lock().take()
    }

    /// Returns `permit` to this held place if it carries a shared slot (used
    /// when a temporary warm-up page finishes borrowing a pool Session's
    /// pre-admitted permit).
    pub(crate) fn put_back(&self, permit: governor::Permit) {
        if let Some(slot) = &self.0 {
            *slot.lock() = Some(permit);
        }
    }

    /// Drop-safe counterpart to [`Self::put_back`].
    pub(crate) fn put_back_on_drop(&self, permit: governor::Permit) {
        if let Some(slot) = &self.0
            && let Some(mut guard) = slot.lock_on_drop()
        {
            *guard = Some(permit);
        }
    }
}

impl PartialEq for HeldPlace {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(held), Some(other)) => Arc::ptr_eq(held, other),
            _ => false,
        }
    }
}

impl Eq for HeldPlace {}

/// A request the navigation gate is asked to admit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Navigation {
    /// Its URL, as it leaves.
    pub url: String,
    /// Its method.
    pub method: String,
    /// What it is.
    pub kind: NavigationKind,
}

/// What a request the navigation gate admits is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NavigationKind {
    /// The first request of a main-frame navigation, whatever started it:
    /// a call, a click, the page's own script, a history step, a reload, or
    /// a refresh stub's hop.
    Document,
    /// A redirect hop, which the 3xx before it started: of a main-frame
    /// navigation or of a `page.request`.
    Redirect,
    /// A service worker's request carrying a navigation of a page it
    /// controls (ADR 0121): in `navigate` mode, or to the URL, fragment
    /// removed, of a navigation still pending on such a page.
    ServiceWorker,
    /// The first request of a `page.request`.
    Request,
    /// A route rewrote the URL of a crawl request's own document fetch
    /// (ADR 0104): judged as a Hook's rewrite against scope, domain policy,
    /// robots.txt and Site preferences.
    RouteRewrite,
    /// The first main-frame request of a crawl request's own document fetch
    /// (ADRs 0086 and 0093): its Frontier admission already took its Permit
    /// and reserved its start, so the gate checks site preferences and paces
    /// its send without double-taking a start (#1621).
    OwnDocument,
    /// A redirect or refresh-stub hop of a crawl request's own document fetch
    /// (ADR 0118): judged against scope, domain policy, duplicate visits,
    /// robots.txt, Site preferences, and Politeness.
    OwnRedirect,
}

/// The right a navigation gate gives one admitted request to go on, held
/// until the request's hop ends: a 3xx or a refresh stub releases a hop's,
/// the response a `page.request`'s, and a page's `load` event its
/// navigation's last. Releasing it is dropping it.
#[must_use = "a permit is released when dropped"]
pub struct Permit {
    release: Option<Box<dyn FnOnce() + Send + Sync>>,
}

impl Permit {
    /// A permit that calls `release` once it is released.
    pub fn new(release: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self {
            release: Some(Box::new(release)),
        }
    }

    /// A permit with nothing to release, as an empty gate gives.
    pub fn unlimited() -> Self {
        Self { release: None }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            release();
        }
    }
}

impl Debug for Permit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Permit")
            .field("releases", &self.release.is_some())
            .finish()
    }
}

/// Why a navigation gate refused a request or a response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A site preference refused it: it raises `site_preferences_refused`
    /// with the reason.
    Preference {
        /// The preference that refused it.
        reason: SitePreference,
        /// What the error's message says of it.
        message: String,
    },
    /// A file of the site's preferences passed a limit on what the engine
    /// reads: it raises `response_limit_exceeded`.
    PastALimit(LimitExceeded),
    /// Under `strict_replay`, a required `robots.txt` was absent from the
    /// Response recording: raises `response_not_recorded` (#4868).
    NotRecorded(Box<goodfetch_engine::robots_txt::MissingRecorded>),
    /// The Run's egress policy refused the request's URL or an address its
    /// host resolved to: it raises `egress_refused` with the URL and rule.
    Egress(EgressRefused),
    /// A crawl-level rule refused the navigation (such as a route rewrite or
    /// redirect hop leaving scope or duplicating another request): the browser
    /// aborts the request with `navigation_failed` carrying `message` while
    /// the crawl records its own stop reason (ADRs 0104 and 0118).
    Aborted {
        /// What the error's message says of the refusal.
        message: String,
    },
    /// A local failure (such as a withheld mandatory proxy Permit or Run
    /// cancellation) stopped a prerequisite fetch (e.g. robots.txt) before it
    /// left: preserved as its typed `CallError` rather than site refusal.
    Withheld(goodfetch_engine::robots_txt::Withheld),
}

/// A document's response, as the navigation gate's second method judges
/// it: before the page renders any of it.
#[derive(Clone, Copy, Debug)]
pub struct DocumentResponse<'a> {
    /// The URL that answered.
    pub url: &'a str,
    /// Its status.
    pub status: u16,
    /// Its headers, as the browser gives them.
    pub headers: &'a [(String, String)],
    /// Its body, after any content coding, for a signal a `<meta>` carries;
    /// empty for a gate that reads none
    /// ([`NavigationGate::reads_document_body`]).
    pub body: &'a [u8],
}

/// A boxed future the interfaces answer, so they stay object-safe.
pub type Admission<'a> = Pin<Box<dyn Future<Output = Result<Permit, Refusal>> + Send + 'a>>;

/// The boxed future [`NavigationGate::sending`] answers.
pub type Sending<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// The boxed future [`NavigationGate::answered`] answers.
pub type Answered<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// A 3xx response on a crawl request's own main-frame navigation, paused
/// before the browser follows it (ADR 0118).
#[derive(Clone, Copy, Debug)]
pub struct RedirectResponse<'a> {
    /// The URL that answered with the 3xx.
    pub url: &'a str,
    /// The HTTP method of the request that answered.
    pub method: &'a str,
    /// Its 3xx status.
    pub status: u16,
    /// Its headers, their names lower-cased, as the site sent them.
    pub headers: &'a [(String, String)],
}

/// How [`NavigationGate::judge_redirect`] tells the browser to act on a 3xx
/// response of a crawl request's own navigation (ADR 0118).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RedirectAction {
    /// Let the browser follow the redirect (after any `Retry-After` wait
    /// completed inside `judge_redirect`).
    Follow,
    /// Deliver this 3xx response unfollowed as the document (`crawl.handle_statuses`),
    /// stripping `Location` from the browser's response while keeping the site's
    /// original headers on the navigation's answer.
    Handle,
    /// Stop the navigation at once without sending another hop (e.g.
    /// `too_many_redirects`, `response_not_ok`, or `response_unavailable`),
    /// failing the browser navigation with `message`.
    Abort(String),
}

/// The boxed future [`NavigationGate::judge_redirect`] answers.
pub type RedirectJudgment<'a> = Pin<Box<dyn Future<Output = RedirectAction> + Send + 'a>>;

/// The boxed future [`NavigationGate::judge_document`] answers.
pub type DocumentJudgment<'a> = Pin<Box<dyn Future<Output = Result<(), Refusal>> + Send + 'a>>;

/// The navigation gate (ADRs 0087 and 0093): consulted at step 6 of the
/// interception, after the domain policy and the Filter lists, for each
/// request [`NavigationKind`] names. Time spent in [`NavigationGate::admit`]
/// counts against no timeout, and its page's [`LeaseCheck`] holds the lease
/// through it.
pub trait NavigationGate: Debug + Send + Sync {
    /// Ask the attempt's owner to reserve its pool Session until all peer
    /// work items have finished. Gates without a pool cannot grant a lend.
    fn reserve_for_lend(&self, _session: SessionId) -> Opening<'_, Option<LendCommit>> {
        Box::pin(std::future::ready(None))
    }

    /// Admits `navigation` with a permit, or refuses it: a refused request
    /// never leaves the browser.
    fn admit<'a>(&'a self, navigation: &'a Navigation) -> Admission<'a>;

    /// Hears that a request to `url` it admitted left the browser: once the
    /// browser took the command that sends it on, and again once it took
    /// the Session's proxy credentials after a `407`, since the request
    /// goes only then (ADR 0086: a delay counts from a request's real
    /// send, never from its admission). The page waits for it before it
    /// acts on the request's next event.
    fn sending<'a>(&'a self, url: &'a str) -> Sending<'a>;

    /// Hears that a request to `url` it admitted answered `latency` after it
    /// was sent, for `politeness.domain.adaptive_delay` (#1621).
    fn answered<'a>(&'a self, _url: &'a str, _latency: std::time::Duration) -> Answered<'a> {
        Box::pin(std::future::ready(()))
    }

    /// Judges the document a main-frame navigation's response carries, for
    /// a signal the response itself sends (aipref's `Content-Usage` header,
    /// `TDMRep`'s headers and `<meta>`, RSL's `Link` header), which may
    /// name a file the gate fetches first, such as an RSL license: a
    /// refusal raises from the call that asked for the navigation, and the
    /// page is left on a blank document. The response stays paused
    /// meanwhile.
    ///
    /// # Errors
    ///
    /// The refusal.
    fn judge_document<'a>(&'a self, response: &'a DocumentResponse<'a>) -> DocumentJudgment<'a>;

    /// Whether [`NavigationGate::judge_document`] reads the document's
    /// body: a gate that does not is handed an empty one, and the page
    /// takes no body from the browser for it.
    fn reads_document_body(&self) -> bool;

    /// Judges a 3xx response on a crawl request's own main-frame navigation
    /// before the browser follows it (ADR 0118): enforces `fetch.redirect.max`,
    /// `crawl.handle_statuses`, unfollowed 3xx (`response_not_ok`), and 3xx
    /// `Retry-After` waits.
    fn judge_redirect<'a>(&'a self, _response: &'a RedirectResponse<'a>) -> RedirectJudgment<'a> {
        Box::pin(std::future::ready(RedirectAction::Follow))
    }
}

/// What a page carries for Foxhound (ADR 0087): its navigation gate and its
/// lease check, each empty unless Foxhound set it, the Page check its
/// crawl request's Label declares, which judges the page in place of its
/// Session's (ADR 0093), and the main-content step its Label's
/// `content.extractor` chooses, which `page.formats` reads with over its
/// Session's and its Run's (spec #580). Clones share them.
#[derive(Clone, Debug, Default)]
pub struct PageValue {
    gate: Option<Arc<dyn NavigationGate>>,
    lease: Option<Arc<dyn LeaseCheck>>,
    page_check: Option<PageCheck>,
    extractor: Option<BuiltIn>,
}

impl PageValue {
    /// The value of a page a program opens: no gate, no lease check.
    pub fn empty() -> Self {
        Self::default()
    }

    /// A value whose navigation gate is `gate` and lease check `lease`;
    /// every page that takes it shares them.
    pub fn new(gate: impl NavigationGate + 'static, lease: impl LeaseCheck + 'static) -> Self {
        Self {
            gate: Some(Arc::new(gate)),
            lease: Some(Arc::new(lease)),
            page_check: None,
            extractor: None,
        }
    }

    /// A value carrying only a [`NavigationGate`] (used by a live Spare page
    /// to refuse self-started navigations without holding any attempt's lease,
    /// ADR 0143).
    pub(crate) fn gate_only(gate: impl NavigationGate + 'static) -> Self {
        Self {
            gate: Some(Arc::new(gate)),
            lease: None,
            page_check: None,
            extractor: None,
        }
    }

    /// The same value, its pages judged by `page_check` in place of their
    /// Session's Page check when it is given.
    #[must_use]
    pub fn with_page_check(mut self, page_check: Option<PageCheck>) -> Self {
        self.page_check = page_check;
        self
    }

    /// The Page check that judges its pages in place of their Session's,
    /// when it carries one.
    pub(crate) fn page_check(&self) -> Option<&PageCheck> {
        self.page_check.as_ref()
    }

    /// The same value, its pages' main content read with `extractor` over
    /// their Session's and their Run's `content.extractor` when it is
    /// given.
    #[must_use]
    pub fn with_extractor(mut self, extractor: Option<BuiltIn>) -> Self {
        self.extractor = extractor;
        self
    }

    /// The main-content step its pages read with over their Session's and
    /// their Run's, when it carries one.
    pub(crate) fn extractor(&self) -> Option<BuiltIn> {
        self.extractor
    }

    /// Its navigation gate, when it has one.
    pub(crate) fn gate(&self) -> Option<&Arc<dyn NavigationGate>> {
        self.gate.as_ref()
    }

    /// Its lease check, when it has one.
    pub(crate) fn lease(&self) -> Option<&Arc<dyn LeaseCheck>> {
        self.lease.as_ref()
    }
}

/// A response the engine observed on a page, one a service worker of its
/// Session answered included.
#[derive(Clone, Copy, Debug)]
pub struct ObservedResponse<'a> {
    /// The page whose request got it, so a page a handler opened in its
    /// Session is told from the handler's own (ADR 0110).
    pub page_id: &'a PageId,
    /// The engine's ID for its request's hop, as `PageResponse::request_id`
    /// and `response.body` name it.
    pub request_id: &'a str,
    /// The URL that answered.
    pub url: &'a str,
    /// The request's HTTP method (e.g. `GET`, `POST`).
    pub method: &'a str,
    /// The request's headers, names in lowercase, as the browser reported them.
    pub request_headers: &'a [(String, String)],
    /// The request's decoded body bytes, when it carried one.
    pub request_body: Option<&'a [u8]>,
    /// The browser's resource type in lowercase (e.g. `document`, `image`, `font`).
    pub resource_type: &'a str,
    /// Whether this response belongs to a main-frame document navigation (or one
    /// of its redirect hops), as opposed to a subresource or iframe.
    pub is_main_frame_document: bool,
    /// Whether the response came from the network rather than a browser cache
    /// or service worker.
    pub from_the_network: bool,
    /// The length of its whole body, after any content coding: more than
    /// the observer receives when its byte cap cut it; 0 for a body
    /// unavailable.
    pub body_length: usize,
    /// Its status.
    pub status: u16,
    /// Its HTTP status text.
    pub status_text: &'a str,
    /// Its headers, as the browser gives them.
    pub headers: &'a [(String, String)],
    /// Whether a service worker's fetch handler answered it, from its cache
    /// or its own fetch, as the browser marks it (`fromServiceWorker()`).
    pub from_service_worker: bool,
}

/// What a response observer keeps: the responses whose URLs its patterns
/// match, through the engine's one matcher (ADR 0081), each body up to its
/// byte cap.
#[derive(Clone, Debug)]
pub struct Kept {
    /// The URL patterns.
    pub urls: Vec<UrlPattern>,
    /// The most bytes of each body it receives.
    pub byte_cap: usize,
}

/// Foxhound's response observer (ADR 0110), which Foxhound registers through
/// [`HandlerPages`]; no part of the page's value.
pub trait ResponseObserver: Debug + Send + Sync {
    /// What it keeps, read once when its page opens.
    fn kept(&self) -> Kept;

    /// URL patterns kept only for main-frame document responses and their
    /// redirect hops, read once when its page opens; empty by default.
    fn kept_documents(&self) -> Vec<UrlPattern> {
        Vec::new()
    }

    /// Receives `response` and its `body`, cut at [`Kept::byte_cap`]: none
    /// when the browser no longer held it, or it was past the Run's
    /// `network.max_body_size` or `network.max_decompression_ratio`.
    fn on_response(&self, response: &ObservedResponse<'_>, body: Option<&[u8]>);

    /// Receives one completed or cut `page.request` hop (including redirect
    /// hops) sent through `browser_fetch` on this page, with decoded body
    /// bytes and wire content-encoding/length headers already stripped when
    /// `!truncated`.
    fn on_page_request(
        &self,
        _request: &goodfetch_engine::response_cache::CacheRequest,
        _head: &goodfetch_engine::response_cache::ResponseHead,
        _body: &[u8],
        _truncated: bool,
    ) {
    }
}

/// A registered [`ResponseObserver`], which every page of its Session
/// shares.
#[derive(Clone, Debug)]
pub struct Observer(Arc<dyn ResponseObserver>);

impl Observer {
    /// `observer`, registered.
    pub fn new(observer: impl ResponseObserver + 'static) -> Self {
        Self(Arc::new(observer))
    }

    /// What it keeps, read once when its page opens.
    pub(crate) fn kept(&self) -> Kept {
        self.0.kept()
    }

    /// URL patterns kept only for main-frame document responses and their
    /// redirect hops, read once when its page opens.
    pub(crate) fn kept_documents(&self) -> Vec<UrlPattern> {
        self.0.kept_documents()
    }

    /// Passes it `response` and its `body`, cut at [`Kept::byte_cap`], or
    /// none when it is unavailable.
    pub(crate) fn on_response(&self, response: &ObservedResponse<'_>, body: Option<&[u8]>) {
        self.0.on_response(response, body);
    }

    /// Passes it one completed or cut `page.request` hop.
    pub(crate) fn on_page_request(
        &self,
        request: &goodfetch_engine::response_cache::CacheRequest,
        head: &goodfetch_engine::response_cache::ResponseHead,
        body: &[u8],
        truncated: bool,
    ) {
        self.0.on_page_request(request, head, body, truncated);
    }
}

/// A main-frame document's response on a handler's page, as its document
/// reader reads it at the interception, before the browser renders any of
/// it (ADR 0119).
#[derive(Clone, Copy, Debug)]
pub struct ReadDocument<'a> {
    /// The page.
    pub page_id: &'a PageId,
    /// The browser's ID of its request, as its `PageResponse` names it.
    pub request_id: &'a str,
    /// Whether it is the document of the crawl request the page was opened
    /// for, the first its navigation reached, rather than one of the
    /// handler's own navigations.
    pub own: bool,
    /// The URL that answered.
    pub url: &'a str,
    /// Its status.
    pub status: u16,
    /// Its headers, their names lower-cased, as the site sent them.
    pub headers: &'a [(String, String)],
}

/// How a document reader has the browser read a response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reading {
    /// As it came.
    AsItCame,
    /// The reader needs its body, after any content coding, to say.
    Body,
    /// In the encoding this WHATWG name names: its `Content-Type`'s
    /// charset is set to it for the browser alone, the handler's response
    /// keeping the site's headers.
    Charset(String),
    /// Not at all: its navigation stops at the interception, the page left
    /// on a blank document, so nothing renders or downloads it; the
    /// handler's response keeps the site's status and headers.
    Stop,
    /// Follow a declarative refresh stub at once as a `303 See Other`
    /// redirect to this resolved HTTP(S) URL, keeping `own` armed for the
    /// next hop (ADR 0118).
    Redirect(String),
    /// Fail the navigation at once (e.g. a refresh stub that exceeds
    /// `fetch.redirect.max`) with `message`.
    Abort(String),
}

/// Foxhound's document reader (ADR 0119), which Foxhound registers through
/// [`HandlerPages`]; no part of the page's value. It reads each main-frame
/// document's response of a page it was registered on, a redirect's
/// excepted.
pub trait DocumentReader: Debug + Send + Sync {
    /// How the browser reads `document`: asked first with no `body`, and
    /// once more with it when the first answer was [`Reading::Body`].
    fn read(&self, document: &ReadDocument<'_>, body: Option<&[u8]>) -> Reading;
}

/// The most responses whose site's headers a page keeps for the navigation
/// answering them (STYLE.md: every buffer is bounded).
const SITES_KEPT: usize = 8;

/// The site's own status and headers of a response a document reader had
/// read otherwise, kept for the navigation it answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SiteResponse {
    /// Its headers, their names lower-cased.
    pub(crate) headers: std::collections::BTreeMap<String, String>,
    /// Whether its navigation was stopped, the page holding no document.
    pub(crate) stopped: bool,
}

/// A registered [`DocumentReader`], as one page holds it: whether its next
/// document is its crawl request's own, and the site's responses its
/// navigations answer with.
#[derive(Clone, Debug)]
pub struct Reader {
    inner: Arc<dyn DocumentReader>,
    held: Arc<crate::sync::Mutex<Held>>,
}

/// What a page's [`Reader`] holds between its documents.
#[derive(Debug, Default)]
struct Held {
    /// Whether the page's next document is its crawl request's own.
    own: bool,
    /// The site's own responses the reader had read otherwise, latest last.
    sites: std::collections::VecDeque<(String, SiteResponse)>,
}

impl Reader {
    /// `reader`, registered on one page.
    pub fn new(reader: impl DocumentReader + 'static) -> Self {
        Self {
            inner: Arc::new(reader),
            held: Arc::default(),
        }
    }

    /// The same reader, registered on another page, a popup of this one's.
    pub(crate) fn for_page(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
            held: Arc::default(),
        }
    }

    /// What it holds, for one step.
    fn held(&self) -> crate::sync::MutexGuard<'_, Held> {
        self.held.lock()
    }

    /// Marks the page's next document as its crawl request's own.
    pub(crate) fn expect_own(&self) {
        self.held().own = true;
    }

    /// Whether the page's document now read is its crawl request's own,
    /// which only its first is.
    pub(crate) fn take_own(&self) -> bool {
        std::mem::take(&mut self.held().own)
    }

    /// Asks the reader how the browser reads `document`.
    pub(crate) fn read(&self, document: &ReadDocument<'_>, body: Option<&[u8]>) -> Reading {
        self.inner.read(document, body)
    }

    /// Keeps `site`, the site's own response to the request `request_id`,
    /// for the navigation it answers.
    pub(crate) fn keep(&self, request_id: &str, site: SiteResponse) {
        let mut held = self.held();
        if held.sites.len() == SITES_KEPT {
            held.sites.pop_front();
        }
        held.sites.push_back((request_id.to_owned(), site));
    }

    /// Takes the site's own response to the request `request_id`, when the
    /// reader had it read otherwise.
    pub(crate) fn site(&self, request_id: &str) -> Option<SiteResponse> {
        let mut held = self.held();
        let at = held.sites.iter().position(|(id, _)| id == request_id)?;
        held.sites.remove(at).map(|(_, site)| site)
    }
}

/// A document a Product's fetch tier fetched without the browser, served
/// to a handler as a page (spec #579; ADR 0093): `page.formats` reads it,
/// and the Product answers every other call on it through
/// [`HandlerPages::call`].
#[derive(Clone)]
pub struct ServedDocument {
    /// The Run it was fetched for, on whose blocking owner it is read.
    pub run: Arc<BrowserRun>,
    /// Its URL, after redirects.
    pub url: ParsedUrl,
    /// Its base URL.
    pub base_url: ParsedUrl,
    /// Its HTML, decoded: a UTF-8 body read in place, the bytes its fetch
    /// kept, shared by every reader of it rather than copied (issue 2187).
    pub html: ByteString,
    /// The main-content step its crawl request's Label chooses with
    /// `content.extractor`, over its Run's; none when the Label leaves it
    /// to the Run.
    pub extractor: Option<BuiltIn>,
    /// Its untouched tree, kept for the attempt while a handler reads it
    /// ([`KeptTree`]): `page.formats` reads a copy of it, never a parse of
    /// `html`. None for a page no handler reads, whose formats parse
    /// `html`.
    pub tree: Option<KeptTree>,
    /// Its formats, read ahead in its hand-off to the analysis pool
    /// ([`ServedFormatsAhead`]): `page.formats` answers a call asking for
    /// them from these, with no read of its own. None when nothing read
    /// them ahead.
    pub formats: Option<Arc<dyn FormatsReadAhead>>,
    /// The `page.formats` fields ADR 0047's extraction-side removal took
    /// elements out of across this document's reads (issue 1637).
    pub removed_fields: Arc<RemovedFieldsSlot>,
}

/// Borrowed served document text and URLs passed to [`ServedFormatsAhead::read`].
#[derive(Clone, Copy, Debug)]
pub struct ServedDocumentSlice<'a> {
    /// Decoded HTML document bytes.
    pub html: &'a ByteString,
    /// Document URL.
    pub url: &'a ParsedUrl,
    /// Effective base URL.
    pub base_url: &'a ParsedUrl,
}

/// How the formats of a Run's served documents are read ahead, as
/// `page.formats` reads them, in each document's one hand-off to the
/// analysis pool, before its tree goes to its Page signature (issue 2189),
/// made by [`BrowserPages::served_formats`].
pub trait ServedFormatsAhead: Send + Sync {
    /// The formats of `document`, read on a copy of its untouched tree `kept`,
    /// which stays as it was, else on a parse of `document.html`, counted on
    /// `work`.
    fn read(
        &self,
        document: ServedDocumentSlice<'_>,
        kept: Option<&ParsedHtml>,
        work: &CountedWork,
    ) -> Arc<dyn FormatsReadAhead>;
}

/// The formats a [`ServedFormatsAhead`] read of one served document, and
/// what its rules did, which `page.formats` answers a call asking for the
/// same request with.
pub trait FormatsReadAhead: Send + Sync {
    /// Its formats, when they are those `request` names.
    fn answers(&self, request: FormatsRequest) -> Option<&PageFormats>;

    /// The Provenance entry of its read, for the page `page_id`, when its
    /// rules ran.
    fn entry(&self, page_id: &PageId) -> Option<Value>;

    /// The `page.formats` fields ADR 0047's removal took elements out of
    /// when reading these formats (issue 1637).
    fn removed_fields(&self) -> RemovedFields {
        RemovedFields::EMPTY
    }
}

impl Debug for ServedDocument {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServedDocument")
            .field("run", self.run.identity.id())
            .field("url", &self.url)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

/// The seam through which a Product sets what the pages it hands to
/// handlers carry, asked as each page of the Session `session` of the Run
/// `run` opens for `opening`, so each attempt's own page and each page its
/// handler opens naming that attempt take that attempt's value, while a
/// program's own page takes none (ADR 0087; #2288).
pub trait HandlerPages: Send + Sync {
    /// The page's value.
    fn value(&self, run: &RunId, session: &SessionId, opening: PageOpening<'_>) -> PageValue;

    /// The page's response observer, when one is registered.
    fn observer(
        &self,
        run: &RunId,
        session: &SessionId,
        opening: PageOpening<'_>,
    ) -> Option<Observer>;

    /// The page's document reader, when one is registered: the
    /// interception settings ADR 0119 sets on a handler's page, no part of
    /// its value. None by default, as on every page a program opens.
    fn reader(&self, run: &RunId, session: &SessionId, opening: PageOpening<'_>) -> Option<Reader> {
        let _ = (run, session, opening);
        None
    }

    /// The Label-scoped Session settings (such as `secrets.placeholders`,
    /// ADRs 0092 and 0093) that a crawl's Label hands to the Sessions opened
    /// for its requests, over the Run's settings and beneath a Session's own.
    /// Empty by default.
    fn session_settings(
        &self,
        run: &RunId,
        session: &SessionId,
        opening: PageOpening<'_>,
    ) -> Values {
        let _ = (run, session, opening);
        Values::default()
    }

    /// Secret placeholder headers returned by a crawl request's
    /// `before_request` Hooks (ADRs 0092 and 0104), to be bound and checked at
    /// every hop of the request's browser navigation. Empty by default.
    fn own_secret_headers(
        &self,
        run: &RunId,
        session: &SessionId,
        opening: PageOpening<'_>,
    ) -> BTreeMap<String, SecretHeader> {
        let _ = (run, session, opening);
        BTreeMap::new()
    }

    /// The document the page `page_id` serves, when a fetch tier opened it
    /// from a document rather than in a browser; none by default.
    fn document(&self, page_id: &PageId) -> Option<Arc<ServedDocument>> {
        let _ = page_id;
        None
    }

    /// Whether a call may enclose the calls on its pages, such as a crawl
    /// handler's (ADR 0080): only then does a cancellable page call look
    /// for an enclosing call's end, so a Product whose pages no call
    /// encloses, as Collie's, pays nothing for it. False by default.
    fn encloses_calls(&self) -> bool {
        false
    }

    /// The end of the call enclosing the calls on the page `page_id`, when
    /// a fetch tier serves that page from a document and a call encloses
    /// its handler, such as a crawl handler under `timeout.handler` (ADR
    /// 0080); none by default. A browser page's is its value's lease's
    /// ([`LeaseCheck::enclosing`]).
    fn enclosing(&self, page_id: &PageId) -> Option<Enclosing> {
        let _ = page_id;
        None
    }

    /// The answer to the call `operation`, its params `params` as its
    /// handler's type read them, on the page `page_id`, when a fetch tier
    /// serves that page from a document and answers the call itself:
    /// served, escalated or refused (ADR 0093); `None` lets the page crate
    /// answer it, as it answers `page.formats` from
    /// [`HandlerPages::document`], and answers params that did not read.
    /// It reads no params of its own, so the call decodes them once (ADR
    /// 0140's E1). None by default.
    fn call(
        &self,
        page_id: &PageId,
        operation: &'static str,
        params: ReadParams<'_>,
        context: &CallContext,
    ) -> Option<GuardAnswer> {
        let _ = (page_id, operation, params, context);
        None
    }

    /// Takes the handle through which the Product opens browser pages for
    /// its handlers itself, given once as the engine is composed; ignored
    /// by default.
    fn opened(&self, pages: Arc<dyn BrowserPages>) {
        let _ = pages;
    }
}

/// The seam of an engine that hands no pages to handlers, Collie's: every
/// page's value is empty and none registers an observer.
#[derive(Clone, Copy, Debug, Default)]
pub struct ProgramPages;

impl HandlerPages for ProgramPages {
    fn value(&self, _run: &RunId, _session: &SessionId, _opening: PageOpening<'_>) -> PageValue {
        PageValue::empty()
    }

    fn observer(
        &self,
        _run: &RunId,
        _session: &SessionId,
        _opening: PageOpening<'_>,
    ) -> Option<Observer> {
        None
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use goodfetch_engine::CallError;
    use goodfetch_protocol::jsonrpc::ProtocolFailure;

    use super::{FetchedBody, FinishedBody, Opening, PendingBody, PendingBodyDriver};
    use crate::sync::{AtomicBool, AtomicU64, Ordering};

    #[derive(Default)]
    struct PendingSpy {
        reads: AtomicU64,
        aborts: AtomicU64,
        dropped_unread: AtomicBool,
    }

    struct ScriptedPendingDriver {
        outcome: Option<Result<FinishedBody, CallError>>,
        spy: Arc<PendingSpy>,
    }

    impl ScriptedPendingDriver {
        fn pending(outcome: Result<FinishedBody, CallError>) -> (PendingBody, Arc<PendingSpy>) {
            let spy = Arc::new(PendingSpy::default());
            let driver = Self {
                outcome: Some(outcome),
                spy: Arc::clone(&spy),
            };
            (PendingBody::new(Box::new(driver)), spy)
        }
    }

    impl PendingBodyDriver for ScriptedPendingDriver {
        fn read(mut self: Box<Self>) -> Opening<'static, Result<FinishedBody, CallError>> {
            self.spy.reads.fetch_add(1, Ordering::AcqRel);
            let outcome = self
                .outcome
                .take()
                .expect("invariant: scripted pending driver read at most once");
            Box::pin(async move { outcome })
        }

        fn abort(mut self: Box<Self>) -> Opening<'static, ()> {
            self.spy.aborts.fetch_add(1, Ordering::AcqRel);
            let _ = self.outcome.take();
            Box::pin(async {})
        }
    }

    impl Drop for ScriptedPendingDriver {
        fn drop(&mut self) {
            if self.outcome.is_some() {
                self.spy.dropped_unread.store(true, Ordering::Release);
            }
        }
    }

    #[test]
    fn pending_body_reads_terminal_whole_cut_and_error_outcomes() {
        let rt = goodfetch_runtime::current_thread()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let (whole, whole_spy) =
                ScriptedPendingDriver::pending(Ok(FinishedBody::Whole(b"<p>paused</p>".to_vec())));
            let got = whole.read().await.expect("whole pending read succeeds");
            assert_eq!(got, FinishedBody::Whole(b"<p>paused</p>".to_vec()));
            assert!(matches!(
                FetchedBody::from(got),
                FetchedBody::Whole(ref bytes) if bytes == b"<p>paused</p>"
            ));
            assert_eq!(whole_spy.reads.load(Ordering::Acquire), 1);
            assert_eq!(whole_spy.aborts.load(Ordering::Acquire), 0);
            assert!(!whole_spy.dropped_unread.load(Ordering::Acquire));

            let (cut, cut_spy) = ScriptedPendingDriver::pending(Ok(FinishedBody::Cut {
                received: 5,
                expected: Some(50),
            }));
            let got_cut = cut.read().await.expect("cut pending read succeeds");
            assert_eq!(
                got_cut,
                FinishedBody::Cut {
                    received: 5,
                    expected: Some(50),
                }
            );
            assert!(matches!(
                FetchedBody::from(got_cut),
                FetchedBody::Cut {
                    received: 5,
                    expected: Some(50)
                }
            ));
            assert_eq!(cut_spy.reads.load(Ordering::Acquire), 1);
            assert_eq!(cut_spy.aborts.load(Ordering::Acquire), 0);
            assert!(!cut_spy.dropped_unread.load(Ordering::Acquire));

            let (errored, err_spy) = ScriptedPendingDriver::pending(Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "browser body decode failed",
            )));
            let err = errored.read().await.expect_err("read error propagates");
            assert_eq!(err.message(), "browser body decode failed");
            assert_eq!(err_spy.reads.load(Ordering::Acquire), 1);
            assert_eq!(err_spy.aborts.load(Ordering::Acquire), 0);
            assert!(!err_spy.dropped_unread.load(Ordering::Acquire));
        });
    }

    #[test]
    fn pending_body_abort_and_unread_drop_cleanup_without_reading() {
        let rt = goodfetch_runtime::current_thread()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let (aborted, abort_spy) =
                ScriptedPendingDriver::pending(Ok(FinishedBody::Whole(b"never-read".to_vec())));
            aborted.abort().await;
            assert_eq!(abort_spy.reads.load(Ordering::Acquire), 0);
            assert_eq!(abort_spy.aborts.load(Ordering::Acquire), 1);
            assert!(!abort_spy.dropped_unread.load(Ordering::Acquire));

            let (dropped, drop_spy) =
                ScriptedPendingDriver::pending(Ok(FinishedBody::Whole(b"dropped-unread".to_vec())));
            drop(dropped);
            assert_eq!(drop_spy.reads.load(Ordering::Acquire), 0);
            assert_eq!(drop_spy.aborts.load(Ordering::Acquire), 0);
            assert!(drop_spy.dropped_unread.load(Ordering::Acquire));
        });
    }
}
