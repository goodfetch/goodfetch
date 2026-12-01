//! The tiers that serve a crawl request (spec #579; ADRs 0020, 0087 and
//! 0093), and the crate's one composition value, [`FetchTiers`]: the seam
//! Foxhound's composition sets on Collie's pages, and the tiers its crawl
//! serves requests with. On the `http` tier, [`HttpTier`] fetches a
//! request's document over reqwest through the fetch driver, and
//! [`FetchTiers::serve`] opens a page served from it, which the handler
//! reads through `page.formats` and whose other calls the `calls` module
//! serves, escalates or refuses; on the `browser` tier,
//! [`FetchTiers::browser`] opens Collie's own page for the handler. The
//! tier each request takes is the `choice` module's; a forced tier not
//! built yet refuses the crawl's start.
//!
//! A served page's document is read in the encoding ADR 0119's order finds
//! (the `charset` module); the links a locator matches in it are read for
//! `enqueueLinks` with that encoding, in which their queries are
//! percent-encoded (ADR 0120). Its request's Label takes only the types its
//! `crawl.content_types` lists (the `content_types` module): another ends
//! the request `skipped` with `content_type`, its body unread, and an
//! accepted type that is no HTML or XHTML opens a page holding no
//! document, which the Frontier learns nothing from and the Page check
//! does not judge. Each page keeps its request's own response, whose body
//! `response.body` reads.
//!
//! Size: the crate's one composition value and the pages it serves, each
//! method a step of one served page's life, from its fetch on the tier
//! its Session takes to its close.

use std::borrow::Borrow;
use std::collections::{BTreeMap, BTreeSet};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::Duration;

use crate::sync::{Mutex, MutexGuard};

use bytes::Bytes;
use bytestring::ByteString;
use encoding_rs::Encoding;
use goodfetch_counted_work::{CountedWork, Row};
use goodfetch_encoding::Kind;
use goodfetch_engine::deadline::Enclosing;
use goodfetch_engine::dns::{HostMapping, ResolverSource};
use goodfetch_engine::egress::Policy;
use goodfetch_engine::happy_eyeballs::Delays;
use goodfetch_engine::home::Home;
use goodfetch_engine::known_certificates::ExceptionKind;
use goodfetch_engine::retry_after::{self, RetryAfter};
use goodfetch_engine::robots_txt::{Answer, MAX_SIZE};
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::run_trace::RunTrace;
use goodfetch_engine::runs::{ReportWarnings, RunKeys};
use goodfetch_engine::settings::{Effective, Resolved, RunSettings, get_or_default};
use goodfetch_engine::tls::{
    CertificateExceptions, ClientCertificates, ExceptionUsed, PinBook, Trust,
};
use goodfetch_page::BrowserRun;

use goodfetch_engine::response_cache::Caching;
use goodfetch_engine::{
    Answered, CALLER, CallContext, CallError, EngineContext, GuardAnswer, ReadParams, RunOfCall,
    named,
};
use goodfetch_extractor::BuiltIn;
use goodfetch_extractor::fields::Found;
use goodfetch_page::HeaderPlaceholders;
use goodfetch_page::blocks::Block;
use goodfetch_page::document_request::{DocumentRequest, Unread};
use goodfetch_page::page_value::{
    BrowserPages, BrowserSampleFacts, CosmeticSelectors, DiscoveredByClicking, HandlerPages,
    KeptFrom, KeptTree, Observer, OwnFetch, PageOpening, PageValue, PooledSession, ProgramPages,
    Reader, ReleaseOptions, RemovedFields, RemovedFieldsSlot, ServedDocument, ServedFormatsAhead,
    SparePageMode,
};
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::catalog::{Product, Setting};
use goodfetch_protocol::connection::CLOSED;
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_BROWSER_PAGE_REUSE, CRAWL_BROWSER_SPARE_PAGE, CRAWL_BROWSER_SPARE_PAGE_IDLE,
    CRAWL_CONTENT_TYPES, CRAWL_HANDLE_STATUSES, CRAWL_START, CrawlRequest,
};
use goodfetch_protocol::foxhound::fetch::{
    FETCH_BACKEND, FETCH_ENCODING, FETCH_HEDGE_ENABLED, FETCH_LIGHT_BROWSER, FETCH_REDIRECT_MAX,
    FETCH_TIER, FETCH_TIER_RACE, FetchTier, IDENTIFIED_CONTACT, REDIRECT_MAX_LIMIT,
};
use goodfetch_protocol::foxhound::frontier::{CRAWL_REQUEST_LINKS, HttpBody};
use goodfetch_protocol::foxhound::outcomes::SkipReason;
use goodfetch_protocol::foxhound::provenance::{
    CertificateExceptionKind, CertificateExceptionMark,
};
use goodfetch_protocol::foxhound::provenance::{
    EncodingProvenance, EncodingSource, ForcedBy, TierChosen, TierProvenance,
};
use goodfetch_protocol::foxhound::report::BROWSER_VERSION_UNREAD;
use goodfetch_protocol::foxhound::settings::FETCH_BLOCK_CLASSIFICATION;
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::emulation::BROWSER_LOCALE;
use goodfetch_protocol::page::proxy::{PROXY_COUNTRY, PROXY_KIND, PROXY_PROVIDER, PROXY_SERVER};
use goodfetch_protocol::page::read::PageField;
use goodfetch_protocol::page::{
    BLOCKED, BlockedDetails, BodyHandle, FormatsRequest, Navigated, PageAttempt, PageFormats,
    PageId, PageResponse, SessionId,
};
use goodfetch_protocol::run::{RunId, RunWarning};
use goodfetch_protocol::settings::page_check::PageCheck;
use goodfetch_protocol::settings::{
    CAPABILITY_UNAVAILABLE, CapabilityUnavailableDetails, SETTING_INVALID, SettingInvalidDetails,
    SettingsLayer,
};
use goodfetch_protocol::tls::{TLS_ACCEPT_INVALID_CERTS, TLS_CLIENT_CERTIFICATES};
use url::Url;

use crate::backend::{self, FetchBackendTransport};
use crate::cached;
use crate::canonical::canonical;
use crate::chain::{
    Followed, Following, HopRead, Reading, Redirected, Skip, Stop, Unfollowed, follow_reading,
};
use crate::charset::{Read, Text};
use crate::choice::{
    ENCODING_CALL, LabelSettings, RunTier, TierChoice, Unserved, undeclared, unsendable, unserved,
};
use crate::content_types::{Accepts, ContentTypes, is_document, typed};
use crate::cookies::{Jars, WithJar};
use crate::discovered_api::Plan;
use crate::document::{self, Matched, SelectorInvalid, matched};
use crate::driver::{
    FetchBounds, FetchFailure, FetchOptions, Fetched, Hop, OwnDocument, Transport, fetch_with,
};
use crate::expected_page::{self, Verdict};
use crate::gate::{Admitted, ChainGate, EndedLease, Gate, HandOver, Lease, RobotsTxtFetch};
use crate::light_browser::{LightBrowser, LightSession};
use crate::pending_bytes::{AttemptBytes, PendingBytesGuard};
use crate::proxied::SessionProxies;
use crate::redundant::{OfRun, Redundant, Requester};
use crate::transports::{
    AddressCheck, BridgeUpstream, BrowserFetch, LocalSource, Reqwest, TransportConfig,
    TransportIdentity,
};
use crate::untouched::{self, Passed, UntouchedReaders};
use crate::use_signals::UseSignals;

pub(crate) mod calls;
mod reading;
mod sitemap;
pub use sitemap::{SourceHeaders, SyndicationFetched, WebSubSubscribeError};
#[cfg(test)]
mod tests;

/// Foxhound's fetch tiers: the pages they serve, which Collie's page
/// crate reads through it as its [`HandlerPages`] seam, and
/// the tier each Run's crawl requests take. Cheap to clone; every clone
/// shares the pages.
#[derive(Clone, Default)]
pub struct FetchTiers {
    served: Arc<Served>,
}

#[derive(Default)]
struct Served {
    pages: Mutex<Pages>,
    /// Live crawl attempts keyed by `(RunId, crawl_request_id, lease_epoch)`.
    handed: Mutex<BTreeMap<AttemptKey, AttemptEntry>>,
    /// How the browser tier opens Collie's pages, which the page crate
    /// hands over once the engine is composed.
    browser: OnceLock<Arc<dyn BrowserPages>>,
    /// The light-browser tier's Lightpanda build, prepared at its first
    /// run (ADR 0020), and one running `lightpanda serve` per Session (issue
    /// 1653).
    light: LightBrowser,
    /// Live Lightpanda CDP pages open in `goodfetch-page` (issue 1653),
    /// guarded here so `Layout` and `Gesture` calls escalate or return
    /// `browser_required` and `page.request` runs through the Session's HTTP
    /// transport without opening a second target in Lightpanda.
    light_pages: Mutex<BTreeMap<PageId, LightPage>>,
    /// What every Run's HTTP tier sends its hops with in place of reqwest:
    /// the fetch tiers' test seam (ADR 0129's primitive), which a
    /// benchmark fills with pages served from memory (ADR 0134); `None` in
    /// every Product.
    transport: Option<Arc<dyn Transport>>,
}

pub(super) struct LightPage {
    pub(super) choice: TierChoice,
    pub(super) escalated: Option<&'static str>,
    pub(super) http: HttpTier,
    pub(super) hand_over: Arc<HandOver>,
    pub(super) bodies: BTreeMap<String, BodyHandle>,
    pub(super) requests: u64,
    session: Arc<LightSession>,
    /// Held until `close_light` finishes closing the target in Lightpanda.
    _permit: tokio::sync::OwnedSemaphorePermit,
}

/// Whether `crawl.browser.page_reuse` is enabled for `run` (ADR 0143).
fn page_reuse_enabled(run: &RunIdentity) -> bool {
    run.settings()
        .is_none_or(|settings| settings.resolved().get::<bool>(&CRAWL_BROWSER_PAGE_REUSE))
}

/// Computes [`ReleaseOptions`] from `run`'s `crawl.browser.*` settings and
/// whether the attempt ended cleanly (ADR 0143; #2182).
fn release_options(run: &RunIdentity, healthy: bool) -> ReleaseOptions {
    let Some(settings) = run.settings() else {
        return ReleaseOptions {
            healthy,
            ..ReleaseOptions::default()
        };
    };
    release_options_from_resolved(settings.resolved(), healthy)
}

