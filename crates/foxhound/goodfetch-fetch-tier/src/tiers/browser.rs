//! Browser and `light_browser` page lifecycle on [`super::FetchTiers`]:
//! session/page opening, retirement, release/close, provenance queries, and
//! rendered-document signatures (ADRs 0020, 0040, 0042, 0047, 0052, 0053,
//! 0104, 0110, 0118, 0119, 0139, 0143).

use std::sync::Arc;

use bytes::Bytes;
use goodfetch_engine::home::Home;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_page::BrowserRun;
use goodfetch_page::page_value::{
    BeforeNavigate, BrowserSampleFacts, CosmeticSelectors, OwnFetch, PooledSession,
};
use goodfetch_protocol::browser_cache::PinnedBy;
use goodfetch_protocol::foxhound::crawl::CrawlRequest;
use goodfetch_protocol::foxhound::frontier::HttpBody;
use goodfetch_protocol::foxhound::provenance::{CertificateExceptionMark, EncodingProvenance};
use goodfetch_protocol::jsonrpc::ProtocolFailure;
use goodfetch_protocol::page::{Navigated, PageId, PageResponse, ResponseRedirect, SessionId};
use goodfetch_protocol::run::RunId;
use url::Url;

use super::FetchTiers;
use super::http_tier::HttpTier;
use super::provenance::{chosen_extractor, mark};
use super::served::{
    self, BorrowedAttemptKey, OwnOpening, light_session_id, page_reuse_enabled, release_options,
};
use crate::choice::{TierChoice, Unserved, unsendable, unserved};
use crate::gate::HandOver;

/// Options controlling how [`FetchTiers::open_browser`] opens a browser page.
#[derive(Default)]
pub struct BrowserOpenOptions<'a> {
    /// Bypass the Session's HTTP cache (used by tier races so browser
    /// navigation does not wait in Chrome's cache lock behind browser-fetch;
    /// ADR 0040, issue 1630).
    pub bypass_cache: bool,
    /// Disable Filter-list blocking for the opened page's lifetime (ADR 0047;
    /// issue 1637). The never-block list and `browser.block_resources` stay.
    pub filter_lists_off: bool,
    /// Optional callback invoked with the newly opened page ID after
    /// settings-named `before_navigation` Hooks and before navigation
    /// (ADR 0104).
    pub before_navigate: Option<BeforeNavigate<'a>>,
}

/// Inputs for opening a `light_browser` page via [`FetchTiers::open_light`].
pub struct LightOpen<'a> {
    pub tier: &'a HttpTier,
    pub run: &'a Arc<BrowserRun>,
    pub pooled: &'a PooledSession,
    pub request: &'a CrawlRequest,
    pub choice: &'a TierChoice,
    pub hand_over: &'a Arc<HandOver>,
    pub home: &'a Home,
    pub pinned_by: &'a PinnedBy,
    pub before_navigate: Option<BeforeNavigate<'a>>,
}

