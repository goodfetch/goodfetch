//! Served-page lifecycle registry, per-attempt ownership guards, browser-read
//! state, and `discovered_api` replay cursor (ADRs 0020, 0093, 0110, 0119,
//! 0143 and 0148).
//!
//! Size: one concern — [`Served`] and the single-lock per-attempt / per-page
//! tables it owns (`Tables`, `PageState`, `AttemptKey`, `AttemptPages`,
//! `ServedPage`, `LightPage`, `BrowserRead`, and `ReplayCursor`), kept in one
//! module so every table invariant, lock-on-drop reclamation path, and
//! encapsulated mutation stays under one owner.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bytes::Bytes;
use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::home::Home;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError, ParsedUrl};
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::page_value::{BrowserPages, ReleaseOptions, ServedDocument, SparePageMode};
use goodfetch_page::url_pattern::UrlPattern;
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_BROWSER_PAGE_REUSE, CRAWL_BROWSER_SPARE_PAGE, CRAWL_BROWSER_SPARE_PAGE_IDLE,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::provenance::{CertificateExceptionMark, EncodingProvenance};
use goodfetch_protocol::page::{
    BodyHandle, DEFAULT_TEST_ID_ATTRIBUTE, LOCATOR_TEST_ID_ATTRIBUTE, PageAttempt, PageId,
    PageResponse, ResponseRedirect, SessionId,
};
use goodfetch_protocol::run::RunId;
use tokio::sync::oneshot;
use url::Url;

use super::decoding::{Classified, Opened, PageFacts};
use super::http_tier::{BuiltError, HttpTier};
use super::provenance::{blocked, classifies_blocks, mark, page_response};
use super::selected_doc::SelectedDocument;
use crate::cached;
use crate::chain::Redirected;
use crate::charset::Read;
use crate::choice::{TierChoice, Unserved, unserved};
use crate::discovered_api::{Plan, Replay};
use crate::document::{Matched, SelectorInvalid};
use crate::driver::Transport;
use crate::gate::HandOver;
use crate::kept_responses::KeptResponses;
use crate::light_browser::{LightBrowser, LightSession};
use crate::pending_bytes::{AttemptBytes, PendingBytesGuard};
use crate::sync::{AsyncMutex, Mutex, MutexGuard};
use crate::transports::{BridgeUpstream, LocalSource};
use crate::untouched;
use crate::use_signals::UseSignals;

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// Shared state backing [`super::FetchTiers`]: open served pages, live attempt
/// hand-overs, browser-page hook, Lightpanda sessions/pages, and optional
/// in-memory test/benchmark transport override.
#[derive(Default)]
pub(in crate::tiers) struct Served {
    /// Single table lock guarding live crawl attempts and unified per-`PageId`
    /// state across served document pages, live `light_browser` pages, and
    /// browser-read tracking entries.
    tables: Mutex<Tables>,
    /// How the browser tier opens Collie's pages, which the page crate
    /// hands over once the engine is composed.
    browser: OnceLock<Arc<dyn BrowserPages>>,
    /// Set when an in-memory scripted [`BrowserPages`] adapter was registered
    /// explicitly via [`super::FetchTiers::open_scripted_browser`], distinct
    /// from `goodfetch-page`'s real browser adapter registered during engine
    /// composition when an in-memory [`Transport`] override is also active.
    scripted_browser: OnceLock<()>,
    /// The light-browser tier's Lightpanda build, prepared at its first
    /// run (ADR 0020), and one running `lightpanda serve` per Session (issue
    /// 1653).
    light: LightBrowser,
    /// What every Run's HTTP tier sends its hops with in place of reqwest:
    /// the fetch tiers' test seam (ADR 0129's primitive), which a
    /// benchmark fills with pages served from memory (ADR 0134); `None` in
    /// every Product.
    transport: Option<Arc<dyn Transport>>,
}

/// An out-of-process Lightpanda session and its open-page slot permit, held
/// while a live `light_browser` page is open.
pub(super) struct LiveLightSession {
    pub(super) session: Arc<LightSession>,
    /// Held until `close_light` finishes closing the target in Lightpanda.
    pub(super) _permit: tokio::sync::OwnedSemaphorePermit,
}

/// A live or scripted `light_browser` page tracked by [`Served`].
pub(super) struct LightPage {
    choice: TierChoice,
    escalated: Option<&'static str>,
    http: HttpTier,
    hand_over: Arc<HandOver>,
    bodies: BTreeMap<String, BodyHandle>,
    requests: u64,
    live: Option<LiveLightSession>,
}

/// Whether `crawl.browser.page_reuse` is enabled for `run` (ADR 0143).
pub(super) fn page_reuse_enabled(run: &RunIdentity) -> bool {
    run.settings()
        .is_none_or(|settings| settings.resolved().get::<bool>(&CRAWL_BROWSER_PAGE_REUSE))
}

/// Computes [`ReleaseOptions`] from `run`'s `crawl.browser.*` settings and
/// whether the attempt ended cleanly (ADR 0143; #2182).
pub(super) fn release_options(run: &RunIdentity, healthy: bool) -> ReleaseOptions {
    let Some(settings) = run.settings() else {
        return ReleaseOptions {
            healthy,
            ..ReleaseOptions::default()
        };
    };
    release_options_from_resolved(settings.resolved(), healthy)
}

/// Computes [`ReleaseOptions`] from a resolved settings snapshot (ADR 0143).
pub(super) fn release_options_from_resolved(resolved: &Resolved, healthy: bool) -> ReleaseOptions {
    let reuse = resolved.get::<bool>(&CRAWL_BROWSER_PAGE_REUSE);
    let spare_page = match resolved.get::<&str>(&CRAWL_BROWSER_SPARE_PAGE) {
        "blank" => SparePageMode::Blank,
        _ => SparePageMode::Live,
    };
    let idle_timeout = resolved.get::<Option<Duration>>(&CRAWL_BROWSER_SPARE_PAGE_IDLE);
    ReleaseOptions {
        reuse,
        healthy,
        spare_page,
        idle_timeout,
    }
}

/// The `goodfetch-page` Session ID backing a crawl pool Session's Lightpanda
/// server, kept distinct from the pool Session's Chromium Session ID so both
/// can coexist during sampling and escalation.
pub(super) fn light_session_id(pooled: &SessionId) -> SessionId {
    SessionId(format!("{}.light", pooled.0))
}

/// What the document reader learned of one browser page's documents.
#[derive(Clone, Default)]
pub(in crate::tiers) struct BrowserRead {
    /// The type of its crawl request's own document, when its Label does
    /// not take it: its request ends `skipped`.
    refused: Option<String>,
    /// The encoding its crawl request's own document was read in, and
    /// where that came from; none when only the browser's guess read it.
    own: Option<Read>,
    /// While the page holds no document: what its response was.
    not_document: Option<NotDocument>,
    /// Replaced main-document response body set by an `after_response` Hook
    /// (`{ body }`, ADR 0104), served by `response.body` in place of CDP's
    /// original network bytes.
    replaced_body: Option<ReplacedBody>,
    /// The URL of the last main-frame document it reached, its own or a
    /// later one a script or the handler navigated to.
    ended_at: Option<String>,
    /// Kept responses collected for this browser page's attempt, so
    /// `response.body` serves them (ADRs 0110 and 0121).
    kept_responses: Option<(KeptResponses, Arc<BrowserRun>)>,
}

/// Call-dispatch parts extracted from [`BrowserRead`].
pub(in crate::tiers) struct BrowserCallParts {
    pub(in crate::tiers) not_document: Option<NotDocument>,
    pub(in crate::tiers) replaced_body: Option<ReplacedBody>,
    pub(in crate::tiers) kept_responses: Option<(KeptResponses, Arc<BrowserRun>)>,
}

impl BrowserRead {
    pub(in crate::tiers) fn into_call_parts(self) -> BrowserCallParts {
        BrowserCallParts {
            not_document: self.not_document,
            replaced_body: self.replaced_body,
            kept_responses: self.kept_responses,
        }
    }

    fn belongs_to_run(&self, run_id: &RunId) -> bool {
        self.kept_responses
            .as_ref()
            .is_some_and(|(_, run)| run.identity.id() == run_id)
            || self
                .not_document
                .as_ref()
                .is_some_and(|doc| doc.run.identity.id() == run_id)
            || self
                .replaced_body
                .as_ref()
                .is_some_and(|replaced| replaced.run.identity.id() == run_id)
    }
}

/// A main-document response body replaced by an `after_response` Hook on a
/// live browser page (ADR 0104).
#[derive(Clone)]
pub(in crate::tiers) struct ReplacedBody {
    request_id: String,
    body: Bytes,
    document_encoding: Option<String>,
    content_type: Option<String>,
    run: Arc<BrowserRun>,
}

/// Parts needed to store a [`ReplacedBody`] in the Run's folder.
pub(in crate::tiers) struct ReplacedBodyStore {
    pub(in crate::tiers) run: Arc<BrowserRun>,
    pub(in crate::tiers) request_id: String,
    pub(in crate::tiers) body: Bytes,
    pub(in crate::tiers) document_encoding: Option<String>,
    pub(in crate::tiers) content_type: Option<String>,
}

impl ReplacedBody {
    pub(in crate::tiers) fn matches_request(&self, request_id: &str) -> bool {
        self.request_id == request_id
    }

    pub(in crate::tiers) fn into_store_parts(self) -> ReplacedBodyStore {
        ReplacedBodyStore {
            run: self.run,
            request_id: self.request_id,
            body: self.body,
            document_encoding: self.document_encoding,
            content_type: self.content_type,
        }
    }
}

/// A response a browser page holds instead of a document.
#[derive(Clone)]
pub(in crate::tiers) struct NotDocument {
    /// Its MIME essence.
    content_type: String,
    /// The response's raw `Content-Type` header value, if present, preserved
    /// for ADR 0119 `BodyHandle.encoding` resolution.
    content_type_header: Option<String>,
    /// The browser's ID of its request, by which `response.body` asks.
    request_id: String,
    /// Its body, after any content coding.
    body: Bytes,
    /// Optional forced encoding from `fetch.encoding` when this is the crawl
    /// request's own response.
    forced_encoding: Option<&'static Encoding>,
    /// The Run its body is stored in once `response.body` asks.
    run: Arc<BrowserRun>,
    /// Unified selected non-HTML document state when this is the crawl
    /// request's own response and its Label explicitly named its exact MIME
    /// essence in `crawl.content_types`.
    selected_doc: Option<SelectedDocument>,
}

/// Parts needed to store a [`NotDocument`] body in the Run's folder.
pub(in crate::tiers) struct NotDocumentStore {
    pub(in crate::tiers) run: Arc<BrowserRun>,
    pub(in crate::tiers) request_id: String,
    pub(in crate::tiers) body: Bytes,
    pub(in crate::tiers) content_type_header: Option<String>,
}

impl NotDocument {
    pub(in crate::tiers) fn new(
        content_type: String,
        content_type_header: Option<String>,
        request_id: String,
        body: Bytes,
        forced_encoding: Option<&'static Encoding>,
        run: Arc<BrowserRun>,
        selected_doc: Option<SelectedDocument>,
    ) -> Self {
        Self {
            content_type,
            content_type_header,
            request_id,
            body,
            forced_encoding,
            run,
            selected_doc,
        }
    }

    pub(in crate::tiers) fn content_type(&self) -> &str {
        &self.content_type
    }

    pub(in crate::tiers) fn selected_doc(&self) -> Option<&SelectedDocument> {
        self.selected_doc.as_ref()
    }

    pub(in crate::tiers) fn matches_request(&self, request_id: &str) -> bool {
        self.request_id == request_id
    }

