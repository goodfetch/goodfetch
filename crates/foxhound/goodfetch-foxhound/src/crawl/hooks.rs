//! A crawl's Hooks in code (ADR 0104): scope builders ([`HookOn`],
//! [`RecordHookOn`]), stage contexts ([`BeforeRequestContext`],
//! [`AfterResponseContext`], [`PageHookContext`],
//! [`BeforeRecordCommitContext`]), change builders ([`RequestChange`],
//! [`ResponseChange`]), declaration checks, and `crawl_hook.handle`
//! dispatch inside [`Crawl::serve`](super::Crawl::serve).
//!
//! Size: one concern, the Rust SDK's Crawl Hook declarations, typed contexts,
//! change builders, ending finishers, and `crawl_hook.handle` dispatch.

use std::any::Any;
use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use goodfetch_collie_client::{BoxError, ClientConnection, Error, ErrorCode, Page, Response, Run};
use goodfetch_protocol::foxhound::block::BlockCause;
use goodfetch_protocol::foxhound::crawl::RETRY_REQUESTED;
use goodfetch_protocol::foxhound::dataset::{DATASET_UNKNOWN, DatasetUnknownDetails};
use goodfetch_protocol::foxhound::fetch::FetchTier;
use goodfetch_protocol::foxhound::frontier::{HttpBody, HttpMethod};
use goodfetch_protocol::foxhound::hook::{
    CRAWL_HOOK_HANDLE, CrawlHookDeclaration, CrawlHookEnding, CrawlHookHandleParams,
    CrawlHookHandled, CrawlHookStage, HOOK_DUPLICATE, HOOK_INEFFECTIVE, HookDuplicateDetails,
    HookIneffectiveDetails,
};
use goodfetch_protocol::foxhound::outcomes::AttemptError;
use goodfetch_protocol::foxhound::record::RecordData;
use goodfetch_protocol::hook::{HOOK_FAILED, HookFailedDetails};
use goodfetch_protocol::page::request::SecretHeader;
use goodfetch_protocol::page::{BLOCKED, PageAttempt};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::context::AttemptRun;
use super::{CrawlId, Dataset, Label, payload_invalid};
use crate::sync::Mutex;

/// A Hook's future, borrowing what the crawl's Hooks borrow (ADR 0112).
pub(super) type HookFuture<'a> =
    Pin<Box<dyn Future<Output = Result<CrawlHookHandled, BoxError>> + Send + 'a>>;

/// Optional list of scoped Label or Dataset `(name, crawl)` pairs.
pub(super) type ScopedHandles = Option<Vec<(Arc<str>, CrawlId)>>;

/// One declared Hook's runtime closure, called for each matching
/// `crawl_hook.handle` call.
pub(super) type HookFn<'a> =
    Arc<dyn Fn(DeliveredHook) -> Result<HookFuture<'a>, Error> + Send + Sync + 'a>;

/// One Hook declared on a [`Crawl`](super::Crawl): its wire declaration and
/// its callable.
#[derive(Clone)]
pub(super) struct DeclaredHook<'a> {
    pub(super) wire: CrawlHookDeclaration,
    pub(super) run: HookFn<'a>,
}

/// Shared ending state recorded by a Hook's explicit ending call (`skip`,
/// `block`, `retry`, `drop_record`, `reject`) so [`HookFinisher`] answers
/// the engine with that ending (ADRs 0104 and 0109).
#[derive(Clone, Debug, Default)]
pub(super) struct HookFinisher {
    ending: Arc<Mutex<Option<CrawlHookEnding>>>,
}

impl HookFinisher {
    fn record(&self, ending: CrawlHookEnding) {
        let mut slot = self.ending.lock();
        if slot.is_none() {
            *slot = Some(ending);
        }
    }

    pub(super) fn resolve(
        self,
        outcome: Result<CrawlHookHandled, BoxError>,
    ) -> Result<CrawlHookHandled, BoxError> {
        let recorded = self.ending.lock().take();
        if let Some(ending) = recorded {
            return Ok(CrawlHookHandled {
                ending: Some(ending),
                ..CrawlHookHandled::default()
            });
        }
        outcome
    }
}

/// What a `before_request` Hook returns to change the request (ADRs 0092 and
/// 0104): optional rewritten URL, plain headers added/set or removed, and
/// Secret-placeholder headers.
///
/// ```compile_fail
/// use goodfetch_foxhound::{BeforeRequestContext, Crawl, ResponseChange};
///
/// fn wrong_stage_return(crawl: &mut Crawl<'_>) {
///     let book = crawl.label::<()>("book").unwrap();
///     let _ = crawl.before_request(&book, |_ctx: BeforeRequestContext<()>| async {
///         Ok(ResponseChange::none())
///     });
/// }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestChange {
    url: Option<String>,
    headers: BTreeMap<String, Option<String>>,
    secret_headers: BTreeMap<String, SecretHeader>,
}