/// Computes [`ReleaseOptions`] from a resolved settings snapshot (ADR 0143).
fn release_options_from_resolved(resolved: &Resolved, healthy: bool) -> ReleaseOptions {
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
fn light_session_id(pooled: &SessionId) -> SessionId {
    SessionId(format!("{}.light", pooled.0))
}

/// Snapshot of a live `light_browser` page needed to dispatch one call.
struct LightCallState {
    choice: TierChoice,
    escalated: Option<&'static str>,
    http: HttpTier,
    hand_over: Arc<HandOver>,
    stored_body: Option<BodyHandle>,
}

/// Snapshot of a browser page's non-document and kept-response state.
struct BrowserPageState {
    not_document: Option<reading::NotDocument>,
    kept_responses: Option<(crate::kept_responses::KeptResponses, Arc<BrowserRun>)>,
}

impl Served {
    /// The served page `page_id`, while it is open.
    fn served_page(&self, page_id: &PageId) -> Option<Arc<ServedPage>> {
        lock(&self.pages).open.get(page_id).map(Arc::clone)
    }

    /// Closes the served page `page_id`, answering what it held as it closed.
    fn close(&self, page_id: &PageId) -> Option<PageFacts> {
        let mut pages = lock(&self.pages);
        pages.links.remove(page_id);
        pages.encodings.remove(page_id);
        if let Some(replaying) = pages.replays.remove(page_id)
            && let Some(kept) = replaying.kept
        {
            kept.end();
        }
        pages.pending_bytes.remove(page_id);
        let use_signals = pages.use_signals.remove(page_id).unwrap_or_default();
        let page = Arc::unwrap_or_clone(pages.open.remove(page_id)?);
        let lookup = BorrowedAttemptKey::from_hand_over(&page.hand_over);
        if let Some(owned) = pages.by_attempt.get_mut(lookup.as_lookup()) {
            owned.served.remove(page_id);
        }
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

    /// Removes `page_id` from `pages.browser` and any owning attempt's
    /// tracking sets, ending its kept-responses collector if present.
    fn detach_browser_page(&self, page_id: &PageId) {
        let kept = {
            let mut pages = lock(&self.pages);
            if let Some(key) = pages.own_browser_owners.remove(page_id)
                && let Some(owned) = pages.by_attempt.get_mut(&key)
            {
                owned.own_browser.remove(page_id);
                owned.browser.remove(page_id);
                owned.light.remove(page_id);
            }
            pages.pending_bytes.remove(page_id);
            pages
                .browser
                .remove(page_id)
                .and_then(|read| read.kept_responses)
                .map(|(kept, _)| kept)
        };
        if let Some(kept) = kept {
            kept.end();
        }
    }

    /// Reclaims every table entry owned by `key` when its [`AttemptPages`]
    /// guard drops (normally, on panic, or on abrupt Run stop).
    fn reclaim_attempt(&self, key: &AttemptKey, run: &Arc<BrowserRun>) {
        if let Some(mut handed) = self.handed.lock_on_drop() {
            handed.remove(key);
        }
        let mut kept_to_end = Vec::new();
        let owned = if let Some(mut pages) = self.pages.lock_on_drop() {
            pages.by_attempt.remove(key).inspect(|owned| {
                pages.reclaim_owned(owned, &mut kept_to_end);
            })
        } else {
            None
        };
        for kept in kept_to_end {
            kept.end();
        }
        let Some(owned) = owned else {
            return;
        };
        let mut held_light: BTreeMap<PageId, LightPage> = BTreeMap::new();
        if (!owned.light.is_empty() || !owned.own_browser.is_empty())
            && let Some(mut light_pages) = self.light_pages.lock_on_drop()
        {
            for page_id in owned.light.iter().chain(owned.own_browser.iter()) {
                if let Some(page) = light_pages.remove(page_id) {
                    held_light.insert(page_id.clone(), page);
                }
            }
        }
        let browser_pages = self.browser.get().map(Arc::clone);
        let can_spawn =
            !run.identity.owner().is_cancelled() && tokio::runtime::Handle::try_current().is_ok();
        if let Some(pages) = browser_pages.filter(|_| can_spawn) {
            for page_id in owned.own_browser {
                let pages = Arc::clone(&pages);
                let light = held_light.remove(&page_id);
                run.identity.spawn(async move {
                    pages.close(&page_id).await;
                    drop(light);
                });
            }
        }
        drop(held_light);
    }

    /// Sweeps every remaining table entry belonging to `run_id` when its
    /// crawl Run ends (safe to call from `Drop` during panic unwinding, ADR 0148).
    fn sweep_run(&self, run_id: &RunId) {
        if let Some(mut handed) = self.handed.lock_on_drop() {
            handed.retain(|key, _| !key.matches_run(run_id));
        }
        let mut kept_to_end = Vec::new();
        if let Some(mut pages) = self.pages.lock_on_drop() {
            let keys: Vec<AttemptKey> = pages
                .by_attempt
                .keys()
                .filter(|key| key.matches_run(run_id))
                .cloned()
                .collect();
            for key in keys {
                if let Some(owned) = pages.by_attempt.remove(&key) {
                    pages.reclaim_owned(&owned, &mut kept_to_end);
                }
            }
            let stray_open: Vec<PageId> = pages
                .open
                .iter()
                .filter(|(_, page)| page.hand_over.run().identity.id() == run_id)
                .map(|(page_id, _)| page_id.clone())
                .collect();
            for page_id in stray_open {
                pages.open.remove(&page_id);
                pages.links.remove(&page_id);
                pages.encodings.remove(&page_id);
                pages.replays.remove(&page_id);
                pages.use_signals.remove(&page_id);
                pages.pending_bytes.remove(&page_id);
            }
            let stray_owners: Vec<PageId> = pages
                .own_browser_owners
                .iter()
                .filter(|(_, key)| key.matches_run(run_id))
                .map(|(page_id, _)| page_id.clone())
                .collect();
            for page_id in stray_owners {
                pages.own_browser_owners.remove(&page_id);
                pages.pending_bytes.remove(&page_id);
                if let Some(read) = pages.browser.remove(&page_id)
                    && let Some((kept, _)) = read.kept_responses
                {
                    kept_to_end.push(kept);
                }
            }
            let stray_browser: Vec<PageId> = pages
                .browser
                .iter()
                .filter(|(_, read)| {
                    read.kept_responses
                        .as_ref()
                        .is_some_and(|(_, run)| run.identity.id() == run_id)
                        || read
                            .not_document
                            .as_ref()
                            .is_some_and(|doc| doc.run.identity.id() == run_id)
                })
                .map(|(page_id, _)| page_id.clone())
                .collect();
            for page_id in stray_browser {
                pages.pending_bytes.remove(&page_id);
                if let Some(read) = pages.browser.remove(&page_id)
                    && let Some((kept, _)) = read.kept_responses
                {
                    kept_to_end.push(kept);
                }
            }
        }
        for kept in kept_to_end {
            kept.end();
        }
        let mut held_light = Vec::new();
        let mut stray_light_ids = Vec::new();
        if let Some(mut light_pages) = self.light_pages.lock_on_drop() {
            let stray_light: Vec<PageId> = light_pages
                .iter()
                .filter(|(_, page)| page.hand_over.run().identity.id() == run_id)
                .map(|(page_id, _)| page_id.clone())
                .collect();
            for page_id in stray_light {
                if let Some(page) = light_pages.remove(&page_id) {
                    stray_light_ids.push(page_id);
                    held_light.push(page);
                }
            }
        }
        if !stray_light_ids.is_empty()
            && let Some(mut pages) = self.pages.lock_on_drop()
        {
            for page_id in &stray_light_ids {
                pages.pending_bytes.remove(page_id);
            }
        }
        drop(held_light);
    }

    /// The ID of the next `page.request` of the served page `page_id`.
    fn next_request(&self, page_id: &PageId) -> String {
        let mut pages = lock(&self.pages);
        let number = pages.open.get_mut(page_id).map_or(0, |page| {
            let page = Arc::make_mut(page);
            page.requests += 1;
            page.requests
        });
        format!("{}-request-{number}", page_id.0)
    }

    /// Keeps `body`, the response body of the served page `page_id`'s
    /// request `request_id`, for `response.body`.
    fn keep_body(&self, page_id: &PageId, request_id: &str, body: BodyHandle) {
        if let Some(page) = lock(&self.pages).open.get_mut(page_id) {
            Arc::make_mut(page)
                .bodies
                .insert(request_id.to_owned(), body);
        }
    }

    /// Puts the document `opened`, which a navigation of the served page
    /// `page_id` reached, in its old one's place, where `at` says in the
    /// page's history.
    fn navigated(&self, page_id: &PageId, opened: Opened, at: History) {
        let mut pages = lock(&self.pages);
        let Some(page) = pages.open.get_mut(page_id) else {
            return;
        };
        let page = Arc::make_mut(page);
        match at {
            History::Pushed => {
                page.history.truncate(page.at + 1);
                page.history.push(opened.document.url.clone());
                page.at = page.history.len() - 1;
            }
            History::At(entry) => {
                page.at = entry;
                if let Some(url) = page.history.get_mut(entry) {
                    url.clone_from(&opened.document.url);
                }
            }
        }
        page.document = Arc::clone(&opened.document);
        page.not_document.clone_from(&opened.not_document);
        page.read = opened.read;
        page.untouched = Arc::clone(&opened.untouched);
        page.classified = Classified::NotRead;
        pages.opened(page_id, opened);
    }

    /// The error of `call` on the served page `page_id`, which its tier
    /// cannot serve exactly: under `auto` the page is escalated, by its
    /// first such call; under a forced tier `browser_required`. `waits`
    /// when the call waits for content the document lacks.
    fn unserved(&self, page_id: &PageId, call: &'static str, waits: bool) -> CallError {
        let mut pages = lock(&self.pages);
        let Some(page) = pages.open.get_mut(page_id) else {
            return CallError::new(
                &goodfetch_protocol::connection::CLOSED,
                format!("the page `{}` is closed", page_id.0),
                &serde_json::json!({ "page_id": page_id }),
            );
        };
        let first = page.escalated.unwrap_or(call);
        match unserved(&page.choice, first, waits) {
            Unserved::Escalated(error) => {
                if page.escalated.is_none() {
                    Arc::make_mut(page).escalated = Some(first);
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
    async fn classified(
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

    /// The non-document response and kept responses held for the browser page
    /// `page_id`, if any.
    fn browser_page_state(&self, page_id: &PageId) -> Option<BrowserPageState> {
        let pages = lock(&self.pages);
        let read = pages.browser.get(page_id)?;
        Some(BrowserPageState {
            not_document: read.not_document.clone(),
            kept_responses: read.kept_responses.clone(),
        })
    }

    /// Snapshot of the live `light_browser` page `page_id` for call dispatch,
    /// including a kept `page.request` body if `body_request_id` matches one.
    fn light_page_call(
        &self,
        page_id: &PageId,
        body_request_id: Option<&str>,
    ) -> Option<LightCallState> {
        let pages = lock(&self.light_pages);
        let page = pages.get(page_id)?;
        let stored_body = body_request_id.and_then(|id| page.bodies.get(id).cloned());
        Some(LightCallState {
            choice: page.choice.clone(),
            escalated: page.escalated,
            http: page.http.clone(),
            hand_over: Arc::clone(&page.hand_over),
            stored_body,
        })
    }

    /// Allocates the next `page.request` ID on the live `light_browser` page
    /// `page_id`, or `closed` if it has already closed.
    fn next_light_request(&self, page_id: &PageId) -> Result<String, CallError> {
        let mut pages = lock(&self.light_pages);
        let Some(page) = pages.get_mut(page_id) else {
            return Err(CallError::new(
                &goodfetch_protocol::connection::CLOSED,
                format!("the page `{}` is closed", page_id.0),
                &serde_json::json!({ "page_id": page_id }),
            ));
        };
        page.requests += 1;
        Ok(format!("light-request-{}", page.requests))
    }

    /// Keeps `body`, the response body of `page_id`'s `page.request`
    /// `request_id`, for `response.body`.
    fn keep_light_body(&self, page_id: &PageId, request_id: String, body: BodyHandle) {
        if let Some(page) = lock(&self.light_pages).get_mut(page_id) {
            page.bodies.insert(request_id, body);
        }
    }

    /// Whether `page_id` is a live `light_browser` page and records `call`
    /// as its escalation under `auto` or returns `browser_required` when
    /// forced.
    fn unserved_light(&self, page_id: &PageId, call: &'static str) -> CallError {
        let mut pages = lock(&self.light_pages);
        let Some(page) = pages.get_mut(page_id) else {
            return CallError::new(
                &goodfetch_protocol::connection::CLOSED,
                format!("the page `{}` is closed", page_id.0),
                &serde_json::json!({ "page_id": page_id }),
            );
        };
        let first = page.escalated.unwrap_or(call);
        match unserved(&page.choice, first, false) {
            Unserved::Escalated(error) => {
                if page.escalated.is_none() {
                    page.escalated = Some(first);
                }
                error
            }
            Unserved::Refused(error) => error,
        }
    }

    /// Arms `waiter` on the `discovered_api` page `page_id`, returning `false`
    /// if the page has no replay plan.
    fn arm_waiter(&self, page_id: &PageId, waiter: Waiter) -> bool {
        let mut pages = lock(&self.pages);
        let Some(replaying) = pages.replays.get_mut(page_id) else {
            return false;
        };
        replaying
            .waiters
            .retain(|waiter| !waiter.answer.is_closed());
        replaying.waiters.push(waiter);
        true
    }

    /// Reads the stored or capped body of a kept response on a
    /// `discovered_api` page for `response.body`.
    fn replayed_kept_body(
        &self,
        page_id: &PageId,
        request_id: &str,
        run: &Arc<BrowserRun>,
    ) -> Option<crate::kept_responses::KeptBodyFuture> {
        let kept = lock(&self.pages)
            .replays
            .get(page_id)
            .and_then(|replaying| replaying.kept.clone())?;
        kept.body(request_id, run)
    }

    /// Whether a wait is armed on the served page `page_id`.
    fn has_armed_waiters(&self, page_id: &PageId) -> bool {
        lock(&self.pages)
            .replays
            .get(page_id)
            .is_some_and(|replaying| {
                replaying
                    .waiters
                    .iter()
                    .any(|waiter| !waiter.answer.is_closed())
            })
    }

    /// Whether any live armed waiter on `page_id` matches `url`.
    fn matches_waiter(&self, page_id: &PageId, url: &str) -> bool {
        lock(&self.pages)
            .replays
            .get(page_id)
            .is_some_and(|replaying| {
                replaying
                    .waiters
                    .iter()
                    .any(|waiter| !waiter.answer.is_closed() && waiter.pattern.matches(url))
            })
    }

    /// Tells every wait armed on `page_id` matching `url` (or all armed waits
    /// when `url` is `None`) what came of the replay.
    fn tell_waiters(&self, page_id: &PageId, url: Option<&str>, replayed: &Replayed) {
        let mut pages = lock(&self.pages);
        let Some(replaying) = pages.replays.get_mut(page_id) else {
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

    pub(super) fn as_lookup(&self) -> &(dyn AttemptKeyLookup + 'a) {
        self
    }
}

impl AttemptKeyLookup for BorrowedAttemptKey<'_> {
    fn key_parts(&self) -> (&str, &str, u64) {
        (self.run_id, self.crawl_request_id, self.lease_epoch)
    }
}

/// Key identifying one live crawl attempt in [`FetchTiers`].
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AttemptKey {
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
    pub(super) fn from_hand_over(hand_over: &HandOver) -> Self {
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

/// Live hand-over state for one crawl attempt.
struct AttemptEntry {
    hand_over: Arc<HandOver>,
    /// Monotonic token counter for active [`OwnOpening`] guards on this attempt.
    next_own_token: u64,
    /// Active hand-overs during `open_browser_session` or `browser_opening`,
    /// keyed by monotonic token so out-of-order drops during a tier race plus
    /// escalation never clear a newer opening's `own_hand_over`.
    own_hand_overs: Vec<(u64, Arc<HandOver>)>,
}

/// Scoped guard registering an active `own_hand_over` for one attempt while its
/// own browser session or crawl page opens.
struct OwnOpening {
    served: Arc<Served>,
    entry: Option<(AttemptKey, u64)>,
}

impl OwnOpening {
    fn enter(
        served: &Arc<Served>,
        lookup: BorrowedAttemptKey<'_>,
        hand_over: Arc<HandOver>,
    ) -> Self {
        let mut handed = lock(&served.handed);
        let key = handed
            .get_key_value(lookup.as_lookup())
            .map(|(key, _)| key.clone());
        let entry = key.and_then(|key| {
            let slot = handed.get_mut(&key)?;
            let token = slot.next_own_token;
            slot.next_own_token += 1;
            slot.own_hand_overs.push((token, hand_over));
            Some((key, token))
        });
        Self {
            served: Arc::clone(served),
            entry,
        }
    }
}

impl Drop for OwnOpening {
    fn drop(&mut self) {
        if let Some((key, token)) = self.entry.take()
            && let Some(mut handed) = self.served.handed.lock_on_drop()
            && let Some(entry) = handed.get_mut(&key)
        {
            entry.own_hand_overs.retain(|(active, _)| *active != token);
        }
    }
}

/// The pages currently owned by one live attempt across every tier.
#[derive(Default)]
pub(super) struct OwnedPages {
    /// Served document-tier pages (`pages.open`, `links`, `encodings`,
    /// `use_signals`, `replays`).
    pub(super) served: BTreeSet<PageId>,
    /// Browser reader entries (`pages.browser`), including the attempt's own
    /// browser/light page, handler-opened pages, and popups.
    pub(super) browser: BTreeSet<PageId>,
    /// The attempt's own browser pages opened via `FetchTiers::browser*` or
    /// `FetchTiers::open_light`, closed on guard drop if not already released
    /// or closed.
    pub(super) own_browser: BTreeSet<PageId>,
    /// Live Lightpanda pages in `Served::light_pages`.
    pub(super) light: BTreeSet<PageId>,
}

/// Ownership guard for one crawl attempt's pages across every tier.
///
/// Created once per attempt via [`FetchTiers::attempt_pages`] and dropped when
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
            && let Some(mut handed) = self.served.handed.lock_on_drop()
            && let Some(entry) = handed.get_mut(&self.key)
        {
            entry.hand_over = previous;
        }
    }
}

impl AttemptPages {
    /// Updates the attempt's live [`HandOver`] (for example, once
    /// `before_request` Hooks add secret headers).
    pub fn update_hand_over(&self, hand_over: Arc<HandOver>) {
        if let Some(entry) = lock(&self.served.handed).get_mut(&self.key) {
            entry.hand_over = hand_over;
        }
    }

    /// Replaces the attempt's live [`HandOver`] for the lifetime of the
    /// returned guard (for example, attaching a browser-sample `Capture`),
    /// restoring the previous [`HandOver`] on exit, cancellation, or panic.
    pub fn scoped_hand_over(&self, hand_over: Arc<HandOver>) -> HandOverScope {
        let previous = lock(&self.served.handed)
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

/// Live entry counts across [`FetchTiers`]'s per-attempt and per-page tables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableCounts {
    /// Live entries in `Served::handed`.
    pub handed: usize,
    /// Live attempt ownership entries in `Pages::by_attempt`.
    pub by_attempt: usize,
    /// Live served document-tier pages in `Pages::open`.
    pub open: usize,
    /// Live `Link` header entries in `Pages::links`.
    pub links: usize,
    /// Live AI-use signal entries in `Pages::use_signals`.
    pub use_signals: usize,
    /// Live document encoding entries in `Pages::encodings`.
    pub encodings: usize,
    /// Live browser-reader entries in `Pages::browser`.
    pub browser: usize,
    /// Live reverse-ownership entries in `Pages::own_browser_owners`.
    pub own_browser_owners: usize,
    /// Live replay plans in `Pages::replays`.
    pub replays: usize,
    /// Live pending-bytes guards in `Pages::pending_bytes`.
    pub pending_bytes: usize,
    /// Live Lightpanda pages in `Served::light_pages`.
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
struct Pages {
    /// The number of the next page served.
    next: u64,
    /// Pages currently owned by each live attempt.
    by_attempt: BTreeMap<AttemptKey, OwnedPages>,
    /// Each open page's state, shared with the calls that read it: a
    /// change after a call took it copies it, never a call (E1-5).
    open: BTreeMap<PageId, Arc<ServedPage>>,
    /// The `Link` header fields of each open page that had any, where
    /// its `rel=canonical` may be.
    links: BTreeMap<PageId, crate::headers::Headers>,
    /// The AI-use signals each open page's response carried.
    use_signals: BTreeMap<PageId, UseSignals>,
    /// The encoding each open page's document was decoded in.
    encodings: BTreeMap<PageId, &'static Encoding>,
    /// What the browser tier's document reader learned of each browser
    /// page a handler holds (ADR 0119).
    browser: BTreeMap<PageId, reading::BrowserRead>,
    /// Reverse index from an attempt's own browser/light page to its owning
    /// attempt, so normal `close_browser` / `release_browser` removes it from
    /// `by_attempt` and never double-closes a released Spare page on drop.
    own_browser_owners: BTreeMap<PageId, AttemptKey>,
    /// The plan each `discovered_api` page replays its calls by, and the
    /// waits armed on it (ADR 0020).
    replays: BTreeMap<PageId, Replaying>,
    /// The pending-analysis byte guard held by each open served page until it
    /// closes or its attempt's [`AttemptPages`] guard drops (spec #2194).
    pending_bytes: BTreeMap<PageId, PendingBytesGuard>,
}

impl Pages {
    fn reclaim_owned(
        &mut self,
        owned: &OwnedPages,
        kept_to_end: &mut Vec<crate::kept_responses::KeptResponses>,
    ) {
        for page_id in &owned.served {
            self.open.remove(page_id);
            self.links.remove(page_id);
            self.encodings.remove(page_id);
            self.replays.remove(page_id);
            self.use_signals.remove(page_id);
            self.pending_bytes.remove(page_id);
        }
        for page_id in owned
            .browser
            .iter()
            .chain(owned.own_browser.iter())
            .chain(owned.light.iter())
        {
            self.pending_bytes.remove(page_id);
            if let Some(read) = self.browser.remove(page_id)
                && let Some((kept, _)) = read.kept_responses
            {
                kept_to_end.push(kept);
            }
        }
        for page_id in &owned.own_browser {
            self.own_browser_owners.remove(page_id);
        }
    }
}

/// The calls a `discovered_api` page replays, the waits armed for them, its
/// kept-responses collector (when `fetch.kept_responses.urls` is set) and its
/// current document's replay cursor.
struct Replaying {
    plan: Plan,
    waiters: Vec<Waiter>,
    kept: Option<crate::kept_responses::KeptResponses>,
    cursor: Arc<crate::sync::AsyncMutex<calls::replayed::ReplayCursor>>,
}

/// A `page.wait_for_response` armed on a `discovered_api` page: answered
/// with the first replayed call its pattern matches, or told none came.
struct Waiter {
    pattern: goodfetch_page::url_pattern::UrlPattern,
    answer: tokio::sync::oneshot::Sender<Replayed>,
}

/// What a wait is told of the calls replayed for it.
#[derive(Clone)]
enum Replayed {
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
    /// The encoding it was decoded in.
    pub encoding: &'static Encoding,
    /// Each element matched, in document order.
    pub elements: Vec<Matched>,
}

/// A page served from a document: the document, the tier that fetched it
/// and how that tier was chosen, the call that escalated it, if one did,
/// and the bodies of the responses its `page.request`s got.
#[derive(Clone)]
struct ServedPage {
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
}

/// What a served page holds of its crawl request's own document, read as
/// one value ([`FetchTiers::facts`] while it is open, and
/// [`FetchTiers::close`] as it closes): a run classifies its page and
/// records its tier from it, so no read can come after the page closed
/// and silently find nothing.
#[derive(Clone, Debug)]
pub struct PageFacts {
    /// The response of its crawl request's own document, whose body
    /// `response.body` reads under its `request_id`.
    pub response: Option<PageResponse>,
    /// The type of its response when that is no HTML document, the page
    /// then holding none (ADR 0119).
    pub not_document: Option<String>,
    /// The encoding its document was read in and where it came from, as
    /// Provenance records them (ADR 0119).
    pub encoding: Option<EncodingProvenance>,
    /// The invalid-certificate exception its document's host was reached
    /// through, as Provenance marks it (ADR 0042, pitfall H03); `None`
    /// when its certificate verified.
    pub certificate_exception: Option<CertificateExceptionMark>,
    /// The Response recording or Response cache that answered in place of
    /// the network, as Provenance marks it (ADRs 0046 and 0105, issue 802).
    pub origin: Option<goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
    /// Whether an HTTP or HTTPS forward proxy forwarded its crawl request's
    /// own document itself (ADR 0053).
    pub forwarded: bool,
    /// The AI-use signals its response carried.
    pub use_signals: UseSignals,
    /// The call that escalated it to the browser, the first its tier could
    /// not serve exactly under `auto`, as of the read: a document only a
    /// guess could read is escalated as it is served (ADR 0119), and a
    /// handler's call while it runs.
    pub escalated: Option<&'static str>,
    /// The `page.formats` fields ADR 0047's extraction-side removal took
    /// elements out of across this served page's reads (issue 1637).
    pub removed_fields: RemovedFields,
    /// The Page signature computed during the single untouched Page analysis,
    /// when requested by `frontier.learning` or a Continuous crawl (ADR 0138,
    /// ADR 0139, ADR 0140).
    pub signature: Option<[u8; 32]>,
    /// RSS and Atom feed URLs discovered via `<link rel="alternate">` during
    /// the untouched Page analysis (`crawl.syndication.discover`, ADR 0139).
    pub discovered_feeds: Vec<Url>,
}

/// A document a fetch answered, read as a served page holds it: its text,
/// its encoding, its `Link` header fields, its AI-use signals and what the
/// readers of its untouched page read of it.
struct Opened {
    document: Arc<ServedDocument>,
    /// The response's type when it is no HTML or XHTML document, its page
    /// then holding none (ADR 0119).
    not_document: Option<String>,
    encoding: &'static Encoding,
    /// The encoding ADR 0119's order found, and where; `None` when only a
    /// guess could read the document, its text then read as UTF-8 and
    /// never served.
    read: Option<Read>,
    links: crate::headers::Headers,
    use_signals: UseSignals,
    /// What the readers of the untouched page read of a crawl request's
    /// own document; nothing of a handler's own navigation's.
    untouched: Arc<untouched::Read>,
    /// The Block cause its hand-off to the CPU pool classified.
    classified: Classified,
}

/// What a served document's hand-off to the CPU pool read of its Block
/// cause (issue 2189).
#[derive(Clone, Debug)]
enum Classified {
    /// The hand-off did not classify it: Block classification reads it in a
    /// hand-off of its own when asked.
    NotRead,
    /// The hand-off classified it: its Block cause, none for a document no
    /// rule classifies.
    Read(Option<Block>),
}

/// What a crawl request's own document's one hand-off to the CPU pool
/// reads beside its untouched readers (issue 2189): its formats, ahead of
/// the code-free crawl's `page.formats`, and its Block cause. Neither
/// takes a hand-off of its own when the document has one.
#[derive(Clone, Default)]
struct ReadAhead {
    /// The reader of the formats a code-free crawl reads of each page.
    formats: Option<Arc<dyn ServedFormatsAhead>>,
    /// The Block classification of the engine's pages, under
    /// `fetch.block_classification`.
    blocks: Option<Arc<dyn BrowserPages>>,
}

/// A document a fetch answered, decoded, and read by the readers of its
/// untouched page in one streaming pass when they can, on the page's own
/// task (issue 2189): what its hand-off to the CPU pool, when it takes
/// one, reads on.
struct Decoding {
    /// The response's type when it is no HTML or XHTML document.
    not_document: Option<String>,
    encoding: &'static Encoding,
    read: Option<Read>,
    /// Its text: empty for a response holding no document; a UTF-8 body
    /// read in place, the bytes the fetch kept (issue 2187).
    html: ByteString,
    /// What the readers of its untouched page read of it in one streaming
    /// pass; none when they read its tree.
    streamed: Option<untouched::StreamRead>,
}

/// A document a fetch answered, decoded and parsed once, before the
/// readers of its untouched page read its tree (ADR 0138).
struct Decoded {
    /// The response's type when it is no HTML or XHTML document.
    not_document: Option<String>,
    encoding: &'static Encoding,
    read: Option<Read>,
    /// Its text: empty for a response holding no document; a UTF-8 body
    /// read in place, the bytes the fetch kept (issue 2187).
    html: ByteString,
    /// What the readers of its untouched page read it on.
    untouched: Untouched,
}

/// What the readers of a document's untouched page read it on.
enum Untouched {
    /// The tree of its text, the one parse of the document.
    Tree(goodfetch_counted_work::ParsedHtml),
    /// What they read of it in one streaming pass, with no tree.
    Streamed(untouched::StreamRead),
}

impl Decoding {
    /// The document `fetched` answered for `run`, decoded in the encoding
    /// ADR 0119's order finds, `forced` being `fetch.encoding`'s: a
    /// response with no `Content-Type` is typed as Chromium's MIME sniffer
    /// types it, and one of a type that is no HTML or XHTML holds no
    /// document. `readers` read it in one streaming pass when they can:
    /// `passed`, the pass the fetch read its text in as it arrived, when
    /// that text is the one read here and `readers` read it (issue 2188),
    /// else a pass over the whole text.
    fn of(
        run: &RunIdentity,
        fetched: &crate::driver::Fetched,
        (forced, readers, passed): (Option<&'static Encoding>, &UntouchedReaders, Option<Passed>),
    ) -> Self {
        let url = fetched.url.as_str();
        let header = fetched.headers.get("content-type");
        let (essence, charset) = typed(header, &fetched.body, fetched.url.path());
        let not_document = (!is_document(&essence)).then_some(essence.clone());
        // The fetch read the text of a document its `Content-Type` typed as
        // its bytes arrived, under the same `fetch.encoding` unless a
        // coalesced fetch read it for another request.
        let text = not_document.is_none().then(|| match &fetched.text {
            Some(streamed) if streamed.read_under(forced) => streamed.text(&fetched.body),
            _ => (
                Text::of(
                    &fetched.body,
                    Kind::of(&essence),
                    charset.as_deref(),
                    forced,
                ),
                false,
            ),
        });
        // The pass read the text as it was handed out: it reads this text
        // only when this is the text handed out.
        let passed = passed
            .filter(|_| text.as_ref().is_some_and(|(_, as_handed)| *as_handed))
            .and_then(|passed| passed.by(readers));
        let (html, read) = text.map_or_else(Default::default, |(text, _)| (text.html, text.read));
        let encoding = read.map_or(encoding_rs::UTF_8, |read| {
            tracing::debug!(run_id = %run.id(), url, encoding = read.encoding.name(), source = read.source.as_str(), "a document's encoding was found");
            read.encoding
        });
        let streamed = passed.map_or_else(|| readers.stream(&html), Passed::read);
        Self {
            not_document,
            encoding,
            read,
            html,
            streamed,
        }
    }

    /// Whether reading it further needs the CPU pool, its one hand-off
    /// (issue 2189): its readers need its tree, or `ahead` reads its
    /// formats, which a document only a guess could read never has.
    fn on_pool(&self, ahead: &ReadAhead) -> bool {
        self.streamed.is_none()
            || (ahead.formats.is_some() && self.not_document.is_none() && self.read.is_some())
    }

    /// Whether reading it further in a redirect chain needs the CPU pool:
    /// its readers need its tree, `ahead` reads its formats, or its body,
    /// typed as no document, is parsed for a refresh directive.
    fn on_pool_for_chain(&self, ahead: &ReadAhead) -> bool {
        self.not_document.is_some() || self.on_pool(ahead)
    }

    /// It, parsed once when its streaming pass did not read it.
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0138: a fetched document's one parse, for its untouched readers, when their streaming pass cannot vouch for it"
    )]
    fn parsed(self, run: &RunIdentity) -> Decoded {
        let Self {
            not_document,
            encoding,
            read,
            html,
            streamed,
        } = self;
        let untouched = match streamed {
            Some(streamed) => Untouched::Streamed(streamed),
            None => Untouched::Tree(
                run.metrics()
                    .counted_work()
                    .parse_html(Row::PageParses, &html),
            ),
        };
        Decoded {
            not_document,
            encoding,
            read,
            html,
            untouched,
        }
    }
}

impl Decoded {
    /// The refresh directive the markup of the HTML hop `fetched` holds,
    /// read on its tree with `readers`: a body whose type sniffs as no
    /// document is read whole for it, as the chain reads every HTML hop.
    fn refresh(
        &self,
        fetched: &crate::driver::Fetched,
        readers: &UntouchedReaders,
        work: &CountedWork,
    ) -> Option<crate::refresh::Refresh> {
        if self.not_document.is_some() {
            return crate::refresh::in_markup(&fetched.url, &fetched.body, work);
        }
        match &self.untouched {
            Untouched::Tree(tree) => readers.refresh(&fetched.url, tree),
            Untouched::Streamed(streamed) => streamed.refresh(&fetched.url),
        }
    }

    /// The served page's read of this document, which `fetched` answered
    /// for `run`, its formats read with `extractor`, its Label's
    /// `content.extractor`: its `<base>` and AI-use signals, then, for a
    /// crawl request's `own` document, what `ahead` reads of it on the
    /// CPU pool, its formats on a copy of its tree, and what `readers`
    /// read of it, its Page signature last, which consumes the tree.
    fn opened(
        self,
        run: &Arc<BrowserRun>,
        fetched: &crate::driver::Fetched,
        (extractor, readers, own): (Option<BuiltIn>, &UntouchedReaders, bool),
        ahead: Option<&ReadAhead>,
    ) -> Opened {
        let Self {
            not_document,
            encoding,
            read,
            html,
            untouched,
        } = self;
        let url = fetched.url.to_string();
        let base_href = match &untouched {
            Untouched::Tree(tree) => readers.base_href(tree),
            Untouched::Streamed(streamed) => streamed.base_href(),
        };
        let base_url = goodfetch_frontier::document_base(&url, base_href.as_deref())
            .map_or_else(|| url.clone(), |base| base.to_string());
        let signals = UseSignals::of(&fetched.headers);
        let work = run.identity.metrics().counted_work();
        // What the hand-off reads ahead, of a crawl request's own document.
        let ahead = ahead.filter(|_| own && not_document.is_none());
        let formats_of = |tree: Option<&goodfetch_counted_work::ParsedHtml>| {
            let reader = ahead?.formats.as_ref().filter(|_| read.is_some())?;
            Some(reader.read((&html, &url, &base_url), tree, work))
        };
        let (use_signals, untouched, kept, formats) = match untouched {
            Untouched::Tree(tree) => {
                let use_signals = readers.use_signals(signals, (&html, &tree), &fetched.url);
                // The formats read a copy of the tree, before the Page
                // signature takes it as served.
                let formats = formats_of(Some(&tree));
                let (untouched, kept) = if own {
                    let signed = |tree| {
                        goodfetch_extractor::page_signature_of(
                            tree,
                            &goodfetch_extractor::Document {
                                html: &html,
                                url: &url,
                                base_url: &base_url,
                                serialization: goodfetch_extractor::Serialization::Served,
                            },
                            chosen_extractor(&run.identity, extractor).extractor(),
                            work,
                        )
                    };
                    readers.read(tree, (&url, &base_url), (signed, work))
                } else {
                    (untouched::Read::default(), Some(tree))
                };
                (use_signals, untouched, kept.map(KeptFrom::Tree), formats)
            }
            Untouched::Streamed(streamed) => (
                UntouchedReaders::streamed_use_signals(signals, &fetched.url),
                if own {
                    readers.read_streamed(streamed, &url, &base_url)
                } else {
                    untouched::Read::default()
                },
                None,
                formats_of(None),
            ),
        };
        let classified =
            ahead
                .and_then(|ahead| ahead.blocks.as_ref())
                .map_or(Classified::NotRead, |pages| {
                    work.count(Row::PageBlockClassifications);
                    let response = calls::page_response(
                        &fetched.url,
                        fetched.status,
                        fetched.headers.clone(),
                        String::new(),
                    );
                    Classified::Read(pages.classify(&response, &html))
                });
        // A handler's reads keep the page's untouched tree, or its HTML,
        // which the first read that needs a tree parses (ADR 0138).
        let tree = (readers.keeps() && not_document.is_none()).then(|| {
            KeptTree::keep(
                &run.identity,
                kept.unwrap_or_else(|| KeptFrom::Html(html.clone())),
            )
        });
        let links = fetched
            .headers
            .all("link")
            .map(|value| ("link", value))
            .collect();
        Opened {
            document: Arc::new(ServedDocument {
                run: Arc::clone(run),
                url,
                base_url,
                html,
                extractor,
                tree,
                formats,
                removed_fields: Arc::new(RemovedFieldsSlot::new()),
            }),
            not_document,
            encoding,
            read,
            links,
            use_signals,
            untouched: Arc::new(untouched),
            classified,
        }
    }
}

impl Opened {
    /// The document `fetched` answered a handler's own navigation of
    /// `run`, as [`Decoding::of`] reads it with the pass it holds, and
    /// [`Decoded::opened`] with `extractor` and `readers`, on the CPU pool.
    fn navigated(
        run: &Arc<BrowserRun>,
        mut fetched: crate::driver::Fetched,
        extractor: Option<BuiltIn>,
        readers: &UntouchedReaders,
    ) -> Self {
        let passed = fetched.pass.take();
        let identity = &run.identity;
        Decoding::of(identity, &fetched, (None, readers, passed))
            .parsed(identity)
            .opened(run, &fetched, (extractor, readers, false), None)
    }
}

/// How a crawl request's chain reads each HTML hop's document: decoded and
/// streamed on the page's own task, then its refresh directive on its one
/// tree, and the document the chain ends on whole, on the same tree, with
/// what `ahead` reads of it, in one hand-off to the CPU pool when it needs
/// one (ADR 0138; issue 2189).
struct OpenedReading {
    run: Arc<BrowserRun>,
    forced: Option<&'static Encoding>,
    extractor: Option<BuiltIn>,
    readers: Arc<UntouchedReaders>,
    ahead: ReadAhead,
}

impl OpenedReading {
    /// Whether reading `decoding`, the document `fetched` answered, needs
    /// the CPU pool: its readers need its tree, `ahead` reads its formats,
    /// or its body, typed as no document, is parsed for a refresh
    /// directive.
    fn pooled(&self, decoding: &Decoding) -> bool {
        decoding.on_pool_for_chain(&self.ahead)
    }
}

impl Reading for OpenedReading {
    type Read = Opened;
    type Decoded = (crate::driver::Fetched, Decoding);

    fn decode(&self, mut fetched: crate::driver::Fetched) -> Self::Decoded {
        let passed = fetched.pass.take();
        let decoding = Decoding::of(
            &self.run.identity,
            &fetched,
            (self.forced, &self.readers, passed),
        );
        (fetched, decoding)
    }

    fn on_pool(&self, (_, decoding): &Self::Decoded) -> bool {
        self.pooled(decoding)
    }

    fn read(
        &self,
        (fetched, decoding): Self::Decoded,
        follows: &dyn Fn(&crate::refresh::Refresh) -> bool,
    ) -> HopRead<Opened> {
        // `ahead` reads only in a hand-off the document takes anyway.
        let ahead = self.pooled(&decoding).then_some(&self.ahead);
        let decoded = decoding.parsed(&self.run.identity);
        let work = self.work();
        if let Some(refresh) = decoded
            .refresh(&fetched, &self.readers, work)
            .filter(|refresh| follows(refresh))
        {
            return HopRead::Refresh(refresh);
        }
        HopRead::Document(decoded.opened(
            &self.run,
            &fetched,
            (self.extractor, &self.readers, true),
            ahead,
        ))
    }

    fn work(&self) -> &CountedWork {
        self.run.identity.metrics().counted_work()
    }
}

impl Pages {
    /// Keeps what the served page `page_id` reads of its document
    /// `opened` beside it: its encoding, links and AI-use signals.
    fn opened(&mut self, page_id: &PageId, opened: Opened) {
        self.encodings.insert(page_id.clone(), opened.encoding);
        if opened.links.is_empty() {
            self.links.remove(page_id);
        } else {
            self.links.insert(page_id.clone(), opened.links);
        }
        if opened.use_signals == UseSignals::default() {
            self.use_signals.remove(page_id);
        } else {
            self.use_signals.insert(page_id.clone(), opened.use_signals);
        }
    }
}

/// Where a navigation's document goes in its served page's history.
#[derive(Clone, Copy, Debug)]
enum History {
    /// A new entry after the one the page was at: `goto`.
    Pushed,
    /// This entry: `reload`, `goBack` and `goForward`.
    At(usize),
}

/// How a served page fared against its Label's Page check.
#[derive(Debug)]
pub enum Judged {
    /// It is the expected page: its handler is given it.
    Passed,
    /// Under `auto`, it failed its expected page, or its markup cannot
    /// judge it: its request runs in the browser instead.
    Escalated,
    /// It fails with this error, its handler never given it.
    Failed(CallError),
}

/// What Provenance names as the cause of an escalation by the Page check,
/// in place of a call: the setting.
pub const PAGE_CHECK_CALL: &str = "session.page_check";

/// What each of a code-free crawl's fields found in a page, in the order of
/// their names, with the document's base URL (ADRs 0123 and 0147).
#[derive(Clone, Debug)]
pub struct FieldsFound {
    /// The document's base URL.
    pub base_url: String,
    /// What each field found.
    pub found: Vec<Found>,
}

/// What the Frontier learns from a served page (ADRs 0005 and 0120): the
/// redirect hops its crawl request's chain followed, and its document.
#[derive(Clone, Debug)]
pub struct Lesson {
    /// Each redirect hop its chain followed to its document, in order.
    pub redirects: Arc<[Redirected]>,
    /// Its document's URL, page signature and `rel=canonical`; `None` for
    /// a page holding no document, which teaches nothing more.
    pub signed: Option<Signed>,
}

/// What the Frontier learns from a served page's document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signed {
    /// The URL it was fetched at.
    pub url: String,
    /// Its page signature.
    pub signature: [u8; 32],
    /// The URL its `rel=canonical` names, resolved, when it names one.
    pub canonical: Option<Url>,
}

/// The `proxy.*` keys that send a Run's Sessions through a proxy.
const PROXY_KEYS: [&Setting; 3] = [&PROXY_SERVER, &PROXY_PROVIDER, &PROXY_KIND];

/// The first `proxy.*` key `settings` send the Run's Sessions through a
/// proxy with, and how it is set.
fn proxied(settings: &Resolved) -> Option<(&'static str, &Effective)> {
    PROXY_KEYS.iter().find_map(|setting| {
        settings
            .effective(setting)
            .filter(|effective| !effective.value.is_null())
            .map(|effective| (setting.name, effective))
    })
}

/// Refuses a Run that allows the light-browser tier beside a proxy: the
/// light-browser bridge connects to sites directly, so Lightpanda's
/// requests would show them the machine's own address the proxy hides,
/// until the bridge chains through the Session's proxy.
///
/// # Errors
///
/// `capability_unavailable` naming `fetch.light_browser`.
fn refuse_light_beside_a_proxy(settings: &Resolved) -> Result<(), CallError> {
    let Some(allowed) = settings
        .effective(&FETCH_LIGHT_BROWSER)
        .filter(|effective| effective.value == serde_json::Value::Bool(true))
    else {
        return Ok(());
    };
    let Some((key, proxied)) = proxied(settings) else {
        return Ok(());
    };
    Err(CallError::new(
        &CAPABILITY_UNAVAILABLE,
        format!(
            "`{light}` allows the `light_browser` tier in {}, whose requests Lightpanda sends past the Run's proxy, which `{proxy}` sets in {}: switch `{light}` off, or unset `{proxy}`.",
            allowed.layer.as_str(),
            proxied.layer.as_str(),
            light = named::setting_in(FETCH_LIGHT_BROWSER.name, allowed.layer),
            proxy = named::setting_in(key, proxied.layer),
        ),
        &CapabilityUnavailableDetails {
            key: FETCH_LIGHT_BROWSER.name.to_owned(),
            layer: allowed.layer,
            kind: FetchTier::LightBrowser.as_str().to_owned(),
            fix: "`fetch.light_browser: false`".to_owned(),
        },
    ))
}

/// `capability_unavailable` for `fetch.tier: light_browser` forced in
/// `layer`, or by `label`, where `settings` do not allow the tier: naming
/// `fetch.light_browser` while it is off, else this platform, for which
/// Lightpanda builds nothing (ADRs 0020 and 0093).
fn light_unavailable(settings: &Resolved, layer: SettingsLayer, label: Option<&str>) -> CallError {
    let set = label.map_or_else(
        || layer.as_str().to_owned(),
        |label| format!("the Label `{label}`"),
    );
    let switched_on: bool = settings.get(&FETCH_LIGHT_BROWSER);
    let (key, fix, message) = if switched_on {
        (
            FETCH_TIER.name,
            "`fetch.tier: auto`",
            format!(
                "Lightpanda builds nothing for this platform, so no crawl request is fetched on the `light_browser` tier, which `fetch.tier` forces in {set}: set `fetch.tier` to `auto`, `http` or `browser`."
            ),
        )
    } else {
        (
            FETCH_LIGHT_BROWSER.name,
            "`fetch.light_browser: true`",
            format!(
                "`fetch.tier` forces the `light_browser` tier in {set}, which the Run does not allow: switch `fetch.light_browser` on, or set `fetch.tier` to `auto`, `http` or `browser`."
            ),
        )
    };
    CallError::new(
        &CAPABILITY_UNAVAILABLE,
        message,
        &CapabilityUnavailableDetails {
            key: key.to_owned(),
            layer,
            kind: FetchTier::LightBrowser.as_str().to_owned(),
            fix: fix.to_owned(),
        },
    )
}

/// Locks `mutex`, panicking and ending its owner if an earlier panic
/// interrupted its state (ADR 0148).
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock()
}

impl FetchTiers {
    /// No tier serving any page yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// No tier serving any page yet, every Run's HTTP tier sending its hops
    /// with `transport` in place of reqwest: the fetch tiers' test seam,
    /// through which a crawl is fed from memory with no network (ADRs 0071
    /// and 0134). Its address check and egress policy still judge each URL
    /// first, by the Run's settings; a Session holding its own local
    /// addresses (`HttpTier::of_session`) still sends on reqwest. Through
    /// it no hop goes through the Run's proxy.
    pub fn serving(transport: Arc<dyn Transport>) -> Self {
        Self {
            served: Arc::new(Served {
                transport: Some(transport),
                ..Served::default()
            }),
        }
    }

    /// Registers one crawl attempt under `(RunId, crawl_request_id, lease_epoch)`
    /// and returns the [`AttemptPages`] guard that owns every page opened for it
    /// until dropped.
    pub fn attempt_pages(&self, hand_over: Arc<HandOver>) -> AttemptPages {
        let key = AttemptKey::from_hand_over(&hand_over);
        let run = Arc::clone(hand_over.run());
        let attempt_bytes = hand_over.attempt_bytes.clone();
        lock(&self.served.handed).insert(
            key.clone(),
            AttemptEntry {
                hand_over,
                next_own_token: 0,
                own_hand_overs: Vec::new(),
            },
        );
        lock(&self.served.pages)
            .by_attempt
            .insert(key.clone(), OwnedPages::default());
        AttemptPages {
            served: Arc::clone(&self.served),
            key,
            run,
            attempt_bytes,
        }
    }

    /// Live entry counts across [`FetchTiers`]'s per-attempt and per-page
    /// tables.
    #[must_use]
    pub fn table_counts(&self) -> TableCounts {
        let handed = lock(&self.served.handed).len();
        let (
            by_attempt,
            open,
            links,
            use_signals,
            encodings,
            browser,
            own_browser_owners,
            replays,
            pending_bytes,
        ) = {
            let pages = lock(&self.served.pages);
            (
                pages.by_attempt.len(),
                pages.open.len(),
                pages.links.len(),
                pages.use_signals.len(),
                pages.encodings.len(),
                pages.browser.len(),
                pages.own_browser_owners.len(),
                pages.replays.len(),
                pages.pending_bytes.len(),
            )
        };
        let light_pages = lock(&self.served.light_pages).len();
        TableCounts {
            handed,
            by_attempt,
            open,
            links,
            use_signals,
            encodings,
            browser,
            own_browser_owners,
            replays,
            pending_bytes,
            light_pages,
        }
    }

    /// Sweeps any remaining table entries owned by `run_id` when its crawl Run
    /// finishes or stops abruptly.
    pub fn sweep_run(&self, run_id: &RunId) {
        self.served.sweep_run(run_id);
    }

    /// Refuses a Run whose `fetch.tier`, its own or one of its Labels' in
    /// `labels`, forces a tier this engine does not build yet, with
    /// `capability_unavailable` naming the setting, one that hedges or
    /// races its tiers where the second copy could never start, one
    /// whose `fetch.encoding` names no encoding, and one whose
    /// `crawl.content_types` is no list of media ranges.
    ///
    /// # Errors
    ///
    /// `capability_unavailable` for `discovered_api`, which replays a plan
    /// only a browser sample gives, for `light_browser` where
    /// `fetch.light_browser` does not allow it, and naming
    /// `fetch.light_browser` when it allows the tier beside a proxy, which
    /// Lightpanda's requests would leave past; `setting_invalid`
    /// for a Run's `fetch.encoding` that is no WHATWG Encoding label, its
    /// `crawl.content_types` that is no list of media ranges (ADR 0119)
    /// and a `fetch.redirect.max` outside 1 to 19 (ADR 0118);
    /// `setting_not_applicable` for hedges or `fetch.tier_race` switched on
    /// while a domain admits one request at a time (ADR 0086).
    pub fn check(
        settings: &Resolved,
        labels: &LabelSettings,
        context: &CallContext,
    ) -> Result<(), CallError> {
        goodfetch_page::run_signing_plan(settings, context)?;
        goodfetch_frontier::refuse_second_copies(settings, &FETCH_HEDGE_ENABLED)?;
        goodfetch_frontier::refuse_second_copies(settings, &FETCH_TIER_RACE)?;
        refuse_redirect_max(settings)?;
        refuse_light_beside_a_proxy(settings)?;
        if let Some(effective) = settings.effective(&FETCH_ENCODING) {
            crate::choice::encoding("the Run", &effective.value)?;
        }
        if let Some(effective) = settings.effective(&FETCH_BACKEND)
            && let Some(name) = effective.value.as_str()
            && let Err(reason) = backend::validate_name(name)
        {
            return Err(CallError::new(
                &SETTING_INVALID,
                format!(
                    "`fetch.backend` is {:?} in {}, which {reason}.",
                    name,
                    effective.layer.as_str()
                ),
                &SettingInvalidDetails {
                    key: FETCH_BACKEND.name.to_owned(),
                    layer: Some(effective.layer),
                    reason: format!("{name:?} {reason}"),
                    limit: None,
                    fix: None,
                },
            ));
        }
        if let Some(effective) = settings.effective(&CRAWL_CONTENT_TYPES) {
            ContentTypes::of(&effective.value).map_err(|reason| {
                CallError::new(
                    &SETTING_INVALID,
                    format!(
                        "`crawl.content_types` is {} in {}, which {reason}.",
                        effective.value,
                        effective.layer.as_str()
                    ),
                    &SettingInvalidDetails {
                        key: CRAWL_CONTENT_TYPES.name.to_owned(),
                        layer: Some(effective.layer),
                        reason: format!("{} {reason}", effective.value),
                        limit: None,
                        fix: None,
                    },
                )
            })?;
        }
        let run = forced(settings).map(|(tier, layer)| (tier, layer, None));
        let by_label = labels
            .forced()
            .map(|(label, tier)| (tier, SettingsLayer::Run, Some(label)));
        let light = Self::light_allowed(settings);
        for (tier, layer, label) in run.into_iter().chain(by_label) {
            if tier == FetchTier::LightBrowser && !light {
                return Err(light_unavailable(settings, layer, label));
            }
        }
        Ok(())
    }

    /// Checks that every Fetch backend capability required by
    /// `fetch.backend_capabilities` is proved before the crawl Run starts
    /// (ADR 0033; spec #597, issue 1124).
    ///
    /// # Errors
    ///
    /// `capability_unavailable` when any required capability is unproved,
    /// failed, or missing.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe. Reads Plugin store metadata without mutating any state.
    pub async fn check_backend_capabilities(
        settings: &Resolved,
        home: &goodfetch_engine::home::Home,
        blocking: &goodfetch_engine::tasks::BlockingThreads,
    ) -> Result<(), CallError> {
        backend::check_required_capabilities(settings, home, blocking).await
    }

    /// Starts reading what the formats of `run`'s served documents take
    /// beside their markup, once the engine's pages were handed over
    /// ([`BrowserPages::prepare_served_formats`]): a crawl whose pages read
    /// a format calls it as it starts (#2573).
    pub fn prepare_served_formats(&self, run: &Arc<BrowserRun>) {
        if let Some(pages) = self.served.browser.get() {
            pages.prepare_served_formats(run);
        }
    }

    /// Whether a browser can be started for `run` without downloading a
    /// missing build into the Browser cache (ADR 0048; issue 1638).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops checking and changes no engine state.
    pub async fn browser_available(&self, run: &BrowserRun, context: &CallContext) -> bool {
        match self.served.browser.get() {
            Some(pages) => pages.browser_available(run, context).await,
            None => false,
        }
    }

    /// The Run's own `fetch.tier`: the tier it forces, else `auto`, set or
    /// the built-in default, under which the engine chooses each request's
    /// tier.
    pub fn run_tier(settings: &Resolved) -> RunTier {
        forced(settings).map_or(RunTier::Auto, |(tier, _)| RunTier::Forced(tier))
    }

    /// An HTTP tier for `run` under its settings, one per Run so its hops
    /// share connections: the one its crawl requests on the `http` tier
    /// take, and its navigation gate fetches robots.txt with, sending from
    /// `local` when the Run sets `egress.local_addresses` (ADR 0044), and
    /// through a proxy of its own when the Run sets one (#1640), its
    /// certificate exceptions pinning in `engine`'s known-certificates
    /// store. Each pool Session's own local addresses and proxy take
    /// [`HttpTier::of_session`]. Its hops are answered from the Run's
    /// Response source, `engine`'s, before they are sent (ADR 0046).
    ///
    /// # Errors
    ///
    /// A message when the transport cannot be built: the system's resolver
    /// configuration, the Session's egress policy or `tls.client_certificates`
    /// cannot be read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the tier.
    pub async fn built(
        &self,
        run: &Arc<BrowserRun>,
        context: &CallContext,
        settings: &Resolved,
        local: Option<LocalSource>,
    ) -> Result<HttpTier, BuiltError> {
        let engine = context.engine();
        let identity = &run.identity;
        let egress =
            Policy::of(settings).map_err(|error| BuiltError::Unavailable(error.to_string()))?;
        let trust = Trust::of(settings, identity.owner()).await;
        let client_certificates = ClientCertificates::listed(
            settings.value(&TLS_CLIENT_CERTIFICATES),
            run.keys.secrets().clone(),
            settings
                .effective(&TLS_CLIENT_CERTIFICATES)
                .map(|effective| effective.layer),
            Some(identity.id().clone()),
        )
        .map_err(|error| BuiltError::Unavailable(error.to_string()))?;
        let config = TransportConfig {
            trust,
            exceptions: exceptions_of((identity, &run.keys), engine, settings),
            client_certificates: Some(client_certificates),
            proxy: None,
            resolve: HostMapping::of(settings),
            egress: egress.clone(),
            clock: identity.clock(),
            resolver: ResolverSource::system(),
            local,
            delays: Delays::of(settings),
        };
        // Every Session of the Run shares one transport identity: for an
        // `identified` Run its product User-Agent and Web Bot Auth signer
        // (ADRs 0021, 0045 and 0090; issue 2497), otherwise the document
        // request of the browser build its Sessions would launch.
        let presents = transport_identity(
            self.served.browser.get(),
            run,
            context,
            engine.host_lang(),
            settings,
        )
        .await
        .map_err(BuiltError::Call)?;
        let reqwest = Reqwest::new(config.clone())
            .map_err(|error| BuiltError::Unavailable(error.to_string()))?
            .presenting(presents.clone());
        let addresses = reqwest.address_check();
        let bridge_upstream = reqwest.bridge_upstream();
        let (site_transport, proxies): (Arc<dyn Transport>, _) = match &self.served.transport {
            Some(transport) => (Arc::clone(transport), None),
            None if proxied(settings).is_some() => {
                let proxies = SessionProxies::new(
                    run,
                    settings,
                    config.clone(),
                    presents.clone(),
                    Arc::new(reqwest),
                );
                (proxies.of_run(), Some(Arc::new(proxies)))
            }
            None => (Arc::new(reqwest), None),
        };
        let bounds = FetchBounds::of(settings);
        let backend = self.configured_backend(
            run,
            settings,
            &addresses,
            &bounds,
            Arc::clone(&site_transport),
        );
        let uncached: Arc<dyn Transport> = match &backend {
            Some(backend) => Arc::clone(backend) as Arc<dyn Transport>,
            None => Arc::clone(&site_transport),
        };
        let caching = build_caching(run, context, settings);
        let state_owner = run.identity.owner().state_owner();
        Ok(HttpTier {
            addresses,
            bridge_upstream,
            transport: answering(caching.as_ref(), &uncached),
            uncached,
            site_transport,
            backend,
            caching,
            jar: None,
            proxies,
            session_proxy: None,
            egress,
            bounds,
            redundant: Arc::new(Redundant::owned(settings, state_owner.clone())),
            following: Following::of(settings),
            sessions: Arc::new(SessionTransports::owned(
                config,
                presents,
                engine.host_lang().map(str::to_owned),
                state_owner,
            )),
            jars: Arc::new(Jars::new(identity.clock())),
            warc: None,
        })
    }

    /// Builds the Run's configured Fetch backend transport when `fetch.backend`
    /// is set and no test seam overrides the transport (spec #597).
    fn configured_backend(
        &self,
        run: &Arc<BrowserRun>,
        settings: &Resolved,
        addresses: &AddressCheck,
        bounds: &FetchBounds,
        fallback: Arc<dyn Transport>,
    ) -> Option<Arc<FetchBackendTransport>> {
        if self.served.transport.is_some() {
            return None;
        }
        let name = settings.value(&FETCH_BACKEND).as_str()?;
        if name.is_empty() {
            return None;
        }
        let timeout = if bounds.first_byte.duration() < bounds.navigation.duration() {
            bounds.first_byte.clone()
        } else {
            bounds.navigation.clone()
        };
        Some(Arc::new(FetchBackendTransport::new(
            name.to_owned(),
            Arc::clone(run),
            settings.clone(),
            addresses.clone(),
            timeout,
            fallback,
        )))
    }

    /// The HTTP tier of an attempt of `run` in a Session that may move to
    /// the browser, `pooled` of the crawl's Session pool: `http` sending
    /// through browser-fetch from inside that Session's browser context,
    /// for the call `context`, the pages it sends from holding the lease of
    /// `hand_over`, the attempt's (ADR 0020). Its document, and each
    /// `page.request` of the page served from it, then carry the Session's
    /// cookies and TLS fingerprint, as its browser tier does (pitfall
    /// H20). `http` itself when the engine composed no browser pages.
    pub fn in_browser(
        &self,
        http: &HttpTier,
        run: &RunIdentity,
        pooled: &PooledSession,
        hand_over: &Arc<HandOver>,
        context: &CallContext,
    ) -> HttpTier {
        let Some(pages) = self.served.browser.get() else {
            return http.clone();
        };
        let transport: Arc<dyn Transport> = Arc::new(BrowserFetch {
            pages: Arc::clone(pages),
            run_id: run.id().clone(),
            pooled: pooled.clone(),
            value: PageValue::new(Admitted, Lease::new(Arc::clone(hand_over))),
            context: context.clone(),
            egress: http.egress.clone(),
            reuse: release_options(run, true),
        });
        // The browser decodes what it fetches, which the Response cache
        // never stores, so it answers none of its hops.
        HttpTier {
            uncached: Arc::clone(&transport),
            transport: wrap_warc_if_all(http.warc.as_ref(), transport),
            backend: None,
            caching: None,
            ..http.clone()
        }
    }

    /// Fetches `request`'s document on `tier` for `run`, sent for
    /// `requester`, and opens a page served from it, whose ID the handler
    /// is given, its calls served as `choice` says. An identical request in
    /// flight from its Session answers its first hop instead, and a slow
    /// one is hedged (ADR 0040; the `redundant` module). Its redirects and
    /// refresh stubs are followed as the browser follows them (ADR 0118;
    /// the `chain` module), each hop after the first through the
    /// Frontier's checks and the navigation gate of `hand_over`, the
    /// attempt's.
    ///
    /// # Errors
    ///
    /// [`Stop::Failed`] with the fetch driver's errors (`deadline_exceeded`,
    /// `navigation_failed` with its network error, `response_truncated`)
    /// or the chain's (`too_many_redirects`, `response_not_ok`,
    /// `response_unavailable`), and `browser_required` under a forced tier
    /// for a document only a guess could read, which under `auto` opens a
    /// page already escalated at `fetch.encoding` instead (ADR 0119);
    /// [`Stop::Skipped`] for a hop the Frontier or
    /// the gate refuses, and with `domain_policy` for one the transport's
    /// egress check refuses; each with the redirect hops its chain followed
    /// ([`Unfollowed`]).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the fetch's connections and opens no
    /// page.
    pub async fn serve(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        request: &CrawlRequest,
        requester: &Requester<'_>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
    ) -> Result<PageId, Unfollowed> {
        let (hop, following) = prepare_serve_hop(tier, request, hand_over)?;
        let gate = ChainGate {
            hand_over: Arc::clone(hand_over),
        };
        let accepts = Accepts {
            types: hand_over.content_types.clone(),
            handled: following.handled.clone(),
        };
        let identity = &run.identity;
        let clock = identity.clock();
        let mut first = true;
        let ahead = self.read_ahead(run, hand_over).await;
        let reading = Arc::new(OpenedReading {
            run: Arc::clone(run),
            forced: hand_over.encoding,
            extractor: hand_over.extractor,
            readers: Arc::clone(&hand_over.untouched),
            ahead: ahead.clone(),
        });
        let on = (&clock, identity.owner(), &reading);
        let own = OwnDocument {
            accepts: &accepts,
            encoding: hand_over.encoding,
            readers: Some(&hand_over.untouched),
        };
        let tier_bound;
        let tier = if tier.backend.is_some() {
            tier_bound = tier.with_attempt(Arc::clone(&hand_over.lease), &hand_over.label_settings);
            &tier_bound
        } else {
            tier
        };
        let (serve_transport, deferred_cache) = tier.deferred_transport();
        let mut secret_hop = bind_secret_hop(run, hand_over, tier, &serve_transport, &hop.url)?;
        let fetched = follow_reading(hop, &following, &gate, on, |mut hop| {
            let lead = std::mem::replace(&mut first, false);
            let clock = &clock;
            let serve_transport = Arc::clone(&serve_transport);
            let secret_hop = secret_hop.as_mut().map(|secret| secret.for_hop(&hop.url));
            async move {
                if let Some((secret, drop_authorization)) = secret_hop {
                    return fetch_secret_hop(
                        &secret.placeholders,
                        drop_authorization,
                        secret.transport.as_ref(),
                        &tier.bounds,
                        &mut hop,
                        clock,
                        own,
                    )
                    .await;
                }
                if lead {
                    tier.redundant
                        .fetch(
                            serve_transport.as_ref(),
                            &tier.bounds,
                            OfRun {
                                identity: &run.identity,
                                trace: &run.trace,
                                charging: &run.charging,
                                governor: &run.governor,
                                pending_bytes: &hand_over.of_run.pending_bytes,
                            },
                            (&hop, Some(own)),
                            requester,
                        )
                        .await
                } else {
                    let options = FetchOptions {
                        own: Some(own),
                        ..Default::default()
                    };
                    fetch_with(serve_transport.as_ref(), &hop, &tier.bounds, clock, options).await
                }
            }
        })
        .await;
        // The document's fetch ended: the page being analysed holds no
        // place among the requests in flight (ADR 0138).
        hand_over.fetch_admission.give_back();
        let followed = fetched?;
        if let Some(refused) = followed.fetched.unaccepted {
            return Err(unaccepted_content_type(
                &followed.fetched.url,
                &refused,
                followed.redirects,
            ));
        }
        self.open_served(
            tier,
            run,
            choice,
            followed,
            (hand_over, hand_over.encoding, ahead, deferred_cache),
        )
        .await
        .map_err(Unfollowed::from)
    }

    /// What the hand-off of each document a crawl request of `run` ends on
    /// reads beside its untouched readers (issue 2189): a code-free crawl's
    /// formats, which the hand-over's readers name, read with its
    /// extractor, and its Block cause, under `fetch.block_classification`.
    /// Nothing before the engine's pages were handed over.
    async fn read_ahead(&self, run: &Arc<BrowserRun>, hand_over: &HandOver) -> ReadAhead {
        let Some(pages) = self.served.browser.get() else {
            return ReadAhead::default();
        };
        let formats = match hand_over.untouched.formats() {
            Some(request) => {
                pages
                    .served_formats(run, request, hand_over.extractor)
                    .await
            }
            None => None,
        };
        ReadAhead {
            formats,
            blocks: classifies_blocks(&run.identity).then(|| Arc::clone(pages)),
        }
    }

    /// Opens a page served from `fetched` on `tier` for `run`, its calls
    /// served as `choice` says and gated by `hand_over`, the attempt's, its
    /// document read with `forced` from `fetch.encoding`, its formats with
    /// the hand-over's extractor, its Label's `content.extractor`, and its
    /// untouched page with the hand-over's readers, and what `ahead` reads
    /// of it in its hand-off to the CPU pool: `followed`, the document its
    /// chain ended on, with what the chain read of it and the redirect hops
    /// it followed.
    ///
    /// # Errors
    ///
    /// `browser_required` under a forced tier for a document only a guess
    /// could read, which under `auto` opens a page already escalated at
    /// `fetch.encoding` instead (ADR 0119).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future opens no page; the document's read, on the
    /// CPU pool, runs to its end once it started.
    async fn open_served(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        choice: &TierChoice,
        Followed {
            fetched,
            read: opened,
            redirects,
            body_guard,
        }: Followed<Opened>,
        (hand_over, forced, ahead, deferred_cache): (
            &Arc<HandOver>,
            Option<&'static Encoding>,
            ReadAhead,
            cached::DeferredStores,
        ),
    ) -> Result<PageId, Stop> {
        let status = fetched.status;
        let (url, headers, body) = (
            fetched.url.clone(),
            fetched.headers.clone(),
            fetched.body.clone(),
        );
        let certificate_exception = fetched.certificate_exception.as_ref().map(mark);
        let origin = fetched.origin.clone();
        let forwarded = fetched.forwarded;
        // The document is decoded and streamed on the page's own task, and
        // parsed and read on the CPU pool, in one hand-off, never on an
        // async worker (STYLE.md; ADR 0138; issue 2189).
        let opened = if let Some(opened) = opened {
            opened
        } else {
            let (reading, extractor) = (Arc::clone(run), hand_over.extractor);
            let readers = Arc::clone(&hand_over.untouched);
            let mut fetched = fetched;
            let passed = fetched.pass.take();
            let identity = &run.identity;
            let decoding = Decoding::of(identity, &fetched, (forced, &readers, passed));
            if decoding.on_pool(&ahead) {
                identity
                    .owner()
                    .analysis(identity.metrics().counted_work(), move || {
                        decoding.parsed(&reading.identity).opened(
                            &reading,
                            &fetched,
                            (extractor, &readers, true),
                            Some(&ahead),
                        )
                    })
                    .await
            } else {
                decoding.parsed(&run.identity).opened(
                    run,
                    &fetched,
                    (extractor, &readers, true),
                    None,
                )
            }
        };
        // A document only a guess could read is never served: under a
        // forced tier it fails, and under `auto` its page escalates before
        // its handler runs (ADR 0119). A page holding no document is never
        // decoded.
        let escalated = match (&opened.read, &choice.forced) {
            _ if opened.not_document.is_some() => None,
            (Some(_), _) => None,
            (None, Some(forced)) => {
                return Err(Stop::failed(undeclared(
                    choice.tier.clone(),
                    forced,
                    &opened.document.url,
                )));
            }
            (None, None) => Some(ENCODING_CALL),
        };
        let mut pages = lock(&self.served.pages);
        pages.next += 1;
        let page_id = PageId(format!("document-{}", pages.next));
        let mut response =
            calls::page_response(&url, status, headers, format!("{}-response", page_id.0));
        response.encoding = opened.read.map(|read| read.encoding.name().to_owned());
        pages.open.insert(
            page_id.clone(),
            Arc::new(ServedPage {
                history: vec![opened.document.url.clone()],
                at: 0,
                document: Arc::clone(&opened.document),
                status,
                http: tier.clone(),
                choice: choice.clone(),
                escalated,
                requests: 0,
                bodies: BTreeMap::new(),
                not_document: opened.not_document.clone(),
                read: opened.read,
                untouched: Arc::clone(&opened.untouched),
                classified: opened.classified.clone(),
                own: Some((response, body)),
                certificate_exception,
                origin,
                forwarded,
                hand_over: Arc::clone(hand_over),
                redirects: redirects.into(),
                pending_cache: deferred_cache,
            }),
        );
        pages.opened(&page_id, opened);
        if let Some(guard) = body_guard {
            pages.pending_bytes.insert(page_id.clone(), guard);
        }
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        if let Some(owned) = pages.by_attempt.get_mut(lookup.as_lookup()) {
            owned.served.insert(page_id.clone());
        }
        Ok(page_id)
    }

    /// Whether these fetch tiers serve from an in-memory [`Transport`]
    /// fixture (benchmarks and in-memory tests) rather than the live network
    /// and out-of-process Lightpanda.
    #[must_use]
    pub fn serves_in_memory(&self) -> bool {
        self.served.transport.is_some()
    }

    /// Loads `request`'s URL on the `light_browser` tier from the in-memory
    /// [`Transport`] fixture (for B1's `light_browser` counts cell, issue
    /// 936/1653), serving the page through [`Self::open_served`]'s one-analysis
    /// path without starting Lightpanda or opening a socket.
    ///
    /// # Errors
    ///
    /// As [`Self::serve`]'s.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future opens no page.
    pub async fn light_in_memory(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        request: &CrawlRequest,
        requester: &Requester<'_>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
    ) -> Result<PageId, Unfollowed> {
        self.serve(tier, run, request, requester, choice, hand_over)
            .await
    }

    /// Opens a live Lightpanda CDP page (`lightpanda serve`, one process per
    /// Session) for `request` through `goodfetch-cdp` and `goodfetch-page`'s
    /// driver and interception (issue 1653).
    ///
    /// # Errors
    ///
    /// The Browser cache's Error codes, `navigation_failed`,
    /// `certificate_invalid`, `certificate_changed`, a client-certificate
    /// error when the bridge refuses upstream TLS (issue 1657), or
    /// `goodfetch-page`'s navigation errors.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future releases the page slot and opens no guarded light
    /// page.
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors FetchTiers::light + browser_opening inputs for one cohesive entry point"
    )]
    pub async fn open_light(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
        (home, pinned_by): (&Home, &PinnedBy),
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        let unsent = crate::light_browser::unsent(request).or_else(|| {
            (!hand_over.secret_headers.is_empty()).then_some(crate::light_browser::HEADERS_CALL)
        });
        if let Some(call) = unsent {
            let error = match &choice.forced {
                Some(forced) => unsendable(choice.tier.clone(), forced, call),
                None => match unserved(choice, call, false) {
                    Unserved::Escalated(error) | Unserved::Refused(error) => error,
                },
            };
            return Err(error);
        }
        let prepared = self
            .served
            .light
            .prepared(&run.identity, home, pinned_by)
            .await?;
        let session = self
            .served
            .light
            .session(
                &run.identity,
                &pooled.id,
                &prepared.executable,
                tier.bridge_upstream.clone(),
            )
            .await?;
        let permit = session.acquire_page().await;
        // Clear any TLS failure left over from a prior failed navigation on
        // this Session before starting a new navigation.
        let _ = session.tls_failure();
        let light_pooled = PooledSession {
            id: light_session_id(&pooled.id),
            source: Some(None),
            address_ordinal: pooled.address_ordinal,
            proxy_kind: pooled.proxy_kind,
            place: pooled.place.clone(),
            local_cdp: Some(session.ws_url().to_owned()),
        };
        let opened = self
            .browser_opening(hand_over, &light_pooled, request, context, false, false)
            .await;
        match opened {
            Ok((page_id, navigated)) => {
                lock(&self.served.light_pages).insert(
                    page_id.clone(),
                    LightPage {
                        choice: choice.clone(),
                        escalated: None,
                        http: tier.without_backend(),
                        hand_over: Arc::clone(hand_over),
                        bodies: BTreeMap::new(),
                        requests: 0,
                        session,
                        _permit: permit,
                    },
                );
                let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
                if let Some(owned) = lock(&self.served.pages)
                    .by_attempt
                    .get_mut(lookup.as_lookup())
                {
                    owned.light.insert(page_id.clone());
                }
                Ok((page_id, navigated))
            }
            Err(error) => {
                if let Some(tls_failure) = session.tls_failure() {
                    return Err(tls_failure.error(&request.url));
                }
                Err(error)
            }
        }
    }

    /// The first call that escalated the live `light_browser` page `page_id`
    /// under `auto`, if any.
    pub fn light_escalated(&self, page_id: &PageId) -> Option<&'static str> {
        lock(&self.served.light_pages)
            .get(page_id)
            .and_then(|page| page.escalated)
    }

    /// The invalid-certificate exception the light-browser bridge recorded
    /// for `url`'s host on `page_id`, if any (issue 1657).
    pub fn light_exception(&self, page_id: &PageId, url: &str) -> Option<CertificateExceptionMark> {
        let parsed = Url::parse(url).ok()?;
        if parsed.scheme() != "https" {
            return None;
        }
        let host = parsed.host_str()?;
        let pages = lock(&self.served.light_pages);
        let page = pages.get(page_id)?;
        page.session.exception(host).as_ref().map(mark)
    }

    /// Closes the live `light_browser` page `page_id` in Lightpanda and
    /// releases its Session's single open-page slot.
    ///
    /// # Cancel safety
    ///
    /// `page_id` is removed from `light_pages` before the first `.await`, so
    /// dropping the future still releases the Session's single open-page slot
    /// and never leaks the `LightPage` entry, though Lightpanda's CDP target
    /// may stay open until the Session or Run ends.
    pub async fn close_light(&self, page_id: &PageId) {
        let held = lock(&self.served.light_pages).remove(page_id);
        self.close_browser(page_id).await;
        drop(held);
    }

    /// Synchronously detaches the live `light_browser` page `page_id` when its
    /// owning attempt is cancelled or dropped before [`Self::close_light`]
    /// runs, ensuring `light_pages` never leaks and Lightpanda's single
    /// open-page slot is always released (issue 1653).
    pub fn release_light(&self, page_id: &PageId) {
        self.served.detach_browser_page(page_id);
        let Some(held) = lock(&self.served.light_pages).remove(page_id) else {
            return;
        };
        if let Some(pages) = self.served.browser.get()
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

    /// Whether a Run's resolved `settings` let its crawl take the
    /// `light_browser` tier: `fetch.light_browser` is on, and this platform
    /// has a pinned Lightpanda build (ADR 0020), or the tiers serve from an
    /// in-memory fixture.
    pub fn light_allowed(settings: &Resolved) -> bool {
        settings.get::<bool>(&FETCH_LIGHT_BROWSER) && crate::light_browser::pinned_here().is_some()
    }

    /// What the served page `page_id` holds of its crawl request's own
    /// document now, read as one value ([`PageFacts`]); `None` once the
    /// page closed, when [`FetchTiers::close`] answered its last.
    pub fn facts(&self, page_id: &PageId) -> Option<PageFacts> {
        let pages = lock(&self.served.pages);
        let page = pages.open.get(page_id)?;
        Some(PageFacts {
            response: page.own.as_ref().map(|(response, _)| response.clone()),
            not_document: page.not_document.clone(),
            encoding: page.encoding(),
            certificate_exception: page.certificate_exception.clone(),
            origin: page.origin.clone(),
            forwarded: page.forwarded,
            use_signals: pages.use_signals.get(page_id).cloned().unwrap_or_default(),
            escalated: page.escalated,
            removed_fields: page.document.removed_fields.load(),
            signature: page.untouched.signed().map(|(signature, _)| signature),
            discovered_feeds: page.untouched.discovered_feeds().to_vec(),
        })
    }

    /// What the served page `page_id` teaches the Frontier (ADRs 0005 and
    /// 0120): the redirect hops its chain followed, and its document's URL,
    /// page signature and `rel=canonical`, read on its Run's blocking
    /// owner; `None` once the page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn lesson(&self, page_id: &PageId) -> Option<Lesson> {
        let page = self.served_page(page_id)?;
        Some(Lesson {
            redirects: Arc::clone(&page.redirects),
            signed: self.signed(page_id, &page).await,
        })
    }

    /// The URL, the page signature and the `rel=canonical` of `page`, the
    /// served page `page_id`, read on its Run's blocking owner; `None` for
    /// a page holding no document.
    async fn signed(&self, page_id: &PageId, page: &ServedPage) -> Option<Signed> {
        if page.not_document.is_some() {
            return None;
        }
        let served = Arc::clone(&page.document);
        let links = lock(&self.served.pages)
            .links
            .get(page_id)
            .cloned()
            .unwrap_or_default();
        // The readers of its untouched page signed it as they read it.
        if let Some((signature, in_head)) = page.untouched.signed() {
            let canonical = in_head.cloned().or_else(|| {
                Url::parse(&served.url)
                    .ok()
                    .and_then(|url| crate::canonical::in_headers(&links, &url))
            });
            return Some(Signed {
                url: served.url.clone(),
                signature,
                canonical,
            });
        }
        let run = served.run.identity.clone();
        let work = run.metrics().counted_work().clone();
        let extractor = chosen_extractor(&run, served.extractor);
        let signed = run
            .owner()
            .analysis(run.metrics().counted_work(), move || {
                let signature = goodfetch_extractor::page_signature(
                    &goodfetch_extractor::Document {
                        html: &served.html,
                        url: &served.url,
                        base_url: &served.base_url,
                        serialization: goodfetch_extractor::Serialization::Served,
                    },
                    extractor.extractor(),
                    &work,
                );
                let canonical = match (Url::parse(&served.base_url), Url::parse(&served.url)) {
                    (Ok(base), Ok(url)) => canonical(&served.html, &links, &base, &url, &work),
                    _ => None,
                };
                Signed {
                    url: served.url.clone(),
                    signature,
                    canonical,
                }
            })
            .await;
        Some(signed)
    }

    /// The elements the CSS selector `selector` matches in the page
    /// `page_id`'s document: a served page's, read on its Run's blocking
    /// owner; a browser page's, read by the page itself in the guard's
    /// isolated world with what a person sees of each element (the
    /// Frontier's `trap_links`, ADR 0035); `None` when no tier serves that
    /// page, as a closed one.
    ///
    /// # Errors
    ///
    /// When `selector` is no CSS selector, or the browser page's read
    /// failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn links(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        operation: &'static str,
        work: &CountedWork,
    ) -> Option<Result<ServedLinks, LinksUnread>> {
        let opened = {
            let pages = lock(&self.served.pages);
            pages.open.get(&locator.page_id).map(|page| {
                let encoding = pages
                    .encodings
                    .get(&locator.page_id)
                    .copied()
                    .unwrap_or(encoding_rs::UTF_8);
                (
                    Arc::clone(&page.document),
                    encoding,
                    Arc::clone(&page.untouched),
                )
            })
        };
        let Some((served, encoding, untouched)) = opened else {
            return self.browser_links(locator, work).await;
        };
        if !locator.steps.is_empty() {
            if let Err(error) =
                goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(locator))
            {
                return Some(Err(LinksUnread::Page(error)));
            }
            return Some(Err(LinksUnread::Page(self.served.unserved(
                &locator.page_id,
                operation,
                false,
            ))));
        }
        // The readers of its untouched page read the links the Run asked
        // for as they read it.
        if let Some(read) = untouched.links(&locator.selector) {
            return Some(
                read.map(|elements| ServedLinks {
                    url: served.url.clone(),
                    base_url: served.base_url.clone(),
                    encoding,
                    elements,
                })
                .map_err(LinksUnread::Selector),
            );
        }
        // Any other selector reads the page's kept tree while a handler
        // reads it, else a parse of its document (ADR 0138).
        let selector = locator.selector.clone();
        let work = served.run.identity.metrics().counted_work().clone();
        let document = Arc::clone(&served);
        let read = calls::on_tree(&served, move |tree| {
            matched(tree, &selector, &work).map(|elements| ServedLinks {
                url: document.url.clone(),
                base_url: document.base_url.clone(),
                encoding,
                elements,
            })
        })
        .await?;
        Some(read.map_err(LinksUnread::Selector))
    }

    /// The base URL of the page `page_id`'s document, against which a
    /// handler's relative `enqueue` resolves (ADR 0120): a served page's,
    /// held as its document was read; a browser page's, read by the page
    /// itself from the document it shows now, as [`FetchTiers::links`]
    /// reads it. `None` when no tier serves that page, as a closed one.
    ///
    /// # Errors
    ///
    /// When the browser page's read failed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn base_url(
        &self,
        page_id: &PageId,
        work: &CountedWork,
    ) -> Option<Result<String, CallError>> {
        if let Some(page) = self.served_page(page_id) {
            return Some(Ok(page.document.base_url.clone()));
        }
        // A selector that matches nothing reads the document's base URL
        // alone.
        let read = self
            .browser_links(
                &goodfetch_protocol::page::Locator::new(page_id.clone(), ":not(*)"),
                work,
            )
            .await?;
        Some(
            read.map(|read| read.base_url)
                .map_err(|unread| match unread {
                    LinksUnread::Page(error) => error,
                    LinksUnread::Selector(invalid) => CallError::protocol(
                        ProtocolFailure::InternalError,
                        format!("the engine's own selector of no element did not parse: {invalid}"),
                    ),
                }),
        )
    }

    /// What each of `fields` finds in the page `page_id`'s document, in
    /// the order of their names: a served page's, read on its Run's
    /// blocking owner, by CSS selectors and `XPath` 1.0 expressions alike,
    /// as a browser reads them; a browser page's, read by the page itself
    /// in one engine read (ADRs 0123 and 0147). `None` when no tier serves
    /// that page, as a closed one.
    ///
    /// # Errors
    ///
    /// `invalid_params` for a CSS selector or an `XPath` expression the
    /// engine does not read, and those of the browser page's read.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn field_elements(
        &self,
        page_id: &PageId,
        fields: &BTreeMap<String, PageField>,
    ) -> Option<Result<FieldsFound, CallError>> {
        let served = {
            let pages = lock(&self.served.pages);
            pages
                .open
                .get(page_id)
                .map(|page| (Arc::clone(&page.document), Arc::clone(&page.untouched)))
        };
        let Some((served, untouched)) = served else {
            return self.browser_field_elements(page_id, fields).await;
        };
        let invalid =
            |sentence: String| CallError::protocol(ProtocolFailure::InvalidParams, sentence);
        // The readers of its untouched page read the value fields the Run
        // asked for as they read it.
        if let Some(locators) = document::value_locators(fields)
            && let Some(read) = untouched.fields(&locators)
        {
            return Some(
                read.map(|elements| FieldsFound {
                    base_url: served.base_url.clone(),
                    found: elements.into_iter().map(Found::One).collect(),
                })
                .map_err(|refused| invalid(refused.to_string())),
            );
        }
        let fields = fields.clone();
        let work = served.run.identity.metrics().counted_work().clone();
        let base_url = served.base_url.clone();
        let read = calls::on_tree(&served, move |tree| {
            document::found(tree, &fields, &work).map(|found| FieldsFound { base_url, found })
        })
        .await?;
        Some(read.map_err(invalid))
    }

    /// What each of `fields` finds in the browser page `page_id`'s
    /// document, as [`FetchTiers::field_elements`] reads them; `None` for a
    /// page no browser holds.
    async fn browser_field_elements(
        &self,
        page_id: &PageId,
        fields: &BTreeMap<String, PageField>,
    ) -> Option<Result<FieldsFound, CallError>> {
        let pages = self.served.browser.get()?;
        let answer = match pages
            .read(
                page_id,
                goodfetch_page::fields::READ,
                goodfetch_page::fields::argument(fields),
                CosmeticSelectors::Omit,
                CRAWL_START.name,
            )
            .await
        {
            Ok(Some(answer)) => answer,
            // Its document went, or the page closed: no tier serves it now.
            Ok(None) => return None,
            Err(error) if error.code() == CLOSED.name => return None,
            Err(error) => return Some(Err(error)),
        };
        Some(
            goodfetch_page::fields::answered(&answer, fields, CRAWL_START.name).map(|answered| {
                FieldsFound {
                    base_url: answered.base_url,
                    found: answered.found,
                }
            }),
        )
    }

    /// The elements `locator` matches in its browser page's document, as
    /// [`FetchTiers::links`] reads them; `None` for a page no browser holds.
    async fn browser_links(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        work: &CountedWork,
    ) -> Option<Result<ServedLinks, LinksUnread>> {
        static READ_SCRIPT: LazyLock<String> = LazyLock::new(|| {
            goodfetch_page::locator::wrap_call_function(goodfetch_frontier::trap_links::READ)
        });
        let pages = self.served.browser.get()?;
        if !locator.steps.is_empty()
            && let Err(error) =
                goodfetch_page::locator::validate(goodfetch_page::locator::LocatorRef::of(locator))
        {
            return Some(Err(LinksUnread::Page(error)));
        }
        // Checked through the engine's cache, so a Run's pages compile the
        // selector once between them (#1884's C2-3).
        if let Err(invalid) = document::matcher(&locator.selector, work) {
            return Some(Err(LinksUnread::Selector(invalid)));
        }
        let answer = match pages
            .read(
                &locator.page_id,
                &READ_SCRIPT,
                goodfetch_frontier::trap_links::read_params(&locator.selector, &locator.steps),
                CosmeticSelectors::Include,
                CRAWL_REQUEST_LINKS.name,
            )
            .await
        {
            Ok(Some(answer)) => answer,
            // Its document went, or the page closed: no tier serves it now.
            Ok(None) => return None,
            Err(error) if error.code() == CLOSED.name => return None,
            Err(error) => return Some(Err(LinksUnread::Page(error))),
        };
        if let Some(invalid) = answer.get("invalid") {
            let selector = invalid.get("selector").and_then(serde_json::Value::as_str);
            let message = invalid
                .get("message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("invalid locator");
            return Some(Err(LinksUnread::Page(goodfetch_page::locator::unparsed(
                selector, message,
            ))));
        }
        let Some((url, base_url, encoding, elements)) = document::browser_matched(&answer) else {
            return Some(Err(LinksUnread::Page(CallError::protocol(
                ProtocolFailure::InternalError,
                "the browser page's read of its links answered no list of elements",
            ))));
        };
        Some(Ok(ServedLinks {
            url,
            base_url,
            encoding: Encoding::for_label(encoding.as_bytes()).unwrap_or(encoding_rs::UTF_8),
            elements,
        }))
    }

    /// Judges the served page `page_id`'s document against `check`, its
    /// Label's Page check, before its handler is given it (ADRs 0006 and
    /// 0093), read on its Run's blocking owner: a page failing its expected
    /// page, or one its markup cannot judge, escalates under `auto` and
    /// fails under a forced tier, with `page_check_failed` or, unjudged,
    /// `browser_required`; a login page fails with `logged_out` on every
    /// tier. A page holding no document has no markup to judge: it passes.
    /// `None` once the page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the verdict; the page stays open.
    pub async fn judge(&self, page_id: &PageId, check: &PageCheck) -> Option<Judged> {
        let page = self.served_page(page_id)?;
        if page.not_document.is_some() {
            return Some(Judged::Passed);
        }
        let ServedPage {
            document,
            status,
            choice,
            own,
            untouched,
            ..
        } = &*page;
        let document = Arc::clone(document);
        let status = *status;
        let run = Arc::clone(&document.run);
        let url = document.url.clone();
        let headers = own
            .as_ref()
            .map(|(response, _)| response.headers.clone())
            .unwrap_or_default();
        // The readers of its untouched page judged it as they read it.
        let (verdict, noindex) = if let Some((verdict, robots)) = untouched.judged(check) {
            let noindex = verdict == Verdict::NotExpected
                && goodfetch_page::noindex::marked(&headers, robots);
            (verdict, noindex)
        } else {
            let check = check.clone();
            let identity = &run.identity;
            let work = identity.metrics().counted_work().clone();
            identity
                .owner()
                .analysis(identity.metrics().counted_work(), move || {
                    expected_page::judge(&check, &document.url, &document.html, &headers, &work)
                })
                .await
        };
        if !matches!(verdict, Verdict::Expected) {
            page.pending_cache.keep_out();
        }
        Some(match verdict {
            Verdict::Expected => Judged::Passed,
            Verdict::LoginPage => Judged::Failed(expected_page::logged_out(&url, status)),
            Verdict::NotExpected | Verdict::Unjudged if choice.forced.is_none() => {
                Judged::Escalated
            }
            Verdict::NotExpected => Judged::Failed(expected_page::failed(&url, status, noindex)),
            Verdict::Unjudged => match unserved(choice, PAGE_CHECK_CALL, false) {
                Unserved::Escalated(_) => Judged::Escalated,
                Unserved::Refused(error) => Judged::Failed(error),
            },
        })
    }

    /// The Block cause of the served page `page_id`'s document, as the
    /// Product's Block classification tells it (ADR 0035), with the
    /// `blocked` its crawl request ends with when nothing moves it: the
    /// rules a browser page's navigation is judged by, so a crawl's HTTP
    /// tiers meet the blocks its browser does (spec #600). `None` for a
    /// document no rule classifies, a page holding no document, one closed,
    /// or before the engine's pages were handed over.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only the verdict; the page stays open.
    pub async fn block(&self, page_id: &PageId) -> Option<(Block, CallError)> {
        let page = self.served_page(page_id)?;
        if page.not_document.is_some() {
            return None;
        }
        let response = page.own.as_ref().map(|(response, _)| response.clone())?;
        let run = Arc::clone(&page.document.run);
        let found = if let Classified::Read(classified) = &page.classified {
            let received = run.identity.clock().wall();
            classified
                .clone()
                .map(|block| (block.clone(), blocked(block, &response, received)))
        } else {
            self.served
                .classified(&run.identity, response, Arc::clone(&page.document))
                .await
        };
        if found.is_some() {
            page.pending_cache.keep_out();
        }
        found
    }

    /// Commits any deferred Response cache entries of the served page
    /// `page_id` once Block classification and Page check passed; discards
    /// them if either check marked the page kept out (ADRs 0006 and 0046,
    /// issue 795).
    pub async fn commit_cached(&self, page_id: &PageId) {
        let Some(page) = self.served_page(page_id) else {
            return;
        };
        page.pending_cache.commit().await;
    }

    /// The formats `request` names of the page `page_id`, served or a
    /// browser's, as `page.formats` answers them: what a code-free crawl
    /// reads of each page (ADR 0103). `None` before the engine's pages were
    /// handed over.
    ///
    /// # Errors
    ///
    /// Those of `page.formats`, such as `closed` for a page closed.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future loses only what it reads; the page stays open.
    pub async fn formats(
        &self,
        page_id: &PageId,
        request: FormatsRequest,
    ) -> Option<Result<PageFormats, CallError>> {
        let pages = Arc::clone(self.served.browser.get()?);
        Some(pages.formats(page_id, request).await)
    }

    /// Closes the served page `page_id`: later calls on it answer
    /// `closed`. Answers what it held as it closed, the call that
    /// escalated it while its handler ran included; `None` for a page
    /// already closed.
    pub fn close(&self, page_id: &PageId) -> Option<PageFacts> {
        self.served.close(page_id)
    }

    /// Has the served page `page_id`, on `discovered_api`, replay the
    /// calls of `plan`, its Label's, for the documents its navigations
    /// reach (ADRs 0020 and 0110).
    pub fn replay_on(&self, page_id: &PageId, plan: Plan) {
        let mut pages = lock(&self.served.pages);
        let Some(page) = pages.open.get(page_id) else {
            return;
        };
        let kept = page.hand_over.kept_config.as_ref().map(|config| {
            let kept = crate::kept_responses::KeptResponses::new(
                page.hand_over.crawl_request.clone(),
                config.clone(),
                Some(goodfetch_engine::run_trace::RequestLog::new(
                    &page.hand_over.run().trace,
                )),
            );
            kept.bind_page(page_id);
            kept
        });
        let initial = Url::parse(&page.document.url)
            .ok()
            .map(|document| plan.replay(&document));
        let cursor = Arc::new(crate::sync::AsyncMutex::owned(
            calls::replayed::ReplayCursor::new(initial),
            page.hand_over.run().identity.owner().state_owner(),
        ));
        pages.replays.insert(
            page_id.clone(),
            Replaying {
                plan,
                waiters: Vec::new(),
                kept,
                cursor,
            },
        );
    }

    /// Opens Collie's page on the browser tier for a handler of the live
    /// Run `run_id`, in the Session of the crawl's Session pool that
    /// serves the handler, `pooled`, its own browser context, for the call
    /// `context`, whose
    /// Connection's Client then reaches it, and navigates it to
    /// `request`'s URL through its navigation gate, its document fetched
    /// with `request`'s method and body: the attempt hands its Run's pages over
    /// first, as `hand_over`, and the page takes that hand-over's value,
    /// reader and observer, however many of the Run's attempts handed its
    /// pages over since. Answers its ID and the navigation's answer.
    ///
    /// # Errors
    ///
    /// Those of `run.new_page` and `page.goto`.
    ///
    /// Whether the browser context of `pooled` in `run_id` has already
    /// opened (spec #600; ADR 0102).
    pub async fn browser_session_open(&self, run_id: &RunId, pooled: &PooledSession) -> bool {
        match self.served.browser.get() {
            Some(pages) => pages.is_session_open(run_id, pooled).await,
            None => true,
        }
    }

    /// Opens the browser context of `pooled` for `hand_over`'s Run before
    /// opening a page, binding the Session's opening to `hand_over`'s attempt
    /// so the Session takes its own Label's settings, reporting waiting reason
    /// `session` while a new or replacement Session opens (spec #600; ADRs 0093
    /// and 0102).
    ///
    /// # Errors
    ///
    /// Those of `run.new_session`.
    pub async fn open_browser_session(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let run_id = hand_over.run().identity.id();
        let attempt = hand_over.attempt();
        let lookup = BorrowedAttemptKey::from_hand_over(hand_over);
        let _opening = OwnOpening::enter(&self.served, lookup, Arc::clone(hand_over));
        match self.served.browser.get() {
            Some(pages) => {
                pages
                    .open_session(run_id, pooled, Some(&attempt), context)
                    .await
            }
            None => Ok(()),
        }
    }

    /// # Cancel safety
    ///
    /// Dropping the future once the page opened closes it, its navigation
    /// with it.
    pub async fn browser(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        self.browser_opening(hand_over, pooled, request, context, false, false)
            .await
    }

    /// As [`FetchTiers::browser`], disabling Filter-list blocking for the
    /// opened page's lifetime (ADR 0047; issue 1637). The never-block list
    /// and `browser.block_resources` stay.
    ///
    /// # Errors
    ///
    /// As [`FetchTiers::browser`].
    ///
    /// # Cancel safety
    ///
    /// As [`FetchTiers::browser`].
    pub async fn browser_without_blocking(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        self.browser_opening(hand_over, pooled, request, context, false, true)
            .await
    }

    /// Clicks every element matching `locator` on its page in document order
    /// through the guard to discover script-only links (issue 1087): on a
    /// non-browser tier it escalates under `fetch.tier: auto` and fails with
    /// `browser_required` under a forced tier.
    ///
    /// # Errors
    ///
    /// `attempt_ended` (escalated) or `browser_required` on a non-browser tier,
    /// `invalid_params` for an invalid CSS selector, `closed` when the page is
    /// closed, or the browser's error.
    ///
    /// # Cancel safety
    ///
    /// Not cancel-safe once a click has been dispatched: dropping the future
    /// disarms discovery interception via RAII drop guard, though already-sent
    /// click inputs on the page remain applied.
    pub async fn discover_links_by_clicking(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        context: &CallContext,
    ) -> Result<DiscoveredByClicking, CallError> {
        let is_document_tier = lock(&self.served.pages).open.contains_key(&locator.page_id);
        if is_document_tier {
            return Err(self.served.unserved(
                &locator.page_id,
                goodfetch_protocol::foxhound::frontier::CRAWL_REQUEST_ENQUEUE_LINKS_BY_CLICKING_ELEMENTS.name,
                false,
            ));
        }
        if lock(&self.served.light_pages).contains_key(&locator.page_id) {
            return Err(self.served.unserved_light(
                &locator.page_id,
                goodfetch_protocol::foxhound::frontier::CRAWL_REQUEST_ENQUEUE_LINKS_BY_CLICKING_ELEMENTS.name,
            ));
        }
        let Some(pages) = self.served.browser.get() else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "the engine's composition handed the fetch tiers no browser pages",
            ));
        };
        pages.discover_links_by_clicking(locator, context).await
    }

    /// As [`FetchTiers::browser`], bypassing the Session's HTTP cache for the
    /// navigation so a tier race's navigation does not wait in Chrome's HTTP
    /// cache lock behind its in-flight browser-fetch (ADR 0040; issue 1630).
    ///
    /// # Errors
    ///
    /// As [`FetchTiers::browser`].
    ///
    /// # Cancel safety
    ///
    /// As [`FetchTiers::browser`]: dropping the future cancels the navigation
    /// and closes any newly opened page.
    pub async fn browser_raced(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        context: &CallContext,
        filter_lists_off: bool,
    ) -> Result<(PageId, Navigated), CallError> {
        self.browser_opening(hand_over, pooled, request, context, true, filter_lists_off)
            .await
    }

    /// Filter-list blocking counts and extraction removal fields recorded on
    /// the browser page `page_id` so far (ADRs 0047 and 0052; issue 1637).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops reading and changes no page state.
    pub async fn browser_sample_facts(&self, page_id: &PageId) -> BrowserSampleFacts {
        let Some(pages) = self.served.browser.get() else {
            return BrowserSampleFacts::default();
        };
        pages.sample_facts(page_id).await
    }

    async fn browser_opening(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        context: &CallContext,
        bypass_cache: bool,
        filter_lists_off: bool,
    ) -> Result<(PageId, Navigated), CallError> {
        let Some(pages) = self.served.browser.get() else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "the engine's composition handed the fetch tiers no browser pages",
            ));
        };
        let hand_over = if hand_over.kept_responses.is_none() && hand_over.kept_config.is_some() {
            Arc::new(hand_over.with_fresh_kept_responses())
        } else {
            Arc::clone(hand_over)
        };
        hand_over.browser_chain.start(
            &request.url,
            &request.method,
            request
                .body
                .as_ref()
                .map(|body| Bytes::copy_from_slice(body.bytes())),
        );
        let run_id = hand_over.run().identity.id();
        let attempt = hand_over.attempt();
        let lookup = BorrowedAttemptKey::from_hand_over(&hand_over);
        let _opening = OwnOpening::enter(&self.served, lookup, Arc::clone(&hand_over));
        let own = OwnFetch {
            url: &request.url,
            method: request.method.as_str(),
            headers: (!request.headers.is_empty()).then_some(&request.headers),
            body: request.body.as_ref().map(HttpBody::bytes),
            bypass_cache,
            filter_lists_off,
            page_reuse: page_reuse_enabled(&hand_over.run().identity),
            attempt: Some(&attempt),
        };
        let opened = pages.open(run_id, pooled, own, context).await?;
        if let Some(kept) = &hand_over.kept_responses {
            kept.bind_page(&opened.0);
            if let Some(response) = &opened.1.response {
                kept.exclude_own_document(&response.request_id);
            }
        }
        {
            let mut pages = lock(&self.served.pages);
            let owner_key = pages
                .by_attempt
                .get_key_value(lookup.as_lookup())
                .map(|(key, _)| key.clone());
            if let (Some(key), Some(owned)) =
                (owner_key, pages.by_attempt.get_mut(lookup.as_lookup()))
            {
                owned.own_browser.insert(opened.0.clone());
                if let Some(kept) = &hand_over.kept_responses {
                    owned.browser.insert(opened.0.clone());
                    pages
                        .browser
                        .entry(opened.0.clone())
                        .or_default()
                        .kept_responses = Some((kept.clone(), Arc::clone(hand_over.run())));
                }
                pages.own_browser_owners.insert(opened.0.clone(), key);
            }
        }
        Ok(opened)
    }

    /// The invalid-certificate exception the browser page `page_id`
    /// reached the host of `url`, its document's, through, as its Records'
    /// Provenance marks it (ADR 0042): the one its Session's egress relay
    /// terminated that host's connections under; none without one.
    pub async fn browser_exception(
        &self,
        page_id: &PageId,
        url: &str,
    ) -> Option<CertificateExceptionMark> {
        let pages = self.served.browser.get()?;
        let url = Url::parse(url).ok()?;
        let host = url.host_str()?;
        pages
            .certificate_exception(page_id, host)
            .await
            .as_ref()
            .map(mark)
    }

    /// Whether an HTTP or HTTPS forward proxy forwarded the document
    /// `response` of the browser page `page_id` itself (ADR 0053): false
    /// when it came from a service worker, went around the proxy via
    /// `proxy.bypass`, went over HTTPS/SOCKS, or had no proxy.
    ///
    /// # Cancel safety
    ///
    /// Cancel-safe: reads recorded route state without modifying it; dropping
    /// the future discards only the answer.
    pub async fn browser_forwarded(&self, page_id: &PageId, response: &PageResponse) -> bool {
        if response.from_service_worker {
            return false;
        }
        let Some(pages) = self.served.browser.get() else {
            return false;
        };
        pages.forwarded(page_id, &response.url).await
    }

    /// Retires the browser context of the Session `pooled` of the Run
    /// `run_id`'s Session pool, once the pool retired that Session and no
    /// attempt holds it: its pages close, and the pool's replacement opens
    /// a new one. One that never opened a browser page changes nothing.
    ///
    /// # Errors
    ///
    /// `internal`, for a Session its table does not let the pool retire.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the browser context open, until its
    /// Run ends.
    pub async fn retire_browser(
        &self,
        run_id: &RunId,
        pooled: &SessionId,
        context: &CallContext,
    ) -> Result<(), CallError> {
        let light_id = light_session_id(pooled);
        let result = match self.served.browser.get() {
            Some(pages) => {
                let first = pages.retire(run_id, pooled, context).await;
                let _ = pages.retire(run_id, &light_id, context).await;
                first
            }
            None => Ok(()),
        };
        self.served.light.retire(run_id, pooled);
        result
    }

    /// The type of the browser page `page_id`'s crawl request's own
    /// document, when its Label's `crawl.content_types` does not take it:
    /// its navigation stopped at the interception, before anything read
    /// its body, and its request ends `skipped` (ADR 0119).
    pub fn browser_refused(&self, page_id: &PageId) -> Option<String> {
        lock(&self.served.pages)
            .browser
            .get(page_id)
            .and_then(|read| read.refused.clone())
    }

    /// The encoding the browser page `page_id`'s crawl request's own
    /// document was read in, as `encoding`, its `document.characterSet`,
    /// names it, and where ADR 0119's order found it; no source where only
    /// the browser's guess read it.
    pub fn browser_encoding(
        &self,
        page_id: &PageId,
        encoding: Option<&str>,
    ) -> Option<EncodingProvenance> {
        let own = lock(&self.served.pages)
            .browser
            .get(page_id)
            .and_then(|read| read.own);
        let encoding = encoding
            .map(str::to_owned)
            .or_else(|| own.map(|read| read.encoding.name().to_owned()))?;
        Some(EncodingProvenance {
            encoding,
            source: own.map(|read| read.source.provenance()),
        })
    }

    /// The URL of the last main-frame document the browser page `page_id`
    /// reached, which a script's redirect moves past its navigation's
    /// answer (ADR 0118); `None` before it reached one.
    pub fn browser_ended_at(&self, page_id: &PageId) -> Option<String> {
        lock(&self.served.pages)
            .browser
            .get(page_id)
            .and_then(|read| read.ended_at.clone())
    }

    /// Computes the Page signature of an open browser page `page_id` for a
    /// Continuous crawl revisit (ADR 0139): reads the rendered document HTML
    /// via [`BrowserPages::read`], enforces `network.max_body_size` under
    /// `crawl.analysis.budget_scope: all_bodies` (spec #2194; #3250), and
    /// hashes it on `run`'s analysis pool. Returns `Ok(None)` if the page is
    /// closed or cannot be read.
    ///
    /// # Errors
    ///
    /// `response_limit_exceeded` naming `network.max_body_size` when under
    /// `all_bodies` and the rendered HTML exceeds `network.max_body_size`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future cancels the read or discards the computed signature
    /// without mutating page or tier state.
    pub async fn browser_signature(
        &self,
        run: &RunIdentity,
        page_id: &PageId,
        url: &str,
        extractor: Option<goodfetch_extractor::BuiltIn>,
    ) -> Result<Option<[u8; 32]>, CallError> {
        let Some(pages) = self.served.browser.get() else {
            return Ok(None);
        };
        let Ok(Some(value)) = pages
            .read(
                page_id,
                "() => ({ html: document.documentElement ? document.documentElement.outerHTML : '', base: document.baseURI || location.href })",
                serde_json::json!({}),
                CosmeticSelectors::Omit,
                "revisit.signature",
            )
            .await
        else {
            return Ok(None);
        };
        let Some(html) = value.get("html").and_then(serde_json::Value::as_str) else {
            return Ok(None);
        };
        let html = html.to_owned();
        let bytes = u64::try_from(html.len()).unwrap_or(u64::MAX);
        goodfetch_engine::response_limits::Limits::judge_rendered_document(
            run.settings()
                .map(goodfetch_engine::settings::RunSettings::resolved),
            url,
            bytes,
        )
        .map_err(|exceeded| exceeded.error())?;
        let base_url = value
            .get("base")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(url)
            .to_owned();
        let url = url.to_owned();
        let work = run.metrics().counted_work().clone();
        let extractor = chosen_extractor(run, extractor);
        let signature = run
            .owner()
            .analysis(run.metrics().counted_work(), move || {
                goodfetch_extractor::page_signature(
                    &goodfetch_extractor::Document {
                        html: &html,
                        url: &url,
                        base_url: &base_url,
                        serialization: goodfetch_extractor::Serialization::Served,
                    },
                    extractor.extractor(),
                    &work,
                )
            })
            .await;
        Ok(Some(signature))
    }

    /// Closes the browser page `page_id` [`FetchTiers::browser`] opened.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the page open, until its Run ends.
    pub async fn close_browser(&self, page_id: &PageId) {
        self.served.detach_browser_page(page_id);
        let held_light = lock(&self.served.light_pages).remove(page_id);
        if let Some(pages) = self.served.browser.get() {
            pages.close(page_id).await;
        }
        drop(held_light);
    }

    /// Releases the browser page `page_id` back to its Session as a Spare page
    /// when `crawl.browser.page_reuse` is on and `healthy` is true, otherwise
    /// closes it (ADR 0143; #2182). Lightpanda pages always close.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the page open, until its Run ends.
    pub async fn release_browser(&self, run: &RunIdentity, page_id: &PageId, healthy: bool) {
        self.served.detach_browser_page(page_id);
        let held_light = lock(&self.served.light_pages).remove(page_id);
        if let Some(pages) = self.served.browser.get() {
            if held_light.is_some() {
                pages.close(page_id).await;
            } else {
                pages.release(page_id, release_options(run, healthy)).await;
            }
        }
        drop(held_light);
    }

    /// The [`KeptResponses`] collector attached to the open browser or
    /// `light_browser` page `page_id`, if any (ADR 0110).
    pub fn browser_kept_responses(
        &self,
        page_id: &PageId,
    ) -> Option<crate::kept_responses::KeptResponses> {
        lock(&self.served.pages)
            .browser
            .get(page_id)
            .and_then(|read| read.kept_responses.as_ref().map(|(kept, _)| kept.clone()))
    }

    /// Marks the served document-tier page `page_id` as escalated (under
    /// `auto`) or returns `browser_required` (under a forced tier) for `call`.
    pub fn unserved_call(&self, page_id: &PageId, call: &'static str) -> CallError {
        self.served.unserved(page_id, call, false)
    }

    /// As [`Self::unserved_call`], for a wait no replayed call answered.
    pub fn unserved_wait(&self, page_id: &PageId, call: &'static str) -> CallError {
        self.served.unserved(page_id, call, true)
    }

    /// Answers `crawl_request.kept_response` on the `discovered_api` page
    /// `page_id` from its replayed calls (ADRs 0093 and 0110).
    ///
    /// # Errors
    ///
    /// `egress_refused` when a replayed call violates the Run's egress policy,
    /// `response_limit_exceeded` when a replayed JSON body nests past
    /// `network.max_json_depth`, `attempt_ended` (`escalated`) under `auto` or
    /// `browser_required` under a forced tier when no replayed call matches
    /// `pattern`, or `closed` once the page closes.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future stops waiting; any call already
    /// replayed remains kept in the page's collector for later reads, and any
    /// in-flight call is retried on the next read without skipping the rest of
    /// its series.
    pub async fn replayed_kept_response(
        &self,
        page_id: &PageId,
        pattern: &goodfetch_page::url_pattern::UrlPattern,
    ) -> Result<PageResponse, CallError> {
        calls::replayed::kept_response(&self.served, page_id, pattern).await
    }

    /// Answers `crawl_request.kept_responses` on the `discovered_api` page
    /// `page_id` from its replayed calls (ADRs 0093 and 0110).
    ///
    /// # Errors
    ///
    /// `egress_refused`, `response_limit_exceeded`, `attempt_ended`
    /// (`escalated`) under `auto` or `browser_required` under a forced tier
    /// when replay breaks or keeps no matching call, or `closed` once the page
    /// closes.
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future stops stepping the replay cursor;
    /// calls already replayed remain kept in the page's collector, and any
    /// in-flight call is retried on the next read without skipping the rest of
    /// its series.
    pub async fn replayed_kept_responses(
        &self,
        page_id: &PageId,
        filter: Option<&goodfetch_page::url_pattern::UrlPattern>,
    ) -> Result<Vec<PageResponse>, CallError> {
        calls::replayed::kept_responses(&self.served, page_id, filter).await
    }

    /// The served page `page_id`, while it is open.
    fn served_page(&self, page_id: &PageId) -> Option<Arc<ServedPage>> {
        self.served.served_page(page_id)
    }

    /// Looks up the live [`HandOver`] for `(run, attempt)`, preferring the
    /// active `own_hand_over` (carrying per-navigation `KeptResponses`) when
    /// `own` is true.
    fn lookup_attempt(
        &self,
        run: &RunId,
        attempt: &PageAttempt,
        own: bool,
    ) -> Option<Arc<HandOver>> {
        let lookup = BorrowedAttemptKey::from_attempt(run, attempt);
        let handed = lock(&self.served.handed);
        let entry = handed.get(lookup.as_lookup())?;
        if own && let Some((_, own_hand_over)) = entry.own_hand_overs.last() {
            return Some(Arc::clone(own_hand_over));
        }
        Some(Arc::clone(&entry.hand_over))
    }
}