    pub(in crate::tiers) fn into_store_parts(self) -> NotDocumentStore {
        NotDocumentStore {
            run: self.run,
            request_id: self.request_id,
            body: self.body,
            content_type_header: self.content_type_header,
        }
    }
}

/// Snapshot of a live `light_browser` page's call-dispatch inputs.
pub(in crate::tiers) struct LightCall {
    pub choice: TierChoice,
    pub escalated: Option<&'static str>,
    pub http: HttpTier,
    pub hand_over: Arc<HandOver>,
    pub stored_body: Option<BodyHandle>,
}

/// Unified call-dispatch snapshot for one tracked page in [`Served`].
pub(in crate::tiers) enum PageCall {
    /// A served document-tier page (`http`, `browser_fetch`, `discovered_api`,
    /// or in-memory `light_browser`).
    Document(Arc<ServedPage>),
    /// A live `light_browser` page, optionally carrying browser-read state.
    Light {
        call: Box<LightCall>,
        browser: Option<Box<BrowserRead>>,
    },
    /// A browser-tier page carrying recorded browser-read state.
    Browser(Box<BrowserRead>),
}

/// Next step yielded by [`ReplayCursor::next_call`].
pub(in crate::tiers) enum CursorNext {
    Call(Url),
    Exhausted,
    Broken,
    Failed(CallError),
}

/// Serialized progress of replaying a `discovered_api` page's current document.
pub(in crate::tiers) struct ReplayCursor {
    state: CursorState,
}

enum CursorState {
    Active {
        replay: Box<Replay>,
        /// The call already pulled from `replay.next_call()` whose fetch or
        /// delivery has not completed yet. Kept on the cursor so dropping
        /// `step_one` mid-await leaves it available for the next read to retry
        /// without advancing `replay` into `end_series()`.
        in_flight: Option<Url>,
    },
    Exhausted,
    Broken,
    Failed(CallError),
}

impl ReplayCursor {
    /// Starts a cursor for `initial` (`None` when the document URL did not
    /// parse, treated as exhausted).
    pub(in crate::tiers) fn new(initial: Option<Replay>) -> Self {
        Self {
            state: match initial {
                Some(replay) => CursorState::Active {
                    replay: Box::new(replay),
                    in_flight: None,
                },
                None => CursorState::Exhausted,
            },
        }
    }

    pub(in crate::tiers) fn reset(&mut self, replay: Replay) {
        self.state = CursorState::Active {
            replay: Box::new(replay),
            in_flight: None,
        };
    }

    /// Returns the next (or retried in-flight) call URL, or the cursor's
    /// terminal state.
    pub(in crate::tiers) fn next_call(&mut self) -> CursorNext {
        match &mut self.state {
            CursorState::Active { replay, in_flight } => {
                if let Some(call) = in_flight.clone() {
                    CursorNext::Call(call)
                } else if let Some(call) = replay.next_call() {
                    *in_flight = Some(call.clone());
                    CursorNext::Call(call)
                } else {
                    self.state = CursorState::Exhausted;
                    CursorNext::Exhausted
                }
            }
            CursorState::Exhausted => CursorNext::Exhausted,
            CursorState::Broken => CursorNext::Broken,
            CursorState::Failed(error) => CursorNext::Failed(error.clone()),
        }
    }

    /// Records a successfully delivered JSON response for the in-flight call.
    pub(in crate::tiers) fn mark_answered(&mut self, json: &serde_json::Value) {
        if let CursorState::Active { replay, in_flight } = &mut self.state {
            *in_flight = None;
            replay.answered(json);
        }
    }

    /// Handles a non-terminal call failure; returns `true` when the series can
    /// end cleanly and replay continues, `false` when the cursor is now broken.
    pub(in crate::tiers) fn mark_call_failure(&mut self) -> bool {
        if let CursorState::Active { replay, in_flight } = &mut self.state
            && replay.can_end_on_failure()
        {
            *in_flight = None;
            replay.failed();
            return true;
        }
        self.state = CursorState::Broken;
        false
    }

    pub(in crate::tiers) fn mark_failed(&mut self, error: CallError) {
        self.state = CursorState::Failed(error);
    }

    pub(in crate::tiers) fn mark_broken(&mut self) {
        self.state = CursorState::Broken;
    }
}

/// Replay state returned to `calls::replayed::replay` on a navigation.
pub(in crate::tiers) type NavigationReplay = (
    Plan,
    Option<KeptResponses>,
    Arc<AsyncMutex<ReplayCursor>>,
    Arc<BrowserRun>,
);

/// Replay state returned to `calls::replayed::kept_response(s)`.
pub(in crate::tiers) type KeptReplayState = (
    KeptResponses,
    Arc<AsyncMutex<ReplayCursor>>,
    Arc<BrowserRun>,
);

impl Served {
    pub(super) fn with_transport(transport: Arc<dyn Transport>) -> Self {
        Self {
            transport: Some(transport),
            ..Self::default()
        }
    }

    pub(super) fn has_transport_override(&self) -> bool {
        self.transport.is_some()
    }

    pub(super) fn transport_override(&self) -> Option<Arc<dyn Transport>> {
        self.transport.clone()
    }