impl FetchTiers {
    /// Opens a `light_browser` CDP page for `open.request` through
    /// `goodfetch-cdp` and `goodfetch-page`'s driver and interception
    /// (`lightpanda serve`, one process per Session in production; directly
    /// over the in-memory scripted [`BrowserPages`] adapter registered via
    /// [`Self::open_scripted_browser`] when [`Self::serves_in_memory`] and
    /// [`Self::light_uses_browser`] are both true; issue 1653, #5167). When
    /// `open.before_navigate` is `Some`, registers the opened [`PageId`] in
    /// `light_pages` before invoking `before_navigate` after settings-named
    /// `before_navigation` Hooks and before navigation (ADR 0104), cleaning up
    /// the early entry on error or cancellation.
    ///
    /// # Errors
    ///
    /// The Browser cache's Error codes, `navigation_failed`,
    /// `certificate_invalid`, `certificate_changed`, a client-certificate
    /// error when the bridge refuses upstream TLS (issue 1657),
    /// `goodfetch-page`'s navigation errors, or the error returned by
    /// `before_navigate`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future releases the page slot and opens no guarded light
    /// page.
    pub async fn open_light(
        &self,
        open: LightOpen<'_>,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        let LightOpen {
            tier,
            run,
            pooled,
            request,
            choice,
            hand_over,
            home,
            pinned_by,
            before_navigate,
        } = open;
        let unsent = crate::light_browser::unsent(request).or_else(|| {
            hand_over
                .has_secret_headers()
                .then_some(crate::light_browser::HEADERS_CALL)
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
        let (light_pooled, live) = self
            .prepare_light_session(tier, run, pooled, (home, pinned_by))
            .await?;
        let early_guard = served::EarlyLightPageGuard::new(&self.served, hand_over);
        let wrapped_cb = before_navigate.map(|cb| {
            let guard = &early_guard;
            move |page_id: PageId| {
                self.served.register_light_page(
                    &page_id,
                    choice,
                    tier.without_backend(),
                    hand_over,
                    None,
                );
                guard.track(page_id.clone());
                let fut: goodfetch_page::page_value::Opening<'_, Result<(), CallError>> =
                    cb(page_id);
                fut
            }
        });
        let wrapped_ref: Option<BeforeNavigate<'_>> =
            wrapped_cb.as_ref().map(|cb| cb as BeforeNavigate<'_>);
        let opened = self
            .open_browser(
                hand_over,
                &light_pooled,
                request,
                BrowserOpenOptions {
                    bypass_cache: false,
                    filter_lists_off: false,
                    before_navigate: wrapped_ref,
                },
                context,
            )
            .await;
        match opened {
            Ok((page_id, navigated)) => {
                if let Some(early_id) = early_guard.disarm()
                    && early_id != page_id
                {
                    self.served.unregister_light_page_on_drop(
                        BorrowedAttemptKey::from_hand_over(hand_over),
                        &early_id,
                    );
                }
                self.served.finish_light_page(
                    &page_id,
                    choice,
                    tier.without_backend(),
                    hand_over,
                    live,
                );
                Ok((page_id, navigated))
            }
            Err(error) => {
                drop(early_guard);
                if let Some(live) = live
                    && let Some(tls_failure) = live.session.tls_failure()
                {
                    return Err(tls_failure.error(&request.url));
                }
                Err(error)
            }
        }
    }

    async fn prepare_light_session(
        &self,
        tier: &HttpTier,
        run: &BrowserRun,
        pooled: &PooledSession,
        (home, pinned_by): (&Home, &PinnedBy),
    ) -> Result<(PooledSession, Option<served::LiveLightSession>), CallError> {
        let (local_cdp, live) = if self.serves_in_memory() && self.served.has_scripted_browser() {
            (None, None)
        } else {
            let session = self
                .served
                .open_light_session(
                    &run.identity,
                    &pooled.id,
                    home,
                    pinned_by,
                    tier.bridge_upstream(),
                )
                .await?;
            let permit = session.acquire_page().await;
            // Clear any TLS failure left over from a prior failed navigation on
            // this Session before starting a new navigation.
            let _ = session.tls_failure();
            let ws_url = session.ws_url().to_owned();
            (
                Some(ws_url),
                Some(served::LiveLightSession {
                    session,
                    _permit: permit,
                }),
            )
        };
        let light_pooled = PooledSession {
            id: light_session_id(&pooled.id),
            source: Some(None),
            source_origin: None,
            address_ordinal: pooled.address_ordinal,
            proxy_kind: pooled.proxy_kind,
            place: pooled.place.clone(),
            local_cdp,
        };
        Ok((light_pooled, live))
    }

    /// The first call that escalated the live `light_browser` page `page_id`
    /// under `auto`, if any.
    pub fn light_escalated(&self, page_id: &PageId) -> Option<&'static str> {
        self.served.light_escalated(page_id)
    }

    /// The invalid-certificate exception the light-browser bridge recorded
    /// for `url`'s host on `page_id`, if any (issue 1657).
    pub fn light_exception(&self, page_id: &PageId, url: &str) -> Option<CertificateExceptionMark> {
        self.served.light_exception(page_id, url)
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
        self.close_browser(page_id).await;
    }

    /// Synchronously detaches the live `light_browser` page `page_id` when its
    /// owning attempt is cancelled or dropped before [`Self::close_light`]
    /// runs, ensuring `light_pages` never leaks and Lightpanda's single
    /// open-page slot is always released (issue 1653).
    pub fn release_light(&self, page_id: &PageId) {
        self.served.release_light(page_id);
    }

    /// Whether the browser context of `pooled` in `run_id` has already
    /// opened (spec #600; ADR 0102).
    pub async fn browser_session_open(&self, run_id: &RunId, pooled: &PooledSession) -> bool {
        match self.served.browser() {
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
        match self.served.browser() {
            Some(pages) => {
                pages
                    .open_session(run_id, pooled, Some(&attempt), context)
                    .await
            }
            None => Ok(()),
        }
    }

    /// Opens Collie's page on the browser tier for a handler of the live Run
    /// in `pooled`'s browser context, navigating it to `request`'s URL through
    /// its navigation gate with the requested [`BrowserOpenOptions`].
    ///
    /// # Errors
    ///
    /// Those of `run.new_page` and `page.goto`, or the error returned by
    /// `options.before_navigate`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future once the page opened closes it, its navigation
    /// with it.
    pub async fn open_browser(
        &self,
        hand_over: &Arc<HandOver>,
        pooled: &PooledSession,
        request: &CrawlRequest,
        options: BrowserOpenOptions<'_>,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        let Some(pages) = self.served.browser() else {
            return Err(CallError::protocol(
                ProtocolFailure::InternalError,
                "the engine's composition handed the fetch tiers no browser pages",
            ));
        };
        let hand_over = if hand_over.kept_responses().is_none() && hand_over.kept_config.is_some() {
            Arc::new(hand_over.with_fresh_kept_responses())
        } else {
            Arc::clone(hand_over)
        };
        hand_over.start_browser_chain(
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
            bypass_cache: options.bypass_cache,
            filter_lists_off: options.filter_lists_off,
            page_reuse: page_reuse_enabled(&hand_over.run().identity),
            attempt: Some(&attempt),
        };
        let mut opened = if options.before_navigate.is_some() {
            pages
                .open_with_before_navigation(run_id, pooled, own, options.before_navigate, context)
                .await?
        } else {
            pages.open(run_id, pooled, own, context).await?
        };
        let chain = hand_over.browser_redirects();
        if let Some(response) = &mut opened.1.response {
            if !chain.is_empty() {
                response.redirect_chain = chain
                    .iter()
                    .map(|hop| ResponseRedirect {
                        url: hop.from.to_string(),
                        status: hop.status,
                        refresh: hop.refresh,
                    })
                    .collect();
            } else if !response.redirect_chain.is_empty() {
                hand_over.record_observed_browser_chain(&response.redirect_chain, &response.url);
            }
        }
        if let Some(kept) = hand_over.kept_responses() {
            kept.bind_page(&opened.0);
            if let Some(response) = &opened.1.response {
                kept.exclude_own_document(&response.request_id);
            }
        }
        self.served
            .record_own_browser_page(lookup, &opened.0, &hand_over);
        Ok(opened)
    }

    /// Filter-list blocking counts and extraction removal fields recorded on
    /// the browser page `page_id` so far (ADRs 0047 and 0052; issue 1637).
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops reading and changes no page state.
    pub async fn browser_sample_facts(&self, page_id: &PageId) -> BrowserSampleFacts {
        let Some(pages) = self.served.browser() else {
            return BrowserSampleFacts::default();
        };
        pages.sample_facts(page_id).await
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
        let pages = self.served.browser()?;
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
        let Some(pages) = self.served.browser() else {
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
        let result = match self.served.browser() {
            Some(pages) => {
                let first = pages.retire(run_id, pooled, context).await;
                let _ = pages.retire(run_id, &light_id, context).await;
                first
            }
            None => Ok(()),
        };
        self.served.retire_light(run_id, pooled);
        result
    }

    /// The type of the browser page `page_id`'s crawl request's own
    /// document, when its Label's `crawl.content_types` does not take it:
    /// its navigation stopped at the interception, before anything read
    /// its body, and its request ends `skipped` (ADR 0119).
    pub fn browser_refused(&self, page_id: &PageId) -> Option<String> {
        self.served.browser_refused(page_id)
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
        self.served.browser_encoding(page_id, encoding)
    }

    /// The URL of the last main-frame document the browser page `page_id`
    /// reached, which a script's redirect moves past its navigation's
    /// answer (ADR 0118); `None` before it reached one.
    pub fn browser_ended_at(&self, page_id: &PageId) -> Option<String> {
        self.served.browser_ended_at(page_id)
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
        let Some(pages) = self.served.browser() else {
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

    /// Closes the browser page `page_id` [`FetchTiers::open_browser`] opened.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the page open, until its Run ends.
    pub async fn close_browser(&self, page_id: &PageId) {
        let held_light = self.served.take_browser_or_light(page_id);
        if let Some(pages) = self.served.browser() {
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
        let held_light = self.served.take_browser_or_light(page_id);
        if let Some(pages) = self.served.browser() {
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
        self.served.browser_kept_responses(page_id)
    }
}