// The Run a raw call names by a page a document tier serves, whose trace
// records it (ADR 0099); a browser page's is Collie's Sessions'.
impl RunOfCall for FetchTiers {
    fn page_run<'a>(
        &'a self,
        page_id: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<RunId>> + Send + 'a>> {
        let run = self
            .served_page(&PageId(page_id.to_owned()))
            .map(|page| page.hand_over.run().identity.id().clone());
        Box::pin(std::future::ready(run))
    }

    fn session_run(&self, _session_id: &str) -> Option<RunId> {
        None
    }
}

impl HandlerPages for FetchTiers {
    /// The value of the attempt named by `opening`: exact
    /// `(crawl_request_id, lease_epoch)` match when live, an ended lease
    /// failing closed with `attempt_ended` when stale, and empty for a
    /// program's own page ([`PageOpening::Program`]).
    fn value(&self, run: &RunId, session: &SessionId, opening: PageOpening<'_>) -> PageValue {
        match opening {
            PageOpening::Program => ProgramPages.value(run, session, opening),
            PageOpening::Handler(attempt) | PageOpening::Own(attempt) => {
                let own = matches!(opening, PageOpening::Own(_));
                match self.lookup_attempt(run, attempt, own) {
                    Some(hand_over) => {
                        let (page_check, extractor) =
                            (hand_over.page_check.clone(), hand_over.extractor);
                        PageValue::new(Gate::new(Arc::clone(&hand_over)), Lease::new(hand_over))
                            .with_page_check(page_check)
                            .with_extractor(extractor)
                    }
                    None => PageValue::new(Admitted, EndedLease::new(attempt)),
                }
            }
        }
    }