    pub(super) fn build_http_tier<'a>(
        &'a self,
        run: &'a Arc<BrowserRun>,
        context: &'a CallContext,
        settings: &'a Resolved,
        local: Option<LocalSource>,
    ) -> impl std::future::Future<Output = Result<HttpTier, BuiltError>> + 'a {
        HttpTier::build(
            self.browser.get(),
            self.transport.as_ref(),
            run,
            context,
            settings,
            local,
        )
    }

    pub(super) fn browser(&self) -> Option<&Arc<dyn BrowserPages>> {
        self.browser.get()
    }

    pub(super) fn set_browser(&self, pages: Arc<dyn BrowserPages>) {
        // A second composition of the same value keeps the first's pages.
        let _ = self.browser.set(pages);
    }

    pub(super) fn set_scripted_browser(&self, pages: Arc<dyn BrowserPages>) {
        if self.browser.set(pages).is_ok() {
            let _ = self.scripted_browser.set(());
        }
    }

    pub(super) fn has_scripted_browser(&self) -> bool {
        self.scripted_browser.get().is_some()
    }

    pub(super) async fn open_light_session(
        &self,
        run: &RunIdentity,
        pooled: &SessionId,
        home: &Home,
        pinned_by: &PinnedBy,
        upstream: BridgeUpstream,
    ) -> Result<Arc<LightSession>, CallError> {
        let prepared = self.light.prepared(run, home, pinned_by).await?;
        self.light
            .session(run, pooled, &prepared.executable, upstream)
            .await
    }

    pub(super) fn retire_light(&self, run_id: &RunId, pooled: &SessionId) {
        self.light.retire(run_id, pooled);
    }

    fn register_own_hand_over(
        &self,
        lookup: BorrowedAttemptKey<'_>,
        hand_over: Arc<HandOver>,
    ) -> Option<(AttemptKey, u64)> {
        let mut tables = lock(&self.tables);
        let key = tables
            .attempts
            .get_key_value(lookup.as_lookup())
            .map(|(key, _)| key.clone())?;
        let slot = tables.attempts.get_mut(&key)?;
        let token = slot.next_own_token;
        slot.next_own_token += 1;
        slot.own_hand_overs.push((token, hand_over));
        Some((key, token))
    }

    fn unregister_own_hand_over_on_drop(&self, key: &AttemptKey, token: u64) {
        if let Some(mut tables) = self.tables.lock_on_drop()
            && let Some(entry) = tables.attempts.get_mut(key)
        {
            entry.own_hand_overs.retain(|(active, _)| *active != token);
        }
    }

    /// Registers one crawl attempt under `(RunId, crawl_request_id, lease_epoch)`
    /// and returns the [`AttemptPages`] guard that owns every page opened for it
    /// until dropped.
    pub(super) fn register_attempt(self: &Arc<Self>, hand_over: Arc<HandOver>) -> AttemptPages {
        let key = AttemptKey::from_hand_over(&hand_over);
        let run = Arc::clone(hand_over.run());
        let attempt_bytes = hand_over.attempt_bytes.clone();
        lock(&self.tables).attempts.insert(
            key.clone(),
            AttemptEntry {
                hand_over,
                next_own_token: 0,
                own_hand_overs: Vec::new(),
                owned_pages: BTreeSet::new(),
            },
        );
        AttemptPages {
            served: Arc::clone(self),
            key,
            run,
            attempt_bytes,
        }
    }

    /// Live entry counts across [`Served`]'s per-attempt and per-page tables.
    pub(super) fn table_counts(&self) -> TableCounts {
        let tables = lock(&self.tables);
        let mut counts = TableCounts {
            handed: tables.attempts.len(),
            by_attempt: tables.attempts.len(),
            ..TableCounts::default()
        };
        for state in tables.pages.values() {
            match state {
                PageState::Document(doc) => {
                    counts.open += 1;
                    counts.encodings += 1;
                    if !doc.links.is_empty() {
                        counts.links += 1;
                    }
                    if doc.use_signals != UseSignals::default() {
                        counts.use_signals += 1;
                    }
                    if doc.replay.is_some() {
                        counts.replays += 1;
                    }
                    if doc.pending_bytes.is_some() {
                        counts.pending_bytes += 1;
                    }
                }
                PageState::Light(entry) => {
                    counts.light_pages += 1;
                    if entry.browser.is_some() {
                        counts.browser += 1;
                    }
                    if entry.own_browser {
                        counts.own_browser_owners += 1;
                    }
                    if entry.pending_bytes.is_some() {
                        counts.pending_bytes += 1;
                    }
                }
                PageState::Browser(entry) => {
                    if entry.read.is_some() {
                        counts.browser += 1;
                    }
                    if entry.own_browser {
                        counts.own_browser_owners += 1;
                    }
                    if entry.pending_bytes.is_some() {
                        counts.pending_bytes += 1;
                    }
                }
            }
        }
        counts
    }

    /// Inserts a newly opened document-tier page and binds it to its owning
    /// attempt.
    pub(super) fn open_served_page(
        &self,
        (tier, choice, hand_over): (&HttpTier, &TierChoice, &Arc<HandOver>),
        opened: Opened,
        (url, status, headers, body): (&Url, u16, crate::headers::Headers, Bytes),
        (escalated, certificate_exception, origin, observed_at, forwarded): (
            Option<&'static str>,
            Option<CertificateExceptionMark>,
            Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
            Option<std::time::SystemTime>,
            bool,
        ),
        (redirects, deferred_cache, body_guard): (
            Vec<Redirected>,
            cached::DeferredStores,
            Option<PendingBytesGuard>,
        ),
    ) -> PageId {
        let super::decoding::OpenedParts {
            document,
            not_document,
            encoding,
            read,
            links,
            use_signals,
            untouched,
            classified,
            response,
        } = opened.into_parts();
        let mut tables = lock(&self.tables);
        tables.next += 1;
        let page_id = PageId(format!("document-{}", tables.next));
        let request_id = format!("{}-response", page_id.0);
        let mut response = match response {
            Some(mut response) => {
                response.request_id = request_id;
                response
            }
            None => page_response(url, status, headers, request_id),
        };
        response.encoding = read.map(|read| read.encoding.name().to_owned());
        response.redirect_chain = redirects
            .iter()
            .map(|hop| ResponseRedirect {
                url: hop.from.to_string(),
                status: hop.status,
                refresh: hop.refresh,
            })
            .collect();
        let declared_charset = response
            .headers
            .get("content-type")
            .and_then(|header| goodfetch_encoding::content_type(header).1)
            .map(str::to_owned);
        let selected_doc = not_document.as_deref().and_then(|essence| {
            SelectedDocument::maybe_new(
                essence,
                &hand_over.content_types,
                document.url.as_str(),
                &body,
                declared_charset,
                hand_over.encoding,
                &document.run,
            )
        });
        let page = Arc::new(ServedPage {
            history: vec![document.url.as_str().to_owned()],
            at: 0,
            document,
            status,
            http: tier.clone(),
            choice: choice.clone(),
            escalated,
            requests: 0,
            bodies: BTreeMap::new(),
            not_document,
            selected_doc,
            read,
            untouched,
            classified,
            own: Some((response, body)),
            certificate_exception,
            origin,
            observed_at,
            forwarded,
            hand_over: Arc::clone(hand_over),
            redirects: redirects.into(),
            pending_cache: deferred_cache,
        });
        tables.pages.insert(
            page_id.clone(),
            PageState::Document(DocumentPage {
                page,
                links,
                use_signals,
                encoding,
                replay: None,
                pending_bytes: body_guard,
            }),
        );
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        if let Some(attempt) = tables.attempts.get_mut(lookup.as_lookup()) {
            attempt.owned_pages.insert(page_id.clone());
        }
        page_id
    }

    /// Registers a newly opened `light_browser` page and links it to its
    /// owning attempt, preserving any browser-read or ownership state already
    /// recorded on `page_id`.
    pub(super) fn register_light_page(
        &self,
        page_id: &PageId,
        choice: &TierChoice,
        http: HttpTier,
        hand_over: &Arc<HandOver>,
        live: Option<LiveLightSession>,
    ) {
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let light = Box::new(LightPage {
            choice: choice.clone(),
            escalated: None,
            http,
            hand_over: Arc::clone(hand_over),
            bodies: BTreeMap::new(),
            requests: 0,
            live,
        });
        let replaced = {
            let mut tables = lock(&self.tables);
            let owner = tables
                .attempts
                .get_key_value(lookup.as_lookup())
                .map(|(key, _)| key.clone());
            if let Some(key) = &owner
                && let Some(attempt) = tables.attempts.get_mut(key)
            {
                attempt.owned_pages.insert(page_id.clone());
            }
            match tables.pages.remove(page_id) {
                Some(PageState::Browser(entry)) => {
                    tables.pages.insert(
                        page_id.clone(),
                        PageState::Light(LightEntry {
                            light,
                            browser: entry.read,
                            own_browser: entry.own_browser,
                            owner: owner.or(entry.owner),
                            pending_bytes: entry.pending_bytes,
                        }),
                    );
                    None
                }
                Some(PageState::Light(mut entry)) => {
                    let old = std::mem::replace(&mut entry.light, light);
                    if entry.owner.is_none() {
                        entry.owner = owner;
                    }
                    tables
                        .pages
                        .insert(page_id.clone(), PageState::Light(entry));
                    Some(PageState::Light(LightEntry {
                        light: old,
                        browser: None,
                        own_browser: false,
                        owner: None,
                        pending_bytes: None,
                    }))
                }
                old @ (Some(PageState::Document(_)) | None) => {
                    tables.pages.insert(
                        page_id.clone(),
                        PageState::Light(LightEntry {
                            light,
                            browser: None,
                            own_browser: false,
                            owner,
                            pending_bytes: None,
                        }),
                    );
                    old
                }
            }
        };
        drop(replaced);
    }

    /// Attaches `live` to an early-registered `light_browser` page (preserving
    /// any `escalated`, `bodies`, `requests`, or browser-read state recorded
    /// during `before_navigation` / navigation), or promotes / inserts a fresh
    /// `LightPage` when `open_light` had no `before_navigate` hook.
    pub(super) fn finish_light_page(
        &self,
        page_id: &PageId,
        choice: &TierChoice,
        http: HttpTier,
        hand_over: &Arc<HandOver>,
        live: Option<LiveLightSession>,
    ) {
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let dropped = {
            let mut tables = lock(&self.tables);
            let owner = tables
                .attempts
                .get_key_value(lookup.as_lookup())
                .map(|(key, _)| key.clone());
            if let Some(key) = &owner
                && let Some(attempt) = tables.attempts.get_mut(key)
            {
                attempt.owned_pages.insert(page_id.clone());
            }
            if let Some(PageState::Light(entry)) = tables.pages.get_mut(page_id) {
                if entry.owner.is_none() {
                    entry.owner = owner;
                }
                (std::mem::replace(&mut entry.light.live, live), None)
            } else {
                let light = Box::new(LightPage {
                    choice: choice.clone(),
                    escalated: None,
                    http,
                    hand_over: Arc::clone(hand_over),
                    bodies: BTreeMap::new(),
                    requests: 0,
                    live,
                });
                let (entry, stale) = match tables.pages.remove(page_id) {
                    Some(PageState::Browser(browser)) => (
                        LightEntry {
                            light,
                            browser: browser.read,
                            own_browser: browser.own_browser,
                            owner: owner.or(browser.owner),
                            pending_bytes: browser.pending_bytes,
                        },
                        None,
                    ),
                    stale @ (Some(PageState::Document(_) | PageState::Light(_)) | None) => (
                        LightEntry {
                            light,
                            browser: None,
                            own_browser: false,
                            owner,
                            pending_bytes: None,
                        },
                        stale,
                    ),
                };
                tables
                    .pages
                    .insert(page_id.clone(), PageState::Light(entry));
                (None, stale)
            }
        };
        drop(dropped);
    }

    /// Removes an early-registered `light_browser` page from `tables` and its
    /// owning attempt when `open_light` fails, panics, or is cancelled
    /// (ADR 0148: uses `lock_on_drop` for drop safety).
    pub(super) fn unregister_light_page_on_drop(
        &self,
        lookup: BorrowedAttemptKey<'_>,
        page_id: &PageId,
    ) {
        let removed = if let Some(mut tables) = self.tables.lock_on_drop() {
            let removed = if matches!(tables.pages.get(page_id), Some(PageState::Light(_))) {
                tables.pages.remove(page_id)
            } else {
                None
            };
            if let Some(attempt) = tables.attempts.get_mut(lookup.as_lookup()) {
                attempt.owned_pages.remove(page_id);
            }
            if let Some(owner) = removed.as_ref().and_then(PageState::owner)
                && let Some(attempt) = tables.attempts.get_mut(owner)
            {
                attempt.owned_pages.remove(page_id);
            }
            removed
        } else {
            None
        };
        if let Some(PageState::Light(entry)) = removed {
            if let Some(browser) = entry.browser
                && let Some((kept, _)) = browser.kept_responses
            {
                kept.end();
            }
            drop(entry.light);
        }
    }

    pub(super) fn light_escalated(&self, page_id: &PageId) -> Option<&'static str> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_light)
            .and_then(|entry| entry.light.escalated)
    }

    pub(super) fn light_exception(
        &self,
        page_id: &PageId,
        url: &str,
    ) -> Option<CertificateExceptionMark> {
        let parsed = Url::parse(url).ok()?;
        if parsed.scheme() != "https" {
            return None;
        }
        let host = parsed.host_str()?;
        let tables = lock(&self.tables);
        let entry = tables.pages.get(page_id)?.as_light()?;
        entry
            .light
            .live
            .as_ref()?
            .session
            .exception(host)
            .as_ref()
            .map(mark)
    }

    /// Atomically removes a browser or `light_browser` page from `tables` and
    /// its owning attempt, ending any kept-responses collector outside the
    /// lock and returning any held [`LightPage`] so the caller drops it after
    /// closing the CDP target.
    pub(super) fn take_browser_or_light(&self, page_id: &PageId) -> Option<LightPage> {
        let removed = {
            let mut tables = lock(&self.tables);
            if !matches!(
                tables.pages.get(page_id),
                Some(PageState::Browser(_) | PageState::Light(_))
            ) {
                return None;
            }
            let state = tables.pages.remove(page_id);
            if let Some(owner) = state.as_ref().and_then(PageState::owner)
                && let Some(attempt) = tables.attempts.get_mut(owner)
            {
                attempt.owned_pages.remove(page_id);
            }
            state
        };
        match removed {
            Some(PageState::Light(entry)) => {
                if let Some(browser) = entry.browser
                    && let Some((kept, _)) = browser.kept_responses
                {
                    kept.end();
                }
                Some(*entry.light)
            }
            Some(PageState::Browser(entry)) => {
                if let Some(read) = entry.read
                    && let Some((kept, _)) = read.kept_responses
                {
                    kept.end();
                }
                None
            }
            Some(PageState::Document(_)) | None => None,
        }
    }

    pub(super) fn release_light(&self, page_id: &PageId) {
        let Some(held) = self.take_browser_or_light(page_id) else {
            return;
        };
        if let Some(pages) = self.browser.get()
            && !held.hand_over.run().identity.owner().is_cancelled()
            && tokio::runtime::Handle::try_current().is_ok()
        {
            let pages = Arc::clone(pages);
            let page_id = page_id.clone();
            let run = Arc::clone(held.hand_over.run());
            run.identity.spawn(async move {
                pages.close(&page_id).await;
                drop(held);
            });
            return;
        }
        drop(held);
    }

    pub(super) fn facts(&self, page_id: &PageId) -> Option<PageFacts> {
        let tables = lock(&self.tables);
        let doc = tables.pages.get(page_id)?.as_document()?;
        let page = &doc.page;
        Some(PageFacts {
            response: page.own.as_ref().map(|(response, _)| response.clone()),
            not_document: page.not_document.clone(),
            encoding: page.encoding(),
            certificate_exception: page.certificate_exception.clone(),
            origin: page.origin.clone(),
            forwarded: page.forwarded,
            use_signals: doc.use_signals.clone(),
            escalated: page.escalated,
            removed_fields: page.document.removed_fields.load(),
            signature: page.untouched.signed().map(|(signature, _)| signature),
            discovered_feeds: page.untouched.discovered_feeds().to_vec(),
        })
    }

    pub(super) fn page_links(&self, page_id: &PageId) -> crate::headers::Headers {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .map(|doc| doc.links.clone())
            .unwrap_or_default()
    }

    pub(super) fn open_for_links(
        &self,
        page_id: &PageId,
    ) -> Option<(Arc<ServedPage>, &'static Encoding)> {
        let tables = lock(&self.tables);
        let doc = tables.pages.get(page_id)?.as_document()?;
        Some((Arc::clone(&doc.page), doc.encoding))
    }

    pub(super) fn browser_not_document(&self, page_id: &PageId) -> Option<String> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.not_document.as_ref())
            .map(|doc| doc.content_type().to_owned())
    }

    pub(super) fn open_for_fields(
        &self,
        page_id: &PageId,
    ) -> Option<(
        Arc<ServedDocument>,
        Arc<untouched::Read>,
        Option<std::time::SystemTime>,
    )> {
        let tables = lock(&self.tables);
        let doc = tables.pages.get(page_id)?.as_document()?;
        Some((
            Arc::clone(&doc.page.document),
            Arc::clone(&doc.page.untouched),
            doc.page.observed_at,
        ))
    }

    pub(super) fn replay_on(&self, page_id: &PageId, plan: Plan) {
        let mut tables = lock(&self.tables);
        let Some(doc) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
        else {
            return;
        };
        let page = &doc.page;
        let kept = page.hand_over.kept_config.as_ref().map(|config| {
            let kept = KeptResponses::new(
                page.hand_over.crawl_request.clone(),
                config.clone(),
                Some(goodfetch_engine::run_trace::RequestLog::new(
                    &page.hand_over.run().trace,
                )),
            );
            kept.bind_page(page_id);
            kept
        });
        let initial = Some(plan.replay(page.document.url.as_url()));
        let cursor = Arc::new(AsyncMutex::owned(
            ReplayCursor::new(initial),
            page.hand_over.run().identity.owner().state_owner(),
        ));
        doc.replay = Some(Box::new(Replaying {
            plan,
            waiters: Vec::new(),
            kept,
            cursor,
        }));
    }

    pub(super) fn is_light_page(&self, page_id: &PageId) -> bool {
        lock(&self.tables)
            .pages
            .get(page_id)
            .is_some_and(|state| matches!(state, PageState::Light(_)))
    }

    pub(super) fn record_own_browser_page(
        &self,
        lookup: BorrowedAttemptKey<'_>,
        page_id: &PageId,
        hand_over: &HandOver,
    ) {
        let mut tables = lock(&self.tables);
        let Some(owner_key) = tables
            .attempts
            .get_key_value(lookup.as_lookup())
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        if let Some(attempt) = tables.attempts.get_mut(&owner_key) {
            attempt.owned_pages.insert(page_id.clone());
        }
        let kept = hand_over
            .kept_responses()
            .map(|kept| (kept.clone(), Arc::clone(hand_over.run())));
        match tables.pages.get_mut(page_id) {
            Some(PageState::Light(entry)) => {
                entry.own_browser = true;
                entry.owner = Some(owner_key);
                if let Some(kept) = kept {
                    entry
                        .browser
                        .get_or_insert_with(|| Box::new(BrowserRead::default()))
                        .kept_responses = Some(kept);
                }
            }
            Some(PageState::Browser(entry)) => {
                entry.own_browser = true;
                entry.owner = Some(owner_key);
                if let Some(kept) = kept {
                    entry
                        .read
                        .get_or_insert_with(|| Box::new(BrowserRead::default()))
                        .kept_responses = Some(kept);
                }
            }
            Some(PageState::Document(_)) => {}
            None => {
                let read = kept.map(|kept| {
                    Box::new(BrowserRead {
                        kept_responses: Some(kept),
                        ..BrowserRead::default()
                    })
                });
                tables.pages.insert(
                    page_id.clone(),
                    PageState::Browser(BrowserEntry {
                        read,
                        own_browser: true,
                        owner: Some(owner_key),
                        pending_bytes: None,
                    }),
                );
            }
        }
    }

    pub(super) fn browser_refused(&self, page_id: &PageId) -> Option<String> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.refused.clone())
    }

    pub(super) fn browser_encoding(
        &self,
        page_id: &PageId,
        encoding: Option<&str>,
    ) -> Option<EncodingProvenance> {
        let own = lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.own);
        let encoding = encoding
            .map(str::to_owned)
            .or_else(|| own.map(|read| read.encoding.name().to_owned()))?;
        Some(EncodingProvenance {
            encoding,
            source: own.map(|read| read.source.provenance()),
        })
    }

    pub(super) fn browser_ended_at(&self, page_id: &PageId) -> Option<String> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.ended_at.clone())
    }

    pub(super) fn browser_kept_responses(&self, page_id: &PageId) -> Option<KeptResponses> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::browser_read)
            .and_then(|read| read.kept_responses.as_ref().map(|(kept, _)| kept.clone()))
    }

    /// Looks up the live [`HandOver`] for `(run, attempt)`, preferring the
    /// active `own_hand_over` (carrying per-navigation `KeptResponses`) when
    /// `own` is true.
    pub(super) fn lookup_attempt(
        &self,
        run: &RunId,
        attempt: &PageAttempt,
        own: bool,
    ) -> Option<Arc<HandOver>> {
        let lookup = BorrowedAttemptKey::from_attempt(run, attempt);
        let tables = lock(&self.tables);
        let entry = tables.attempts.get(lookup.as_lookup())?;
        if own && let Some((_, own_hand_over)) = entry.own_hand_overs.last() {
            return Some(Arc::clone(own_hand_over));
        }
        Some(Arc::clone(&entry.hand_over))
    }

    pub(super) fn document(&self, page_id: &PageId) -> Option<Arc<ServedDocument>> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .map(|doc| Arc::clone(&doc.page.document))
    }

    pub(super) fn enclosing(&self, page_id: &PageId) -> Option<Enclosing> {
        let hand_over = lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .map(|doc| Arc::clone(&doc.page.hand_over))?;
        hand_over.lease.check().ok()?;
        hand_over.lease.enclosing()
    }

    /// Updates a browser or `light_browser` page's learned state while its
    /// owning attempt is live.
    fn learn_browser(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        change: impl FnOnce(&mut BrowserRead),
    ) {
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let mut tables = lock(&self.tables);
        let Some(owner_key) = tables
            .attempts
            .get_key_value(lookup.as_lookup())
            .map(|(key, _)| key.clone())
        else {
            return;
        };
        if let Some(attempt) = tables.attempts.get_mut(&owner_key) {
            attempt.owned_pages.insert(page_id.clone());
        }
        match tables.pages.get_mut(page_id) {
            Some(PageState::Light(entry)) => {
                if entry.owner.is_none() {
                    entry.owner = Some(owner_key);
                }
                change(
                    entry
                        .browser
                        .get_or_insert_with(|| Box::new(BrowserRead::default())),
                );
            }
            Some(PageState::Browser(entry)) => {
                if entry.owner.is_none() {
                    entry.owner = Some(owner_key);
                }
                change(
                    entry
                        .read
                        .get_or_insert_with(|| Box::new(BrowserRead::default())),
                );
            }
            Some(PageState::Document(_)) => {}
            None => {
                let mut read = BrowserRead::default();
                change(&mut read);
                tables.pages.insert(
                    page_id.clone(),
                    PageState::Browser(BrowserEntry {
                        read: Some(Box::new(read)),
                        own_browser: false,
                        owner: Some(owner_key),
                        pending_bytes: None,
                    }),
                );
            }
        }
    }

    pub(super) fn learn_browser_ended_at(&self, hand_over: &HandOver, page_id: &PageId, url: &str) {
        self.learn_browser(hand_over, page_id, |read| {
            read.ended_at = Some(url.to_owned());
        });
    }

    pub(super) fn learn_browser_refused(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        refused: String,
    ) {
        self.learn_browser(hand_over, page_id, |read| {
            read.refused = Some(refused);
        });
    }

    pub(super) fn learn_browser_not_document(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        not_document: NotDocument,
    ) {
        self.learn_browser(hand_over, page_id, |read| {
            read.not_document = Some(not_document);
        });
    }

    /// Returns the cached [`SelectedDocument`] for `page_id` on either a served
    /// document-tier page or a live browser/`light_browser` page, when this
    /// page holds the crawl request's own explicitly-selected non-HTML
    /// document response.
    pub(super) fn selected_doc(&self, page_id: &PageId) -> Option<SelectedDocument> {
        let tables = lock(&self.tables);
        match tables.pages.get(page_id)? {
            PageState::Document(doc) => doc.page.selected_doc.clone(),
            state => state
                .browser_read()
                .and_then(|read| read.not_document.as_ref())
                .and_then(|doc| doc.selected_doc.clone()),
        }
    }

    /// Returns the crawl request's own raw response bytes, forced encoding (if
    /// any), and [`CountedWork`] for `page_id` while the page is open.
    pub(super) fn own_response_bytes(
        &self,
        page_id: &PageId,
    ) -> Option<(Bytes, Option<&'static Encoding>, CountedWork)> {
        let tables = lock(&self.tables);
        match tables.pages.get(page_id)? {
            PageState::Document(doc) => {
                let (_, body) = doc.page.own.as_ref()?;
                Some((
                    body.clone(),
                    doc.page.hand_over.encoding,
                    doc.page
                        .document
                        .run
                        .identity
                        .metrics()
                        .counted_work()
                        .clone(),
                ))
            }
            state => {
                let browser = state.browser_read()?;
                if let Some(doc) = &browser.not_document {
                    return Some((
                        doc.body.clone(),
                        doc.forced_encoding,
                        doc.run.identity.metrics().counted_work().clone(),
                    ));
                }
                browser.replaced_body.as_ref().map(|replaced| {
                    (
                        replaced.body.clone(),
                        None,
                        replaced.run.identity.metrics().counted_work().clone(),
                    )
                })
            }
        }
    }

    pub(super) fn clear_browser_not_document(&self, hand_over: &HandOver, page_id: &PageId) {
        self.learn_browser(hand_over, page_id, |read| {
            read.not_document = None;
        });
    }

    pub(super) fn record_browser_own_document(
        &self,
        hand_over: &HandOver,
        page_id: &PageId,
        found: Option<Read>,
        guard: PendingBytesGuard,
    ) {
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let dropped_guard = {
            let mut tables = lock(&self.tables);
            let Some(owner_key) = tables
                .attempts
                .get_key_value(lookup.as_lookup())
                .map(|(key, _)| key.clone())
            else {
                drop(tables);
                drop(guard);
                return;
            };
            if let Some(attempt) = tables.attempts.get_mut(&owner_key) {
                attempt.owned_pages.insert(page_id.clone());
            }
            match tables.pages.get_mut(page_id) {
                Some(PageState::Light(entry)) => {
                    if entry.owner.is_none() {
                        entry.owner = Some(owner_key);
                    }
                    let read = entry
                        .browser
                        .get_or_insert_with(|| Box::new(BrowserRead::default()));
                    read.not_document = None;
                    read.own = found;
                    entry.pending_bytes.replace(guard)
                }
                Some(PageState::Browser(entry)) => {
                    if entry.owner.is_none() {
                        entry.owner = Some(owner_key);
                    }
                    let read = entry
                        .read
                        .get_or_insert_with(|| Box::new(BrowserRead::default()));
                    read.not_document = None;
                    read.own = found;
                    entry.pending_bytes.replace(guard)
                }
                Some(PageState::Document(_)) => Some(guard),
                None => {
                    tables.pages.insert(
                        page_id.clone(),
                        PageState::Browser(BrowserEntry {
                            read: Some(Box::new(BrowserRead {
                                own: found,
                                ..BrowserRead::default()
                            })),
                            own_browser: false,
                            owner: Some(owner_key),
                            pending_bytes: Some(guard),
                        }),
                    );
                    None
                }
            }
        };
        drop(dropped_guard);
    }

    /// The served document-tier page `page_id`, while it is open.
    pub(in crate::tiers) fn served_page(&self, page_id: &PageId) -> Option<Arc<ServedPage>> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .map(|doc| Arc::clone(&doc.page))
    }

    /// Closes the served document-tier page `page_id`, answering what it held
    /// as it closed.
    pub(in crate::tiers) fn close(&self, page_id: &PageId) -> Option<PageFacts> {
        let removed = {
            let mut tables = lock(&self.tables);
            if !matches!(tables.pages.get(page_id), Some(PageState::Document(_))) {
                return None;
            }
            let Some(PageState::Document(doc)) = tables.pages.remove(page_id) else {
                return None;
            };
            let lookup = BorrowedAttemptKey::from_hand_over(&doc.page.hand_over);
            if let Some(attempt) = tables.attempts.get_mut(lookup.as_lookup()) {
                attempt.owned_pages.remove(page_id);
            }
            doc
        };
        let DocumentPage {
            page,
            links: _,
            use_signals,
            encoding: _,
            replay,
            pending_bytes,
        } = removed;
        drop(pending_bytes);
        if let Some(replaying) = replay
            && let Some(kept) = replaying.kept
        {
            kept.end();
        }
        let page = Arc::unwrap_or_clone(page);
        Some(PageFacts {
            encoding: page.encoding(),
            response: page.own.map(|(response, _)| response),
            not_document: page.not_document,
            certificate_exception: page.certificate_exception,
            origin: page.origin,
            forwarded: page.forwarded,
            use_signals,
            escalated: page.escalated,
            removed_fields: page.document.removed_fields.load(),
            signature: page.untouched.signed().map(|(signature, _)| signature),
            discovered_feeds: page.untouched.discovered_feeds().to_vec(),
        })
    }

    /// Detaches browser-read and pending-bytes state for `page_id` on
    /// `page.close` (#4865), ending any kept-responses collector outside the
    /// lock. Removes a `Browser` entry completely; for a `Light` page, clears
    /// browser-read, own-browser, and pending-bytes state while keeping
    /// `PageState::Light` owned by its attempt so `close_light`,
    /// `release_light`, or `AttemptPages::drop` still reclaims its
    /// [`LightPage`].
    pub(super) fn detach_browser_page(&self, page_id: &PageId) {
        let (kept, dropped_pending, dropped_browser) = {
            let mut tables = lock(&self.tables);
            match tables.pages.get_mut(page_id) {
                Some(PageState::Browser(_)) => {
                    if let Some(PageState::Browser(entry)) = tables.pages.remove(page_id) {
                        if let Some(owner) = &entry.owner
                            && let Some(attempt) = tables.attempts.get_mut(owner)
                        {
                            attempt.owned_pages.remove(page_id);
                        }
                        let mut read = entry.read;
                        let kept = read
                            .as_mut()
                            .and_then(|read| read.kept_responses.take())
                            .map(|(kept, _)| kept);
                        (kept, entry.pending_bytes, read)
                    } else {
                        (None, None, None)
                    }
                }
                Some(PageState::Light(entry)) => {
                    entry.own_browser = false;
                    let pending = entry.pending_bytes.take();
                    let mut browser = entry.browser.take();
                    let kept = browser
                        .as_mut()
                        .and_then(|read| read.kept_responses.take())
                        .map(|(kept, _)| kept);
                    (kept, pending, browser)
                }
                Some(PageState::Document(_)) | None => (None, None, None),
            }
        };
        drop(dropped_pending);
        drop(dropped_browser);
        if let Some(kept) = kept {
            kept.end();
        }
    }

    /// Reclaims every table entry owned by `key` when its [`AttemptPages`]
    /// guard drops (normally, on panic, or on abrupt Run stop).
    fn reclaim_attempt(&self, key: &AttemptKey, run: &Arc<BrowserRun>) {
        let removed = {
            let Some(mut tables) = self.tables.lock_on_drop() else {
                return;
            };
            let Some(entry) = tables.attempts.remove(key) else {
                return;
            };
            let mut removed = Vec::with_capacity(entry.owned_pages.len());
            for page_id in entry.owned_pages {
                if let Some(state) = tables.pages.remove(&page_id) {
                    removed.push((page_id, state));
                }
            }
            removed
        };
        let browser_pages = self.browser.get().map(Arc::clone);
        let can_spawn =
            !run.identity.owner().is_cancelled() && tokio::runtime::Handle::try_current().is_ok();
        for (page_id, state) in removed {
            match state {
                PageState::Document(doc) => {
                    if let Some(replaying) = doc.replay
                        && let Some(kept) = replaying.kept
                    {
                        kept.end();
                    }
                }
                PageState::Light(entry) => {
                    if let Some(browser) = entry.browser
                        && let Some((kept, _)) = browser.kept_responses
                    {
                        kept.end();
                    }
                    if entry.own_browser
                        && can_spawn
                        && let Some(pages) = &browser_pages
                    {
                        let pages = Arc::clone(pages);
                        let light = entry.light;
                        run.identity.spawn(async move {
                            pages.close(&page_id).await;
                            drop(light);
                        });
                    }
                }
                PageState::Browser(entry) => {
                    if let Some(read) = entry.read
                        && let Some((kept, _)) = read.kept_responses
                    {
                        kept.end();
                    }
                    if entry.own_browser
                        && can_spawn
                        && let Some(pages) = &browser_pages
                    {
                        let pages = Arc::clone(pages);
                        run.identity.spawn(async move {
                            pages.close(&page_id).await;
                        });
                    }
                }
            }
        }
    }

    /// Sweeps every remaining table entry belonging to `run_id` when its
    /// crawl Run ends (safe to call from `Drop` during panic unwinding, ADR 0148).
    pub(super) fn sweep_run(&self, run_id: &RunId) {
        let removed = {
            let Some(mut tables) = self.tables.lock_on_drop() else {
                return;
            };
            let mut removed = Vec::new();
            let keys: Vec<AttemptKey> = tables
                .attempts
                .keys()
                .filter(|key| key.matches_run(run_id))
                .cloned()
                .collect();
            for key in keys {
                if let Some(entry) = tables.attempts.remove(&key) {
                    for page_id in entry.owned_pages {
                        if let Some(state) = tables.pages.remove(&page_id) {
                            removed.push(state);
                        }
                    }
                }
            }
            let stray: Vec<PageId> = tables
                .pages
                .iter()
                .filter(|(_, state)| state.belongs_to_run(run_id))
                .map(|(page_id, _)| page_id.clone())
                .collect();
            for page_id in stray {
                if let Some(state) = tables.pages.remove(&page_id) {
                    removed.push(state);
                }
            }
            removed
        };
        for state in removed {
            match state {
                PageState::Document(doc) => {
                    if let Some(replaying) = doc.replay
                        && let Some(kept) = replaying.kept
                    {
                        kept.end();
                    }
                }
                PageState::Light(entry) => {
                    if let Some(browser) = entry.browser
                        && let Some((kept, _)) = browser.kept_responses
                    {
                        kept.end();
                    }
                }
                PageState::Browser(entry) => {
                    if let Some(read) = entry.read
                        && let Some((kept, _)) = read.kept_responses
                    {
                        kept.end();
                    }
                }
            }
        }
    }

    /// The ID of the next `page.request` of the served page `page_id`.
    pub(in crate::tiers) fn next_request(&self, page_id: &PageId) -> String {
        let mut tables = lock(&self.tables);
        let number = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
            .map_or(0, |doc| {
                let page = Arc::make_mut(&mut doc.page);
                page.requests += 1;
                page.requests
            });
        format!("{}-request-{number}", page_id.0)
    }

    /// Keeps `body`, the response body of the served page `page_id`'s
    /// request `request_id`, for `response.body`.
    pub(in crate::tiers) fn keep_body(&self, page_id: &PageId, request_id: &str, body: BodyHandle) {
        if let Some(doc) = lock(&self.tables)
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
        {
            Arc::make_mut(&mut doc.page)
                .bodies
                .insert(request_id.to_owned(), body);
        }
    }

    /// Puts the document `opened`, which a navigation of the served page
    /// `page_id` reached, in its old one's place, where `at` says in the
    /// page's history.
    pub(in crate::tiers) fn navigated(
        &self,
        page_id: &PageId,
        opened: Opened,
        observed_at: Option<std::time::SystemTime>,
        at: History,
    ) {
        let super::decoding::OpenedParts {
            document,
            not_document,
            encoding,
            read,
            links,
            use_signals,
            untouched,
            classified: _,
            response: _,
        } = opened.into_parts();
        let mut tables = lock(&self.tables);
        let Some(doc) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
        else {
            return;
        };
        let page = Arc::make_mut(&mut doc.page);
        match at {
            History::Pushed => {
                page.history.truncate(page.at + 1);
                page.history.push(document.url.as_str().to_owned());
                page.at = page.history.len() - 1;
            }
            History::At(entry) => {
                page.at = entry;
                if let Some(url) = page.history.get_mut(entry) {
                    url.clear();
                    url.push_str(document.url.as_str());
                }
            }
        }
        page.document = document;
        page.not_document = not_document;
        page.selected_doc = None;
        page.read = read;
        page.untouched = untouched;
        page.classified = Classified::NotRead;
        page.observed_at = observed_at;
        doc.encoding = encoding;
        doc.links = links;
        doc.use_signals = use_signals;
    }

    /// Replaces the crawl request's own response body on the served page
    /// `page_id` with `body` and its newly decoded document `opened` (ADR
    /// 0104, `after_response` `{ body }`), clearing any cached response body
    /// handle so subsequent `response.body()` / `page.content()` calls see
    /// the replacement.
    pub(in crate::tiers) fn replace_body(&self, page_id: &PageId, opened: Opened, body: Bytes) {
        let super::decoding::OpenedParts {
            document,
            not_document,
            encoding,
            read,
            links,
            use_signals,
            untouched,
            classified,
            response: _,
        } = opened.into_parts();
        let mut tables = lock(&self.tables);
        let Some(doc) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
        else {
            return;
        };
        let page = Arc::make_mut(&mut doc.page);
        let declared_charset = page
            .own
            .as_ref()
            .and_then(|(response, _)| response.headers.get("content-type"))
            .and_then(|header| goodfetch_encoding::content_type(header).1)
            .map(str::to_owned);
        let selected_doc = not_document.as_deref().and_then(|essence| {
            SelectedDocument::maybe_new(
                essence,
                &page.hand_over.content_types,
                document.url.as_str(),
                &body,
                declared_charset,
                page.hand_over.encoding,
                &document.run,
            )
        });
        if let Some((response, own_body)) = &mut page.own {
            page.bodies.remove(&response.request_id);
            response.encoding = read.map(|r| r.encoding.name().to_owned());
            response
                .headers
                .insert("content-length".to_owned(), body.len().to_string());
            *own_body = body;
        }
        page.document = document;
        page.not_document = not_document;
        page.selected_doc = selected_doc;
        page.read = read;
        page.untouched = untouched;
        page.classified = classified;
        doc.encoding = encoding;
        doc.links = links;
        doc.use_signals = use_signals;
    }

    /// Replaces a browser or `light_browser` page's stored non-document
    /// response body, if any. Returns `true` when `page_id` holds a
    /// non-document response so the caller skips injecting HTML via
    /// `document.write`.
    pub(in crate::tiers) fn replace_browser_not_document_body(
        &self,
        page_id: &PageId,
        body: Bytes,
    ) -> bool {
        let mut tables = lock(&self.tables);
        if let Some(browser) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::browser_read_mut)
            && let Some(not_document) = &mut browser.not_document
        {
            if let Some(doc) = &mut not_document.selected_doc {
                *doc = doc.with_body(body.clone());
            }
            not_document.body = body;
            return true;
        }
        false
    }

    /// Stores replaced main-document response bytes on a live browser page so
    /// subsequent `response.body` calls see the `after_response` replacement
    /// rather than the original CDP network bytes (ADR 0104).
    pub(in crate::tiers) fn replace_browser_body(
        &self,
        page_id: &PageId,
        request_id: String,
        body: Bytes,
        encoding: goodfetch_engine::run_files::BodyEncodingHint<'_>,
        run: Arc<BrowserRun>,
    ) {
        let replaced = ReplacedBody {
            request_id,
            body,
            document_encoding: encoding.document_encoding.map(str::to_owned),
            content_type: encoding.content_type.map(str::to_owned),
            run,
        };
        let mut tables = lock(&self.tables);
        match tables.pages.get_mut(page_id) {
            Some(PageState::Browser(entry)) => {
                entry
                    .read
                    .get_or_insert_with(|| Box::new(BrowserRead::default()))
                    .replaced_body = Some(replaced);
            }
            Some(PageState::Light(entry)) => {
                entry
                    .browser
                    .get_or_insert_with(|| Box::new(BrowserRead::default()))
                    .replaced_body = Some(replaced);
            }
            Some(PageState::Document(_)) => {}
            None => {
                tables.pages.insert(
                    page_id.clone(),
                    PageState::Browser(BrowserEntry {
                        read: Some(Box::new(BrowserRead {
                            replaced_body: Some(replaced),
                            ..BrowserRead::default()
                        })),
                        own_browser: false,
                        owner: None,
                        pending_bytes: None,
                    }),
                );
            }
        }
    }

    /// The error of `call` on the served page `page_id`, which its tier
    /// cannot serve exactly: under `auto` the page is escalated, by its
    /// first such call; under a forced tier `browser_required`. `waits`
    /// when the call waits for content the document lacks.
    pub(in crate::tiers) fn unserved(
        &self,
        page_id: &PageId,
        call: &'static str,
        waits: bool,
    ) -> CallError {
        let mut tables = lock(&self.tables);
        let Some(doc) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
        else {
            return CallError::new(
                &goodfetch_protocol::connection::CLOSED,
                format!("the page `{}` is closed", page_id.0),
                &serde_json::json!({ "page_id": page_id }),
            );
        };
        let first = doc.page.escalated.unwrap_or(call);
        match unserved(&doc.page.choice, first, waits) {
            Unserved::Escalated(error) => {
                if doc.page.escalated.is_none() {
                    Arc::make_mut(&mut doc.page).escalated = Some(first);
                }
                error
            }
            Unserved::Refused(error) => error,
        }
    }

    /// The Block cause of `document`, which `response` answered for
    /// `run`, as the Product's Block classification tells it (ADR 0035),
    /// with the `blocked` its crawl request ends with when nothing moves
    /// it, read on the CPU pool, and counted on `F1.block_classifications`.
    /// `None` for a document no rule classifies, under
    /// `fetch.block_classification` off, which reads none (ADR 0138), or
    /// before the engine's pages were handed over.
    pub(in crate::tiers) async fn classified(
        &self,
        run: &RunIdentity,
        response: PageResponse,
        document: Arc<ServedDocument>,
    ) -> Option<(Block, CallError)> {
        if !classifies_blocks(run) {
            return None;
        }
        let pages = Arc::clone(self.browser.get()?);
        run.metrics()
            .counted_work()
            .count(Row::PageBlockClassifications);
        let received = run.clock().wall();
        let (block, response) = run
            .owner()
            .analysis(run.metrics().counted_work(), move || {
                let block = pages.classify(&response, &document.html);
                block.map(|block| (block, response))
            })
            .await?;
        Some((block.clone(), blocked(block, &response, received)))
    }

    /// Unified call-dispatch snapshot for `page_id` across served document,
    /// live `light_browser`, and browser-read pages under one table lock.
    pub(in crate::tiers) fn page_call(
        &self,
        page_id: &PageId,
        body_request_id: Option<&str>,
    ) -> Option<PageCall> {
        let tables = lock(&self.tables);
        match tables.pages.get(page_id)? {
            PageState::Document(doc) => Some(PageCall::Document(Arc::clone(&doc.page))),
            PageState::Light(entry) => {
                let stored_body =
                    body_request_id.and_then(|id| entry.light.bodies.get(id).cloned());
                Some(PageCall::Light {
                    call: Box::new(LightCall {
                        choice: entry.light.choice.clone(),
                        escalated: entry.light.escalated,
                        http: entry.light.http.clone(),
                        hand_over: Arc::clone(&entry.light.hand_over),
                        stored_body,
                    }),
                    browser: entry.browser.clone(),
                })
            }
            PageState::Browser(entry) => entry.read.clone().map(PageCall::Browser),
        }
    }

    /// Allocates the next `page.request` ID on the live `light_browser` page
    /// `page_id`, or `closed` if it has already closed.
    pub(in crate::tiers) fn next_light_request(
        &self,
        page_id: &PageId,
    ) -> Result<String, CallError> {
        let mut tables = lock(&self.tables);
        let Some(entry) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_light_mut)
        else {
            return Err(CallError::new(
                &goodfetch_protocol::connection::CLOSED,
                format!("the page `{}` is closed", page_id.0),
                &serde_json::json!({ "page_id": page_id }),
            ));
        };
        entry.light.requests += 1;
        Ok(format!("light-request-{}", entry.light.requests))
    }

    /// Keeps `body`, the response body of `page_id`'s `page.request`
    /// `request_id`, for `response.body`.
    pub(in crate::tiers) fn keep_light_body(
        &self,
        page_id: &PageId,
        request_id: String,
        body: BodyHandle,
    ) {
        if let Some(entry) = lock(&self.tables)
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_light_mut)
        {
            entry.light.bodies.insert(request_id, body);
        }
    }

    /// Records `call` as the escalation of the live `light_browser` page
    /// `page_id` under `auto`, or returns `browser_required` when forced.
    pub(in crate::tiers) fn unserved_light(
        &self,
        page_id: &PageId,
        call: &'static str,
    ) -> CallError {
        let mut tables = lock(&self.tables);
        let Some(entry) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_light_mut)
        else {
            return CallError::new(
                &goodfetch_protocol::connection::CLOSED,
                format!("the page `{}` is closed", page_id.0),
                &serde_json::json!({ "page_id": page_id }),
            );
        };
        let first = entry.light.escalated.unwrap_or(call);
        match unserved(&entry.light.choice, first, false) {
            Unserved::Escalated(error) => {
                if entry.light.escalated.is_none() {
                    entry.light.escalated = Some(first);
                }
                error
            }
            Unserved::Refused(error) => error,
        }
    }

    /// Arms a `page.wait_for_*` waiter on the `discovered_api` page `page_id`,
    /// returning `false` if the page has no replay plan.
    pub(in crate::tiers) fn arm_waiter(
        &self,
        page_id: &PageId,
        pattern: UrlPattern,
        answer: oneshot::Sender<Replayed>,
    ) -> bool {
        let mut tables = lock(&self.tables);
        let Some(replaying) = tables
            .pages
            .get_mut(page_id)
            .and_then(PageState::as_document_mut)
            .and_then(|doc| doc.replay.as_deref_mut())
        else {
            return false;
        };
        replaying
            .waiters
            .retain(|waiter| !waiter.answer.is_closed());
        replaying.waiters.push(Waiter { pattern, answer });
        true
    }

    /// Reads the replay plan, collector, cursor, and Run needed to replay
    /// calls after a navigation on `page_id`.
    pub(in crate::tiers) fn navigation_replay(&self, page_id: &PageId) -> Option<NavigationReplay> {
        let tables = lock(&self.tables);
        let doc = tables.pages.get(page_id)?.as_document()?;
        let replaying = doc.replay.as_deref()?;
        Some((
            replaying.plan.clone(),
            replaying.kept.clone(),
            Arc::clone(&replaying.cursor),
            Arc::clone(&doc.page.document.run),
        ))
    }

    /// Resolves the kept-responses collector, cursor, and Run for
    /// `crawl_request.kept_response(s)` on `page_id`, returning `Err(Some(call))`
    /// if the page already escalated or `Err(None)` if no collector exists.
    pub(in crate::tiers) fn resolve_kept_replay(
        &self,
        page_id: &PageId,
    ) -> Result<KeptReplayState, Option<&'static str>> {
        let tables = lock(&self.tables);
        match tables.pages.get(page_id).and_then(PageState::as_document) {
            Some(doc) if doc.page.escalated.is_some() => Err(doc.page.escalated),
            Some(doc) => match doc.replay.as_deref() {
                Some(replaying) => match &replaying.kept {
                    Some(kept) => Ok((
                        kept.clone(),
                        Arc::clone(&replaying.cursor),
                        Arc::clone(&doc.page.document.run),
                    )),
                    None => Err(None),
                },
                None => Err(None),
            },
            None => Err(None),
        }
    }

    /// Reads the stored or capped body of a kept response on a
    /// `discovered_api` page for `response.body`.
    pub(in crate::tiers) fn replayed_kept_body(
        &self,
        page_id: &PageId,
        request_id: &str,
        run: &Arc<BrowserRun>,
    ) -> Option<crate::kept_responses::KeptBodyFuture> {
        let kept = lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .and_then(|doc| doc.replay.as_deref())
            .and_then(|replaying| replaying.kept.clone())?;
        kept.body(request_id, run)
    }

    /// Whether a wait is armed on the served page `page_id`.
    pub(in crate::tiers) fn has_armed_waiters(&self, page_id: &PageId) -> bool {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .and_then(|doc| doc.replay.as_deref())
            .is_some_and(|replaying| {
                replaying
                    .waiters
                    .iter()
                    .any(|waiter| !waiter.answer.is_closed())
            })
    }

    /// Whether any live armed waiter on `page_id` matches `url`.
    pub(in crate::tiers) fn matches_waiter(&self, page_id: &PageId, url: &str) -> bool {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .and_then(|doc| doc.replay.as_deref())
            .is_some_and(|replaying| {
                replaying
                    .waiters
                    .iter()
                    .any(|waiter| !waiter.answer.is_closed() && waiter.pattern.matches(url))
            })
    }

    /// Tells every wait armed on `page_id` matching `url` (or all armed waits
    /// when `url` is `None`) what came of the replay.
    pub(in crate::tiers) fn tell_waiters(
        &self,
        page_id: &PageId,
        url: Option<&str>,
        replayed: &Replayed,
    ) {
        let matched = {
            let mut tables = lock(&self.tables);
            let Some(replaying) = tables
                .pages
                .get_mut(page_id)
                .and_then(PageState::as_document_mut)
                .and_then(|doc| doc.replay.as_deref_mut())
            else {
                return;
            };
            let (matched, waiting): (Vec<Waiter>, Vec<Waiter>) = match url {
                Some(url) => replaying
                    .waiters
                    .drain(..)
                    .partition(|waiter| waiter.pattern.matches(url)),
                None => (std::mem::take(&mut replaying.waiters), Vec::new()),
            };
            replaying.waiters = waiting;
            matched
        };
        for waiter in matched {
            let _ = waiter.answer.send(replayed.clone());
        }
    }
}