impl RequestChange {
    /// No change to the request.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Rewrites the request's URL (checked against the crawl's scope and the
    /// Run's domain policy; leaving them ends the request `skipped`).
    #[must_use]
    pub fn url(mut self, url: impl Into<String>) -> Self {
        self.url = Some(url.into());
        self
    }

    /// Adds or replaces a plain header on the request (matched without regard
    /// to case). Forbidden headers (`Host`, `Cookie`, `Authorization`,
    /// `Proxy-*`, method overrides) fail the Hook with `header_forbidden`
    /// inside `hook_failed`.
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.insert(name.into(), Some(value.into()));
        self
    }

    /// Removes a plain header from the request (sent as `null` on the wire).
    #[must_use]
    pub fn remove_header(mut self, name: impl Into<String>) -> Self {
        self.headers.insert(name.into(), None);
        self
    }

    /// Adds or replaces a Secret-placeholder header on the request (ADRs 0092
    /// and 0104).
    #[must_use]
    pub fn secret_header(mut self, name: impl Into<String>, value: SecretHeader) -> Self {
        self.secret_headers.insert(name.into(), value);
        self
    }

    pub(super) fn into_handled(self) -> CrawlHookHandled {
        CrawlHookHandled {
            url: self.url,
            headers: (!self.headers.is_empty()).then_some(self.headers),
            secret_headers: (!self.secret_headers.is_empty()).then_some(self.secret_headers),
            ..CrawlHookHandled::default()
        }
    }
}

/// What an `after_response` Hook returns to replace the response body
/// (ADR 0104).
///
/// ```compile_fail
/// use goodfetch_foxhound::{AfterResponseContext, Crawl, RequestChange};
///
/// fn wrong_stage_return(crawl: &mut Crawl<'_>) {
///     let book = crawl.label::<()>("book").unwrap();
///     let _ = crawl.after_response(&book, |_ctx: AfterResponseContext<()>| async {
///         Ok(RequestChange::none())
///     });
/// }
/// ```
///
/// ```compile_fail
/// use goodfetch_foxhound::{Crawl, PageHookContext, RequestChange};
///
/// fn page_stage_cannot_return_change(crawl: &mut Crawl<'_>) {
///     let book = crawl.label::<()>("book").unwrap();
///     let _ = crawl.page_ready(&book, |_ctx: PageHookContext<()>| async {
///         Ok(RequestChange::none())
///     });
/// }
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResponseChange {
    body: Option<HttpBody>,
}

impl ResponseChange {
    /// No change to the response.
    #[must_use]
    pub fn none() -> Self {
        Self::default()
    }

    /// Replaces the response body bytes (accepts `String`, `&str`, `Vec<u8>`,
    /// `&[u8]`, or any `Into<Vec<u8>>`).
    #[must_use]
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = Some(HttpBody::new(body.into()));
        self
    }

    pub(super) fn into_handled(self) -> CrawlHookHandled {
        CrawlHookHandled {
            body: self.body,
            ..CrawlHookHandled::default()
        }
    }
}

/// What `crawl_hook.handle` delivered for one Hook invocation.
pub(super) struct DeliveredHook {
    pub(super) connection: ClientConnection,
    pub(super) run: AttemptRun,
    pub(super) page: Option<Page>,
    pub(super) response: Option<Response>,
    pub(super) params: CrawlHookHandleParams,
    pub(super) payload: Value,
    pub(super) record_dataset: Option<String>,
    pub(super) record_value: Option<Value>,
    pub(super) record_raw: Option<RecordData>,
    pub(super) finisher: HookFinisher,
}

impl DeliveredHook {
    /// Builds a delivered Hook call from wire `params` and the Run it runs on.
    pub(super) fn new(
        connection: ClientConnection,
        run: &Run,
        mut params: CrawlHookHandleParams,
        crawl: CrawlId,
        declared: Arc<[String]>,
    ) -> Self {
        let payload = params.crawl_request.payload.take().unwrap_or(Value::Null);
        let attempt_run = AttemptRun::for_lease(
            run,
            connection.clone(),
            params.run_id.clone(),
            params.crawl_request.id.clone(),
            params.lease_epoch,
            crawl,
            declared,
        );
        let page_attempt = PageAttempt {
            crawl_request_id: params.crawl_request.id.clone(),
            lease_epoch: params.lease_epoch,
        };
        let page = params
            .page
            .clone()
            .map(|page_ref| run.page_of(page_ref.page_id, page_ref.session_id, Some(page_attempt)));
        let response = params
            .response
            .clone()
            .and_then(|wire_response| page.as_ref().map(|page| page.response_of(wire_response)));
        let (record_dataset, record_value, record_raw) = match params.record.take() {
            Some(pushed) => {
                let value =
                    serde_json::from_str::<Value>(pushed.data.json()).unwrap_or(Value::Null);
                (Some(pushed.dataset), Some(value), Some(pushed.data))
            }
            None => (None, None, None),
        };
        Self {
            connection,
            run: attempt_run,
            page,
            response,
            params,
            payload,
            record_dataset,
            record_value,
            record_raw,
            finisher: HookFinisher::default(),
        }
    }

