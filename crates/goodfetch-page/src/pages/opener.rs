//! [`BrowserPages`] implementation ([`Opener`]) driving crawl-opened browser
//! pages, own-document navigations, and browser-fetch hops (ADR 0104, ADR 0119).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::response_limits::Limits;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_engine::{CallContext, CallError};
use goodfetch_extractor::BuiltIn;
use goodfetch_protocol::page::{
    DEFAULT_TEST_ID_ATTRIBUTE, FormatsParams, FormatsRequest, Locator, Navigated, PageFormats,
    PageId, PageResponse, SessionId, WaitUntil,
};
use goodfetch_protocol::run::RunId;
use serde::Serialize;
use serde_json::{Map, Value};

use super::{Charge, Navigating, Pages, discovery, served_formats};
use crate::blocks::Block;
use crate::browser_fetch;
use crate::browser_run::BrowserRun;
use crate::cdp::CdpPage;
use crate::document_request::{DocumentRequest, Unread};
use crate::page_navigation::Destination;
use crate::page_value::{
    BeforeNavigate, BrowserPages, BrowserSampleFacts, CosmeticSelectors, DiscoveredByClicking,
    EngineFetch, EngineFetched, FetchedBody, FinishedBody, Opening, OwnFetch, PageOpening,
    PageValue, PooledSession, ServedFormatsAhead,
};
use crate::placeholders::HeaderPlaceholders;
use crate::proxy;
use crate::sessions::{OpenPage, PageEvent, Sessions, interception_run};

/// The browser pages the Product opens for its handlers itself: each in the
/// Session of its Session pool that serves the handler, navigated as
/// `page.goto` navigates.
pub(super) struct Opener {
    pub(super) pages: Pages,
}

/// A page [`Opener`] opened whose navigation has not answered yet: dropped
/// so, as when its opening is cancelled, it closes on a task of its Session's
/// owner (ADR 0143, ADR 0146), its navigation with it.
struct ClosingOnDrop {
    sessions: Sessions,
    page_id: Option<PageId>,
}

impl ClosingOnDrop {
    /// Keeps the page open: its navigation answered.
    fn disarm(mut self) {
        self.page_id = None;
    }
}

impl Drop for ClosingOnDrop {
    fn drop(&mut self) {
        let Some(page_id) = self.page_id.take() else {
            return;
        };
        self.sessions.close_page_detached(&page_id);
    }
}

/// Completes a browser-fetch hop's [`EnginePage`] after its body finishes:
/// records retained bytes and releases healthy whole-body hops back to the
/// Session, or closes cut hops immediately.
async fn finish_hop_body(
    sessions: &crate::sessions::Sessions,
    session: &SessionId,
    mut engine_page: crate::sessions::EnginePage,
    reuse: crate::page_value::ReleaseOptions,
    body: browser_fetch::Body,
) -> FinishedBody {
    match body {
        browser_fetch::Body::Whole(bytes) => {
            engine_page.record_retained_body(bytes.len());
            sessions.release_hop_page(session, engine_page, reuse);
            FinishedBody::Whole(bytes)
        }
        browser_fetch::Body::Cut { received, expected } => {
            engine_page.close().await;
            FinishedBody::Cut { received, expected }
        }
    }
}

/// Owns the [`crate::sessions::EnginePage`] and paused [`browser_fetch::PendingBody`]
/// handed out by `BrowserPages::fetch` until the caller reads or aborts it
/// (issue 1632).
struct EnginePendingBody {
    sessions: crate::sessions::Sessions,
    session: SessionId,
    reuse: crate::page_value::ReleaseOptions,
    unread: Option<UnreadPage>,
}

/// The paused response and its page are always claimed together.
struct UnreadPage {
    engine_page: crate::sessions::EnginePage,
    pending: browser_fetch::PendingBody,
}