/// Borrowed lookup view for [`AttemptKey`] so read-path `BTreeMap` lookups
/// allocate zero `String`s on Shared paths F1 and C7 (STYLE.md).
pub(super) trait AttemptKeyLookup {
    fn key_parts(&self) -> (&str, &str, u64);
}

impl PartialEq for dyn AttemptKeyLookup + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.key_parts() == other.key_parts()
    }
}

impl Eq for dyn AttemptKeyLookup + '_ {}

impl PartialOrd for dyn AttemptKeyLookup + '_ {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for dyn AttemptKeyLookup + '_ {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.key_parts().cmp(&other.key_parts())
    }
}

/// Borrowed attempt key used for zero-allocation lookups against
/// `BTreeMap<AttemptKey, _>`.
#[derive(Clone, Copy, Debug)]
pub(super) struct BorrowedAttemptKey<'a> {
    run_id: &'a str,
    crawl_request_id: &'a str,
    lease_epoch: u64,
}

impl<'a> BorrowedAttemptKey<'a> {
    pub(super) fn from_hand_over(hand_over: &'a HandOver) -> Self {
        Self {
            run_id: hand_over.run().identity.id().as_str(),
            crawl_request_id: hand_over.crawl_request.as_str(),
            lease_epoch: hand_over.lease_epoch,
        }
    }

