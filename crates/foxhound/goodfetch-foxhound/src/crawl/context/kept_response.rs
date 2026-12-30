//! Kept-response calls on a handler's attempt (`crawl_request.kept_response`
//! and `crawl_request.kept_responses`, ADRs 0110 and 0121).

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie_client::{Error, Response};
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_REQUEST_KEPT_RESPONSE, CRAWL_REQUEST_KEPT_RESPONSES, CrawlRequestKeptResponseParams,
    CrawlRequestKeptResponses, CrawlRequestKeptResponsesParams,
};
use goodfetch_protocol::page::PageResponse;
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::settings::TIMEOUT_WAIT;

use super::{Attempt, CrawlContext, WireTimeout};

impl Attempt {
    /// Assembles `crawl_request.kept_response` parameters for this attempt.
    fn kept_response_params(&self, url: UrlMatcher) -> CrawlRequestKeptResponseParams {
        CrawlRequestKeptResponseParams {
            run_id: self.data.params.run_id.clone(),
            crawl_request_id: self.data.params.crawl_request.id.clone(),
            lease_epoch: self.data.params.lease_epoch,
            url,
            timeout: None,
        }
    }

    /// Waits for one kept response and binds the answer to this attempt's page.
    fn kept_response(
        self: Arc<Self>,
        params: CrawlRequestKeptResponseParams,
        timeout: WireTimeout,
    ) -> impl Future<Output = Result<Response, Error>> + Send + 'static {
        let page = self.data.page.clone();
        let call = self.call_with_wire_timeout::<PageResponse, _>(
            CRAWL_REQUEST_KEPT_RESPONSE.name,
            TIMEOUT_WAIT.name,
            timeout,
            Ok(params),
        );
        async move {
            let response = call.await?;
            Ok(page.response_of(response))
        }
    }

    /// Lists kept responses so far and binds each answer to this attempt's page.
    fn kept_responses(
        self: Arc<Self>,
        url: Option<UrlMatcher>,
    ) -> impl Future<Output = Result<Vec<Response>, Error>> + Send + 'static {
        let params = CrawlRequestKeptResponsesParams {
            run_id: self.data.params.run_id.clone(),
            crawl_request_id: self.data.params.crawl_request.id.clone(),
            lease_epoch: self.data.params.lease_epoch,
            url,
        };
        let page = self.data.page.clone();
        let call = self
            .call::<CrawlRequestKeptResponses, _>(CRAWL_REQUEST_KEPT_RESPONSES.name, Ok(params));
        async move {
            let listed = call.await?;
            Ok(listed
                .responses
                .into_iter()
                .map(|response| page.response_of(response))
                .collect())
        }
    }
}

impl<P> CrawlContext<P> {
    /// Returns the first kept response of the crawl request's own page whose
    /// URL matches `url`, in arrival order, waiting under `timeout.wait` for
    /// one to arrive from the start of the request's navigation (redirects and
    /// service workers included) until its attempt ends (ADRs 0110 and 0121).
    /// The response's body is read with `response.body`, raising
    /// `body_unavailable` naming `fetch.kept_responses.max_size` when it passed
    /// the cap. On a Label that sets no `fetch.kept_responses.urls`, fails at
    /// once with `responses_not_kept`. On `http` or `browser_fetch`, escalates
    /// under `fetch.tier: auto` and fails with `browser_required` under a
    /// forced tier. Past `timeout`, raises `deadline_exceeded` naming
    /// `timeout.wait` and the matcher, with a fix naming
    /// `fetch.kept_responses.urls`. Fails with `attempt_ended` once the attempt
    /// ends.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// Awaiting it fails with `responses_not_kept` on a Label that sets no
    /// `fetch.kept_responses.urls`, `browser_required` on a forced non-browser
    /// tier that cannot answer the wait, `deadline_exceeded` once its
    /// `timeout` runs out (or while queued behind `calls_in_flight`),
    /// `setting_invalid` for a zero timeout, `pattern_unsupported` for a
    /// matcher the engine cannot match, and `attempt_ended` once the attempt
    /// has ended (including escalation under `fetch.tier: auto`).
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future cancels the wait with `$/cancel`
    /// without removing any already-kept response from the attempt's
    /// collector.
    pub fn kept_response(&self, url: UrlMatcher) -> KeptResponse {
        KeptResponse::new(&self.attempt, url)
    }

    /// Lists the kept responses of the crawl request's own page kept so far,
    /// optionally filtered by `url`, in arrival order and without waiting
    /// (ADRs 0110 and 0121). Each response's body is read with `response.body`,
    /// raising `body_unavailable` naming `fetch.kept_responses.max_size` when
    /// it passed the cap. On a Label that sets no `fetch.kept_responses.urls`,
    /// fails at once with `responses_not_kept`. On `http` or `browser_fetch`,
    /// escalates under `fetch.tier: auto` and fails with `browser_required`
    /// under a forced tier. Fails with `attempt_ended` once the attempt ends.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// # Errors
    ///
    /// Awaiting it fails with `responses_not_kept` on a Label that sets no
    /// `fetch.kept_responses.urls`, `browser_required` on a forced non-browser
    /// tier that cannot answer the call, `pattern_unsupported` for a filter
    /// the engine cannot match, and `attempt_ended` once the attempt has ended
    /// (including escalation under `fetch.tier: auto`).
    ///
    /// # Cancel safety
    ///
    /// Cancel safe: dropping the future stops reading without removing any
    /// already-kept response from the attempt's collector.
    pub fn kept_responses(
        &self,
        url: Option<UrlMatcher>,
    ) -> impl Future<Output = Result<Vec<Response>, Error>> + Send + 'static {
        Arc::clone(&self.attempt).kept_responses(url)
    }
}

/// The wait for one kept response of a handler's attempt
/// (`crawl_request.kept_response`, ADR 0110), which awaiting sends.
///
/// # Errors
///
/// As [`crate::CrawlContext::kept_response`].
///
/// # Cancel safety
///
/// As [`crate::CrawlContext::kept_response`].
#[must_use = "a kept_response wait is sent only when it is awaited"]
#[derive(Debug)]
pub struct KeptResponse {
    attempt: Arc<Attempt>,
    params: CrawlRequestKeptResponseParams,
    timeout: WireTimeout,
}

impl KeptResponse {
    /// The wait, on `attempt`, for the first kept response matching `url`.
    pub(super) fn new(attempt: &Arc<Attempt>, url: UrlMatcher) -> Self {
        Self {
            params: attempt.kept_response_params(url),
            attempt: Arc::clone(attempt),
            timeout: WireTimeout::Default,
        }
    }

    /// How long the wait may take, in place of `timeout.wait` (ADR 0080).
    pub fn timeout(mut self, duration: Duration) -> Self {
        self.timeout = WireTimeout::After(duration);
        self
    }

    /// Waits with no per-call timeout (enclosing timeouts still apply, ADR 0080).
    pub fn no_timeout(mut self) -> Self {
        self.timeout = WireTimeout::Off;
        self
    }
}

impl IntoFuture for KeptResponse {
    type Output = Result<Response, Error>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'static>>;

    fn into_future(self) -> Self::IntoFuture {
        let Self {
            attempt,
            params,
            timeout,
        } = self;
        Box::pin(attempt.kept_response(params, timeout))
    }
}