impl crate::page_value::PendingBodyDriver for EnginePendingBody {
    fn read(mut self: Box<Self>) -> Opening<'static, Result<FinishedBody, CallError>> {
        Box::pin(async move {
            let Some(UnreadPage {
                mut engine_page,
                pending,
            }) = self.unread.take()
            else {
                return Err(crate::errors::network_error(
                    "",
                    "the browser closed the request's page",
                ));
            };
            let result = crate::cdp::driver::counted_as_hop(async {
                let (driver, document_continued) = engine_page.fetch_parts();
                pending.read(driver, document_continued).await
            })
            .await;
            match result {
                Ok(body) => Ok(finish_hop_body(
                    &self.sessions,
                    &self.session,
                    engine_page,
                    self.reuse,
                    body,
                )
                .await),
                Err(error) => {
                    engine_page.close().await;
                    Err(error)
                }
            }
        })
    }

    fn abort(mut self: Box<Self>) -> Opening<'static, ()> {
        Box::pin(async move {
            if let Some(UnreadPage {
                engine_page,
                pending,
            }) = self.unread.take()
            {
                pending.abort(engine_page.driver()).await;
                engine_page.close().await;
            }
        })
    }
}

impl Drop for EnginePendingBody {
    fn drop(&mut self) {
        if let Some(UnreadPage {
            engine_page,
            pending,
        }) = self.unread.take()
        {
            engine_page.close_failing(pending.paused_id().clone());
        }
    }
}

/// The Block cause of `error` when it is one that would retire a non-exempt
/// Session pool Session (`challenge`, `captcha`, `rate_limit`, or `ip_block`;
/// ADRs 0021, 0035, 0045, 0048, and 0056). `payment_required` and
/// `consent_required` never retire a Session.
fn retiring_block_cause(error: &CallError) -> Option<goodfetch_protocol::block::BlockCause> {
    if error.code() != goodfetch_protocol::page::BLOCKED.name {
        return None;
    }
    let cause: goodfetch_protocol::block::BlockCause =
        serde_json::from_value(error.details()?.get("cause")?.clone()).ok()?;
    cause.retires_session().then_some(cause)
}

impl Opener {
    /// Raises a Human pause on the live page `page_id` when a crawl's exempt
    /// pool Session (a Profile directory used in place or a Borrowed browser,
    /// ADR 0056) hits a Block cause that would otherwise retire a pool Session.
    async fn pause_exempt_block(
        &self,
        page_id: PageId,
        page: &OpenPage,
        url: &str,
        cause: goodfetch_protocol::block::BlockCause,
        context: &CallContext,
    ) -> Result<(PageId, Navigated), CallError> {
        let pause_params = goodfetch_protocol::page::pause::PagePauseParams {
            page_id: page_id.clone(),
            reason: Some(format!(
                "Blocked (`{}`) on `{url}` in a user's own browser; resolve the block and answer Done to continue.",
                cause.as_str(),
            )),
            until: None,
            timeout: None,
        };
        Box::pin(self.pages.pause_with_origin(
            pause_params,
            context.form(),
            goodfetch_protocol::run::PauseOrigin::Engine {
                step: goodfetch_protocol::run::EngineStep::ChallengeLadder,
            },
        ))
        .await?;
        let response = page
            .owner
            .current_document()
            .map(|(_, response, _)| response);
        Ok((page_id, Navigated { response }))
    }

    fn open_inner<'a, 'b: 'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        before_navigate: Option<BeforeNavigate<'b>>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        Box::pin(async move {
            // Boxed: opening holds a live Run's lookup and a browser
            // context's opening (clippy's `large_futures`, reached on
            // Windows too).
            let opening = PageOpening::own(own.attempt);
            let opened = Box::pin(self.pages.sessions.new_pool_page(
                run_id,
                pooled,
                own.page_reuse,
                opening,
                context,
            ))
            .await?;
            let page_id = opened.page_id;
            let page = self.pages.sessions.page(&page_id).await?;
            // Dropped before its navigation answered (or on setup error), the
            // page closes and releases its governor permit.
            let closing = ClosingOnDrop {
                sessions: self.pages.sessions.clone(),
                page_id: Some(page_id.clone()),
            };
            // The document its navigation reaches is its crawl request's
            // own, which its document reader reads as such (ADR 0119).
            if let Some(reader) = page.driver.reader() {
                reader.expect_own();
            }
            let own_secret_headers =
                self.pages
                    .product
                    .own_secret_headers(run_id, &page.session, opening);
            let own_placeholders = if own_secret_headers.is_empty() {
                None
            } else {
                let effective = self.pages.session_settings(&page)?;
                HeaderPlaceholders::bind(
                    (&page.run.identity, &page.run.keys),
                    effective.as_ref(),
                    &own_secret_headers,
                )?
            };
            // Its document is fetched with the crawl request's method and
            // body for as long as the navigation goes on, its request charged
            // at its admission already.
            if own.filter_lists_off {
                page.owner.disable_filter_lists();
            }
            let sent = page.owner.send_own_document(own, own_placeholders);
            if own.bypass_cache {
                CdpPage::of(&page.driver).set_cache_disabled(true).await?;
            }
            let navigated = self
                .pages
                .navigate_with_before(
                    &page_id,
                    Destination::Url(own.url),
                    Navigating::OwnDocument,
                    WaitUntil::Load,
                    None,
                    Charge::Nothing,
                    before_navigate,
                    context,
                )
                .await;
            if own.bypass_cache {
                let _ = CdpPage::of(&page.driver).set_cache_disabled(false).await;
            }
            drop(sent);
            match navigated {
                Ok(navigated) => {
                    closing.disarm();
                    Ok((page_id, navigated))
                }
                Err(error) => {
                    if self
                        .pages
                        .sessions
                        .is_exempt_from_pool_rotation(&page.session)
                        && let Some(cause) = retiring_block_cause(&error)
                    {
                        let outcome = self
                            .pause_exempt_block(page_id.clone(), &page, own.url, cause, context)
                            .await;
                        closing.disarm();
                        if outcome.is_err() {
                            self.close(&page_id).await;
                        }
                        return outcome;
                    }
                    closing.disarm();
                    self.close(&page_id).await;
                    Err(error)
                }
            }
        })
    }
}