    fn from_attempt(run_id: &'a RunId, attempt: &'a PageAttempt) -> Self {
        Self {
            run_id: run_id.as_str(),
            crawl_request_id: attempt.crawl_request_id.as_str(),
            lease_epoch: attempt.lease_epoch,
        }
    }

    fn as_lookup(&self) -> &(dyn AttemptKeyLookup + 'a) {
        self
    }
}

impl AttemptKeyLookup for BorrowedAttemptKey<'_> {
    fn key_parts(&self) -> (&str, &str, u64) {
        (self.run_id, self.crawl_request_id, self.lease_epoch)
    }
}

/// Key identifying one live crawl attempt in [`super::FetchTiers`].
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AttemptKey {
    run_id: Arc<str>,
    crawl_request_id: Arc<str>,
    lease_epoch: u64,
}

impl Clone for AttemptKey {
    fn clone(&self) -> Self {
        Self {
            run_id: Arc::clone(&self.run_id),
            crawl_request_id: Arc::clone(&self.crawl_request_id),
            lease_epoch: self.lease_epoch,
        }
    }
}

impl AttemptKey {
    fn from_hand_over(hand_over: &HandOver) -> Self {
        Self {
            run_id: Arc::from(hand_over.run().identity.id().as_str()),
            crawl_request_id: Arc::from(hand_over.crawl_request.as_str()),
            lease_epoch: hand_over.lease_epoch,
        }
    }

