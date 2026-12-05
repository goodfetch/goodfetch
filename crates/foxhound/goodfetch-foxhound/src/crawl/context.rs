//! What a handler is given for one attempt of a Crawl request (ADRs 0093
//! and 0109): the attempt, how the handler ended it itself, and the
//! context whose calls push Records and enqueue requests under its lease.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie_client::{
    BoxError, ClientConnection, Error, HandlerCall, Locator, Page, Response, Run,
};
use goodfetch_protocol::foxhound::crawl::{
    ATTEMPT_ENDED, CRAWL_REQUEST_KEPT_RESPONSE, CRAWL_REQUEST_KEPT_RESPONSES,
    CrawlRequestHandleParams, CrawlRequestHandled, CrawlRequestKeptResponseParams,
    CrawlRequestKeptResponses, CrawlRequestKeptResponsesParams, HandlerSkip, RETRY_REQUESTED,
};
use goodfetch_protocol::foxhound::dataset::{
    CRAWL_REQUEST_PUSH, CrawlRequestPushParams, CrawlRequestPushed,
};
use goodfetch_protocol::foxhound::error_code;
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::frontier::{
    CRAWL_REQUEST_ENQUEUE, CRAWL_REQUEST_ENQUEUE_LINKS, CRAWL_REQUEST_LINKS,
    CrawlRequestEnqueueLinksParams, CrawlRequestEnqueueParams, CrawlRequestLinks,
    CrawlRequestLinksParams, Enqueued, EnqueuedLinks, HttpMethod,
};
use goodfetch_protocol::page::route::UrlMatcher;
use goodfetch_protocol::page::{PageAttempt, PageResponse};
use goodfetch_protocol::run::RunId;
use goodfetch_protocol::settings::TIMEOUT_WAIT;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::{CrawlId, Dataset, Label, label_unknown, payload_invalid};
use crate::sync::Mutex;

mod attempt_run;
mod enqueue;
mod kept_response;

pub use attempt_run::AttemptRun;
pub use enqueue::{Enqueue, EnqueueLinks, LinkPayload};
pub use kept_response::KeptResponse;

/// The `retry_requested` of a handler's `ctx.retry(message)` (ADR 0093).
fn retry_requested(message: &str) -> Error {
    Error::of_sdk(
        &RETRY_REQUESTED,
        &format!("the handler asked to retry its attempt: {message}"),
        "The request is retried under `crawl.retry.max`: raise it for more attempts.",
        &json!({ "message": message }),
    )
}

/// How a handler ended its attempt itself, which the serve answers
/// whatever the handler then returned.
#[derive(Clone, Debug)]
enum Ending {
    /// `ctx.skip(message)`: the request ends `skipped` with the reason
    /// `handler`.
    Skipped(String),
    /// `ctx.retry(message)`: the attempt ends with `retry_requested`.
    RetryRequested(String),
}

/// The terminal state of an attempt in the SDK once ended by `skip`, `retry`,
/// or handler completion/failure.
#[derive(Clone, Debug)]
enum AttemptState {
    Explicit(Ending),
    Finished(&'static str),
}

impl AttemptState {
    fn reason(&self) -> &'static str {
        match self {
            Self::Explicit(Ending::Skipped(_)) => "skipped",
            Self::Explicit(Ending::RetryRequested(_)) => "retry_requested",
            Self::Finished(reason) => reason,
        }
    }
}

/// Immutable per-attempt delivery data owned by [`Attempt`].
#[derive(Debug)]
struct AttemptData {
    connection: ClientConnection,
    /// The page `params` names, served from the request's document.
    page: Page,
    /// The main document's final response, after redirects.
    response: Response,
    params: CrawlRequestHandleParams,
    crawl: CrawlId,
    /// The names of the Labels the crawl declares, in order, which the
    /// serve reads once for every attempt.
    declared: Arc<[String]>,
}