    /// The response observer of the attempt opening a page: an attempt's own
    /// crawl page ([`PageOpening::Own`]) gets its kept-responses collector
    /// (ADR 0110) and/or a sample's `discovered_api` capture; a page opened by
    /// a handler ([`PageOpening::Handler`]) gets only the sample capture (no
    /// kept-responses observer, ADR 0110); a program's page gets none.
    fn observer(
        &self,
        run: &RunId,
        session: &SessionId,
        opening: PageOpening<'_>,
    ) -> Option<Observer> {
        match opening {
            PageOpening::Program => ProgramPages.observer(run, session, opening),
            PageOpening::Handler(attempt) => {
                let hand_over = self.lookup_attempt(run, attempt, false)?;
                hand_over.capture.clone().map(Observer::new)
            }
            PageOpening::Own(attempt) => {
                let hand_over = self.lookup_attempt(run, attempt, true)?;
                let kept = hand_over.kept_responses.clone();
                let capture = hand_over.capture.clone();
                match (capture, kept) {
                    (Some(capture), Some(kept)) => Some(Observer::new(
                        crate::kept_responses::CombinedObserver::new(capture, kept),
                    )),
                    (Some(capture), None) => Some(Observer::new(capture)),
                    (None, Some(kept)) => Some(Observer::new(kept)),
                    (None, None) => ProgramPages.observer(run, session, opening),
                }
            }
        }
    }