    pub(super) fn finisher(&self) -> HookFinisher {
        self.finisher.clone()
    }
}

/// Which Labels a request or page Hook runs for, and its optional name
/// (ADR 0104):
///
/// - `&label` scopes the Hook to one Label, typing its Payload as `P`.
/// - [`HookOn::every_label()`] runs for every Label, typing its Payload as
///   [`serde_json::Value`].
/// - [`HookOn::only`] narrows to one or more Labels of any Payload type,
///   typing the Payload as [`serde_json::Value`].
/// - [`HookOn::named`] sets the Hook's name explicitly (recommended for
///   `runHook` and the Run trace; anonymous closures otherwise get
///   `stage#position`).
///
/// ```compile_fail
/// use goodfetch_foxhound::{BeforeRequestContext, Crawl, RequestChange};
///
/// fn undefined_label_handle(crawl: &mut Crawl<'_>) {
///     let _book = crawl.label::<()>("book").unwrap();
///     let _ = crawl.before_request(&missing_label, |_ctx: BeforeRequestContext<()>| async {
///         Ok(RequestChange::none())
///     });
/// }
/// ```
#[derive(Clone, Debug)]
pub struct HookOn<P = Value> {
    labels: Option<Vec<(Arc<str>, CrawlId)>>,
    name: Option<String>,
    payload: PhantomData<fn() -> P>,
}

impl<P> From<&Label<P>> for HookOn<P> {
    fn from(label: &Label<P>) -> Self {
        Self {
            labels: Some(vec![(Arc::clone(&label.name), label.crawl)]),
            name: None,
            payload: PhantomData,
        }
    }
}

impl HookOn<Value> {
    /// Runs the Hook on requests of every Label the crawl declares, carrying
    /// each request's Payload as [`serde_json::Value`].
    #[must_use]
    pub fn every_label() -> Self {
        Self {
            labels: None,
            name: None,
            payload: PhantomData,
        }
    }

    /// Scopes the Hook to the Labels in `labels`, carrying their Payloads as
    /// [`serde_json::Value`]. An empty iterator fails immediately with
    /// `hook_ineffective`.
    #[must_use]
    pub fn labels<'l, Q: 'l>(labels: impl IntoIterator<Item = &'l Label<Q>>) -> Self {
        Self {
            labels: Some(
                labels
                    .into_iter()
                    .map(|label| (Arc::clone(&label.name), label.crawl))
                    .collect(),
            ),
            name: None,
            payload: PhantomData,
        }
    }
}

impl<P> HookOn<P> {
    /// Scopes the Hook to `label` (or adds `label` to its existing Labels),
    /// typing its Payload as [`serde_json::Value`] so Labels with different
    /// Payload types can share one Hook.
    #[must_use]
    pub fn only<Q>(self, label: &Label<Q>) -> HookOn<Value> {
        let mut labels = self.labels.unwrap_or_default();
        labels.push((Arc::clone(&label.name), label.crawl));
        HookOn {
            labels: Some(labels),
            name: self.name,
            payload: PhantomData,
        }
    }

    /// Names the Hook explicitly, for `hook_failed`, the Run trace and
    /// `runHook`. Without it, a closure gets `stage#position`.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub(super) fn into_parts(self) -> (ScopedHandles, Option<String>) {
        (self.labels, self.name)
    }
}

/// Which Datasets and Labels a `before_record_commit` Hook runs for, and its
/// optional name (ADR 0104):
///
/// - `&dataset` scopes the Hook to one Dataset, typing its Record as `T`.
/// - [`RecordHookOn::every_dataset()`] runs for every Dataset, typing its
///   Record as [`serde_json::Value`].
/// - [`RecordHookOn::only_dataset`] narrows to one or more Datasets of any
///   Record type, typing the Record as [`serde_json::Value`].
/// - [`RecordHookOn::only`] narrows by Label while keeping `T`.
/// - [`RecordHookOn::named`] sets the Hook's name explicitly.
#[derive(Clone, Debug)]
pub struct RecordHookOn<T = Value> {
    datasets: Option<Vec<(Arc<str>, CrawlId)>>,
    labels: Option<Vec<(Arc<str>, CrawlId)>>,
    name: Option<String>,
    record: PhantomData<fn() -> T>,
}

