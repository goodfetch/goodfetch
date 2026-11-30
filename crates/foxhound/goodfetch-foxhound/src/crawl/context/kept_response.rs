//! Kept-response calls on a handler's attempt (`crawl_request.kept_response`
//! and `crawl_request.kept_responses`, ADRs 0110 and 0121).

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie_client::{Error, Response};
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_REQUEST_KEPT_RESPONSE, CrawlRequestKeptResponseParams,
};
use goodfetch_protocol::page::PageResponse;
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::settings::TIMEOUT_WAIT;

use super::{Attempt, WireTimeout};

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
            attempt: Arc::clone(attempt),
            params: CrawlRequestKeptResponseParams {
                run_id: attempt.params.run_id.clone(),
                crawl_request_id: attempt.params.crawl_request.id.clone(),
                lease_epoch: attempt.params.lease_epoch,
                url,
                timeout: None,
            },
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
        let page = attempt.page.clone();
        let call = attempt.call_with_wire_timeout::<PageResponse, _>(
            CRAWL_REQUEST_KEPT_RESPONSE.name,
            TIMEOUT_WAIT.name,
            timeout,
            Ok(params),
        );
        Box::pin(async move {
            let response = call.await?;
            Ok(page.response_of(response))
        })
    }
}