    /// The browser tier's document reader of the attempt named by `opening`;
    /// none for a program's page or a stale attempt.
    fn reader(&self, run: &RunId, session: &SessionId, opening: PageOpening<'_>) -> Option<Reader> {
        match opening {
            PageOpening::Program => ProgramPages.reader(run, session, opening),
            PageOpening::Handler(attempt) | PageOpening::Own(attempt) => {
                let own = matches!(opening, PageOpening::Own(_));
                let hand_over = self.lookup_attempt(run, attempt, own)?;
                Some(Reader::new(reading::BrowserReader {
                    served: Arc::clone(&self.served),
                    hand_over,
                }))
            }
        }
    }

    fn session_settings(
        &self,
        run: &RunId,
        _session: &SessionId,
        opening: PageOpening<'_>,
    ) -> goodfetch_engine::settings::Values {
        match opening {
            PageOpening::Own(attempt) => self
                .lookup_attempt(run, attempt, true)
                .map(|hand_over| hand_over.label_settings.clone())
                .unwrap_or_default(),
            PageOpening::Program | PageOpening::Handler(_) => {
                goodfetch_engine::settings::Values::default()
            }
        }
    }

    fn own_secret_headers(
        &self,
        run: &RunId,
        _session: &SessionId,
        opening: PageOpening<'_>,
    ) -> BTreeMap<String, goodfetch_protocol::page::request::SecretHeader> {
        match opening {
            PageOpening::Own(attempt) => self
                .lookup_attempt(run, attempt, true)
                .map(|hand_over| hand_over.secret_headers.clone())
                .unwrap_or_default(),
            PageOpening::Program | PageOpening::Handler(_) => BTreeMap::new(),
        }
    }

