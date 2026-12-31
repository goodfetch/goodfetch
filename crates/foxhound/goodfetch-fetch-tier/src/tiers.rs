//! The tiers that serve a crawl request (spec #579; ADRs 0020, 0087 and
//! 0093), and the crate's one composition value, [`FetchTiers`]: the seam
//! Foxhound's composition sets on Collie's pages, and the tiers its crawl
//! serves requests with. On the `http` tier, [`HttpTier`] fetches a
//! request's document over direct `hyper-util` through the fetch driver, and
//! [`FetchTiers::serve`] opens a page served from it, which the handler
//! reads through `page.formats` and whose other calls the `calls` module
//! serves, escalates or refuses; on the `browser` tier,
//! [`FetchTiers::open_browser`] opens Collie's own page for the handler. The
//! tier each request takes is the `choice` module's; a forced tier not
//! built yet refuses the crawl's start.
//!
//! Preflight tier checks live in `check`, browser and `light_browser` page
//! lifecycle in `browser`, document inspection and judgement in `inspect`,
//! [`HandlerPages`]/[`RunOfCall`] seams in `seam`, HTTP transport construction
//! in `http_tier`, provenance and hop helpers in `provenance`, document
//! decoding/analysis in `decoding`, served-page/attempt tables in `served`,
//! served-call dispatch in `calls`, browser interception in `reading`, and
//! sitemap/syndication fetches in `source`.

use std::sync::Arc;

use bytes::Bytes;
use encoding_rs::Encoding;
use goodfetch_counted_work::CountedWork;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::settings::Resolved;
use goodfetch_engine::{CallContext, CallError, ParsedUrl};
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{BrowserPages, CosmeticSelectors, PooledSession};
use goodfetch_protocol::foxhound::crawl::CrawlRequest;
use goodfetch_protocol::foxhound::fetch::FETCH_LIGHT_BROWSER;
use goodfetch_protocol::foxhound::provenance::ResponseOrigin;
use goodfetch_protocol::page::{FormatsRequest, PageFormats, PageId, PageResponse};
use goodfetch_protocol::run::RunId;
use url::Url;

use crate::cached;
use crate::chain::{Followed, ReadingRuntime, Stop, Unfollowed, follow_reading};
use crate::choice::{RunTier, TierChoice};
use crate::content_types::Accepts;
use crate::discovered_api::Plan;
use crate::driver::{Fetched, OwnDocument, Transport};
use crate::gate::{ChainGate, HandOver};
use crate::redundant::{OfRun, Requester};
use crate::transports::LocalSource;

mod browser;
pub(crate) mod calls;
mod check;
mod decoding;
mod http_tier;
mod inspect;
mod plugin_doc;
mod provenance;
mod reading;
mod seam;
mod selected_doc;
mod served;
mod source;
#[cfg(test)]
mod tests;

pub use browser::{BrowserOpenOptions, LightOpen};
pub(crate) use check::run_pool_sources;
pub use decoding::{FieldsFound, Judged, Lesson, PAGE_CHECK_CALL, PageFacts, Signed};
pub use http_tier::{BuiltError, HttpTier};
pub use provenance::{Chosen, Race, RaceEnd, record_race, record_tier, tier_provenance};
pub use served::{AttemptPages, HandOverScope, LinksUnread, ServedLinks, TableCounts};
pub use source::{SourceFetched, SourceHeaders, SourceKind, WebSubSubscribeError};

use decoding::{Decoding, Opened, OpenedReading, ReadAhead};
use provenance::{
    SecretHop, classifies_blocks, forced, mark, prepare_serve_hop, unaccepted_content_type,
};
use served::{Served, ServedPage, release_options};

/// Attempt context carried into [`FetchTiers::open_served`].
struct OpenServedContext<'a> {
    hand_over: &'a Arc<HandOver>,
    forced: Option<&'static Encoding>,
    ahead: ReadAhead,
    deferred_cache: cached::DeferredStores,
}

/// Saved document response passed to [`FetchTiers::serve_saved`] (ADR 0105,
/// `crawl.run_handler` and `crawl.run_hook`).
pub struct SavedResponse {
    pub url: Url,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub origin: Option<ResponseOrigin>,
}