/// One attempt of a Crawl request, which its handler's context reads.
#[derive(Debug)]
struct Attempt {
    data: AttemptData,
    /// Terminal state of the attempt once ended explicitly or by return/failure.
    ended: Mutex<Option<AttemptState>>,
}

impl Attempt {
    /// Builds the attempt `params` names, of the Run `run`'s crawl `crawl`
    /// whose Labels are `declared`, on `connection`, together with the
    /// attempt-bound [`AttemptRun`] owned by its context.
    fn new(
        connection: ClientConnection,
        run: &Run,
        params: CrawlRequestHandleParams,
        crawl: CrawlId,
        declared: Arc<[String]>,
    ) -> (Self, AttemptRun) {
        let page = run.page_of(
            params.page_id.clone(),
            params.session.id.clone(),
            Some(PageAttempt {
                crawl_request_id: params.crawl_request.id.clone(),
                lease_epoch: params.lease_epoch,
            }),
        );
        let response = page.response_of(params.response.clone().unwrap_or_else(|| PageResponse {
            url: params.crawl_request.url.clone(),
            status: 0,
            status_text: String::new(),
            headers: std::collections::BTreeMap::new(),
            encoding: None,
            request_id: String::new(),
            from_service_worker: false,
            redirect_chain: Vec::new(),
        }));
        let attempt_run = AttemptRun::new(
            run,
            connection.clone(),
            &params,
            crawl,
            Arc::clone(&declared),
        );
        let attempt = Self {
            data: AttemptData {
                connection,
                page,
                response,
                params,
                crawl,
                declared,
            },
            ended: Mutex::new(None),
        };
        (attempt, attempt_run)
    }

    /// The attempt's served page.
    fn page(&self) -> &Page {
        &self.data.page
    }

    /// The request's URL.
    fn url(&self) -> &str {
        &self.data.params.crawl_request.url
    }

    /// The crawl request's ID within its Run.
    fn id(&self) -> &str {
        &self.data.params.crawl_request.id
    }

    /// The request's Label.
    fn label(&self) -> &str {
        &self.data.params.crawl_request.label
    }

    /// The extra request headers carried from the request's seed or enqueue.
    fn headers(&self) -> &BTreeMap<String, String> {
        &self.data.params.crawl_request.headers
    }

    /// The attempt's number, 1 for the first.
    fn number(&self) -> u32 {
        self.data.params.attempt
    }

    /// The Run's ID.
    fn run_id(&self) -> &RunId {
        &self.data.params.run_id
    }

    /// `label`'s name when it belongs to this attempt's crawl, or its
    /// `label_unknown`.
    fn own_label<Q>(&self, label: &Label<Q>) -> Result<String, Error> {
        if label.crawl == self.data.crawl {
            Ok(label.name.to_string())
        } else {
            Err(label_unknown(&label.name, self.data.declared.to_vec()))
        }
    }

    /// The `attempt_ended` of a call on an attempt that already ended.
    fn ended_error(&self, reason: &'static str) -> Error {
        Error::of_sdk(
            &ATTEMPT_ENDED,
            &format!(
                "the attempt {} of the crawl request `{}` already ended ({reason})",
                self.data.params.attempt, self.data.params.crawl_request.id
            ),
            "Make the call before the handler skips, retries or returns.",
            &json!({
                "crawl_request_id": &self.data.params.crawl_request.id,
                "reason": reason,
            }),
        )
    }

    /// How the handler ended the attempt itself, if it did.
    fn ending(&self) -> Option<Ending> {
        match self.ended.lock().as_ref() {
            Some(AttemptState::Explicit(ending)) => Some(ending.clone()),
            _ => None,
        }
    }

    /// Marks the attempt finished once the handler returned or failed, if not
    /// already ended by `ctx.skip` or `ctx.retry`, so any stored context or
    /// un-awaited call fails with `attempt_ended` naming `reason` (ADR 0093).
    fn finish(&self, reason: &'static str) {
        self.ended
            .lock()
            .get_or_insert(AttemptState::Finished(reason));
    }