impl BrowserPages for Opener {
    fn open<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        self.open_inner(run_id, pooled, own, None, context)
    }

    fn open_with_before_navigation<'a, 'b: 'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        own: OwnFetch<'a>,
        before_navigate: Option<BeforeNavigate<'b>>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(PageId, Navigated), CallError>> {
        self.open_inner(run_id, pooled, own, before_navigate, context)
    }

    fn is_session_open<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
    ) -> Opening<'a, bool> {
        Box::pin(std::future::ready(
            self.pages.sessions.is_pool_session_open(run_id, pooled),
        ))
    }

    fn open_session<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        attempt: Option<&'a goodfetch_protocol::page::PageAttempt>,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        Box::pin(async move {
            Box::pin(self.pages.sessions.pool_session(
                run_id,
                pooled,
                PageOpening::own(attempt),
                context,
            ))
            .await
            .map(|_| ())
        })
    }

    fn close<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, ()> {
        Box::pin(async move {
            if let Some(owner) = self.pages.sessions.page_owner(page_id) {
                owner.flush_observer().await;
            }
            self.pages.sessions.close_page_detached(page_id);
        })
    }

    fn release<'a>(
        &'a self,
        page_id: &'a PageId,
        options: crate::page_value::ReleaseOptions,
    ) -> Opening<'a, ()> {
        Box::pin(async move {
            if let Some(owner) = self.pages.sessions.page_owner(page_id) {
                owner.flush_observer().await;
            }
            self.pages
                .sessions
                .release_pool_page(page_id, options)
                .await;
        })
    }

    fn document_request<'a>(
        &'a self,
        run: &'a RunIdentity,
    ) -> Opening<'a, Result<Option<DocumentRequest>, Unread>> {
        Box::pin(self.pages.sessions.document_request(run))
    }

    fn start_turn_watch<'a>(
        &'a self,
        page_id: &'a PageId,
        initial_url: &'a str,
    ) -> Opening<'a, Result<crate::turns::TurnWatch, CallError>> {
        let initial_url = initial_url.to_owned();
        Box::pin(async move {
            let page = self.pages.sessions.page(page_id).await?;
            let active = page.driver.access_info().other_code_may_read;
            let (current_page_id, streams) = if active {
                let (id, navigations, lost) = page.owner.turn_watch_streams();
                (id, Some((navigations, lost)))
            } else {
                (page_id.clone(), None)
            };
            Ok(crate::turns::TurnWatch::start(
                initial_url,
                current_page_id,
                active,
                streams,
            ))
        })
    }

    fn retire<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a SessionId,
        context: &'a CallContext,
    ) -> Opening<'a, Result<(), CallError>> {
        Box::pin(async move { self.pages.sessions.retire(run_id, pooled, context).await })
    }

    fn certificate_exception<'a>(
        &'a self,
        page_id: &'a PageId,
        host: &'a str,
    ) -> Opening<'a, Option<goodfetch_engine::tls::ExceptionUsed>> {
        Box::pin(async move {
            let page = self.pages.sessions.page(page_id).await.ok()?;
            page.driver.relay()?.exception(host)
        })
    }

    fn forwarded<'a>(&'a self, page_id: &'a PageId, url: &'a str) -> Opening<'a, bool> {
        Box::pin(async move {
            let Ok(page) = self.pages.sessions.page(page_id).await else {
                return false;
            };
            page.driver
                .proxy()
                .is_some_and(|proxy| proxy.forwarded(url))
        })
    }

    fn sample_facts<'a>(&'a self, page_id: &'a PageId) -> Opening<'a, BrowserSampleFacts> {
        Box::pin(async move {
            let Ok(page) = self.pages.sessions.page(page_id).await else {
                return BrowserSampleFacts::default();
            };
            page.owner.sample_facts()
        })
    }

    fn browser_available<'a>(
        &'a self,
        run: &'a BrowserRun,
        context: &'a CallContext,
    ) -> Opening<'a, bool> {
        Box::pin(self.pages.sessions.browser_available(run, context))
    }

    fn fetch<'a>(
        &'a self,
        run_id: &'a RunId,
        pooled: &'a PooledSession,
        value: PageValue,
        request: &'a EngineFetch,
        context: &'a CallContext,
    ) -> Opening<'a, Result<EngineFetched, CallError>> {
        Box::pin(async move {
            let session = self
                .pages
                .sessions
                .pool_session(run_id, pooled, PageOpening::Program, context)
                .await?;
            let (run, own) = self.pages.sessions.own_settings(&session)?;
            let side = self.pages.sessions.interception_of(&session)?;
            let steps = self
                .pages
                .interception
                .engine_requests_of(&side, &interception_run(&run), &own)
                .await?;
            let headers: BTreeMap<String, String> = request.headers.iter().cloned().collect();
            let post_data = request
                .body
                .as_deref()
                .map(|b| data_encoding::BASE64.encode(b));
            let sent = browser_fetch::Request {
                url: &request.url,
                method: (request.method != "GET").then_some(request.method.as_str()),
                headers: (!headers.is_empty()).then_some(&headers),
                post_data: post_data.as_deref(),
                max_redirects: 0,
                option: "fetch.redirect.max",
                limits: Limits::of_run(run.identity.settings()),
                read: browser_fetch::BodyRead::Whole,
                placeholders: None,
                observer: None,
            };
            // A cancelled fetch closes the engine's page as it drops; a clean
            // hop returns it to the Session's kept hop pages under `page_reuse`
            // (ADR 0143; #3266).
            let mut engine_page = self
                .pages
                .sessions
                .hop_engine_page(&session, &value, request.reuse.reuse)
                .await?;
            let opened = crate::cdp::driver::counted_as_hop(async {
                let (driver, document_continued, isolated) = engine_page.hop_fetch_parts();
                browser_fetch::open(driver, document_continued, isolated, &steps, &sent).await
            })
            .await;
            let opened = match opened {
                Ok(opened) => opened,
                Err(error) => {
                    engine_page.close().await;
                    return Err(error);
                }
            };
            let (response, body, forwarded, observation) = match opened {
                browser_fetch::Opened::Ready { fetched, forwarded } => {
                    let body = finish_hop_body(
                        &self.pages.sessions,
                        &session,
                        engine_page,
                        request.reuse,
                        fetched.body,
                    )
                    .await
                    .into();
                    (fetched.response, body, forwarded, fetched.observation)
                }
                browser_fetch::Opened::Paused {
                    response,
                    forwarded,
                    pending,
                } => (
                    response,
                    FetchedBody::Pending(crate::page_value::PendingBody::new(Box::new(
                        EnginePendingBody {
                            sessions: self.pages.sessions.clone(),
                            session,
                            reuse: request.reuse,
                            unread: Some(UnreadPage {
                                engine_page,
                                pending: *pending,
                            }),
                        },
                    ))),
                    forwarded,
                    crate::page_value::FetchObservation::Live,
                ),
            };
            let headers = response
                .headers
                .iter()
                .flat_map(|(name, values)| {
                    values
                        .split('\n')
                        .map(move |value| (name.clone(), value.to_owned()))
                })
                .collect();
            Ok(EngineFetched {
                url: response.url,
                status: response.status,
                headers,
                body,
                forwarded,
                observation,
            })
        })
    }

    fn read<'a>(
        &'a self,
        page_id: &'a PageId,
        function: &'static str,
        argument: Value,
        cosmetic: CosmeticSelectors,
        operation: &'static str,
    ) -> Opening<'a, Result<Option<Value>, CallError>> {
        /// Borrows the read's object fields, the page's applied cosmetic
        /// selectors, and any non-default `locator.test_id_attribute` directly
        /// into CDP serialization with zero selector clones (C2-2).
        #[derive(Serialize)]
        struct WithCosmetic<'a> {
            #[serde(flatten)]
            argument: &'a Map<String, Value>,
            cosmetic: &'a [String],
            #[serde(skip_serializing_if = "Option::is_none")]
            test_id_attribute: Option<&'a str>,
        }

        Box::pin(async move {
            let page = self.pages.sessions.page(page_id).await?;
            match (cosmetic, argument) {
                (CosmeticSelectors::Include, Value::Object(mut fields)) => {
                    fields.remove("cosmetic");
                    let test_id_attribute = (!fields.contains_key("test_id_attribute")
                        && page.test_id_attribute.as_ref() != DEFAULT_TEST_ID_ATTRIBUTE)
                        .then_some(page.test_id_attribute.as_ref());
                    page.life
                        .call(PageEvent::Read, async {
                            let applied = page.owner.applied_cosmetic_selectors().await;
                            let argument = WithCosmetic {
                                argument: &fields,
                                cosmetic: &applied,
                                test_id_attribute,
                            };
                            page.owner
                                .reads()
                                .await?
                                .in_page(function, &argument, operation)
                                .await
                        })
                        .await
                }
                (_, argument) => {
                    page.life
                        .call(PageEvent::Read, async {
                            page.owner
                                .reads()
                                .await?
                                .in_page(function, argument, operation)
                                .await
                        })
                        .await
                }
            }
        })
    }

    fn observed_at<'a>(
        &'a self,
        page_id: &'a PageId,
    ) -> Opening<'a, Option<std::time::SystemTime>> {
        Box::pin(async move {
            self.pages
                .sessions
                .page(page_id)
                .await
                .ok()
                .and_then(|page| page.observed_at())
        })
    }

    fn formats<'a>(
        &'a self,
        page_id: &'a PageId,
        request: FormatsRequest,
    ) -> Opening<'a, Result<PageFormats, CallError>> {
        Box::pin(self.pages.formats(
            FormatsParams {
                page_id: page_id.clone(),
                formats: request,
                resolve: None,
                selection: None,
            },
            None,
        ))
    }

    fn served_formats<'a>(
        &'a self,
        run: &'a BrowserRun,
        request: FormatsRequest,
        label: Option<BuiltIn>,
    ) -> Opening<'a, Option<Arc<dyn ServedFormatsAhead>>> {
        Box::pin(async move {
            let reader = served_formats::ServedFormatsReader::prepare_ahead(
                &self.pages.interception,
                run,
                request,
                label,
            )
            .await;
            Some(Arc::new(reader) as Arc<dyn ServedFormatsAhead>)
        })
    }

    fn prepare_served_formats(&self, run: &BrowserRun) {
        let (pages, preparing) = (self.pages.clone(), interception_run(run));
        run.identity.spawn(async move {
            drop(pages.interception.served_cosmetic(&preparing).await);
        });
    }

    fn classify(&self, response: &PageResponse, markup: &str) -> Option<Block> {
        // A tier's transport ends a hop its proxy answered with the proxy's
        // own error before a document is served, so a served one is the
        // site's.
        self.pages
            .blocks
            .classify(response, proxy::Party::Site, markup)
    }

    fn discover_links_by_clicking<'a>(
        &'a self,
        locator: &'a Locator,
        context: &'a CallContext,
    ) -> Opening<'a, Result<DiscoveredByClicking, CallError>> {
        Box::pin(async move {
            let (page, _) = self
                .pages
                .open(
                    &locator.page_id,
                    |page| Ok(Some(page.driver.action_deadline().clone())),
                    Some(context),
                )
                .await?;
            Box::pin(discovery::run(
                &self.pages.sessions,
                &page,
                locator,
                context,
            ))
            .await
        })
    }
}