/// Foxhound's fetch tiers: the pages they serve, which Collie's page
/// crate reads through it as its [`HandlerPages`] seam, and
/// the tier each Run's crawl requests take. Cheap to clone; every clone
/// shares the pages.
#[derive(Clone, Default)]
pub struct FetchTiers {
    served: Arc<Served>,
}

/// A crawl request together with its already-parsed URL, carried across the
/// crawl/fetch-tier boundary without re-parsing (#5017).
#[derive(Clone, Copy, Debug)]
pub struct ServeRequest<'a> {
    /// The crawl request being served.
    pub request: &'a CrawlRequest,
    /// Pre-parsed URL for [`Self::request`], avoiding redundant parses when present.
    pub parsed_url: Option<&'a ParsedUrl>,
}

/// Decodes and analyses a fetched document on the CPU analysis pool (or inline
/// when `Decoding::on_pool` says no analysis pool work is needed), shared by
/// [`FetchTiers::open_served`] and [`FetchTiers::replace_served_body`]
/// (STYLE.md; ADR 0138; issue 2189).
async fn decode_for_serve(
    run: &Arc<BrowserRun>,
    mut fetched: Fetched,
    hand_over: &HandOver,
    forced: Option<&'static Encoding>,
    ahead: &ReadAhead,
) -> (Opened, Fetched) {
    let passed = fetched.pass.take();
    let identity = &run.identity;
    let decoding = Decoding::of(identity, &fetched, (forced, &hand_over.untouched, passed));
    if decoding.on_pool(ahead) {
        let (reading, extractor) = (Arc::clone(run), hand_over.extractor);
        let readers = Arc::clone(&hand_over.untouched);
        let ahead = ahead.clone();
        identity
            .owner()
            .analysis(identity.metrics().counted_work(), move || {
                let opened = decoding.finish_for_serve(
                    &reading,
                    &mut fetched,
                    extractor,
                    &readers,
                    Some(&ahead),
                );
                (opened, fetched)
            })
            .await
    } else {
        let opened = decoding.finish_for_serve(
            run,
            &mut fetched,
            hand_over.extractor,
            &hand_over.untouched,
            None,
        );
        (opened, fetched)
    }
}

impl FetchTiers {
    /// No tier serving any page yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// No tier serving any page yet, every Run's HTTP tier sending its hops
    /// with `transport` in place of direct `hyper-util`: the fetch tiers' test
    /// seam, through which a crawl is fed from memory with no network (ADRs
    /// 0071 and 0134). Its address check and egress policy still judge each
    /// URL first, by the Run's settings; a Session holding its own local
    /// addresses (`HttpTier::of_session`) still sends on direct `hyper-util`.
    /// Through it no hop goes through the Run's proxy.
    pub fn serving(transport: Arc<dyn Transport>) -> Self {
        Self {
            served: Arc::new(Served::with_transport(transport)),
        }
    }

    /// The in-memory test/benchmark transport override configured via
    /// [`Self::serving`], when present.
    #[must_use]
    pub fn transport_override(&self) -> Option<Arc<dyn Transport>> {
        self.served.transport_override()
    }

    /// Registers one crawl attempt under `(RunId, crawl_request_id, lease_epoch)`
    /// and returns the [`AttemptPages`] guard that owns every page opened for it
    /// until dropped.
    pub fn attempt_pages(&self, hand_over: Arc<HandOver>) -> AttemptPages {
        self.served.register_attempt(hand_over)
    }

    /// Live entry counts across [`FetchTiers`]'s per-attempt and per-page
    /// tables.
    #[must_use]
    pub fn table_counts(&self) -> TableCounts {
        self.served.table_counts()
    }

    /// Sweeps any remaining table entries owned by `run_id` when its crawl Run
    /// finishes or stops abruptly.
    pub fn sweep_run(&self, run_id: &RunId) {
        self.served.sweep_run(run_id);
    }