    /// Answers the engine's `call` with `outcome`, honouring any `ctx.skip`
    /// or `ctx.retry` recorded on this attempt (ADR 0109).
    fn answer(&self, call: HandlerCall, outcome: Result<(), BoxError>) -> Result<(), Error> {
        self.finish(if outcome.is_ok() {
            "returned"
        } else {
            "handler_failed"
        });
        match (self.ending(), outcome) {
            (Some(Ending::Skipped(message)), _) => call.answer(
                serde_json::to_value(CrawlRequestHandled {
                    skipped: Some(HandlerSkip { message }),
                    expected_records: None,
                })
                .expect("invariant: a skip's answer serializes"),
            ),
            (Some(Ending::RetryRequested(message)), _) => {
                call.fail(retry_requested(&message), error_code::HANDLER_FAILED)
            }
            (None, Ok(())) => call.answer(
                serde_json::to_value(CrawlRequestHandled::default())
                    .expect("invariant: an empty answer serializes"),
            ),
            (None, Err(error)) => call.fail(error, error_code::HANDLER_FAILED),
        }
    }

    /// Ends the attempt as `ending` and returns the error the handler
    /// returns for it: `retry_requested` for a retry, `attempt_ended` for
    /// a skip. Once the handler ended it, the attempt stays as it was and
    /// the call is `attempt_ended`.
    fn end(&self, ending: Ending) -> BoxError {
        let mut ended = self.ended.lock();
        let error = match (&*ended, &ending) {
            (None, Ending::RetryRequested(message)) => retry_requested(message),
            (None, Ending::Skipped(_)) => self.ended_error("skipped"),
            (Some(existing), _) => self.ended_error(existing.reason()),
        };
        ended.get_or_insert(AttemptState::Explicit(ending));
        Box::new(error)
    }

    /// `attempt_ended` once the attempt ended.
    fn ensure_running(&self) -> Result<(), Error> {
        match self.ended.lock().as_ref() {
            Some(state) => Err(self.ended_error(state.reason())),
            None => Ok(()),
        }
    }

    /// Runs `work` on one of this attempt's connection's tracked blocking threads.
    async fn run_blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error> {
        self.data.connection.run_blocking(work).await
    }

    /// A blocking handle to the connection this attempt came on.
    fn blocking_connection(&self) -> goodfetch_collie_client::blocking::ClientConnection {
        goodfetch_collie_client::blocking::ClientConnection::from(self.data.connection.clone())
    }

    /// The call of `method` with `params`, sent while the attempt runs,
    /// whose answer reads as `T`: what each of the attempt's own calls
    /// sends. It fails with what made `params`, or `attempt_ended` once
    /// the attempt has ended.
    async fn call<T, C>(
        self: Arc<Self>,
        method: &'static str,
        params: Result<C, Error>,
    ) -> Result<T, Error>
    where
        T: DeserializeOwned + Send + 'static,
        C: Serialize + Send + 'static,
    {
        let params = params?;
        self.ensure_running()?;
        self.data.connection.call::<T>(method, &params).await
    }

    /// As [`Attempt::call`], forwarding the operation's own `timeout` under
    /// `setting` so the client bounds queue wait behind `calls_in_flight` and
    /// encodes durations with `wire_millis` (ADR 0080).
    async fn call_with_wire_timeout<T, C>(
        self: Arc<Self>,
        method: &'static str,
        setting: &'static str,
        timeout: WireTimeout,
        params: Result<C, Error>,
    ) -> Result<T, Error>
    where
        T: DeserializeOwned + Send + 'static,
        C: Serialize + Send + 'static,
    {
        let params = params?;
        self.ensure_running()?;
        let mut call = self
            .data
            .connection
            .call::<T>(method, &params)
            .wire_timeout(setting);
        call = match timeout {
            WireTimeout::Default => call,
            WireTimeout::Off => call.no_timeout(),
            WireTimeout::After(duration) => call.timeout(duration),
        };
        call.await
    }