    fn document(&self, page_id: &PageId) -> Option<Arc<ServedDocument>> {
        lock(&self.served.pages)
            .open
            .get(page_id)
            .map(|page| Arc::clone(&page.document))
    }

    /// A crawl handler's call encloses the calls on its pages (ADR 0080).
    fn encloses_calls(&self) -> bool {
        true
    }

    /// The handler call enclosing the served page's attempt, through its
    /// lease (ADR 0080).
    fn enclosing(&self, page_id: &PageId) -> Option<Enclosing> {
        let hand_over = lock(&self.served.pages)
            .open
            .get(page_id)
            .map(|page| Arc::clone(&page.hand_over))?;
        hand_over.lease.enclosing()
    }

    fn call(
        &self,
        page_id: &PageId,
        operation: &'static str,
        params: ReadParams<'_>,
        context: &CallContext,
    ) -> Option<GuardAnswer> {
        let served = calls::on_browser(&self.served, page_id, operation, params)
            .or_else(|| calls::answer(&self.served, page_id, operation, params))?;
        let context = context.clone();
        Some(Box::pin(async move {
            Answered::encode(&context, &served.await?)
        }))
    }

    fn opened(&self, pages: Arc<dyn BrowserPages>) {
        // A second composition of the same value keeps the first's pages.
        let _ = self.served.browser.set(pages);
    }
}

/// Hands the Run's report the warning that the installed browser's version
/// was not read, so its Sessions' own transport presents no browser
/// identity (ADR 0021).
async fn warn_version_unread((run, warnings): (&RunIdentity, &ReportWarnings), unread: &Unread) {
    let warning = RunWarning {
        code: BROWSER_VERSION_UNREAD.to_owned(),
        message: unread.to_string(),
        sessions: Vec::new(),
        folder: None,
    };
    if let Err(error) = warnings.warn(warning).await {
        tracing::warn!(%error, run_id = %run.id(), "the warning that the installed browser's version was not read was not kept");
    }
}

/// The HTTP tier of one Run: its transport, whose connections its hops
/// share, and the engine's timeouts its fetches wait under.
#[derive(Clone)]
pub struct HttpTier {
    /// reqwest, or browser-fetch in a Session that may move to the browser,
    /// answering from `caching` first.
    transport: Arc<dyn Transport>,
    /// `transport` without `caching`, which a pool Session's own caching
    /// is put over.
    uncached: Arc<dyn Transport>,
    /// The engine's own fallback HTTP transport (reqwest, `SessionProxies`, or
    /// the test seam), passed to `configured_backend` and `of_session`'s
    /// `backend.for_session` when no proxy or per-session local transport is
    /// bound.
    site_transport: Arc<dyn Transport>,
    /// The Run's configured Fetch backend transport (`fetch.backend`), when
    /// set (spec #597; ADRs 0033 and 0104).
    backend: Option<Arc<FetchBackendTransport>>,
    /// The Run's egress policy, which every transport judges each URL by.
    egress: Policy,
    /// The address check of the tier's reqwest connections, run ahead of a
    /// request whatever transport then sends it.
    addresses: AddressCheck,
    /// The upstream connection policy the light-browser bridge uses for this
    /// tier's Session (local address + per-host TLS settings, issue 1657).
    bridge_upstream: BridgeUpstream,
    /// The timeouts its fetches wait under and the limits they read under.
    bounds: FetchBounds,
    /// Its Run's hedges and requests in flight, which no other Run shares.
    redundant: Arc<Redundant>,
    /// What its requests' redirect chains follow.
    following: Following,
    /// The reqwest transports of the Run's Sessions that hold their own
    /// local addresses, which every clone shares.
    sessions: Arc<SessionTransports>,
    /// The cookie jars of the Run's Sessions that send their HTTP
    /// themselves, which every clone shares.
    jars: Arc<Jars>,
    /// The proxies of the Run's Sessions, when it sets one, which every
    /// clone shares (#1640).
    proxies: Option<Arc<SessionProxies>>,
    /// The proxied transport of the specific Session [`HttpTier::of_session`]
    /// bound this tier to, when the Run uses a proxy (spec #600).
    session_proxy: Option<Arc<crate::proxied::Proxied>>,
    /// What its transports answer from before they send, unless the Run
    /// only sends (ADR 0046).
    caching: Option<Arc<Caching>>,
    /// The Session's cookie jar when [`HttpTier::keeping_cookies_of`] wrapped
    /// the transport, kept so [`HttpTier::deferred_transport`] preserves it.
    jar: Option<Arc<crate::cookies::Jar>>,
    /// Per-attempt WARC capture tap when `warc.enabled` is true (ADRs 0105
    /// and 0122; spec #582).
    warc: Option<crate::warc::WarcCapture>,
}