impl<T> From<&Dataset<T>> for RecordHookOn<T> {
    fn from(dataset: &Dataset<T>) -> Self {
        Self {
            datasets: Some(vec![(Arc::clone(&dataset.name), dataset.crawl)]),
            labels: None,
            name: None,
            record: PhantomData,
        }
    }
}

impl RecordHookOn<Value> {
    /// Runs the Hook on Records of every Dataset the crawl declares, carrying
    /// each Record as [`serde_json::Value`].
    #[must_use]
    pub fn every_dataset() -> Self {
        Self {
            datasets: None,
            labels: None,
            name: None,
            record: PhantomData,
        }
    }

    /// Scopes the Hook to the Datasets in `datasets`, carrying their Records
    /// as [`serde_json::Value`]. An empty iterator fails immediately with
    /// `hook_ineffective`.
    #[must_use]
    pub fn datasets<'d, U: 'd>(datasets: impl IntoIterator<Item = &'d Dataset<U>>) -> Self {
        Self {
            datasets: Some(
                datasets
                    .into_iter()
                    .map(|dataset| (Arc::clone(&dataset.name), dataset.crawl))
                    .collect(),
            ),
            labels: None,
            name: None,
            record: PhantomData,
        }
    }
}

impl<T> RecordHookOn<T> {
    /// Scopes the Hook to `dataset` (or adds `dataset` to its existing
    /// Datasets), typing its Record as [`serde_json::Value`].
    #[must_use]
    pub fn only_dataset<U>(self, dataset: &Dataset<U>) -> RecordHookOn<Value> {
        let mut datasets = self.datasets.unwrap_or_default();
        datasets.push((Arc::clone(&dataset.name), dataset.crawl));
        RecordHookOn {
            datasets: Some(datasets),
            labels: self.labels,
            name: self.name,
            record: PhantomData,
        }
    }

    /// Scopes the Hook to `label` (or adds `label` to its existing Labels)
    /// while keeping the Dataset's Record type `T`.
    #[must_use]
    pub fn only<Q>(mut self, label: &Label<Q>) -> Self {
        let labels = self.labels.get_or_insert_with(Vec::new);
        labels.push((Arc::clone(&label.name), label.crawl));
        self
    }

    /// Scopes the Hook to the Labels in `labels` while keeping the Dataset's
    /// Record type `T`. An empty iterator fails immediately with
    /// `hook_ineffective`.
    #[must_use]
    pub fn labels<'l, Q: 'l>(mut self, labels: impl IntoIterator<Item = &'l Label<Q>>) -> Self {
        self.labels = Some(
            labels
                .into_iter()
                .map(|label| (Arc::clone(&label.name), label.crawl))
                .collect(),
        );
        self
    }

    /// Names the Hook explicitly, for `hook_failed`, the Run trace and
    /// `runHook`. Without it, a closure gets `stage#position`.
    #[must_use]
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub(super) fn into_parts(self) -> (ScopedHandles, ScopedHandles, Option<String>) {
        (self.datasets, self.labels, self.name)
    }
}

/// Shared metadata carried by every Hook context.
#[derive(Debug)]
struct HookBase {
    connection: ClientConnection,
    run: AttemptRun,
    params: CrawlHookHandleParams,
    finisher: HookFinisher,
}

/// What a `before_request` Hook receives for one fetch attempt (ADR 0104):
/// the request's metadata, typed Payload, Run bound to the attempt, the tier
/// about to fetch, the enqueued method/body/headers, and any previous
/// attempt's error.
#[derive(Debug)]
pub struct BeforeRequestContext<P> {
    base: HookBase,
    payload: P,
}

impl<P> BeforeRequestContext<P> {
    pub(super) fn new(delivered: DeliveredHook, payload: P) -> Self {
        Self {
            base: HookBase {
                connection: delivered.connection,
                run: delivered.run,
                params: delivered.params,
                finisher: delivered.finisher,
            },
            payload,
        }
    }

    /// The connection this call came on, for blocking Hook execution.
    pub(crate) fn connection(&self) -> &ClientConnection {
        &self.base.connection
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        &self.base.params.crawl_request.id
    }

    /// The request's current URL.
    pub fn url(&self) -> &str {
        &self.base.params.crawl_request.url
    }

    /// The request's Label name.
    pub fn label(&self) -> &str {
        &self.base.params.crawl_request.label
    }

    /// The request's Payload, typed by the Hook's scope.
    pub fn payload(&self) -> &P {
        &self.payload
    }

    /// The request's crawl depth (`0` for a seed).
    pub fn depth(&self) -> u32 {
        self.base.params.crawl_request.depth
    }