    /// Stages `record` in `dataset` under this attempt's lease.
    fn push<I: Serialize>(
        self: Arc<Self>,
        dataset: &Dataset<I>,
        record: &I,
    ) -> impl Future<Output = Result<(), Error>> + Send + 'static {
        // The connection encodes a call's params as a `Value`, which sorts
        // the Record's fields: the order `record` writes them is not kept
        // yet (issue 2394's follow-up).
        let params = dataset.encode(record).map(|record| CrawlRequestPushParams {
            run_id: self.data.params.run_id.clone(),
            crawl_request_id: self.data.params.crawl_request.id.clone(),
            lease_epoch: self.data.params.lease_epoch,
            dataset: dataset.name.to_string(),
            records: vec![record],
        });
        let pushed = self.call::<CrawlRequestPushed, _>(CRAWL_REQUEST_PUSH.name, params);
        async move { pushed.await.map(drop) }
    }

    /// Assembles the default `crawl_request.enqueue` parameters for this attempt.
    fn enqueue_params<Q: Serialize + DeserializeOwned>(
        &self,
        url: String,
        label: &Label<Q>,
        payload: &Q,
    ) -> Result<CrawlRequestEnqueueParams, Error> {
        let name = self.own_label(label)?;
        Ok(CrawlRequestEnqueueParams {
            run_id: self.data.params.run_id.clone(),
            crawl_request_id: self.data.params.crawl_request.id.clone(),
            lease_epoch: self.data.params.lease_epoch,
            url,
            label: name,
            payload: Some(label.encode(payload)?),
            priority: 0,
            forefront: false,
            method: HttpMethod::default(),
            headers: BTreeMap::new(),
            secret_headers: BTreeMap::new(),
            body: None,
            key: None,
            page_id: Some(self.data.params.page_id.clone()),
        })
    }

    /// Sends a prepared `crawl_request.enqueue` call under this attempt's lease.
    async fn enqueue(
        self: Arc<Self>,
        params: Result<CrawlRequestEnqueueParams, Error>,
    ) -> Result<Enqueued, Error> {
        self.call(CRAWL_REQUEST_ENQUEUE.name, params).await
    }

    /// Assembles the default `crawl_request.enqueue_links` parameters for this
    /// attempt, resolving `payload` only after confirming `label` belongs to
    /// the crawl.
    fn enqueue_links_params<Q: Serialize + DeserializeOwned>(
        &self,
        locator: &goodfetch_protocol::page::Locator,
        label: &Label<Q>,
        encode_payload: impl FnOnce() -> Result<Option<Value>, Error>,
    ) -> Result<CrawlRequestEnqueueLinksParams, Error> {
        let name = self.own_label(label)?;
        let payload = encode_payload()?;
        Ok(CrawlRequestEnqueueLinksParams {
            run_id: self.data.params.run_id.clone(),
            crawl_request_id: self.data.params.crawl_request.id.clone(),
            lease_epoch: self.data.params.lease_epoch,
            locator: locator.clone(),
            label: name,
            payload,
            payloads: None,
            include: Vec::new(),
            exclude: Vec::new(),
            limit: None,
            priority: 0,
        })
    }

    /// Reads matched link elements for `locator` under this attempt's lease.
    async fn read_links(
        self: Arc<Self>,
        locator: goodfetch_protocol::page::Locator,
    ) -> Result<CrawlRequestLinks, Error> {
        let read = CrawlRequestLinksParams {
            run_id: self.data.params.run_id.clone(),
            crawl_request_id: self.data.params.crawl_request.id.clone(),
            lease_epoch: self.data.params.lease_epoch,
            locator,
        };
        self.call(CRAWL_REQUEST_LINKS.name, Ok(read)).await
    }

    /// Sends a prepared `crawl_request.enqueue_links` call under this attempt's lease.
    async fn enqueue_links(
        self: Arc<Self>,
        params: CrawlRequestEnqueueLinksParams,
    ) -> Result<EnqueuedLinks, Error> {
        self.call(CRAWL_REQUEST_ENQUEUE_LINKS.name, Ok(params))
            .await
    }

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