    fn matches_run(&self, run_id: &RunId) -> bool {
        self.run_id.as_ref() == run_id.as_str()
    }
}

impl AttemptKeyLookup for AttemptKey {
    fn key_parts(&self) -> (&str, &str, u64) {
        (&self.run_id, &self.crawl_request_id, self.lease_epoch)
    }
}

impl<'a> Borrow<dyn AttemptKeyLookup + 'a> for AttemptKey {
    fn borrow(&self) -> &(dyn AttemptKeyLookup + 'a) {
        self
    }
}

/// Live hand-over state and owned pages for one crawl attempt.
struct AttemptEntry {
    hand_over: Arc<HandOver>,
    /// Monotonic token counter for active [`OwnOpening`] guards on this attempt.
    next_own_token: u64,
    /// Active hand-overs during `open_browser_session` or `browser_opening`,
    /// keyed by monotonic token so out-of-order drops during a tier race plus
    /// escalation never clear a newer opening's `own_hand_over`.
    own_hand_overs: Vec<(u64, Arc<HandOver>)>,
    /// Every `PageId` owned by this attempt across document, `light_browser`,
    /// and browser tiers.
    owned_pages: BTreeSet<PageId>,
}

/// Scoped guard registering an active `own_hand_over` for one attempt while its
/// own browser session or crawl page opens.
pub(super) struct OwnOpening {
    served: Arc<Served>,
    entry: Option<(AttemptKey, u64)>,
}