    /// Which attempt this is, from `1`.
    pub fn attempt(&self) -> u32 {
        self.base.params.attempt
    }

    /// The crawl's Run bound to this attempt.
    pub fn run(&self) -> &AttemptRun {
        &self.base.run
    }

    /// The Fetch tier about to fetch this attempt, when known.
    pub fn tier(&self) -> Option<&FetchTier> {
        self.base.params.tier.as_ref()
    }

    /// The HTTP method the request was enqueued with.
    pub fn method(&self) -> &HttpMethod {
        &self.base.params.crawl_request.method
    }

    /// The HTTP body the request was enqueued with, if any.
    pub fn body(&self) -> Option<&HttpBody> {
        self.base.params.crawl_request.body.as_ref()
    }

    /// The request headers built so far (enqueue headers and earlier Hooks).
    pub fn headers(&self) -> &BTreeMap<String, String> {
        &self.base.params.crawl_request.headers
    }

    /// The error of the attempt before; `None` on the first attempt.
    pub fn previous_error(&self) -> Option<&AttemptError> {
        self.base.params.previous_error.as_ref()
    }

    /// Ends the request `skipped` with reason `hook` and `message` (ADRs 0104
    /// and 0109). Return the error from the Hook: `return Err(ctx.skip("..."))`.
    #[must_use = "a skip is returned from the Hook: `return Err(ctx.skip(…))`"]
    pub fn skip(&self, message: impl Into<String>) -> BoxError {
        let message = message.into();
        self.base.finisher.record(CrawlHookEnding::Skip {
            message: message.clone(),
        });
        Box::new(Error::refused(
            CRAWL_HOOK_HANDLE.name,
            &format!("the `before_request` Hook skipped the request: {message}"),
            "Return `Err(ctx.skip(...))` from the Hook so the engine skips the request.",
        ))
    }
}

/// What an `after_response` Hook receives once the final response arrived
/// (ADR 0104): the request, typed Payload, Run, tier and final [`Response`].
#[derive(Debug)]
pub struct AfterResponseContext<P> {
    base: HookBase,
    payload: P,
    response: Response,
}

impl<P> AfterResponseContext<P> {
    pub(super) fn new(delivered: DeliveredHook, payload: P) -> Result<Self, Error> {
        let Some(response) = delivered.response else {
            let reason = if delivered.params.response.is_some() && delivered.page.is_none() {
                "an `after_response` Hook call carried no `page`"
            } else {
                "an `after_response` Hook call carried no `response`"
            };
            return Err(Error::refused(
                CRAWL_HOOK_HANDLE.name,
                reason,
                "Use an engine of this SDK's own version.",
            ));
        };
        Ok(Self {
            base: HookBase {
                connection: delivered.connection,
                run: delivered.run,
                params: delivered.params,
                finisher: delivered.finisher,
            },
            payload,
            response,
        })
    }

    // Each async hook context intentionally exposes inherent request-metadata accessors
    // mirroring `BeforeRequestContext` without requiring a trait import (ADR 0104).
    // jscpd:ignore-start
    /// The connection this call came on, for blocking Hook execution.
    pub(crate) fn connection(&self) -> &ClientConnection {
        &self.base.connection
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        &self.base.params.crawl_request.id
    }

    /// The request's current URL.
    pub fn url(&self) -> &str {
        &self.base.params.crawl_request.url
    }

    /// The request's Label name.
    pub fn label(&self) -> &str {
        &self.base.params.crawl_request.label
    }

    /// The request's Payload, typed by the Hook's scope.
    pub fn payload(&self) -> &P {
        &self.payload
    }

    /// The request's crawl depth (`0` for a seed).
    pub fn depth(&self) -> u32 {
        self.base.params.crawl_request.depth
    }

    /// Which attempt this is, from `1`.
    pub fn attempt(&self) -> u32 {
        self.base.params.attempt
    }

    /// The crawl's Run bound to this attempt.
    pub fn run(&self) -> &AttemptRun {
        &self.base.run
    }

    /// The Fetch tier running this attempt, when known.
    pub fn tier(&self) -> Option<&FetchTier> {
        self.base.params.tier.as_ref()
    }
    // jscpd:ignore-end

    /// The final response after redirects.
    pub fn response(&self) -> &Response {
        &self.response
    }