/// One attempt the engine delivered, and its request's Payload, taken out
/// of its params so it is read without a copy.
pub(super) struct Delivered {
    attempt: Arc<Attempt>,
    run: AttemptRun,
    payload: Value,
}

/// Handle held across a handler's execution to answer the engine's call with
/// any `ctx.skip` or `ctx.retry` recorded on the attempt.
pub(super) struct AttemptFinisher(Arc<Attempt>);

impl AttemptFinisher {
    /// Answers `call` with `outcome`, honouring any `ctx.skip` or `ctx.retry`
    /// recorded on the attempt (ADR 0109).
    pub(super) fn answer(
        self,
        call: HandlerCall,
        outcome: Result<(), BoxError>,
    ) -> Result<(), Error> {
        self.0.answer(call, outcome)
    }
}

impl Delivered {
    /// Builds a delivered attempt from its wire `params` on `connection` and `run`.
    pub(super) fn new(
        connection: ClientConnection,
        run: &Run,
        mut params: CrawlRequestHandleParams,
        crawl: CrawlId,
        declared: Arc<[String]>,
    ) -> Self {
        let payload = params.crawl_request.payload.take().unwrap_or(Value::Null);
        let (attempt, attempt_run) = Attempt::new(connection, run, params, crawl, declared);
        Self {
            attempt: Arc::new(attempt),
            run: attempt_run,
            payload,
        }
    }

    /// The delivered request's Label name.
    pub(super) fn label(&self) -> &str {
        self.attempt.label()
    }

    /// A handle that answers the engine's call once the handler finishes.
    pub(super) fn finisher(&self) -> AttemptFinisher {
        AttemptFinisher(Arc::clone(&self.attempt))
    }

    /// Converts this delivered attempt into a typed [`CrawlContext`], decoding
    /// its Payload as `P`.
    pub(super) fn decode_context<P: DeserializeOwned>(self) -> Result<CrawlContext<P>, Error> {
        let payload = P::deserialize(self.payload).map_err(payload_invalid)?;
        Ok(CrawlContext::new(self.attempt, self.run, payload))
    }

    /// Converts this delivered attempt into a [`CrawlContext`] carrying its raw
    /// JSON Payload.
    pub(super) fn into_json_context(self) -> CrawlContext<Value> {
        CrawlContext::new(self.attempt, self.run, self.payload)
    }
}

/// How an attempt call carrying its own wire `timeout` parameter sets it
/// (ADR 0080).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WireTimeout {
    /// Leave `timeout` absent so the engine applies its default setting.
    Default,
    /// Send `timeout: null` (enclosing timeouts still apply).
    Off,
    /// Send `timeout` in whole milliseconds rounded up via `wire_millis`.
    After(Duration),
}

/// What a handler is given for one attempt of a request of its Label
/// (ADR 0093): the request, its Payload of type `P`, and the calls that
/// push Records and enqueue requests under the attempt's lease.
#[derive(Debug)]
pub struct CrawlContext<P> {
    attempt: Arc<Attempt>,
    run: AttemptRun,
    payload: P,
}

impl<P> CrawlContext<P> {
    /// The context of `attempt`, whose Payload reads as `payload`.
    fn new(attempt: Arc<Attempt>, run: AttemptRun, payload: P) -> Self {
        Self {
            attempt,
            run,
            payload,
        }
    }

    /// Answers `call` with `outcome`, honouring any `ctx.skip` or `ctx.retry`
    /// recorded on this context's attempt (ADR 0109).
    pub(super) fn answer(
        self,
        call: HandlerCall,
        outcome: Result<(), BoxError>,
    ) -> Result<(), Error> {
        self.attempt.answer(call, outcome)
    }

