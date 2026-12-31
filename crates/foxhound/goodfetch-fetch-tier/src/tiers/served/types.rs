//! Value types stored inside [`super::Served`]'s unified page table:
//! [`ServedPage`], [`LightPage`], [`BrowserRead`], [`NotDocument`],
//! [`ReplacedBody`], [`TableCounts`], and browser release helpers.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use encoding_rs::Encoding;
use goodfetch_engine::ParsedUrl;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Resolved;
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{ReleaseOptions, ServedDocument, SparePageMode};
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_BROWSER_PAGE_REUSE, CRAWL_BROWSER_SPARE_PAGE, CRAWL_BROWSER_SPARE_PAGE_IDLE,
};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::provenance::{CertificateExceptionMark, EncodingProvenance};
use goodfetch_protocol::page::{BodyHandle, PageResponse, SessionId};
use goodfetch_protocol::run::RunId;

use super::super::decoding::Classified;
use super::super::http_tier::HttpTier;
use super::super::selected_doc::SelectedDocument;
use crate::cached;
use crate::chain::Redirected;
use crate::charset::Read;
use crate::choice::TierChoice;
use crate::document::{Matched, SelectorInvalid};
use crate::gate::HandOver;
use crate::kept_responses::KeptResponses;
use crate::light_browser::LightSession;
use crate::untouched;

/// An out-of-process Lightpanda session and its open-page slot permit, held
/// while a live `light_browser` page is open.
pub(in crate::tiers) struct LiveLightSession {
    pub(in crate::tiers) session: Arc<LightSession>,
    /// Held until `close_light` finishes closing the target in Lightpanda.
    pub(in crate::tiers) _permit: tokio::sync::OwnedSemaphorePermit,
}

/// A live or scripted `light_browser` page tracked by [`super::Served`].
pub(in crate::tiers) struct LightPage {
    pub(super) choice: TierChoice,
    pub(super) escalated: Option<&'static str>,
    pub(super) http: HttpTier,
    pub(super) hand_over: Arc<HandOver>,
    pub(super) bodies: BTreeMap<String, BodyHandle>,
    pub(super) requests: u64,
    pub(super) live: Option<LiveLightSession>,
}

/// Whether `crawl.browser.page_reuse` is enabled for `run` (ADR 0143).
pub(in crate::tiers) fn page_reuse_enabled(run: &RunIdentity) -> bool {
    run.settings()
        .is_none_or(|settings| settings.resolved().get::<bool>(&CRAWL_BROWSER_PAGE_REUSE))
}

/// Computes [`ReleaseOptions`] from `run`'s `crawl.browser.*` settings and
/// whether the attempt ended cleanly (ADR 0143; #2182).
pub(in crate::tiers) fn release_options(run: &RunIdentity, healthy: bool) -> ReleaseOptions {
    let Some(settings) = run.settings() else {
        return ReleaseOptions {
            healthy,
            ..ReleaseOptions::default()
        };
    };
    release_options_from_resolved(settings.resolved(), healthy)
}