/// The reqwest transport of each local source an open Session of the Run sends
/// from (ADR 0044), built on its first use, so the hops of Sessions that share
/// one share its connections. Each source stays kept only while at least one
/// open Session holds it: when the last Session holding a source closes
/// ([`SessionTransports::forget`]), the source's transport is dropped so a
/// closed source keeps neither its connection pool nor its resolver
/// (STYLE.md, bounded memory; #2369).
struct SessionTransports {
    /// The Run's transport configuration, its `local` replaced for each.
    config: TransportConfig,
    /// The identity each presents: its Sessions' browser document request or
    /// `identified` user agent and signer.
    presents: Option<TransportIdentity>,
    /// The host's `LANG` captured at engine start (ADR 0059), for Sessions
    /// whose `browser.locale` is unset.
    host_lang: Option<String>,
    built: Mutex<Built>,
}

/// One kept local source: its shared transport and the open Sessions that
/// currently hold it.
struct KeptSource {
    transport: (Arc<Reqwest>, AddressCheck),
    holders: BTreeSet<SessionId>,
}

/// The transports a Run's open Sessions hold, indexed by local source and by
/// open Session so closing a Session drops its source once no open Session
/// holds it.
#[derive(Default)]
struct Built {
    transports: BTreeMap<LocalSource, KeptSource>,
    sessions: BTreeMap<SessionId, LocalSource>,
}

/// A Session's own local source with its built transport and address check.
type OwnSessionTransport<'a> = (&'a LocalSource, Arc<Reqwest>, AddressCheck);

impl SessionTransports {
    #[cfg(test)]
    fn new(
        config: TransportConfig,
        presents: Option<TransportIdentity>,
        host_lang: Option<String>,
    ) -> Self {
        Self {
            config,
            presents,
            host_lang,
            built: Mutex::new(Built::default()),
        }
    }

    fn owned(
        config: TransportConfig,
        presents: Option<TransportIdentity>,
        host_lang: Option<String>,
        owner: goodfetch_engine::sync::StateOwner,
    ) -> Self {
        Self {
            config,
            presents,
            host_lang,
            built: Mutex::owned(Built::default(), owner),
        }
    }

    /// The local source, transport and address check of `session` when
    /// `local` differs from the Run's own local source; `None` when the
    /// Run's own transport already sends from `local`.
    ///
    /// # Errors
    ///
    /// A message when its transport cannot be built.
    fn for_session<'a>(
        &self,
        session: &SessionId,
        local: Option<&'a LocalSource>,
    ) -> Result<Option<OwnSessionTransport<'a>>, String> {
        let Some(local) = local.filter(|local| self.config.local.as_ref() != Some(*local)) else {
            return Ok(None);
        };
        let (transport, addresses) = self.of(session, local)?;
        Ok(Some((local, transport, addresses)))
    }

    /// The transport of `local` held for `session`, built when no open Session
    /// holds `local` yet.
    ///
    /// # Errors
    ///
    /// A message when its transport cannot be built.
    fn of(
        &self,
        session: &SessionId,
        local: &LocalSource,
    ) -> Result<(Arc<Reqwest>, AddressCheck), String> {
        let mut built = self.built.lock();
        if built.sessions.get(session) == Some(local)
            && let Some(kept) = built.transports.get(local)
        {
            return Ok(kept.transport.clone());
        }
        if let Some(previous) = built.sessions.remove(session) {
            Self::detach(&mut built.transports, &previous, session);
        }
        if let Some(kept) = built.transports.get_mut(local) {
            kept.holders.insert(session.clone());
            let transport = kept.transport.clone();
            built.sessions.insert(session.clone(), local.clone());
            tracing::trace!(
                target: "goodfetch::session_transports",
                action = "attached",
                kept = built.transports.len(),
                open_sessions = built.sessions.len(),
                "a Session shared a kept local source transport"
            );
            return Ok(transport);
        }
        let transport = Reqwest::new(TransportConfig {
            local: Some(local.clone()),
            ..self.config.clone()
        })
        .map_err(|error| error.to_string())?
        .presenting(self.presents.clone());
        let addresses = transport.address_check();
        let transport = (Arc::new(transport), addresses);
        built.transports.insert(
            local.clone(),
            KeptSource {
                transport: transport.clone(),
                holders: BTreeSet::from([session.clone()]),
            },
        );
        built.sessions.insert(session.clone(), local.clone());
        tracing::trace!(
            target: "goodfetch::session_transports",
            action = "built",
            kept = built.transports.len(),
            open_sessions = built.sessions.len(),
            "built a local source transport for a Session"
        );
        Ok(transport)
    }

    /// Detaches `session` from its local source, dropping that source's
    /// transport once no open Session holds it.
    fn forget(&self, session: &SessionId) {
        let mut built = self.built.lock();
        let Some(local) = built.sessions.remove(session) else {
            return;
        };
        let dropped = Self::detach(&mut built.transports, &local, session);
        tracing::trace!(
            target: "goodfetch::session_transports",
            action = if dropped { "dropped" } else { "detached" },
            kept = built.transports.len(),
            open_sessions = built.sessions.len(),
            "forgot a closed Session's local source"
        );
    }

    /// Removes `session` from `local`'s holders, removing `local` from
    /// `transports` and answering `true` when it was the last holder.
    fn detach(
        transports: &mut BTreeMap<LocalSource, KeptSource>,
        local: &LocalSource,
        session: &SessionId,
    ) -> bool {
        let remove = transports.get_mut(local).is_some_and(|kept| {
            kept.holders.remove(session);
            kept.holders.is_empty()
        });
        if remove {
            transports.remove(local);
        }
        remove
    }
}

/// Why a Run's [`HttpTier`] could not be built (issue 2497).
#[derive(Debug)]
pub enum BuiltError {
    /// A typed protocol error (such as `setting_invalid` or a Secret
    /// provider error) whose own code and details end the Run.
    Call(CallError),
    /// A transport or environment fault whose message ends the Run as
    /// `run_state_unavailable`.
    Unavailable(String),
}

/// The identity `run`'s HTTP transport presents on each hop (ADRs 0021, 0045
/// and 0090; issues 2315 and 2497).
async fn transport_identity(
    browser: Option<&Arc<dyn BrowserPages>>,
    run: &Arc<BrowserRun>,
    context: &CallContext,
    host_lang: Option<&str>,
    settings: &Resolved,
) -> Result<Option<TransportIdentity>, CallError> {
    if let Some(plan) = goodfetch_page::run_signing_plan(settings, context)? {
        let signer = goodfetch_page::open_signing_plan(run, &plan, context).await?;
        let product = Product::Foxhound.executable_name();
        let version = &context.identity().product_version;
        let user_agent = match settings.value(&IDENTIFIED_CONTACT).as_str() {
            Some(contact) => format!("{product}/{version} (+{contact})"),
            None => format!("{product}/{version}"),
        };
        return Ok(Some(TransportIdentity::Identified { user_agent, signer }));
    }
    let request = match browser {
        Some(pages) => match pages.document_request(&run.identity).await {
            Ok(request) => request,
            Err(unread) => {
                warn_version_unread((&run.identity, &run.warnings), &unread).await;
                None
            }
        },
        None => None,
    };
    let locale = settings
        .value(&BROWSER_LOCALE)
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    Ok(request.map(|doc| TransportIdentity::Browser(doc.with_locale(locale, host_lang))))
}

/// A transport wrapper that overrides the presented `accept-language` header
/// for a `standard` Session whose `browser.locale` differs from the Run's
/// default (ADR 0021; issue 2533).
struct WithLocale {
    transport: Arc<dyn Transport>,
    accept_language: String,
}

impl Transport for WithLocale {
    fn send<'a>(
        &'a self,
        hop: &'a Hop,
        reuse: crate::driver::Reuse,
    ) -> crate::driver::Sending<'a, crate::driver::Sent> {
        self.transport.send(hop, reuse)
    }

    fn presents(&self, url: &Url) -> crate::headers::Headers {
        let mut headers = self.transport.presents(url);
        headers.replace_in_place("accept-language", &self.accept_language);
        headers
    }

    fn sign(&self, url: &Url) -> Option<goodfetch_engine::request_signing::SignedHeaders> {
        self.transport.sign(url)
    }

    fn proxy(&self) -> Option<Url> {
        self.transport.proxy()
    }

    fn tier(&self) -> FetchTier {
        self.transport.tier()
    }
}

/// Builds the Run's Response-cache wrapper, carrying its Secret masks and
/// optional proxy country.
fn build_caching(
    run: &BrowserRun,
    context: &CallContext,
    settings: &Resolved,
) -> Option<Arc<Caching>> {
    Caching::of(
        context
            .engine()
            .response_source_for(run.identity.id(), settings)
            .active_effects(run.send_window.active_bodies()),
        CALLER,
        run.identity.id().clone(),
        run.identity.clock(),
    )
    .map(|caching| {
        let caching = caching.with_masks(run.keys.secrets().mask().masks().clone());
        match settings.value(&PROXY_COUNTRY).as_str() {
            Some(country) if !country.is_empty() => caching.with_country(country),
            _ => caching,
        }
    })
}

/// `transport` answering from `caching` first, when the Run does not only
/// send.
fn answering(caching: Option<&Arc<Caching>>, transport: &Arc<dyn Transport>) -> Arc<dyn Transport> {
    match caching {
        Some(caching) => cached::over(caching, Arc::clone(transport)),
        None => Arc::clone(transport),
    }
}

/// Wraps `transport` with `warc`'s tap when `warc.content` is `all` (so
/// non-document HTTP requests such as `robots.txt` and `page.request` are
/// captured in addition to documents and redirect hops).
fn wrap_warc_if_all(
    warc: Option<&crate::warc::WarcCapture>,
    transport: Arc<dyn Transport>,
) -> Arc<dyn Transport> {
    match warc {
        Some(capture)
            if capture.content == goodfetch_protocol::foxhound::warc::WarcContent::All =>
        {
            crate::warc::wrap(capture.clone(), transport)
        }
        _ => transport,
    }
}

/// How many redirects a robots.txt fetch follows: RFC 9309 §2.3.1.2's
/// least.
const ROBOTS_TXT_REDIRECTS: usize = goodfetch_engine::robots_txt::MAX_REDIRECTS;

impl HttpTier {
    /// The tier as the pool Session `session`, holding the local addresses
    /// `local` and resolved `browser.locale` `locale`, sends on it: its
    /// connections and DNS queries leave from `local` (ADR 0044), from the
    /// Run's for `None`; when the Run sets a proxy, its hops go through the
    /// proxy the Session took on its first hop, which it holds until it
    /// retires (#1640); and on a `standard` Session, a Session-specific
    /// `locale` overrides the Run's presented `Accept-Language` on its
    /// documents, redirect hops and robots.txt reads (ADR 0021; issue 2533).
    ///
    /// # Errors
    ///
    /// A message when its transport cannot be built.
    pub fn of_session(
        &self,
        session: &SessionId,
        proxy_kind: Option<goodfetch_protocol::page::proxy::ProxyKind>,
        local: Option<&LocalSource>,
        locale: Option<&str>,
    ) -> Result<HttpTier, String> {
        let (own, direct, addresses, bridge_upstream) =
            match self.sessions.for_session(session, local)? {
                Some((local, transport, addresses)) => {
                    let bridge_upstream = transport.bridge_upstream();
                    (
                        Some(local),
                        Some(transport as Arc<dyn Transport>),
                        addresses,
                        bridge_upstream,
                    )
                }
                None => (
                    None,
                    None,
                    self.addresses.clone(),
                    self.bridge_upstream.clone(),
                ),
            };
        let (mut uncached, session_proxy, backend, mut rebuilt) = if let Some(backend) =
            &self.backend
        {
            let session_proxy = self
                .proxies
                .as_ref()
                .map(|proxies| proxies.of(session, proxy_kind, own.cloned(), direct.clone()));
            let fallback: Arc<dyn Transport> = match (&session_proxy, direct) {
                (Some(proxy), _) => Arc::clone(proxy) as Arc<dyn Transport>,
                (None, Some(direct)) => direct,
                (None, None) => Arc::clone(&self.site_transport),
            };
            let bound =
                Arc::new(backend.for_session(addresses.clone(), session_proxy.clone(), fallback));
            let uncached: Arc<dyn Transport> = Arc::clone(&bound) as Arc<dyn Transport>;
            (uncached, session_proxy, Some(bound), true)
        } else {
            match (&self.proxies, direct) {
                (Some(proxies), direct) => {
                    let bound = proxies.of(session, proxy_kind, own.cloned(), direct);
                    let session_proxy = Arc::clone(&bound);
                    (bound as Arc<dyn Transport>, Some(session_proxy), None, true)
                }
                (None, Some(direct)) => (direct, None, None, true),
                (None, None) => (Arc::clone(&self.uncached), None, None, false),
            }
        };
        let accept_language = match locale {
            Some(locale)
                if matches!(self.sessions.presents, Some(TransportIdentity::Browser(_))) =>
            {
                Some(DocumentRequest::accept_language_for(
                    Some(locale),
                    self.sessions.host_lang.as_deref(),
                ))
            }
            _ => None,
        };
        if let Some(accept_language) = accept_language {
            uncached = Arc::new(WithLocale {
                transport: uncached,
                accept_language,
            });
            rebuilt = true;
        }
        if !rebuilt {
            // The Run's own transport, already answering from its source.
            return Ok(HttpTier {
                addresses,
                bridge_upstream,
                ..self.clone()
            });
        }
        let cached = answering(self.caching.as_ref(), &uncached);
        let with_jar: Arc<dyn Transport> = match &self.jar {
            Some(jar) => Arc::new(WithJar {
                transport: cached,
                jar: Arc::clone(jar),
            }),
            None => cached,
        };
        Ok(HttpTier {
            transport: wrap_warc_if_all(self.warc.as_ref(), with_jar),
            uncached,
            backend,
            addresses,
            bridge_upstream,
            session_proxy,
            ..self.clone()
        })
    }

    /// Whether this Session's proxy has not finished opening yet (spec #600;
    /// ADR 0102).
    #[must_use]
    pub fn needs_session_open(&self) -> bool {
        self.session_proxy
            .as_ref()
            .is_some_and(|proxy| !proxy.is_open())
    }

    /// Opens this Session's proxy now if it has not opened yet, returning any
    /// proxy open [`CallError`] (such as `proxy_unavailable` or
    /// `setting_invalid`) without re-opening on the subsequent fetch (spec
    /// #600; ADR 0102).
    ///
    /// # Errors
    ///
    /// A proxy open [`CallError`] when opening the Session's proxy failed.
    pub async fn open_session(&self) -> Result<(), CallError> {
        let Some(proxy) = &self.session_proxy else {
            return Ok(());
        };
        match proxy.ensure_open().await {
            Err(crate::driver::TransportFailure::Proxy(failure)) => Err(failure.0),
            Ok(()) | Err(_) => Ok(()),
        }
    }

    /// The tier as the pool Session `session` sends on it itself: its
    /// hops carry the cookies the answers to its earlier hops set, a
    /// redirect's among them, and keep those their own answers set (RFC
    /// 6265), in a jar no other Session reads (ADR 0021); those it sends
    /// with a cookie or a credential, or whose answer sets one, are
    /// answered from and kept in its own partition of the Response cache,
    /// which no other Session reads (ADR 0046).
    #[must_use]
    pub fn keeping_cookies_of(&self, session: &SessionId) -> HttpTier {
        let own = self
            .caching
            .as_ref()
            .map(|caching| caching.of_session(session));
        let jar = self.jars.of(session);
        let base: Arc<dyn Transport> = Arc::new(WithJar {
            transport: answering(own.as_ref(), &self.uncached),
            jar: Arc::clone(&jar),
        });
        HttpTier {
            transport: wrap_warc_if_all(self.warc.as_ref(), base),
            caching: own,
            jar: Some(jar),
            ..self.clone()
        }
    }

    /// Attaches a per-attempt WARC capture tap to this tier (ADRs 0105 and
    /// 0122; spec #582). Document fetches and their redirect hops are always
    /// captured; non-document HTTP fetches (`robots.txt`, `page.request`) are
    /// captured when `capture.content` is `all`.
    #[must_use]
    pub fn with_warc_capture(&self, capture: crate::warc::WarcCapture) -> HttpTier {
        let base = answering(self.caching.as_ref(), &self.uncached);
        let with_jar: Arc<dyn Transport> = match &self.jar {
            Some(jar) => Arc::new(WithJar {
                transport: base,
                jar: Arc::clone(jar),
            }),
            None => base,
        };
        HttpTier {
            transport: wrap_warc_if_all(Some(&capture), with_jar),
            warc: Some(capture),
            ..self.clone()
        }
    }

    /// A transport for one served document fetch whose cache stores wait in
    /// the returned [`cached::DeferredStores`] until Block classification and
    /// Page check pass (ADRs 0006 and 0046, issue 795).
    fn deferred_transport(&self) -> (Arc<dyn Transport>, cached::DeferredStores) {
        let (base, deferred) = match &self.caching {
            None => {
                let with_jar: Arc<dyn Transport> = match &self.jar {
                    Some(jar) => Arc::new(WithJar {
                        transport: Arc::clone(&self.uncached),
                        jar: Arc::clone(jar),
                    }),
                    None => Arc::clone(&self.uncached),
                };
                (with_jar, cached::DeferredStores::default())
            }
            Some(caching) => {
                let deferred = cached::DeferredStores::default();
                let cached_transport =
                    cached::over_deferred(caching, Arc::clone(&self.uncached), deferred.clone());
                let with_jar: Arc<dyn Transport> = match &self.jar {
                    Some(jar) => Arc::new(WithJar {
                        transport: cached_transport,
                        jar: Arc::clone(jar),
                    }),
                    None => cached_transport,
                };
                (with_jar, deferred)
            }
        };
        let transport = match &self.warc {
            Some(capture) => crate::warc::wrap(capture.clone(), base),
            None => base,
        };
        (transport, deferred)
    }

    /// Returns a clone whose Fetch backend transport is bound to `lease` and
    /// `label_settings` so every `fetch.request` checks and never outlives the
    /// attempt's lease (ADRs 0033 and 0080) and bypasses the Fetch backend for
    /// logged-in or `session.http_credentials` Labels (story 7-205).
    pub(crate) fn with_attempt(
        &self,
        lease: Arc<dyn goodfetch_engine::lease::LeaseCheck>,
        label_settings: &goodfetch_engine::settings::Values,
    ) -> Self {
        let Some(backend) = &self.backend else {
            return self.clone();
        };
        let bound = Arc::new(backend.for_attempt(lease, label_settings));
        let uncached: Arc<dyn Transport> = Arc::clone(&bound) as Arc<dyn Transport>;
        let cached = answering(self.caching.as_ref(), &uncached);
        let transport: Arc<dyn Transport> = match &self.jar {
            Some(jar) => Arc::new(WithJar {
                transport: cached,
                jar: Arc::clone(jar),
            }),
            None => cached,
        };
        Self {
            transport: wrap_warc_if_all(self.warc.as_ref(), transport),
            uncached,
            backend: Some(bound),
            ..self.clone()
        }
    }

    /// Returns a clone whose HTTP transport uses the engine's own client
    /// rather than any configured Fetch backend, preserving caching and the
    /// Session's cookie jar (used by `light_browser` pages so handler
    /// `page.request` calls never route through `fetch.backend`, issue 1103).
    #[must_use]
    pub(crate) fn without_backend(&self) -> Self {
        let Some(backend) = &self.backend else {
            return self.clone();
        };
        let uncached = backend.fallback();
        let cached = answering(self.caching.as_ref(), &uncached);
        let transport: Arc<dyn Transport> = match &self.jar {
            Some(jar) => Arc::new(WithJar {
                transport: cached,
                jar: Arc::clone(jar),
            }),
            None => cached,
        };
        Self {
            transport: wrap_warc_if_all(self.warc.as_ref(), transport),
            uncached,
            backend: None,
            ..self.clone()
        }
    }

    /// The Session's engine HTTP transport, bypassing any Fetch backend while
    /// keeping the Session's cookie jar, Response recording / cache, and
    /// `warc.content: all` capture: used by `page.request` inside a declared
    /// Effect (ADR 0106) and by site-level files (`robots.txt`,
    /// `/.well-known/tdmrep.json`, RSL licenses; ADRs 0086, 0105 and 0122).
    pub(crate) fn engine_transport(&self) -> Arc<dyn Transport> {
        let Some(backend) = &self.backend else {
            return Arc::clone(&self.transport);
        };
        let fallback = answering(self.caching.as_ref(), &backend.fallback());
        let with_jar: Arc<dyn Transport> = match &self.jar {
            Some(jar) => Arc::new(WithJar {
                transport: fallback,
                jar: Arc::clone(jar),
            }),
            None => fallback,
        };
        wrap_warc_if_all(self.warc.as_ref(), with_jar)
    }

    /// The tier Provenance names for a document this tier fetched under
    /// the tier choice `chosen` (ADR 0023): the tier that sent its hops,
    /// `browser_fetch` from inside the Session's browser and `http` on a
    /// transport of its own, whoever chose it; `chosen` itself where it
    /// names more than who sends, as `discovered_api` and `light_browser`
    /// do.
    #[must_use]
    pub fn sent_on(&self, chosen: FetchTier) -> FetchTier {
        match chosen {
            FetchTier::Http | FetchTier::BrowserFetch => self.transport.tier(),
            other => other,
        }
    }