    /// Ends the attempt `blocked` with `cause` and optional `message`
    /// (ADRs 0021, 0104 and 0109). Return the error from the Hook:
    /// `return Err(ctx.block(BlockCause::RateLimit, None))`.
    #[must_use = "a block is returned from the Hook: `return Err(ctx.block(…))`"]
    pub fn block(&self, cause: BlockCause, message: Option<&str>) -> BoxError {
        let owned_message = message.map(str::to_owned);
        let text = owned_message.clone().unwrap_or_else(|| {
            format!(
                "the `after_response` Hook marked the response blocked (`{}`)",
                cause.as_str()
            )
        });
        let details = json!({
            "cause": &cause,
            "url": self.url(),
            "status": self.response.status(),
            "retry_after": Value::Null,
        });
        self.base.finisher.record(CrawlHookEnding::Block {
            cause,
            message: owned_message,
        });
        Box::new(Error::of_sdk(
            &BLOCKED,
            &text,
            "Return `Err(ctx.block(...))` from the Hook so the engine escalates or ends the request blocked.",
            &details,
        ))
    }

    /// Ends the attempt with `retry_requested` and `message` (ADRs 0093, 0104
    /// and 0109). Return the error from the Hook: `return Err(ctx.retry("..."))`.
    #[must_use = "a retry is returned from the Hook: `return Err(ctx.retry(…))`"]
    pub fn retry(&self, message: impl Into<String>) -> BoxError {
        let message = message.into();
        self.base.finisher.record(CrawlHookEnding::Retry {
            message: message.clone(),
        });
        Box::new(Error::of_sdk(
            &RETRY_REQUESTED,
            &format!("the `after_response` Hook asked to retry its attempt: {message}"),
            "The request is retried under `crawl.retry.max`: raise it for more attempts.",
            &json!({ "message": message }),
        ))
    }
}

/// What a `before_navigation`, `after_navigation` or `page_ready` Hook
/// receives (ADR 0104): the request, typed Payload, Run, tier, stage and
/// Collie [`Page`].
#[derive(Debug)]
pub struct PageHookContext<P> {
    base: HookBase,
    payload: P,
    page: Page,
}

impl<P> PageHookContext<P> {
    pub(super) fn new(delivered: DeliveredHook, payload: P) -> Result<Self, Error> {
        let Some(page) = delivered.page else {
            return Err(Error::refused(
                CRAWL_HOOK_HANDLE.name,
                "a page Hook call carried no `page`",
                "Use an engine of this SDK's own version.",
            ));
        };
        Ok(Self {
            base: HookBase {
                connection: delivered.connection,
                run: delivered.run,
                params: delivered.params,
                finisher: delivered.finisher,
            },
            payload,
            page,
        })
    }

    // Each async hook context intentionally exposes inherent request-metadata accessors
    // mirroring `BeforeRequestContext` without requiring a trait import (ADR 0104).
    // jscpd:ignore-start
    /// The connection this call came on, for blocking Hook execution.
    pub(crate) fn connection(&self) -> &ClientConnection {
        &self.base.connection
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        &self.base.params.crawl_request.id
    }

    /// The request's current URL.
    pub fn url(&self) -> &str {
        &self.base.params.crawl_request.url
    }

    /// The request's Label name.
    pub fn label(&self) -> &str {
        &self.base.params.crawl_request.label
    }

    /// The request's Payload, typed by the Hook's scope.
    pub fn payload(&self) -> &P {
        &self.payload
    }

    /// The request's crawl depth (`0` for a seed).
    pub fn depth(&self) -> u32 {
        self.base.params.crawl_request.depth
    }

    /// Which attempt this is, from `1`.
    pub fn attempt(&self) -> u32 {
        self.base.params.attempt
    }

    /// The crawl's Run bound to this attempt.
    pub fn run(&self) -> &AttemptRun {
        &self.base.run
    }

    /// The Fetch tier running this attempt, when known.
    pub fn tier(&self) -> Option<&FetchTier> {
        self.base.params.tier.as_ref()
    }
    // jscpd:ignore-end

    /// Which page stage this Hook is running at.
    pub fn stage(&self) -> &CrawlHookStage {
        &self.base.params.stage
    }

    /// Collie's page for this attempt.
    pub fn page(&self) -> &Page {
        &self.page
    }
}

/// What a `before_record_commit` Hook receives before a staged Record commits
/// (ADR 0104): the request, Run, Dataset name and typed Record `T`.
#[derive(Debug)]
pub struct BeforeRecordCommitContext<T> {
    base: HookBase,
    payload: Value,
    dataset: String,
    record: T,
}

impl<T> BeforeRecordCommitContext<T> {
    pub(super) fn new(delivered: DeliveredHook, dataset: String, record: T) -> Self {
        Self {
            base: HookBase {
                connection: delivered.connection,
                run: delivered.run,
                params: delivered.params,
                finisher: delivered.finisher,
            },
            payload: delivered.payload,
            dataset,
            record,
        }
    }

    /// The connection this call came on, for blocking Hook execution.
    pub(crate) fn connection(&self) -> &ClientConnection {
        &self.base.connection
    }