    /// Runs `work` with this context on one of the connection's tracked
    /// blocking threads.
    pub(crate) async fn run_blocking<T: Send + 'static>(
        self,
        work: impl FnOnce(Self) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, Error>
    where
        P: Send + 'static,
    {
        let attempt = Arc::clone(&self.attempt);
        attempt.run_blocking(move || work(self)).await
    }

    /// A blocking handle to the connection this attempt came on.
    pub(crate) fn blocking_connection(
        &self,
    ) -> goodfetch_collie_client::blocking::ClientConnection {
        self.attempt.blocking_connection()
    }

    /// The request's Payload.
    pub fn payload(&self) -> &P {
        &self.payload
    }

    /// The request's URL.
    pub fn url(&self) -> &str {
        self.attempt.url()
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        self.attempt.id()
    }

    /// The request's Label.
    pub fn label(&self) -> &str {
        self.attempt.label()
    }

    /// The extra request headers carried from the request's seed or enqueue.
    pub fn headers(&self) -> &BTreeMap<String, String> {
        self.attempt.headers()
    }

    /// The attempt's number, 1 for the first.
    pub fn attempt(&self) -> u32 {
        self.attempt.number()
    }

    /// The request's depth in the crawl: 0 for a seed, `parent + 1` for an
    /// enqueued child request (ADR 0093).
    pub fn depth(&self) -> u32 {
        self.attempt.data.params.crawl_request.depth
    }

    /// The fetch tier serving this attempt, as an open value (ADR 0093).
    pub fn tier(&self) -> &FetchTier {
        &self.attempt.data.params.tier
    }

    /// The main document's final response, after redirects, with its status,
    /// headers, redirect chain and body (ADRs 0093, 0118 and 0119).
    pub fn response(&self) -> &Response {
        &self.attempt.data.response
    }

    /// The Run's ID.
    pub fn run_id(&self) -> &RunId {
        self.attempt.run_id()
    }

    /// The crawl's Run, bound to this attempt: a Key-value write through it
    /// commits with the attempt's Records and enqueues, or is discarded
    /// with them, while one through the program's own Run value, captured
    /// by the handler, commits at once on every attempt that runs it.
    pub fn run(&self) -> &AttemptRun {
        &self.run
    }

    /// Already navigated. The handler runs once the request's navigation
    /// has happened, so a route set on this page applies from its next
    /// navigation. To keep a resource kind from loading on every request,
    /// set `browser.block_resources`, which acts before each navigation
    /// (ADR 0117).
    ///
    /// The attempt's page, Collie's [`Page`] served from the request's
    /// document (ADRs 0085 and 0093), whose calls run under the attempt's
    /// lease and count in the crawl's own Run; the handler reads it, or
    /// finds links on it for [`CrawlContext::enqueue_links`], as any page.
    ///
    /// When the Label's `crawl.content_types` accepts a non-document type
    /// (such as `application/pdf`), the page holds no document: calls that
    /// read, wait on or act on the document (locators, `content()`,
    /// `evaluate`, screenshots, AI verbs) fail at once with
    /// `response_not_document` naming the type and pointing at
    /// [`CrawlContext::response`], never escalating, while
    /// `ctx.response().body()` holds the bytes and no download starts
    /// (ADR 0119). A handler's own `goto` or `reload` is not checked by
    /// `crawl.content_types`: navigating to a non-document response returns
    /// its `Response` with its body, starts no download, and leaves the page
    /// holding no document until another navigation loads HTML or XHTML.
    ///
    /// # Errors
    ///
    /// Always succeeds for a live attempt; document calls on the returned
    /// [`Page`] fail with `response_not_document` when the page holds no
    /// document (ADR 0119).
    pub fn page(&self) -> Result<&Page, Error> {
        Ok(self.attempt.page())
    }