/// Computes [`ReleaseOptions`] from a resolved settings snapshot (ADR 0143).
pub(in crate::tiers) fn release_options_from_resolved(
    resolved: &Resolved,
    healthy: bool,
) -> ReleaseOptions {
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
pub(in crate::tiers) fn light_session_id(pooled: &SessionId) -> SessionId {
    SessionId(format!("{}.light", pooled.0))
}

/// What the document reader learned of one browser page's documents.
#[derive(Clone, Default)]
pub(in crate::tiers) struct BrowserRead {
    /// The type of its crawl request's own document, when its Label does
    /// not take it: its request ends `skipped`.
    pub(super) refused: Option<String>,
    /// The encoding its crawl request's own document was read in, and
    /// where that came from; none when only the browser's guess read it.
    pub(super) own: Option<Read>,
    /// While the page holds no document: what its response was.
    pub(super) not_document: Option<NotDocument>,
    /// Replaced main-document response body set by an `after_response` Hook
    /// (`{ body }`, ADR 0104), served by `response.body` in place of CDP's
    /// original network bytes.
    pub(super) replaced_body: Option<ReplacedBody>,
    /// The URL of the last main-frame document it reached, its own or a
    /// later one a script or the handler navigated to.
    pub(super) ended_at: Option<String>,
    /// Kept responses collected for this browser page's attempt, so
    /// `response.body` serves them (ADRs 0110 and 0121).
    pub(super) kept_responses: Option<(KeptResponses, Arc<BrowserRun>)>,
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

    pub(super) fn belongs_to_run(&self, run_id: &RunId) -> bool {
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
    pub(super) request_id: String,
    pub(super) body: Bytes,
    pub(super) document_encoding: Option<String>,
    pub(super) content_type: Option<String>,
    pub(super) run: Arc<BrowserRun>,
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
    pub(super) body: Bytes,
    /// Optional forced encoding from `fetch.encoding` when this is the crawl
    /// request's own response.
    pub(super) forced_encoding: Option<&'static Encoding>,
    /// The Run its body is stored in once `response.body` asks.
    pub(super) run: Arc<BrowserRun>,
    /// Unified selected non-HTML document state when this is the crawl
    /// request's own response and its Label explicitly named its exact MIME
    /// essence in `crawl.content_types`.
    pub(super) selected_doc: Option<SelectedDocument>,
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

/// Unified call-dispatch snapshot for one tracked page in [`super::Served`].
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

/// Live entry counts across [`super::super::FetchTiers`]'s per-attempt and
/// per-page tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableCounts {
    /// Live attempt ownership entries in `Tables::attempts`.
    pub by_attempt: usize,
    /// Live served document-tier pages in `Tables::pages`.
    pub open: usize,
    /// Live served document-tier pages carrying `Link` headers.
    pub links: usize,
    /// Live served document-tier pages carrying AI-use signals.
    pub use_signals: usize,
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

/// Why a page's links could not be read.
#[derive(Debug)]
pub enum LinksUnread {
    /// The locator's selector is no CSS selector.
    Selector(SelectorInvalid),
    /// The browser page's read failed with this Error code.
    Page(goodfetch_engine::CallError),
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
    pub(super) document: Arc<ServedDocument>,
    /// The status its document was answered with.
    pub(super) status: u16,
    pub(super) http: HttpTier,
    pub(super) choice: TierChoice,
    /// The first call its tier could not serve, under `auto`.
    pub(super) escalated: Option<&'static str>,
    /// Its `page.request`s and navigations so far.
    pub(super) requests: u64,
    pub(super) bodies: BTreeMap<String, BodyHandle>,
    /// The URLs of its history's entries, oldest first, and the entry it
    /// is at.
    pub(super) history: Vec<String>,
    pub(super) at: usize,
    /// The type of its response when that is no HTML document (ADR
    /// 0119): the page then holds none.
    pub(super) not_document: Option<String>,
    /// Unified selected non-HTML document state when this page holds the crawl
    /// request's own response whose exact MIME essence was explicitly selected
    /// in `crawl.content_types`.
    pub(super) selected_doc: Option<SelectedDocument>,
    /// The encoding its document was read in and where that came from;
    /// none for a page holding no document.
    pub(super) read: Option<Read>,
    /// What the readers of its untouched page read of its crawl request's
    /// own document, while the page holds it; nothing once a navigation
    /// replaced it.
    pub(super) untouched: Arc<untouched::Read>,
    /// The Block cause its document's hand-off to the CPU pool classified
    /// (issue 2189); not classified once a navigation replaced the
    /// document.
    pub(super) classified: Classified,
    /// The response of its crawl request's own document and its body,
    /// stored in the Run's folder only once `response.body` asks for it.
    pub(super) own: Option<(PageResponse, Bytes)>,
    /// The invalid-certificate exception its document's host was reached
    /// through (ADR 0042).
    pub(super) certificate_exception: Option<CertificateExceptionMark>,
    /// The Response recording or Response cache that answered in place of
    /// the network (ADRs 0046 and 0105, issue 802).
    pub(super) origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    /// When the page's current document was originally observed, if known.
    pub(super) observed_at: Option<std::time::SystemTime>,
    /// Whether an HTTP or HTTPS forward proxy forwarded its crawl request's
    /// own document itself (ADR 0053).
    pub(super) forwarded: bool,
    /// What the attempt it belongs to handed over: the navigation gate and
    /// the lease its navigations and `page.request`s go through.
    pub(super) hand_over: Arc<HandOver>,
    /// Each redirect hop its crawl request's chain followed to its
    /// document, in order, which the Frontier learns from (ADR 0120).
    pub(super) redirects: Arc<[Redirected]>,
    /// Deferred Response cache entries held until Block classification and
    /// Page check pass (ADRs 0006 and 0046, issue 795).
    pub(super) pending_cache: cached::DeferredStores,
}

impl ServedPage {
    /// The encoding its document was read in and where it came from, as
    /// Provenance records them (ADR 0119); `None` for a page holding no
    /// document, and on `light_browser`, where Lightpanda decoded the
    /// document itself, in an encoding the engine does not learn.
    pub(super) fn encoding(&self) -> Option<EncodingProvenance> {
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

    pub(in crate::tiers) fn observed_at(&self) -> Option<std::time::SystemTime> {
        self.observed_at
    }

    pub(in crate::tiers) fn status(&self) -> u16 {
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

    pub(in crate::tiers) fn untouched(&self) -> &Arc<untouched::Read> {
        &self.untouched
    }

    pub(in crate::tiers) fn classified(&self) -> &Classified {
        &self.classified
    }

    pub(in crate::tiers) fn hand_over(&self) -> &Arc<HandOver> {
        &self.hand_over
    }

    pub(in crate::tiers) fn redirects(&self) -> &Arc<[Redirected]> {
        &self.redirects
    }

    pub(in crate::tiers) fn pending_cache(&self) -> &cached::DeferredStores {
        &self.pending_cache
    }

    pub(in crate::tiers) fn body(&self, request_id: &str) -> Option<&BodyHandle> {
        self.bodies.get(request_id)
    }

    pub(in crate::tiers) fn own_response(&self) -> Option<&PageResponse> {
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