impl OwnOpening {
    pub(super) fn enter(
        served: &Arc<Served>,
        lookup: BorrowedAttemptKey<'_>,
        hand_over: Arc<HandOver>,
    ) -> Self {
        let entry = served.register_own_hand_over(lookup, hand_over);
        Self {
            served: Arc::clone(served),
            entry,
        }
    }
}

impl Drop for OwnOpening {
    fn drop(&mut self) {
        if let Some((key, token)) = self.entry.take() {
            self.served.unregister_own_hand_over_on_drop(&key, token);
        }
    }
}

/// RAII guard cleaning up an early-registered `LightPage` if `open_light`
/// fails, panics, or is cancelled while `browser_opening` runs (ADR 0148).
pub(super) struct EarlyLightPageGuard<'a> {
    served: &'a Served,
    hand_over: &'a HandOver,
    page_id: Mutex<Option<PageId>>,
}

impl<'a> EarlyLightPageGuard<'a> {
    pub(super) fn new(served: &'a Served, hand_over: &'a HandOver) -> Self {
        Self {
            served,
            hand_over,
            page_id: Mutex::new(None),
        }
    }

    pub(super) fn track(&self, page_id: PageId) {
        *lock(&self.page_id) = Some(page_id);
    }

    pub(super) fn disarm(&self) -> Option<PageId> {
        lock(&self.page_id).take()
    }
}

impl Drop for EarlyLightPageGuard<'_> {
    fn drop(&mut self) {
        if let Some(mut slot) = self.page_id.lock_on_drop()
            && let Some(page_id) = slot.take()
        {
            self.served.unregister_light_page_on_drop(
                BorrowedAttemptKey::from_hand_over(self.hand_over),
                &page_id,
            );
        }
    }
}

/// Ownership guard for one crawl attempt's pages across every tier.
///
/// Created once per attempt via [`super::FetchTiers::attempt_pages`] and dropped when
/// the attempt ends (normally, on panic, or on abrupt Run stop), reclaiming
/// every table entry owned by that attempt.
#[must_use = "the attempt's pages and table entries are reclaimed when this is dropped"]
pub struct AttemptPages {
    served: Arc<Served>,
    key: AttemptKey,
    run: Arc<BrowserRun>,
    attempt_bytes: AttemptBytes,
}

/// RAII guard returned by [`AttemptPages::scoped_hand_over`] that restores the
/// attempt's previous [`HandOver`] when dropped (safe on cancellation or panic
/// unwinding, ADR 0148).
#[must_use = "the attempt's previous hand-over is restored when this is dropped"]
pub struct HandOverScope {
    served: Arc<Served>,
    key: AttemptKey,
    previous: Option<Arc<HandOver>>,
}

impl Drop for HandOverScope {
    fn drop(&mut self) {
        if let Some(previous) = self.previous.take()
            && let Some(mut tables) = self.served.tables.lock_on_drop()
            && let Some(entry) = tables.attempts.get_mut(&self.key)
        {
            entry.hand_over = previous;
        }
    }
}

impl AttemptPages {
    /// Updates the attempt's live [`HandOver`] (for example, once
    /// `before_request` Hooks add secret headers).
    pub fn update_hand_over(&self, hand_over: Arc<HandOver>) {
        if let Some(entry) = lock(&self.served.tables).attempts.get_mut(&self.key) {
            entry.hand_over = hand_over;
        }
    }

    /// Replaces the attempt's live [`HandOver`] for the lifetime of the
    /// returned guard (for example, attaching a browser-sample `Capture`),
    /// restoring the previous [`HandOver`] on exit, cancellation, or panic.
    pub fn scoped_hand_over(&self, hand_over: Arc<HandOver>) -> HandOverScope {
        let previous = lock(&self.served.tables)
            .attempts
            .get_mut(&self.key)
            .map(|entry| std::mem::replace(&mut entry.hand_over, hand_over));
        HandOverScope {
            served: Arc::clone(&self.served),
            key: self.key.clone(),
            previous,
        }
    }
}

impl Drop for AttemptPages {
    fn drop(&mut self) {
        self.served.reclaim_attempt(&self.key, &self.run);
        self.attempt_bytes.release_all();
    }
}

/// Live entry counts across [`super::FetchTiers`]'s per-attempt and per-page tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableCounts {
    /// Live entries in `Tables::attempts`.
    pub handed: usize,
    /// Live attempt ownership entries in `Tables::attempts`.
    pub by_attempt: usize,
    /// Live served document-tier pages in `Tables::pages`.
    pub open: usize,
    /// Live served document-tier pages carrying `Link` headers.
    pub links: usize,
    /// Live served document-tier pages carrying AI-use signals.
    pub use_signals: usize,
    /// Live served document-tier pages carrying a recorded document encoding.
    pub encodings: usize,
    /// Live browser or `light_browser` pages carrying browser-reader state.
    pub browser: usize,
    /// Live attempt-owned browser or `light_browser` pages tracked for close.
    pub own_browser_owners: usize,
    /// Live served document-tier pages carrying a `discovered_api` replay plan.
    pub replays: usize,
    /// Live pages holding a pending-bytes guard.
    pub pending_bytes: usize,
    /// Live Lightpanda pages in `Tables::pages`.
    pub light_pages: usize,
}

impl TableCounts {
    /// Whether every table holds zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Default)]
struct Tables {
    /// The number of the next document-tier page served.
    next: u64,
    /// Live crawl attempts keyed by `(RunId, crawl_request_id, lease_epoch)`,
    /// holding each attempt's hand-over state and owned `PageId`s.
    attempts: BTreeMap<AttemptKey, AttemptEntry>,
    /// Unified per-`PageId` state across served document pages, live
    /// `light_browser` pages, and browser-read entries.
    pages: BTreeMap<PageId, PageState>,
}

/// Unified per-`PageId` state stored in [`Tables::pages`].
enum PageState {
    Document(DocumentPage),
    Light(LightEntry),
    Browser(BrowserEntry),
}

/// State of an open served document-tier page (`http`, `browser_fetch`,
/// `discovered_api`, or in-memory `light_browser`).
struct DocumentPage {
    /// The open page's state, shared with calls that read it: a change after a
    /// call took it copies it, never a call (E1-5).
    page: Arc<ServedPage>,
    /// Its `Link` header fields, where its `rel=canonical` may be.
    links: crate::headers::Headers,
    /// The AI-use signals its response carried.
    use_signals: UseSignals,
    /// The encoding its document was decoded in.
    encoding: &'static Encoding,
    /// The plan a `discovered_api` page replays its calls by, and its armed
    /// waits (ADR 0020).
    replay: Option<Box<Replaying>>,
    /// Pending-analysis byte guard held until the page closes or its attempt
    /// drops (spec #2194).
    pending_bytes: Option<PendingBytesGuard>,
}

/// State of a live `light_browser` page, optionally carrying browser-read and
/// own-browser ownership state accumulated during `browser_opening`.
struct LightEntry {
    light: Box<LightPage>,
    browser: Option<Box<BrowserRead>>,
    own_browser: bool,
    owner: Option<AttemptKey>,
    pending_bytes: Option<PendingBytesGuard>,
}

/// State of a browser-tier page carrying browser-read state, own-browser
/// ownership, and/or a pending-bytes guard.
struct BrowserEntry {
    read: Option<Box<BrowserRead>>,
    own_browser: bool,
    owner: Option<AttemptKey>,
    pending_bytes: Option<PendingBytesGuard>,
}

impl PageState {
    fn as_document(&self) -> Option<&DocumentPage> {
        match self {
            Self::Document(doc) => Some(doc),
            Self::Light(_) | Self::Browser(_) => None,
        }
    }

    fn as_document_mut(&mut self) -> Option<&mut DocumentPage> {
        match self {
            Self::Document(doc) => Some(doc),
            Self::Light(_) | Self::Browser(_) => None,
        }
    }

    fn as_light(&self) -> Option<&LightEntry> {
        match self {
            Self::Light(entry) => Some(entry),
            Self::Document(_) | Self::Browser(_) => None,
        }
    }

    fn as_light_mut(&mut self) -> Option<&mut LightEntry> {
        match self {
            Self::Light(entry) => Some(entry),
            Self::Document(_) | Self::Browser(_) => None,
        }
    }

    fn browser_read(&self) -> Option<&BrowserRead> {
        match self {
            Self::Light(entry) => entry.browser.as_deref(),
            Self::Browser(entry) => entry.read.as_deref(),
            Self::Document(_) => None,
        }
    }

    fn browser_read_mut(&mut self) -> Option<&mut BrowserRead> {
        match self {
            Self::Light(entry) => entry.browser.as_deref_mut(),
            Self::Browser(entry) => entry.read.as_deref_mut(),
            Self::Document(_) => None,
        }
    }

    fn owner(&self) -> Option<&AttemptKey> {
        match self {
            Self::Light(entry) => entry.owner.as_ref(),
            Self::Browser(entry) => entry.owner.as_ref(),
            Self::Document(_) => None,
        }
    }