    /// Skips the request: it ends `skipped`, with the reason `handler` and
    /// `message`, and what the attempt pushed or enqueued is discarded. The
    /// handler returns what this returns, `return Err(ctx.skip(…))`; the
    /// attempt ends from the call itself, so one swallowed still ends it,
    /// and every later call on the context fails with `attempt_ended`.
    #[must_use = "a skip is returned from the handler: `return Err(ctx.skip(…))`"]
    pub fn skip(&self, message: &str) -> BoxError {
        self.attempt.end(Ending::Skipped(message.to_owned()))
    }

    /// Ends the attempt with `retry_requested`, retryable: the request is
    /// delivered again under `crawl.retry.max`, and ends `failed` with that
    /// error once the retries run out. What the attempt pushed or enqueued
    /// is discarded. As with [`CrawlContext::skip`], the handler returns
    /// what this returns, and the attempt ends from the call itself.
    #[must_use = "a retry is returned from the handler: `return Err(ctx.retry(…))`"]
    pub fn retry(&self, message: &str) -> BoxError {
        self.attempt.end(Ending::RetryRequested(message.to_owned()))
    }

    /// Pushes one Record or several, in one message, into a Dataset the
    /// crawl declares from inside a handler's attempt, a handler context's
    /// `push`, and answers once they are staged: they commit once with the
    /// attempt's other outputs when the handler returns, and are discarded
    /// with them when the attempt ends any other way. Each Record is
    /// checked first. A push of no Record fails with `invalid_params`. A
    /// Dataset the crawl does not declare fails with `dataset_unknown`, and
    /// none of the Records is staged. A Record that is no JSON object, has
    /// a top-level field whose name starts with `#` (reserved for the
    /// engine), fails its Dataset's JSON Schema or lacks one of its key's
    /// fields is not staged: its rejection is staged instead, entering the
    /// Dataset's
    /// rejection table (`run.rejected_records`) if the attempt commits,
    /// while the Records that hold are staged and the attempt keeps what it
    /// staged before; the call then fails with `record_invalid`, naming
    /// each such Record by its position in the list and each of its issues
    /// by its path. An attempt that already ended fails with
    /// `attempt_ended`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// This pushes the one Record `record` into `dataset`
    /// (`crawl_request.push`), which commits once the handler returns
    /// `Ok`. The SDK checks it before sending it: a Record that is not
    /// JSON, such as one holding NaN, or that the Dataset's schema does not
    /// read back as given, is refused at position 0 and nothing is sent.
    ///
    /// # Errors
    ///
    /// `record_invalid` for a Record that is not JSON, that its schema does
    /// not read back as given or that its Dataset refuses, naming its
    /// issues, `dataset_unknown` for a Dataset the crawl does not
    /// declare, and `attempt_ended` once the attempt has ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the Record staged or not.
    pub fn push<I: Serialize>(
        &self,
        dataset: &Dataset<I>,
        record: &I,
    ) -> impl Future<Output = Result<(), Error>> + Send + 'static {
        Arc::clone(&self.attempt).push(dataset, record)
    }

    /// Adds one request to a crawl from inside a handler's attempt, a
    /// handler context's `enqueue`, and answers what the Frontier did with
    /// it: added, with its crawl request's ID and its URL as parsed, or not
    /// added, with its reason (`duplicate`, `out_of_scope`,
    /// `unsupported_scheme`, `invalid_url`, `max_depth`, `max_requests`,
    /// `path_budget` or a URL cap's name). A relative URL resolves against
    /// the document's base URL: its `<base href>`, resolved against the URL
    /// the document was reached at after its redirects, or that URL itself.
    /// A request is `duplicate` when one of its identity was already
    /// admitted: its method, its URL's key (the fragment, `utm_*`, `gclid`,
    /// `fbclid`, empty pairs and `;jsessionid=` dropped, the parameters
    /// sorted) and its body's hash, or the `key` the program declares in
    /// their place; it is still fetched at its own URL. The request sits
    /// one level deeper than the one whose attempt added it. An attempt
    /// whose lease no longer holds fails with `attempt_ended`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// This is the enqueue of the request of `url`, handled by `label`'s
    /// handler with `payload` (`crawl_request.enqueue`), which awaiting
    /// sends; its method, body, priority, forefront and key are the
    /// [`Enqueue`]'s methods.
    ///
    /// # Errors
    ///
    /// Awaiting it fails with `label_unknown` for a Label of another crawl,
    /// `payload_invalid` for a Payload that does not serialize, that its
    /// Label's schema refuses, naming each issue, or that is longer than
    /// `crawl.payload.max_size`, and `attempt_ended` once the attempt has
    /// ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave the request enqueued or not.
    #[expect(
        clippy::needless_pass_by_value,
        reason = "a Payload is given by value, as the TypeScript and Python SDKs take it, and encoded at once"
    )]
    pub fn enqueue<Q: Serialize + DeserializeOwned>(
        &self,
        url: impl Into<String>,
        label: &Label<Q>,
        payload: Q,
    ) -> Enqueue {
        Enqueue::new(&self.attempt, url.into(), label, &payload)
    }

    /// Adds every link a locator matches on the page a handler's attempt
    /// was given, a handler context's `enqueueLinks`, each a `GET` of its
    /// `href` resolved against the document's base URL (its `<base href>`,
    /// resolved against the URL the document was reached at after its
    /// redirects, or that URL itself), its query percent-encoded in the
    /// document's encoding as a browser encodes it, and answers each
    /// matched element in document order: added, with its crawl request's
    /// ID and URL; not added, with its reason, as `crawl_request.enqueue`
    /// answers; `no_link` for an element without an `href`; or
    /// `skipped_by_payload` for one whose entry in `payloads` is `null`.
    /// Every link takes `payload`, or its own entry of `payloads`, the
    /// program's Payload function's answers for the elements
    /// `crawl_request.links` read; a Payload that does not fit its Label
    /// fails the call with `payload_invalid` and adds none. `limit` adds at
    /// most that many links: once they are added, each later element whose
    /// link the Frontier would judge is not added, with `link_limit`.
    /// `include` and `exclude` only narrow the crawl's scope; a pattern the
    /// engine cannot match fails with `pattern_unsupported`. A page no
    /// fetch tier serves fails with `closed`, and an attempt whose lease no
    /// longer holds with `attempt_ended`.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// This is the enqueue of the link of each element `links` matches, all
    /// handled by `label`'s handler (`crawl_request.enqueue_links`), which
    /// awaiting sends; its include and exclude patterns, limit and priority
    /// are the [`EnqueueLinks`]'s methods. `payload` is one Payload for
    /// every link, or [`LinkPayload::with`] a function of each matched
    /// element, which reads them first (`crawl_request.links`) and answers
    /// each link's Payload, or `None` to leave it out.
    ///
    /// # Errors
    ///
    /// Awaiting it fails with `label_unknown` for a Label of another crawl,
    /// `payload_invalid` for a Payload that does not serialize, that its
    /// Label's schema refuses, naming each issue, that is longer than
    /// `crawl.payload.max_size`, or that a function answers as `null` for a
    /// link it keeps, and `attempt_ended` once the attempt has ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future may leave some of the links enqueued or none.
    pub fn enqueue_links<Q: Serialize + DeserializeOwned + 'static>(
        &self,
        links: &Locator,
        label: &Label<Q>,
        payload: impl Into<LinkPayload<Q>>,
    ) -> EnqueueLinks {
        self.enqueue_links_of(links.id(), label, payload.into())
    }

    /// [`CrawlContext::enqueue_links`] of the locator `links` names, which
    /// a blocking handler's locator names too.
    pub(crate) fn enqueue_links_of<Q: Serialize + DeserializeOwned + 'static>(
        &self,
        links: &goodfetch_protocol::page::Locator,
        label: &Label<Q>,
        payload: LinkPayload<Q>,
    ) -> EnqueueLinks {
        EnqueueLinks::new(&self.attempt, links, label, payload)
    }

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