    /// Starts reading what the formats of `run`'s served documents take
    /// beside their markup, once the engine's pages were handed over
    /// ([`BrowserPages::prepare_served_formats`]): a crawl whose pages read
    /// a format calls it as it starts (#2573).
    pub fn prepare_served_formats(&self, run: &Arc<BrowserRun>) {
        if let Some(pages) = self.served.browser() {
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
        match self.served.browser() {
            Some(pages) => pages.browser_available(run, context).await,
            None => false,
        }
    }

    /// The Run's own `fetch.tier`: strict HTTP when `fetch.strict_http` is
    /// enabled, else the tier `fetch.tier` forces, else `auto`.
    pub fn run_tier(settings: &Resolved) -> RunTier {
        if settings.is_strict_http() {
            RunTier::StrictHttp
        } else {
            forced(settings).map_or(RunTier::Auto, |(tier, _)| RunTier::Forced(tier))
        }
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
        self.served
            .build_http_tier(run, context, settings, local)
            .await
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
        let Some(pages) = self.served.browser() else {
            return http.clone();
        };
        http.in_browser(
            Arc::clone(pages),
            run,
            pooled,
            hand_over,
            context,
            release_options(run, true),
        )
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
        request: ServeRequest<'_>,
        requester: &Requester<'_>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
    ) -> Result<PageId, Unfollowed> {
        let work = run.identity.metrics().counted_work();
        let (hop, following) =
            prepare_serve_hop(tier, request.request, request.parsed_url, hand_over, work)?;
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
        let reading = Arc::new(OpenedReading::new(
            Arc::clone(run),
            hand_over.encoding,
            hand_over.extractor,
            Arc::clone(&hand_over.untouched),
            ahead.clone(),
        ));
        let on = ReadingRuntime {
            clock: &clock,
            owner: identity.owner(),
            reading: &reading,
        };
        let own = OwnDocument {
            accepts: &accepts,
            encoding: hand_over.encoding,
            readers: Some(&hand_over.untouched),
        };
        let tier_bound;
        let tier = if tier.has_backend() {
            tier_bound = tier.with_attempt(Arc::clone(&hand_over.lease), &hand_over.label_settings);
            &tier_bound
        } else {
            tier
        };
        let (serve_transport, deferred_cache) = tier.deferred_transport(&following);
        let mut secret_hop = SecretHop::bind(run, hand_over, tier, &serve_transport, &hop.url)?;
        let fetched = follow_reading(hop, &following, &gate, on, |mut hop| {
            let lead = std::mem::replace(&mut first, false);
            let clock = &clock;
            let serve_transport = Arc::clone(&serve_transport);
            let secret_hop = secret_hop.as_mut().map(|secret| secret.for_hop(&hop.url));
            async move {
                if let Some((secret, drop_authorization)) = secret_hop {
                    return secret
                        .fetch(drop_authorization, tier, &mut hop, clock, own)
                        .await;
                }
                if lead {
                    tier.fetch_lead_hop(
                        serve_transport.as_ref(),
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
                    tier.fetch_own_hop(serve_transport.as_ref(), &hop, clock, own)
                        .await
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
            OpenServedContext {
                hand_over,
                forced: hand_over.encoding,
                ahead,
                deferred_cache,
            },
        )
        .await
        .map_err(Unfollowed::from)
    }

    /// Serves a saved document response directly on a document tier without
    /// fetching from the network, robots.txt or Politeness (ADR 0105,
    /// `crawl.run_handler`). Opens a served page through [`Self::open_served`]
    /// so document parsing, encoding, block classification and served-call
    /// escalation behave identically to a live crawl.
    ///
    /// # Errors
    ///
    /// `browser_required` under a forced tier when the document's encoding
    /// requires a guess (ADR 0119).
    ///
    /// # Cancel safety
    ///
    /// As [`Self::open_served`]'s.
    pub async fn serve_saved(
        &self,
        tier: &HttpTier,
        run: &Arc<BrowserRun>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
        saved: SavedResponse,
    ) -> Result<PageId, Stop> {
        let SavedResponse {
            url,
            status,
            headers,
            body,
            origin,
        } = saved;
        let ahead = self.read_ahead(run, hand_over).await;
        let observed_at = match origin {
            Some(ResponseOrigin::ResponseRecording { recorded_at }) => Some(recorded_at),
            Some(ResponseOrigin::ResponseCache { fetched_at, .. }) => Some(fetched_at),
            None => goodfetch_engine::response_recording::http_date_from_headers(&headers),
        };
        let fetched = Fetched {
            url,
            status,
            headers: crate::headers::Headers::from_pairs(headers),
            body,
            unaccepted: None,
            certificate_exception: None,
            origin,
            observed_at,
            forwarded: false,
            text: None,
            pass: None,
        };
        self.open_served(
            tier,
            run,
            choice,
            Followed {
                fetched,
                read: None,
                redirects: Vec::new(),
                body_guard: None,
            },
            OpenServedContext {
                hand_over,
                forced: hand_over.encoding,
                ahead,
                deferred_cache: cached::DeferredStores::default(),
            },
        )
        .await
    }

    /// What the hand-off of each document a crawl request of `run` ends on
    /// reads beside its untouched readers (issue 2189): a code-free crawl's
    /// formats, which the hand-over's readers name, read with its
    /// extractor, and its Block cause, under `fetch.block_classification`.
    /// Nothing before the engine's pages were handed over.
    async fn read_ahead(&self, run: &Arc<BrowserRun>, hand_over: &HandOver) -> ReadAhead {
        let Some(pages) = self.served.browser() else {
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
        ReadAhead::new(
            formats,
            classifies_blocks(&run.identity).then(|| Arc::clone(pages)),
        )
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
        context: OpenServedContext<'_>,
    ) -> Result<PageId, Stop> {
        let OpenServedContext {
            hand_over,
            forced,
            ahead,
            deferred_cache,
        } = context;
        let (opened, fetched) = if let Some(opened) = opened {
            (opened, fetched)
        } else {
            decode_for_serve(run, fetched, hand_over, forced, &ahead).await
        };
        // A document only a guess could read is never served: under a
        // forced tier it fails, and under `auto` its page escalates before
        // its handler runs (ADR 0119). A page holding no document is never
        // decoded.
        let escalated = opened.check_escalation(choice)?;
        let certificate_exception = fetched.certificate_exception.as_ref().map(mark);
        Ok(self.served.open_served_page(
            (tier, choice, hand_over),
            opened,
            (&fetched.url, fetched.status, fetched.headers, fetched.body),
            (
                escalated,
                certificate_exception,
                fetched.origin,
                fetched.observed_at,
                fetched.forwarded,
            ),
            (redirects, deferred_cache, body_guard),
        ))
    }

    /// Whether these fetch tiers serve from an in-memory [`Transport`]
    /// fixture (benchmarks and in-memory tests) rather than the live network
    /// and out-of-process Lightpanda.
    #[must_use]
    pub fn serves_in_memory(&self) -> bool {
        self.served.has_transport_override()
    }

    /// Registers an in-memory scripted [`BrowserPages`] adapter for tests and
    /// benchmarks using [`Self::serving`]: takes precedence over
    /// `goodfetch-page`'s real browser adapter when the engine is composed,
    /// and marks `light_browser` as backed by this in-memory browser rather
    /// than the transport-only document fallback.
    pub fn open_scripted_browser(&self, pages: Arc<dyn BrowserPages>) {
        self.served.set_scripted_browser(pages);
    }

    /// Whether `light_browser` opens through the browser-backed
    /// [`Self::open_light`] path (live Lightpanda or a scripted in-memory
    /// [`BrowserPages`] adapter registered via [`Self::open_scripted_browser`])
    /// rather than the transport-only in-memory document fixture path.
    #[must_use]
    pub fn light_uses_browser(&self) -> bool {
        !self.serves_in_memory() || self.served.has_scripted_browser()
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
        request: ServeRequest<'_>,
        requester: &Requester<'_>,
        choice: &TierChoice,
        hand_over: &Arc<HandOver>,
    ) -> Result<PageId, Unfollowed> {
        self.serve(tier, run, request, requester, choice, hand_over)
            .await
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
        self.served.facts(page_id)
    }

    /// Replaces the response body of `page_id` after an `after_response` Hook
    /// returned `{ body }` (ADR 0104): on a served HTTP / `browser_fetch` /
    /// `discovered_api` / in-memory `light_browser` page, re-decodes and
    /// replaces the document and response bytes in place and returns the
    /// updated [`PageFacts`]; on a live `browser` or `light_browser` page,
    /// stores the replaced response bytes for `response.body` and updates the
    /// main frame's document content unless the response is non-document.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future before completion leaves a served page unchanged
    /// and may leave a live browser page partially updated until its attempt
    /// closes the page.
    pub async fn replace_body(
        &self,
        run: &Arc<BrowserRun>,
        page_id: &PageId,
        request_id: Option<&str>,
        body: Vec<u8>,
        encoding: goodfetch_engine::run_files::BodyEncodingHint<'_>,
    ) -> Option<PageFacts> {
        let body = Bytes::from(body);
        if let Some(page) = self.served.served_page(page_id) {
            return self.replace_served_body(run, page_id, &page, body).await;
        }
        if self
            .served
            .replace_browser_not_document_body(page_id, body.clone())
        {
            return None;
        }
        if self.served.is_light_page(page_id) {
            if let Some(request_id) = request_id {
                match run.files.store_body(body.clone(), encoding).await {
                    Ok(stored) => {
                        self.served
                            .keep_light_body(page_id, request_id.to_owned(), stored);
                    }
                    Err(error) => {
                        tracing::warn!(
                            page_id = %page_id.0,
                            %error,
                            "after_response hook body replacement failed to store light_browser body"
                        );
                    }
                }
            }
        } else if let Some(request_id) = request_id {
            self.served.replace_browser_body(
                page_id,
                request_id.to_owned(),
                body.clone(),
                encoding,
                Arc::clone(run),
            );
        }
        if let Some(browser) = self.served.browser() {
            let html = String::from_utf8_lossy(&body).into_owned();
            if let Err(error) = browser
                .read(
                    page_id,
                    "(html) => { document.open(); document.write(html); document.close(); return true; }",
                    serde_json::Value::String(html),
                    CosmeticSelectors::Omit,
                    "crawl_hook.handle",
                )
                .await
            {
                tracing::warn!(
                    page_id = %page_id.0,
                    code = error.code(),
                    message = error.message(),
                    "after_response hook body replacement failed to update browser document"
                );
            }
        }
        None
    }

    async fn replace_served_body(
        &self,
        run: &Arc<BrowserRun>,
        page_id: &PageId,
        page: &ServedPage,
        body: Bytes,
    ) -> Option<PageFacts> {
        let hand_over = page.hand_over();
        let (url, status, headers) = if let Some(response) = page.own_response() {
            let url = if response.url == page.document().url.as_str() {
                page.document().url.to_url()
            } else {
                Url::parse(&response.url).unwrap_or_else(|_| page.document().url.to_url())
            };
            let mut hdrs = crate::headers::Headers::new();
            for (name, value) in &response.headers {
                hdrs.push(name.clone(), value.clone());
            }
            (url, response.status, hdrs)
        } else {
            (
                page.document().url.to_url(),
                page.status(),
                crate::headers::Headers::new(),
            )
        };
        let fetched = Fetched {
            url,
            status,
            headers,
            body: body.clone(),
            unaccepted: None,
            certificate_exception: None,
            origin: None,
            observed_at: None,
            forwarded: false,
            text: None,
            pass: None,
        };
        let ahead = self.read_ahead(run, hand_over).await;
        let (opened, _) =
            decode_for_serve(run, fetched, hand_over, hand_over.encoding, &ahead).await;
        self.served.replace_body(page_id, opened, body);
        self.served.facts(page_id)
    }

    /// Commits any deferred Response cache entries of the served page
    /// `page_id` once Block classification and Page check passed; discards
    /// them if either check marked the page kept out (ADRs 0006 and 0046,
    /// issue 795).
    pub async fn commit_cached(&self, page_id: &PageId) {
        let Some(page) = self.served_page(page_id) else {
            return;
        };
        page.pending_cache().commit().await;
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
        if let Some(doc) = self.served.selected_doc(page_id) {
            return Some(doc.formats(request).await);
        }
        let pages = Arc::clone(self.served.browser()?);
        Some(pages.formats(page_id, request).await)
    }

    /// Returns the crawl request's own raw response bytes, forced encoding
    /// (if any), and [`CountedWork`] for `page_id` while the page is open,
    /// used by crawl feed Dataset staging (`#4857`).
    #[must_use]
    pub fn own_response_bytes(
        &self,
        page_id: &PageId,
    ) -> Option<(Bytes, Option<&'static Encoding>, CountedWork)> {
        self.served.own_response_bytes(page_id)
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
        self.served.replay_on(page_id, plan);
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
}