    /// The crawl request's ID within its Run.
    pub fn id(&self) -> &str {
        &self.base.params.crawl_request.id
    }

    /// The request's current URL.
    pub fn url(&self) -> &str {
        &self.base.params.crawl_request.url
    }

    /// The request's Label name.
    pub fn label(&self) -> &str {
        &self.base.params.crawl_request.label
    }

    /// The request's Payload as JSON.
    pub fn payload(&self) -> &Value {
        &self.payload
    }

    /// The request's crawl depth (`0` for a seed).
    pub fn depth(&self) -> u32 {
        self.base.params.crawl_request.depth
    }

    /// Which attempt this is, from `1`.
    pub fn attempt(&self) -> u32 {
        self.base.params.attempt
    }

    /// The crawl's Run bound to this attempt.
    pub fn run(&self) -> &AttemptRun {
        &self.base.run
    }

    /// The Dataset the Record is about to commit into.
    pub fn dataset(&self) -> &str {
        &self.dataset
    }

    /// The Record about to commit, typed by the Hook's Dataset scope.
    pub fn record(&self) -> &T {
        &self.record
    }

    /// Consumes the context and returns the owned Record so a Hook can
    /// modify or return it unchanged without requiring `Clone`.
    pub fn into_record(self) -> T {
        self.record
    }

    /// Drops this Record under `reason`: counted by reason in the outcome and
    /// Run report, never stored (ADRs 0103, 0104 and 0109). Return the error
    /// from the Hook: `return Err(ctx.drop_record("duplicate"))`.
    #[must_use = "a drop is returned from the Hook: `return Err(ctx.drop_record(…))`"]
    pub fn drop_record(&self, reason: impl Into<String>) -> BoxError {
        let reason = reason.into();
        self.base.finisher.record(CrawlHookEnding::Drop {
            reason: reason.clone(),
        });
        Box::new(Error::refused(
            CRAWL_HOOK_HANDLE.name,
            &format!("the `before_record_commit` Hook dropped the Record: {reason}"),
            "Return `Err(ctx.drop_record(...))` from the Hook so the engine drops the Record.",
        ))
    }

    /// Rejects this Record under `reason`, writing it into the Dataset's
    /// rejection table (`run.rejected_records`) with this Hook's name
    /// (ADRs 0103, 0104 and 0109). Return the error from the Hook:
    /// `return Err(ctx.reject("bad_price"))`.
    #[must_use = "a rejection is returned from the Hook: `return Err(ctx.reject(…))`"]
    pub fn reject(&self, reason: impl Into<String>) -> BoxError {
        let reason = reason.into();
        self.base.finisher.record(CrawlHookEnding::Reject {
            reason: reason.clone(),
        });
        Box::new(Error::refused(
            CRAWL_HOOK_HANDLE.name,
            &format!("the `before_record_commit` Hook rejected the Record: {reason}"),
            "Return `Err(ctx.reject(...))` from the Hook so the engine rejects the Record.",
        ))
    }
}

/// Encodes a returned `before_record_commit` Record `T` into `CrawlHookHandled`,
/// omitting `record` when its JSON is identical to `original` so unchanged
/// Records skip a second schema validation (ADR 0140, F4).
pub(super) fn encode_hook_record<T: Serialize>(
    record: &T,
    original: Option<&RecordData>,
) -> Result<CrawlHookHandled, BoxError> {
    let encoded = RecordData::of(record).map_err(|error| Box::new(error) as BoxError)?;
    if original.is_some_and(|before| *before == encoded) {
        return Ok(CrawlHookHandled::default());
    }
    Ok(CrawlHookHandled {
        record: Some(encoded),
        ..CrawlHookHandled::default()
    })
}