    /// Forgets the pool Session `session`, retired: its cookie jar, its
    /// local-source transport (once no open Session holds that source, #2369),
    /// its proxy and its own partition of the Response cache end with it (ADR
    /// 0046), the Run warned when it outlived its provider's sticky
    /// lifetime (#1640).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the partition undeleted, which the
    /// Run's discard deletes, or the warning unwritten; the jar, the local
    /// source and the proxy are forgotten before its first `.await`.
    pub async fn forget_session(&self, session: &SessionId) {
        self.jars.forget(session);
        self.sessions.forget(session);
        let proxy = self
            .proxies
            .as_ref()
            .and_then(|proxies| proxies.forget(session));
        if let Some(caching) = &self.caching {
            caching.forget(session).await;
        }
        if let Some(proxy) = proxy {
            proxy.warn_if_outlived().await;
        }
    }

    /// Whether this Run replays a Response recording (ADR 0105).
    pub fn replaying(&self) -> bool {
        self.caching
            .as_ref()
            .is_some_and(|caching| caching.replaying())
    }

    /// The address check of the tier's connections, which judges a crawl
    /// request's URL, and the addresses its name resolves to, before
    /// anything is sent for it (ADR 0017).
    pub fn address_check(&self) -> AddressCheck {
        self.addresses.clone()
    }

    /// [`HttpTier::robots_txt`] as the navigation gate fetches robots.txt.
    pub fn robots_txt_fetch(&self) -> RobotsTxtFetch {
        let tier = self.clone();
        Arc::new(move |run, location| {
            let tier = tier.clone();
            Box::pin(async move { tier.robots_txt(&run, &location).await })
        })
    }

    /// Fetches the AI-use signal file at `url` for `run`, `TDMRep`'s
    /// well-known file or an RSL license, as [`HttpTier::robots_txt`]
    /// fetches robots.txt: its body, its first 500 KiB, when it answers
    /// `2xx`; `None` otherwise.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the fetch's connection.
    pub async fn signal_file(&self, run: &RunIdentity, url: &Url) -> Option<Vec<u8>> {
        match self.robots_txt(run, url).await {
            Answer::Response { status, body } if (200..300).contains(&status) => Some(body),
            _ => None,
        }
    }

    /// Fetches the robots.txt at `location` for `run` (ADR 0086), following
    /// up to five redirects as RFC 9309 §2.3.1.2 asks: a `3xx` with a valid
    /// `Location` past them answers as itself, which is unavailable (no rules
    /// apply, recorded in the Run's Provenance); a `3xx` naming no valid
    /// `Location` or a failed fetch answers unreachable with its reason. Only
    /// its first 500 KiB are read and decoded, all RFC 9309 has a crawler
    /// parse, under the Run's limits (ADR 0067).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future closes the fetch's connection.
    pub async fn robots_txt(&self, run: &RunIdentity, location: &Url) -> Answer {
        let transport = self.engine_transport();
        let mut url = location.clone();
        let mut redirects = 0;
        loop {
            let fetched = match fetch_with(
                transport.as_ref(),
                &Hop::get(url.clone()),
                &self.bounds,
                &run.clock(),
                FetchOptions {
                    keep: Some(MAX_SIZE),
                    ..FetchOptions::default()
                },
            )
            .await
            {
                Ok(fetched) => fetched,
                Err(failure) => {
                    if failure.error().code() == goodfetch_protocol::run::RESPONSE_NOT_RECORDED.name
                    {
                        // Under replay, a robots.txt the recording lacks is
                        // already listed as a miss and reads as no rules
                        // (ADR 0105).
                        return Answer::Response {
                            status: 404,
                            body: Vec::new(),
                        };
                    }
                    return Answer::Unreachable(failure.error().message().to_owned());
                }
            };
            let next = (300..400)
                .contains(&fetched.status)
                .then(|| {
                    fetched
                        .headers
                        .get("location")
                        .and_then(|to| url.join(to).ok())
                })
                .flatten();
            match next {
                Some(next) if redirects < ROBOTS_TXT_REDIRECTS => {
                    redirects += 1;
                    url = next;
                }
                Some(_) => {
                    return Answer::Response {
                        status: fetched.status,
                        body: Vec::new(),
                    };
                }
                None if (300..400).contains(&fetched.status) => {
                    return Answer::Unreachable(format!("answered {}", fetched.status));
                }
                None => {
                    return Answer::Response {
                        status: fetched.status,
                        body: fetched.body.to_vec(),
                    };
                }
            }
        }
    }
}

/// Provenance's action for the tier a crawl request's attempt ran on.
const FETCH_TIER_ACTION: &str = "fetch_tier";

/// How an attempt's run came to be on its tier, for its Provenance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chosen {
    /// As its [`TierChoice`] says: forced, or the comparison's choice.
    AsChosen,
    /// One run of a sample of the crawl's sample comparison; on the
    /// browser, the call its cheaper run escalated at, if it did.
    Sample(Option<&'static str>),
    /// An escalation to the browser at this call, which the cheaper tier
    /// could not serve.
    Escalated(&'static str),
    /// The winning run of a race of browser-fetch against a navigation
    /// (`fetch.tier_race`, ADR 0040).
    Raced,
}

/// How `choice` came to fetch an attempt's document, as `how` says (ADR
/// 0023): `forced`, with who forced it, the Run or the Label; `compared`
/// under `auto`, the sample comparison's choice; `sample`, one run of a
/// sample; `escalation` to the browser, naming the call the cheaper tier
/// could not serve; or `race`, the winner of a tier race. It names no
/// client for replayed calls: the attempt that replays them does.
pub fn tier_provenance(choice: &TierChoice, how: Chosen) -> TierProvenance {
    let (chosen, call) = match how {
        Chosen::AsChosen if choice.forced.is_some() => (TierChosen::Forced, None),
        Chosen::AsChosen => (TierChosen::Compared, None),
        Chosen::Sample(call) => (TierChosen::Sample, call),
        Chosen::Escalated(call) => (TierChosen::Escalation, Some(call)),
        Chosen::Raced => (TierChosen::Race, None),
    };
    TierProvenance {
        tier: choice.tier.clone(),
        chosen,
        forced_by: choice.forced.as_ref().map(|forced| {
            if forced.label.is_some() {
                ForcedBy::Label
            } else {
                ForcedBy::Run
            }
        }),
        call: call.map(str::to_owned),
        calls_sent_on: None,
    }
}

/// Records in the Provenance of `trace`, its Run's, the tier `tier` for an attempt of the
/// crawl request `request_id` of `label`, as [`tier_provenance`] gives it,
/// and the `encoding` its document was read in, with where it came from
/// (ADR 0119), when it read one; a document the browser read only by its
/// guess, after an escalation at `fetch.encoding`, is recorded as
/// `detected`. Answers that encoding as recorded.
///
/// # Cancel safety
///
/// Dropping the future never stops the line being written once it began.
pub async fn record_tier(
    trace: &RunTrace,
    request_id: &str,
    label: &str,
    (tier, no_wall_test): (&TierProvenance, bool),
    encoding: Option<EncodingProvenance>,
    origin: Option<&goodfetch_protocol::foxhound::provenance::ResponseOrigin>,
) -> Option<EncodingProvenance> {
    // The browser reads a document only a guess decodes with its own
    // detector (ADR 0119).
    let encoding = if tier.call.as_deref() == Some(ENCODING_CALL) {
        encoding.map(|encoding| EncodingProvenance {
            source: Some(EncodingSource::Detected),
            ..encoding
        })
    } else {
        encoding
    };
    if !trace.logs_provenance() {
        return encoding;
    }
    let mut entry = serde_json::json!({
        "action": FETCH_TIER_ACTION,
        "crawl_request_id": request_id,
        "label": label,
        "tier": tier.tier,
        "chosen": tier.chosen,
    });
    if let Some(forced_by) = tier.forced_by {
        entry["forced_by"] = serde_json::json!(forced_by);
    }
    if let Some(encoding) = &encoding {
        entry["encoding"] = serde_json::json!(encoding.encoding);
        if let Some(source) = encoding.source {
            entry["encoding_source"] = serde_json::json!(source);
        }
    }
    if let Some(call) = &tier.call {
        entry["call"] = serde_json::json!(call);
        if call == ENCODING_CALL && encoding.is_none() {
            entry["encoding_source"] = serde_json::json!(EncodingSource::Detected);
        }
    }
    if let Some(calls_sent_on) = &tier.calls_sent_on {
        entry["calls_sent_on"] = serde_json::json!(calls_sent_on);
    }
    if let Some(origin) = origin {
        entry["origin"] = serde_json::json!(origin);
    }
    if no_wall_test {
        entry["no_wall_test"] = serde_json::json!(true);
    }
    provenance(trace, entry).await;
    encoding
}

/// Records `entry`, one Provenance entry of a Run, such as of a request
/// a fetch tier sent for it, as a line of `trace`, its Run trace's
/// Provenance log; a line that cannot be written is logged and lost.
///
/// # Cancel safety
///
/// Dropping the future never stops a line being written once it began.
pub(crate) async fn provenance(trace: &RunTrace, entry: serde_json::Value) {
    if let Err(error) = trace.provenance(entry).await {
        tracing::warn!(%error, "a Provenance entry of the Run trace cannot be written");
    }
}

/// Provenance's action for a race of a crawl request's tiers.
const TIER_RACE_ACTION: &str = "tier_race";

/// How one run of a tier race ended (ADR 0040).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RaceEnd {
    /// Its result passed the Page check and its Label's comparison first.
    Won,
    /// It answered no result that could win.
    Failed,
    /// It was sent, then cancelled once the other won.
    Cancelled,
    /// It was never sent: the other won first, or Usage had none left.
    NotSent,
}

impl RaceEnd {
    /// Its name in Provenance.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Won => "won",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::NotSent => "not_sent",
        }
    }
}

/// How a tier race of one crawl request ran, for its Provenance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Race<'a> {
    /// The crawl request's ID.
    pub request_id: &'a str,
    /// Its Label.
    pub label: &'a str,
    /// How long after its first request started the navigation was to
    /// start.
    pub after: Duration,
    /// The tier that sent its first request: `browser_fetch` from inside
    /// a Session's browser, `http` from a Session's own transport (#2421).
    pub first_sent_on: FetchTier,
    /// How its first request ended.
    pub first: RaceEnd,
    /// How the navigation ended.
    pub navigation: RaceEnd,
}

/// Records in the Provenance of `trace`, its Run's, how a tier race ran (ADR 0040): its
/// delay, how each run ended, the first request under the name of the tier
/// that sent it, `browser_fetch` or `http`, and which won, that tier,
/// `browser` or none.
///
/// # Cancel safety
///
/// Dropping the future never stops the line being written once it began.
pub async fn record_race(trace: &RunTrace, race: &Race<'_>) {
    let first = race.first_sent_on.as_str();
    let winner = if race.first == RaceEnd::Won {
        Some(first)
    } else if race.navigation == RaceEnd::Won {
        Some(FetchTier::Browser.as_str())
    } else {
        None
    };
    let mut entry = serde_json::json!({
        "action": TIER_RACE_ACTION,
        "crawl_request_id": race.request_id,
        "label": race.label,
        "after_ms": u64::try_from(race.after.as_millis()).unwrap_or(u64::MAX),
        "navigation": race.navigation.as_str(),
        "winner": winner,
    });
    entry[first] = serde_json::Value::from(race.first.as_str());
    provenance(trace, entry).await;
}

/// Refuses a `fetch.redirect.max` outside 1 to 19, as many redirects as
/// the browser follows (ADR 0118), with `setting_invalid`.
fn refuse_redirect_max(settings: &Resolved) -> Result<(), CallError> {
    let Some(effective) = settings.effective(&FETCH_REDIRECT_MAX) else {
        return Ok(());
    };
    let max = effective.value.as_u64().unwrap_or_default();
    if (1..=REDIRECT_MAX_LIMIT).contains(&max) {
        return Ok(());
    }
    Err(CallError::new(
        &SETTING_INVALID,
        format!(
            "`{}` is {max} in {}, but a fetch follows from 1 to {REDIRECT_MAX_LIMIT} redirects, as many as the browser follows: list a redirect status in `{}` to hand it to the handler unfollowed.",
            named::setting_in(FETCH_REDIRECT_MAX.name, effective.layer),
            effective.layer.as_str(),
            named::setting_in(CRAWL_HANDLE_STATUSES.name, effective.layer),
        ),
        &SettingInvalidDetails {
            key: FETCH_REDIRECT_MAX.name.to_owned(),
            layer: Some(effective.layer),
            reason: format!("expected a count from 1 to {REDIRECT_MAX_LIMIT}, found `{max}`"),
            limit: None,
            fix: None,
        },
    ))
}

/// The tier `fetch.tier` forces and the layer that set it; `None` under
/// `auto`.
fn forced(settings: &Resolved) -> Option<(FetchTier, SettingsLayer)> {
    let effective = settings.effective(&FETCH_TIER)?;
    let tier = FetchTier::named(effective.value.as_str()?)?;
    Some((tier, effective.layer))
}

#[derive(Clone)]
struct SecretHop {
    placeholders: Arc<HeaderPlaceholders>,
    transport: Arc<dyn Transport>,
    last_origin: url::Origin,
    auth_dropped: bool,
}

impl SecretHop {
    /// Advances cross-origin tracking for `url` and returns `(self, drop_authorization)`.
    fn for_hop(&mut self, url: &Url) -> (Self, bool) {
        let origin = url.origin();
        if origin != self.last_origin {
            self.auth_dropped = true;
            self.last_origin = origin;
        }
        (self.clone(), self.auth_dropped)
    }
}

/// Binds `hand_over`'s before-request Hook Secret placeholder headers and
/// selects the transport for secret-bearing hops (replaying through
/// `serve_transport` when replaying, else using the engine's own uncached
/// transport with Session cookies via `WithJar` so plaintext resolved Secrets
/// never cross into a Fetch backend, coalescing, or the Response cache —
/// ADR 0033).
fn bind_secret_hop(
    run: &BrowserRun,
    hand_over: &HandOver,
    tier: &HttpTier,
    serve_transport: &Arc<dyn Transport>,
    first_url: &Url,
) -> Result<Option<SecretHop>, Unfollowed> {
    if hand_over.secret_headers.is_empty() {
        return Ok(None);
    }
    let effective = run.identity.settings().map(|settings| {
        settings
            .resolved()
            .beneath(&hand_over.label_settings)
            .expect("invariant: Label settings were validated at crawl start")
    });
    let Some(placeholders) = HeaderPlaceholders::bind(
        (&run.identity, &run.keys),
        effective.as_ref(),
        &hand_over.secret_headers,
    )
    .map_err(|error| Unfollowed::from(Stop::failed(error)))?
    else {
        return Ok(None);
    };
    let uncached = tier
        .backend
        .as_ref()
        .map_or_else(|| Arc::clone(&tier.uncached), |backend| backend.fallback());
    let transport: Arc<dyn Transport> = if tier.replaying() {
        Arc::clone(serve_transport)
    } else {
        let base: Arc<dyn Transport> = if let Some(jar) = &tier.jar {
            Arc::new(WithJar {
                transport: uncached,
                jar: Arc::clone(jar),
            })
        } else {
            uncached
        };
        match &tier.warc {
            Some(capture) => crate::warc::wrap(capture.clone(), base),
            None => base,
        }
    };
    Ok(Some(SecretHop {
        placeholders: Arc::new(placeholders),
        transport,
        last_origin: first_url.origin(),
        auth_dropped: false,
    }))
}

/// Checks `placeholders` against `hop`'s URL (dropping `Authorization` once a
/// redirect crosses origins; ADRs 0104 and 0118), resolves and injects the
/// remaining Secret headers, and fetches the hop through `transport` (which
/// preserves Session cookies and replay recordings while bypassing coalescing
/// and the Response cache on live Runs).
async fn fetch_secret_hop(
    placeholders: &HeaderPlaceholders,
    drop_authorization: bool,
    transport: &dyn Transport,
    bounds: &FetchBounds,
    hop: &mut Hop,
    clock: &goodfetch_engine::clock::Clock,
    own: OwnDocument<'_>,
) -> Result<Fetched, FetchFailure> {
    placeholders.admit_for_hop(hop.url.as_str(), drop_authorization)?;
    let mut pairs = std::mem::take(&mut hop.headers).into_pairs();
    placeholders
        .apply_to_headers_for_hop(hop.url.as_str(), drop_authorization, &mut pairs)
        .await?;
    hop.headers = crate::headers::Headers::from_pairs(pairs);
    fetch_with(
        transport,
        hop,
        bounds,
        clock,
        FetchOptions {
            own: Some(own),
            ..FetchOptions::default()
        },
    )
    .await
}

/// The first hop of `request`'s fetch.
///
/// # Errors
///
/// `navigation_failed` for a URL that does not parse.
fn first_hop(request: &CrawlRequest) -> Result<Hop, Stop> {
    let url = Url::parse(&request.url).map_err(|error| {
        Stop::failed(CallError::new(
            &goodfetch_protocol::page::NAVIGATION_FAILED,
            format!(
                "The crawl request's URL `{}` does not parse: {error}.",
                request.url
            ),
            &goodfetch_protocol::page::NavigationFailedDetails {
                url: Some(request.url.clone()),
                error: None,
            },
        ))
    })?;
    Ok(Hop {
        url,
        method: http::Method::from_bytes(request.method.as_str().as_bytes())
            .unwrap_or(http::Method::GET),
        headers: request
            .headers
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        body: request
            .body
            .as_ref()
            .map(|body| Bytes::copy_from_slice(body.bytes())),
        // A crawl request is a read whatever its method (ADR 0106).
        read: true,
    })
}

/// The Provenance mark of the exception `used`.
fn mark(used: &ExceptionUsed) -> CertificateExceptionMark {
    CertificateExceptionMark {
        kind: match used.kind {
            ExceptionKind::Any => CertificateExceptionKind::Any,
            _ => CertificateExceptionKind::TrustOnFirstUse,
        },
        spki_sha256: used.certificate.to_string(),
    }
}

/// The invalid-certificate exceptions of `settings`' `tls.accept_invalid_certs`
/// for the Run of `run`, whose Secrets `keys` hold, pinning in the person's
/// known-certificates store of `engine`; none, logged, when an entry names
/// no host.
fn exceptions_of(
    (run, keys): (&RunIdentity, &RunKeys),
    engine: &EngineContext,
    settings: &Resolved,
) -> CertificateExceptions {
    let book = PinBook {
        store: engine.known_certificates().clone(),
        person: CALLER.to_owned(),
        run_id: Some(run.id().clone()),
        audit: Arc::new(engine.audit().clone()),
        clock: run.clock(),
    };
    CertificateExceptions::listed(
        settings.value(&TLS_ACCEPT_INVALID_CERTS),
        book,
        keys.secrets().exception_hosts(),
    )
    .unwrap_or_else(|error| {
        tracing::warn!(%error, "`tls.accept_invalid_certs` names no host, so it makes no exception");
        CertificateExceptions::default()
    })
}

/// The `blocked` a crawl request whose document `response` answered,
/// received at `received`, ends with for `block`: its cause, URL, status
/// and the time the site's `Retry-After` asks for (ADR 0079).
/// Whether the Run `run` reads its documents for a Block cause, its
/// `fetch.block_classification` (ADR 0138).
fn classifies_blocks(run: &RunIdentity) -> bool {
    get_or_default(
        run.settings().map(RunSettings::resolved),
        &FETCH_BLOCK_CLASSIFICATION,
    )
}

fn blocked(block: Block, response: &PageResponse, received: std::time::SystemTime) -> CallError {
    let retry_after = response
        .headers
        .get("retry-after")
        .map(|value| {
            retry_after::read(
                value,
                response.headers.get("date").map(String::as_str),
                received,
            )
        })
        .and_then(|asked| match asked {
            RetryAfter::Until(until) => Some(until),
            RetryAfter::NoWait | RetryAfter::Unparsable => None,
        });
    CallError::new(
        &BLOCKED,
        format!(
            "The document of `{}`, answered with {}, is a block, `{}`: {} (rule `{}`). Its fetch tier is forced, so the request is not moved to the browser.",
            response.url,
            response.status,
            block.cause.as_str(),
            block.cause.description(),
            block.rule,
        ),
        &BlockedDetails {
            cause: block.cause,
            url: response.url.clone(),
            status: Some(response.status),
            retry_after,
        },
    )
}

/// The main-content step a page of `run` is signed with, the one its
/// formats read its main content with: the page crate's one resolver, given
/// its Label's `content.extractor`, `label` (ADR 0138; spec #2164).
fn chosen_extractor(run: &RunIdentity, label: Option<BuiltIn>) -> goodfetch_extractor::Chosen {
    goodfetch_page::extractor::served(run.settings().map(RunSettings::resolved), label)
}

fn prepare_serve_hop(
    tier: &HttpTier,
    request: &CrawlRequest,
    hand_over: &HandOver,
) -> Result<(Hop, Following), Unfollowed> {
    let mut hop = first_hop(request)?;
    let mut following = tier.following.clone();
    apply_conditional_revisit(
        &mut hop,
        &mut following,
        hand_over.conditional_revisit.as_ref(),
    );
    Ok((hop, following))
}

fn unaccepted_content_type(
    url: &Url,
    refused: &str,
    redirects: Vec<crate::chain::Redirected>,
) -> Unfollowed {
    Unfollowed {
        stop: Stop::Skipped(Skip {
            reason: SkipReason::ContentType,
            message: format!(
                "`{url}` answered `{refused}`, which its Label's `crawl.content_types` does not list: its body was not read."
            ),
        }),
        redirects: redirects.into(),
    }
}

/// Attaches a Continuous crawl revisit's stored `ETag` and `Last-Modified`
/// validators to `hop` and enables `304 -> Stop::NotModified` on `following`
/// (ADR 0139).
fn apply_conditional_revisit(
    hop: &mut Hop,
    following: &mut Following,
    conditional: Option<&crate::gate::ConditionalRevisit>,
) {
    let Some(conditional) = conditional else {
        return;
    };
    following.conditional_revisit = true;
    if let Some(etag) = &conditional.etag
        && !hop.headers.contains("if-none-match")
    {
        hop.headers.push("if-none-match", etag.clone());
    }
    if let Some(last_modified) = &conditional.last_modified
        && !hop.headers.contains("if-modified-since")
    {
        hop.headers.push("if-modified-since", last_modified.clone());
    }
}