    fn belongs_to_run(&self, run_id: &RunId) -> bool {
        match self {
            Self::Document(doc) => doc.page.hand_over.run().identity.id() == run_id,
            Self::Light(entry) => {
                entry.light.hand_over.run().identity.id() == run_id
                    || entry
                        .owner
                        .as_ref()
                        .is_some_and(|key| key.matches_run(run_id))
                    || entry
                        .browser
                        .as_ref()
                        .is_some_and(|read| read.belongs_to_run(run_id))
            }
            Self::Browser(entry) => {
                entry
                    .owner
                    .as_ref()
                    .is_some_and(|key| key.matches_run(run_id))
                    || entry
                        .read
                        .as_ref()
                        .is_some_and(|read| read.belongs_to_run(run_id))
            }
        }
    }
}

/// The calls a `discovered_api` page replays, the waits armed for them, its
/// kept-responses collector (when `fetch.kept_responses.urls` is set) and its
/// current document's replay cursor.
struct Replaying {
    plan: Plan,
    waiters: Vec<Waiter>,
    kept: Option<KeptResponses>,
    cursor: Arc<AsyncMutex<ReplayCursor>>,
}

/// A `page.wait_for_response` armed on a `discovered_api` page: answered
/// with the first replayed call its pattern matches, or told none came.
struct Waiter {
    pattern: UrlPattern,
    answer: oneshot::Sender<Replayed>,
}

/// What a wait is told of the calls replayed for it.
#[derive(Clone)]
pub(in crate::tiers) enum Replayed {
    /// The call its pattern matched.
    Answered(Box<goodfetch_protocol::page::events::PageExchange>),
    /// That call's answer passed a limit: `response_limit_exceeded`.
    PastALimit(goodfetch_engine::response_limits::LimitExceeded),
    /// That call was refused by the Run's egress policy: `egress_refused`.
    Refused(CallError),
    /// None came, so it escalates.
    NoneCame,
}

/// Why a page's links could not be read.
#[derive(Debug)]
pub enum LinksUnread {
    /// The locator's selector is no CSS selector.
    Selector(SelectorInvalid),
    /// The browser page's read failed with this Error code.
    Page(CallError),
}

/// The elements a locator matched in a served page's document, with what
/// their links resolve against.
#[derive(Clone, Debug)]
pub struct ServedLinks {
    /// The URL the document was reached at.
    pub url: String,
    /// The document's base URL.
    pub base_url: String,
    /// The already-parsed document base URL, always `Some` for served
    /// documents so link admission skips re-parsing (#5017).
    pub parsed_base_url: Option<ParsedUrl>,
    /// The encoding it was decoded in.
    pub encoding: &'static Encoding,
    /// Each element matched, in document order.
    pub elements: Vec<Matched>,
}

/// A page served from a document: the document, the tier that fetched it
/// and how that tier was chosen, the call that escalated it, if one did,
/// and the bodies of the responses its `page.request`s got.
#[derive(Clone)]
pub(in crate::tiers) struct ServedPage {
    document: Arc<ServedDocument>,
    /// The status its document was answered with.
    status: u16,
    http: HttpTier,
    choice: TierChoice,
    /// The first call its tier could not serve, under `auto`.
    escalated: Option<&'static str>,
    /// Its `page.request`s and navigations so far.
    requests: u64,
    bodies: BTreeMap<String, BodyHandle>,
    /// The URLs of its history's entries, oldest first, and the entry it
    /// is at.
    history: Vec<String>,
    at: usize,
    /// The type of its response when that is no HTML document (ADR
    /// 0119): the page then holds none.
    not_document: Option<String>,
    /// Unified selected non-HTML document state when this page holds the crawl
    /// request's own response whose exact MIME essence was explicitly selected
    /// in `crawl.content_types`.
    selected_doc: Option<SelectedDocument>,
    /// The encoding its document was read in and where that came from;
    /// none for a page holding no document.
    read: Option<Read>,
    /// What the readers of its untouched page read of its crawl request's
    /// own document, while the page holds it; nothing once a navigation
    /// replaced it.
    untouched: Arc<untouched::Read>,
    /// The Block cause its document's hand-off to the CPU pool classified
    /// (issue 2189); not classified once a navigation replaced the
    /// document.
    classified: Classified,
    /// The response of its crawl request's own document and its body,
    /// stored in the Run's folder only once `response.body` asks for it.
    own: Option<(PageResponse, Bytes)>,
    /// The invalid-certificate exception its document's host was reached
    /// through (ADR 0042).
    certificate_exception: Option<CertificateExceptionMark>,
    /// The Response recording or Response cache that answered in place of
    /// the network (ADRs 0046 and 0105, issue 802).
    origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    /// When the page's current document was originally observed, if known.
    observed_at: Option<std::time::SystemTime>,
    /// Whether an HTTP or HTTPS forward proxy forwarded its crawl request's
    /// own document itself (ADR 0053).
    forwarded: bool,
    /// What the attempt it belongs to handed over: the navigation gate and
    /// the lease its navigations and `page.request`s go through.
    hand_over: Arc<HandOver>,
    /// Each redirect hop its crawl request's chain followed to its
    /// document, in order, which the Frontier learns from (ADR 0120).
    redirects: Arc<[Redirected]>,
    /// Deferred Response cache entries held until Block classification and
    /// Page check pass (ADRs 0006 and 0046, issue 795).
    pending_cache: cached::DeferredStores,
}

impl ServedPage {
    /// The encoding its document was read in and where it came from, as
    /// Provenance records them (ADR 0119); `None` for a page holding no
    /// document, and on `light_browser`, where Lightpanda decoded the
    /// document itself, in an encoding the engine does not learn.
    fn encoding(&self) -> Option<EncodingProvenance> {
        self.read
            .filter(|_| self.choice.tier != FetchTier::LightBrowser)
            .map(|read| EncodingProvenance {
                encoding: read.encoding.name().to_owned(),
                source: Some(read.source.provenance()),
            })
    }

    pub(in crate::tiers) fn document(&self) -> &Arc<ServedDocument> {
        &self.document
    }

    /// Resolves `locator.test_id_attribute` for this served page: the Label's
    /// override when set, else the Run's resolved setting, else `data-testid`.
    pub(in crate::tiers) fn test_id_attribute(&self) -> String {
        if let Some(value) = self
            .hand_over
            .label_settings
            .get(LOCATOR_TEST_ID_ATTRIBUTE.name)
            .and_then(serde_json::Value::as_str)
        {
            return value.to_owned();
        }
        self.document.run.identity.settings().map_or_else(
            || DEFAULT_TEST_ID_ATTRIBUTE.to_owned(),
            |settings| {
                settings
                    .resolved()
                    .get::<&str>(&LOCATOR_TEST_ID_ATTRIBUTE)
                    .to_owned()
            },
        )
    }

    pub(in crate::tiers) fn observed_at(&self) -> Option<std::time::SystemTime> {
        self.observed_at
    }

    pub(super) fn status(&self) -> u16 {
        self.status
    }

    pub(in crate::tiers) fn http(&self) -> &HttpTier {
        &self.http
    }

    pub(in crate::tiers) fn choice(&self) -> &TierChoice {
        &self.choice
    }

    pub(in crate::tiers) fn escalated(&self) -> Option<&'static str> {
        self.escalated
    }

    pub(in crate::tiers) fn not_document(&self) -> Option<&str> {
        self.not_document.as_deref()
    }

    pub(in crate::tiers) fn selected_doc(&self) -> Option<&SelectedDocument> {
        self.selected_doc.as_ref()
    }

    pub(super) fn untouched(&self) -> &Arc<untouched::Read> {
        &self.untouched
    }

    pub(super) fn classified(&self) -> &Classified {
        &self.classified
    }

    pub(in crate::tiers) fn hand_over(&self) -> &Arc<HandOver> {
        &self.hand_over
    }

    pub(super) fn redirects(&self) -> &Arc<[Redirected]> {
        &self.redirects
    }

    pub(super) fn pending_cache(&self) -> &cached::DeferredStores {
        &self.pending_cache
    }

    pub(in crate::tiers) fn body(&self, request_id: &str) -> Option<&BodyHandle> {
        self.bodies.get(request_id)
    }

    pub(super) fn own_response(&self) -> Option<&PageResponse> {
        self.own.as_ref().map(|(response, _)| response)
    }

    pub(in crate::tiers) fn own_body_for(&self, request_id: &str) -> Option<OwnBody> {
        let (response, body) = self.own.as_ref()?;
        (response.request_id == request_id).then(|| OwnBody {
            run: Arc::clone(&self.document.run),
            url: response.url.clone(),
            request_id: response.request_id.clone(),
            body: body.clone(),
            document_encoding: response.encoding.clone(),
            content_type: response.headers.get("content-type").cloned(),
        })
    }

    /// Resolves a relative history entry (`0` = reload, `-1` = back, `+1` = forward).
    pub(in crate::tiers) fn history_entry(&self, delta: isize) -> Option<(String, History)> {
        let index = self.at.checked_add_signed(delta)?;
        self.history
            .get(index)
            .map(|url| (url.clone(), History::At(index)))
    }
}

/// Parts needed to store a served page's own response body in its Run's folder.
pub(in crate::tiers) struct OwnBody {
    pub(in crate::tiers) run: Arc<BrowserRun>,
    pub(in crate::tiers) url: String,
    pub(in crate::tiers) request_id: String,
    pub(in crate::tiers) body: Bytes,
    pub(in crate::tiers) document_encoding: Option<String>,
    pub(in crate::tiers) content_type: Option<String>,
}

/// Where a navigation's document goes in its served page's history.
#[derive(Clone, Copy, Debug)]
pub(in crate::tiers) enum History {
    /// A new entry after the one the page was at: `goto`.
    Pushed,
    /// This entry: `reload`, `goBack` and `goForward`.
    At(usize),
}

#[cfg(test)]
mod test_helpers {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use goodfetch_page::page_value::ServedDocument;
    use goodfetch_protocol::foxhound::fetch::FetchTier;
    use goodfetch_protocol::page::PageId;

    use super::{Classified, DocumentPage, HttpTier, PageState, Served, ServedPage, lock};
    use crate::cached;
    use crate::choice::TierChoice;
    use crate::gate::HandOver;
    use crate::headers::Headers;
    use crate::untouched;
    use crate::use_signals::UseSignals;

    impl Served {
        fn insert_test_document_page(
            &self,
            page_id: &PageId,
            document: Arc<ServedDocument>,
            http: HttpTier,
            choice: TierChoice,
            hand_over: Arc<HandOver>,
            url: String,
        ) {
            lock(&self.tables).pages.insert(
                page_id.clone(),
                PageState::Document(DocumentPage {
                    page: Arc::new(ServedPage {
                        document,
                        status: 200,
                        http,
                        choice,
                        escalated: None,
                        requests: 0,
                        bodies: BTreeMap::new(),
                        history: vec![url],
                        at: 0,
                        not_document: None,
                        selected_doc: None,
                        read: None,
                        untouched: Arc::new(untouched::Read::default()),
                        classified: Classified::NotRead,
                        own: None,
                        certificate_exception: None,
                        origin: None,
                        observed_at: None,
                        forwarded: false,
                        hand_over,
                        redirects: Arc::from([]),
                        pending_cache: cached::DeferredStores::default(),
                    }),
                    links: Headers::new(),
                    use_signals: UseSignals::default(),
                    encoding: encoding_rs::UTF_8,
                    replay: None,
                    pending_bytes: None,
                }),
            );
        }

        pub(in crate::tiers) fn insert_test_http_page(
            &self,
            page_id: &PageId,
            document: Arc<ServedDocument>,
            http: HttpTier,
            choice: TierChoice,
            hand_over: Arc<HandOver>,
        ) {
            let url = document.url.as_str().to_owned();
            self.insert_test_document_page(page_id, document, http, choice, hand_over, url);
        }

        pub(in crate::tiers) fn insert_test_discovered_api_page(
            &self,
            page_id: &PageId,
            document: Arc<ServedDocument>,
            http: HttpTier,
            hand_over: Arc<HandOver>,
        ) {
            self.insert_test_document_page(
                page_id,
                document,
                http,
                TierChoice {
                    tier: FetchTier::DiscoveredApi,
                    forced: Some(crate::choice::Forced {
                        label: None,
                        strict_http: false,
                    }),
                },
                hand_over,
                "http://127.0.0.1/feed".to_owned(),
            );
        }
    }
}
