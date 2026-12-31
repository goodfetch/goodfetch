//! Served-page lifecycle registry, unified per-`PageId` table, and document-tier
//! page operations (ADRs 0020, 0093, 0110, 0119, 0143 and 0148).
//!
//! Per-attempt ownership guards and reclamation live in `attempts`, browser and
//! live `light_browser` page state transitions live in `browser_state`,
//! `discovered_api` replay cursors and waiters live in `replay`, and value
//! types live in `types`.

mod attempts;
mod browser_state;
mod replay;
mod types;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use bytes::Bytes;
use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::home::Home;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_page::BrowserRun;
use goodfetch_page::blocks::Block;
use goodfetch_page::page_value::{BrowserPages, ServedDocument};
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::foxhound::provenance::CertificateExceptionMark;
use goodfetch_protocol::page::{BodyHandle, PageId, PageResponse, ResponseRedirect, SessionId};
use goodfetch_protocol::run::RunId;
use url::Url;

use attempts::{AttemptEntry, AttemptKey};
pub use attempts::{AttemptPages, HandOverScope};
pub(in crate::tiers) use attempts::{BorrowedAttemptKey, EarlyLightPageGuard, OwnOpening};
use replay::Replaying;
pub(in crate::tiers) use replay::{CursorNext, ReplayCursor, Replayed};
#[cfg(test)]
pub(in crate::tiers) use types::release_options_from_resolved;
pub(in crate::tiers) use types::{
    BrowserCallParts, BrowserRead, History, LightCall, LightPage, LiveLightSession, NotDocument,
    PageCall, ReplacedBody, ServedPage, light_session_id, page_reuse_enabled, release_options,
};
pub use types::{LinksUnread, ServedLinks, TableCounts};

use super::decoding::{Classified, Opened, PageFacts};
use super::http_tier::{BuiltError, HttpTier};
use super::provenance::{blocked, classifies_blocks, page_response};
use super::selected_doc::SelectedDocument;
use crate::cached;
use crate::chain::Redirected;
use crate::choice::{TierChoice, Unserved, unserved};
use crate::driver::Transport;
use crate::gate::HandOver;
use crate::light_browser::{LightBrowser, LightSession};
use crate::pending_bytes::PendingBytesGuard;
use crate::sync::{Mutex, MutexGuard};
use crate::transports::{BridgeUpstream, LocalSource};
use crate::untouched;
use crate::use_signals::UseSignals;

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

/// Canonical `closed` error returned when a page has already been removed from
/// [`Tables::pages`].
fn page_closed(page_id: &PageId) -> CallError {
    CallError::new(
        &goodfetch_protocol::connection::CLOSED,
        format!("the page `{}` is closed", page_id.0),
        &serde_json::json!({ "page_id": page_id }),
    )
}

/// Records `call` as the first escalation on a served or `light_browser` page
/// under `auto`, or returns `browser_required` when forced.
fn escalate_or_refuse(
    choice: &TierChoice,
    escalated: &mut Option<&'static str>,
    call: &'static str,
    waits: bool,
) -> CallError {
    let first = escalated.unwrap_or(call);
    match unserved(choice, first, waits) {
        Unserved::Escalated(error) => {
            if escalated.is_none() {
                *escalated = Some(first);
            }
            error
        }
        Unserved::Refused(error) => error,
    }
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
    /// What every Run's HTTP tier sends its hops with in place of direct
    /// `hyper-util`: the fetch tiers' test seam (ADR 0129's primitive), which a
    /// benchmark fills with pages served from memory (ADR 0134); `None` in
    /// every Product.
    transport: Option<Arc<dyn Transport>>,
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
/// own-browser ownership state accumulated during `open_browser`.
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

    pub(in crate::tiers) fn browser(&self) -> Option<&Arc<dyn BrowserPages>> {
        self.browser.get()
    }

    pub(in crate::tiers) fn set_browser(&self, pages: Arc<dyn BrowserPages>) {
        // A second composition of the same value keeps the first's pages.
        let _ = self.browser.set(pages);
    }

    pub(super) fn set_scripted_browser(&self, pages: Arc<dyn BrowserPages>) {
        if self.browser.set(pages).is_ok() {
            let _ = self.scripted_browser.set(());
        }
    }

    pub(in crate::tiers) fn has_scripted_browser(&self) -> bool {
        self.scripted_browser.get().is_some()
    }

    pub(in crate::tiers) async fn open_light_session(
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

    pub(in crate::tiers) fn retire_light(&self, run_id: &RunId, pooled: &SessionId) {
        self.light.retire(run_id, pooled);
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

    pub(in crate::tiers) fn page_links(&self, page_id: &PageId) -> crate::headers::Headers {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .map(|doc| doc.links.clone())
            .unwrap_or_default()
    }

    pub(in crate::tiers) fn open_for_links(
        &self,
        page_id: &PageId,
    ) -> Option<(Arc<ServedDocument>, &'static Encoding, Arc<untouched::Read>)> {
        let tables = lock(&self.tables);
        let doc = tables.pages.get(page_id)?.as_document()?;
        Some((
            Arc::clone(&doc.page.document),
            doc.encoding,
            Arc::clone(&doc.page.untouched),
        ))
    }

    pub(in crate::tiers) fn open_for_fields(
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

    pub(in crate::tiers) fn is_served_page(&self, page_id: &PageId) -> bool {
        lock(&self.tables)
            .pages
            .get(page_id)
            .is_some_and(|state| matches!(state, PageState::Document(_)))
    }

    pub(in crate::tiers) fn is_light_page(&self, page_id: &PageId) -> bool {
        lock(&self.tables)
            .pages
            .get(page_id)
            .is_some_and(|state| matches!(state, PageState::Light(_)))
    }

    pub(in crate::tiers) fn document(&self, page_id: &PageId) -> Option<Arc<ServedDocument>> {
        lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .map(|doc| Arc::clone(&doc.page.document))
    }

    pub(in crate::tiers) fn enclosing(&self, page_id: &PageId) -> Option<Enclosing> {
        let hand_over = lock(&self.tables)
            .pages
            .get(page_id)
            .and_then(PageState::as_document)
            .map(|doc| Arc::clone(&doc.page.hand_over))?;
        hand_over.lease.enclosing()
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
            return page_closed(page_id);
        };
        let mut escalated = doc.page.escalated;
        let error = escalate_or_refuse(&doc.page.choice, &mut escalated, call, waits);
        if escalated != doc.page.escalated {
            Arc::make_mut(&mut doc.page).escalated = escalated;
        }
        error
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
        pub(in crate::tiers) fn insert_test_discovered_api_page(
            &self,
            page_id: &PageId,
            document: Arc<ServedDocument>,
            http: HttpTier,
            hand_over: Arc<HandOver>,
        ) {
            lock(&self.tables).pages.insert(
                page_id.clone(),
                PageState::Document(DocumentPage {
                    page: Arc::new(ServedPage {
                        document,
                        status: 200,
                        http,
                        choice: TierChoice {
                            tier: FetchTier::DiscoveredApi,
                            forced: Some(crate::choice::Forced {
                                label: None,
                                strict_http: false,
                            }),
                        },
                        escalated: None,
                        requests: 0,
                        bodies: BTreeMap::new(),
                        history: vec!["http://127.0.0.1/feed".to_owned()],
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
    }
}