/// Validates and builds a [`CrawlHookDeclaration`] for a Hook being declared
/// on a crawl: checks empty scopes (`hook_ineffective`), foreign Labels or
/// Datasets (`label_unknown`, `dataset_unknown`), resolves the default name
/// `stage#position`, and refuses duplicate names (`hook_duplicate`).
#[expect(
    clippy::too_many_arguments,
    reason = "internal helper bundling the crawl's declaration tables and Hook scope inputs"
)]
pub(super) fn build_declaration(
    crawl_id: CrawlId,
    declared_labels: &[String],
    declared_datasets: &[String],
    existing_hooks: &[DeclaredHook<'_>],
    stage: CrawlHookStage,
    labels: Option<Vec<(Arc<str>, CrawlId)>>,
    datasets: Option<Vec<(Arc<str>, CrawlId)>>,
    explicit_name: Option<String>,
) -> Result<CrawlHookDeclaration, Error> {
    let position = existing_hooks
        .iter()
        .filter(|existing| existing.wire.stage == stage)
        .count()
        + 1;
    let name = match explicit_name {
        Some(name) if !name.is_empty() => name,
        _ => format!("{}#{position}", stage.as_str()),
    };

    if existing_hooks
        .iter()
        .any(|existing| existing.wire.name == name)
    {
        return Err(Error::of_sdk(
            &HOOK_DUPLICATE,
            &format!(
                "the crawl already declares a Hook named `{name}` (refused at stage `{}`)",
                stage.as_str()
            ),
            "Give each Hook its own `name` with `.named(...)`.",
            &HookDuplicateDetails {
                hook: name,
                stage: stage.as_str().to_owned(),
            },
        ));
    }

    let wire_labels = match labels {
        Some(scoped) => {
            if scoped.is_empty() {
                return Err(hook_ineffective(
                    &name,
                    &stage,
                    "has an empty `labels` scope and can never run",
                ));
            }
            let mut names = Vec::with_capacity(scoped.len());
            for (label_name, owner) in scoped {
                if owner != crawl_id {
                    return Err(super::label_unknown(&label_name, declared_labels.to_vec()));
                }
                names.push(label_name.to_string());
            }
            Some(names)
        }
        None => None,
    };

    let wire_datasets = match datasets {
        Some(scoped) => {
            if scoped.is_empty() {
                return Err(hook_ineffective(
                    &name,
                    &stage,
                    "has an empty `datasets` scope and can never run",
                ));
            }
            let mut names = Vec::with_capacity(scoped.len());
            for (dataset_name, owner) in scoped {
                if owner != crawl_id {
                    return Err(dataset_unknown(&dataset_name, declared_datasets.to_vec()));
                }
                names.push(dataset_name.to_string());
            }
            Some(names)
        }
        None => None,
    };

    Ok(CrawlHookDeclaration {
        name,
        stage,
        labels: wire_labels,
        datasets: wire_datasets,
    })
}

fn hook_ineffective(hook: &str, stage: &CrawlHookStage, reason: &str) -> Error {
    Error::of_sdk(
        &HOOK_INEFFECTIVE,
        &format!("the Hook `{hook}` at stage `{}` {reason}", stage.as_str()),
        "Scope the Hook to at least one Label or Dataset it can see.",
        &HookIneffectiveDetails {
            hook: hook.to_owned(),
            stage: stage.as_str().to_owned(),
        },
    )
}

fn dataset_unknown(dataset: &str, declared: Vec<String>) -> Error {
    Error::of_sdk(
        &DATASET_UNKNOWN,
        &format!("the crawl does not declare the Dataset `{dataset}`"),
        "Use a Dataset this crawl's `crawl.dataset` returned, or declare it on this crawl.",
        &DatasetUnknownDetails {
            dataset: dataset.to_owned(),
            declared,
        },
    )
}

/// Decodes a Hook's Payload into `P`.
pub(super) fn decode_payload<P: DeserializeOwned>(payload: Value) -> Result<P, Error> {
    P::deserialize(payload).map_err(payload_invalid)
}

/// Decodes a Hook's Record into `T`.
pub(super) fn decode_record<T: DeserializeOwned>(record: Option<Value>) -> Result<T, Error> {
    let Some(value) = record else {
        return Err(Error::refused(
            CRAWL_HOOK_HANDLE.name,
            "a `before_record_commit` Hook call carried no `record`",
            "Use an engine of this SDK's own version.",
        ));
    };
    T::deserialize(value)
        .map_err(|error| Error::of_program(Box::new(error), ErrorCode::HOOK_FAILED))
}

/// The `hook_failed` of a Hook that panicked inside `serve` (ADRs 0104 and
/// 0109).
pub(super) fn hook_panicked(
    stage: &CrawlHookStage,
    hook: &str,
    label: &str,
    panic: &(dyn Any + Send),
) -> Error {
    let message = panic
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic of no message".to_owned());
    Error::of_sdk(
        &HOOK_FAILED,
        &format!("the `{}` Hook `{hook}` panicked: {message}", stage.as_str()),
        "Fix the Hook's panic, or return an error from it instead.",
        &HookFailedDetails {
            stage: stage.into(),
            hook: hook.to_owned(),
            label: Some(label.to_owned()),
            exception_type: "panic".to_owned(),
            exception_message: message,
            exception_stack: String::new(),
            wrapped_code: None,
        },
    )
}

/// The `invalid_params` of a `crawl_hook.handle` call whose params do not read
/// as this SDK's.
pub(super) fn hook_params_unread(error: &serde_json::Error) -> Error {
    Error::refused(
        CRAWL_HOOK_HANDLE.name,
        &format!("its params do not read as this SDK's: {error}"),
        "Use an engine of this SDK's own version.",
    )
}
