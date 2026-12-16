//! A crawl in Rust (ADRs 0093, 0109 and 0112): the program declares a
//! [`Crawl`], its Labels, their handlers and its Datasets, with no
//! connection; [`Foxhound::start_crawl`] starts its Run on the connection's
//! engine, the linked one by default (ADRs 0024 and 0087); and
//! [`Crawl::serve`] answers the engine's Crawl requests of that Run with
//! the handlers, each polled inside the serve's own future and caught at a
//! panic, until the Run ends and its report returns. A program that
//! answers its requests itself reads them from
//! [`CrawlRun::crawl_requests`], the stream beneath the serve. The SDK
//! spawns no task.
//!
//! Size: one concern, the async `Crawl` declaration and `serve` loop
//! dispatching both handler attempts and Hook-in-code calls on its Labels,
//! Datasets and Hooks.

use std::any::Any;
use std::collections::BTreeMap;
use std::fmt;
use std::future::{Future, IntoFuture};
use std::marker::PhantomData;
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt as _, StreamExt as _};
use goodfetch_collie_client::{
    Answer, BoxError, ClientConnection, Error, ErrorCode, EventStream, HandlerCall, Run,
};
use goodfetch_protocol::foxhound::crawl::{
    CRAWL_REQUEST_HANDLE, CRAWL_SERVE, CRAWL_START, CrawlRequestHandleParams, CrawlStartParams,
    HANDLER_FAILED, HandlerFailedDetails, LABEL_DUPLICATE, LABEL_UNHANDLED, LABEL_UNKNOWN,
    LabelDeclaration as WireLabel, LabelUnknownDetails, Seed as SeedRequest, Seeds, SitemapSeed,
};
use goodfetch_protocol::foxhound::dataset::{
    DATASET_DUPLICATE, DatasetDeclaration as WireDataset, DatasetDuplicateDetails,
};
#[cfg(feature = "test-util")]
use goodfetch_protocol::foxhound::dataset::{DATASET_UNKNOWN, DatasetUnknownDetails};
use goodfetch_protocol::foxhound::error_code;
#[cfg(feature = "test-util")]
use goodfetch_protocol::foxhound::hook::{
    CrawlHookDeclaration, HOOK_UNKNOWN, HookUnknownDetails, closest_hook_name,
};
use goodfetch_protocol::foxhound::hook::{CrawlHookHandleParams, CrawlHookHandled, CrawlHookStage};
use goodfetch_protocol::foxhound::report::CrawlRunReport;
use goodfetch_protocol::run::{RunId, RunParams, Tags};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::Foxhound;
use crate::sync::StaticAtomicU64;

mod context;
mod declaration;
mod export;
mod handles;
mod hooks;
mod outcomes;
mod records;
mod run;
mod seeds;
mod start;
#[cfg(test)]
pub(crate) mod tests;
mod view;

use context::Delivered;
pub use context::{AttemptRun, CrawlContext, Enqueue, EnqueueLinks, KeptResponse, LinkPayload};
pub use declaration::{DatasetDeclaration, LabelDeclaration};
pub use export::{Export, ExportDataset};
use handles::Seeded;
pub use handles::{Dataset, Label, Seed};
pub use hooks::{
    AfterResponseContext, BeforeRecordCommitContext, BeforeRequestContext, HookOn, PageHookContext,
    RecordHookOn, RequestChange, ResponseChange,
};
use hooks::{
    DeclaredHook, DeliveredHook, HookFuture, build_declaration, decode_payload, decode_record,
    encode_hook_record, hook_panicked, hook_params_unread,
};
pub use outcomes::{ReadFailedRequests, ReadOutcomes, RetryFailed};
pub use records::{DatasetRecord, ReadRecords, ReadRejectedRecords};
pub use run::{CrawlCall, CrawlRun};
pub use seeds::{AddSeed, AddSeeds};
pub(crate) use start::target;
pub use start::{CrawlTarget, StartCrawl};
pub use view::CrawlRunView;

/// The source of each crawl's own number, which its Labels and Datasets
/// carry, so a crawl tells its own from another's.
static NEXT_CRAWL: StaticAtomicU64 = StaticAtomicU64::new(0);

/// A crawl's own number within the process, which its Labels, Datasets
/// and seeds carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CrawlId(u64);

impl CrawlId {
    /// A number no other crawl of the process has.
    fn next() -> Self {
        Self(NEXT_CRAWL.fetch_add(1, Ordering::Relaxed))
    }
}

/// A handler's future, borrowing what the crawl's handlers borrow.
type HandlerFuture<'a> = Pin<Box<dyn Future<Output = Result<(), BoxError>> + Send + 'a>>;

/// A Label's handler, called once for each attempt: it reads the
/// attempt's Payload, then returns the handler's future. Shared, so a
/// blocking serve hands the connection's runtime a crawl of its own.
type Handler<'a> = Arc<dyn Fn(Delivered) -> Result<HandlerFuture<'a>, Error> + Send + Sync + 'a>;

/// A crawl the program declares (ADRs 0093 and 0112): its Labels, the
/// handler of each, and its Datasets. Declaring needs no connection, and a
/// mistake fails at once: a second Label of one name or a second handler
/// with `label_duplicate`, a handler for another crawl's Label with
/// `label_unknown`. Its lifetime is the one its handlers borrow for, so a
/// handler may borrow from the scope that serves the crawl (ADR 0112).
///
/// ```no_run
/// use goodfetch_foxhound::{ConnectOptions, Crawl, CrawlContext, Foxhound, Seed};
///
/// # async fn crawl() -> Result<(), goodfetch_foxhound::Error> {
/// #[derive(serde::Serialize, serde::Deserialize)]
/// struct Book {
///     shelf: u32,
/// }
///
/// let foxhound = Foxhound::connect(ConnectOptions::default()).await?;
/// let mut crawl = Crawl::new();
/// let book = crawl.label::<Book>("book")?;
/// let titles = crawl.dataset::<String>("titles")?;
/// crawl.handle(&book, move |ctx: CrawlContext<Book>| async move {
///     ctx.push(&titles, &ctx.url().to_owned()).await?;
///     Ok(())
/// })?;
/// let run = foxhound
///     .start_crawl(&crawl, [Seed::new("https://shop.test/", &book, Book { shelf: 1 })])
///     .await?;
/// let report = crawl.serve(&run).await?;
/// foxhound.close().await?;
/// # Ok(())
/// # }
/// ```
pub struct Crawl<'a> {
    id: CrawlId,
    /// Each Label in the order declared.
    labels: Vec<Declared<'a>>,
    datasets: Vec<WireDataset>,
    /// Each Hook in code in the order declared (ADR 0104).
    hooks: Vec<DeclaredHook<'a>>,
}

/// A Label a crawl declares: its name, what `crawl.start` declares it
/// with, and its handler once attached.
#[derive(Clone)]
struct Declared<'a> {
    name: Arc<str>,
    wire: WireLabel,
    handler: Option<Handler<'a>>,
}

impl Default for Crawl<'_> {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Crawl<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let labels: Vec<(&str, bool)> = self
            .labels
            .iter()
            .map(|declared| (&*declared.name, declared.handler.is_some()))
            .collect();
        let hooks: Vec<(&str, &str)> = self
            .hooks
            .iter()
            .map(|hook| (hook.wire.name.as_str(), hook.wire.stage.as_str()))
            .collect();
        formatter
            .debug_struct("Crawl")
            .field("labels", &labels)
            .field("datasets", &self.datasets)
            .field("hooks", &hooks)
            .finish_non_exhaustive()
    }
}

/// Wire declarations returned for `crawl.run_handler` (ADR 0105).
#[cfg(feature = "test-util")]
pub(crate) type RunHandlerDeclarations = (
    CrawlId,
    BTreeMap<String, WireLabel>,
    BTreeMap<String, WireDataset>,
    Arc<[String]>,
);

/// Wire declarations returned for `crawl.run_hook` (ADR 0105).
#[cfg(feature = "test-util")]
pub(crate) struct RunHookDeclarations {
    pub(crate) crawl_id: CrawlId,
    pub(crate) labels: BTreeMap<String, WireLabel>,
    pub(crate) datasets: BTreeMap<String, WireDataset>,
    pub(crate) hooks: Vec<CrawlHookDeclaration>,
    pub(crate) label: String,
    pub(crate) dataset: Option<String>,
    pub(crate) declared: Arc<[String]>,
}

impl<'a> Crawl<'a> {
    /// A crawl that declares nothing yet.
    pub fn new() -> Self {
        Self {
            id: CrawlId::next(),
            labels: Vec::new(),
            datasets: Vec::new(),
            hooks: Vec::new(),
        }
    }

    /// The same crawl, its Labels, handlers, Datasets and Hooks shared: what a
    /// blocking serve moves to the connection's runtime.
    pub(crate) fn shared(&self) -> Self {
        Self {
            id: self.id,
            labels: self.labels.clone(),
            datasets: self.datasets.clone(),
            hooks: self.hooks.clone(),
        }
    }

    /// Declares a Label, whose requests carry a Payload of type `P`, and
    /// returns it, the handle seeds, enqueues and its handler name it by:
    /// a bare name, `crawl.label::<P>(name)`, or a [`LabelDeclaration`]
    /// with the Label's Payload schema and settings (ADR 0099). A seed, an
    /// enqueue and a handler of the Label take a `P`, so the compiler
    /// refuses another type, `()` for a Label without a Payload; with a
    /// schema, the engine checks each Payload against it (ADR 0082).
    ///
    /// # Errors
    ///
    /// `label_duplicate` when the crawl already declares a Label of its
    /// name, and `setting_not_applicable` for a key of its settings a
    /// Label does not set; neither declares it.
    pub fn label<P: Serialize + DeserializeOwned>(
        &mut self,
        declaration: impl Into<LabelDeclaration<'a, P>>,
    ) -> Result<Label<P>, Error> {
        let (name, wire, schema) = declaration.into().into_parts()?;
        if self.labels.iter().any(|declared| *declared.name == *name) {
            return Err(Error::of_sdk(
                &LABEL_DUPLICATE,
                &format!("the crawl already declares the Label `{name}`"),
                "Declare each Label once, and use the Label the first `crawl.label` returned.",
                &json!({ "label": name }),
            ));
        }
        let name: Arc<str> = Arc::from(name);
        self.labels.push(Declared {
            name: Arc::clone(&name),
            wire,
            handler: None,
        });
        Ok(Label {
            name,
            crawl: self.id,
            payload: schema.map(Arc::new),
        })
    }

    /// Attaches `handler` to `label`: the serve calls it once for each
    /// attempt of a request of the Label, with the attempt's context, and
    /// the attempt commits what it pushed once it returns `Ok`. An `Err`,
    /// or a panic, fails the attempt with `handler_failed`, a Goodfetch
    /// [`Error`] keeping its own code (ADR 0109); a handler that called
    /// [`CrawlContext::skip`] or [`CrawlContext::retry`] ends it as it
    /// asked.
    ///
    /// # Errors
    ///
    /// `label_unknown` for a Label of another crawl, and `label_duplicate`
    /// when the Label already has a handler.
    pub fn handle<P, F, Fut>(&mut self, label: &Label<P>, handler: F) -> Result<(), Error>
    where
        P: DeserializeOwned + Send + 'a,
        F: FnOnce(CrawlContext<P>) -> Fut + Clone + Send + Sync + 'a,
        Fut: Future<Output = Result<(), BoxError>> + Send + 'a,
    {
        if label.crawl != self.id {
            return Err(self.label_unknown(&label.name));
        }
        let slot = self
            .labels
            .iter_mut()
            .find_map(|declared| (declared.name == label.name).then_some(&mut declared.handler))
            .expect("invariant: a Label of this crawl is declared on it");
        if slot.is_some() {
            return Err(Error::of_sdk(
                &LABEL_DUPLICATE,
                &format!("the Label `{}` already has a handler", label.name),
                "Attach one handler to each Label.",
                &json!({ "label": &*label.name }),
            ));
        }
        *slot = Some(Arc::new(move |delivered: Delivered| {
            let context = delivered.decode_context::<P>()?;
            let handler = handler.clone();
            let future: HandlerFuture<'a> = Box::pin(handler(context));
            Ok(future)
        }));
        Ok(())
    }

    /// Declares a Dataset, whose Records are of type `I`, and returns it,
    /// the handle a handler pushes Records into: a bare name,
    /// `crawl.dataset::<I>(name)`, which takes any JSON object, or a
    /// [`DatasetDeclaration`] with the schema of its Records and its key
    /// (ADRs 0099 and 0103). A push into it takes an `I`, so the compiler
    /// refuses another type.
    ///
    /// # Errors
    ///
    /// `dataset_duplicate` when the crawl already declares a Dataset of its
    /// name, and `dataset_key_invalid` for a key naming a field that is no
    /// top-level field its schema requires; neither declares it.
    pub fn dataset<I>(
        &mut self,
        declaration: impl Into<DatasetDeclaration<I>>,
    ) -> Result<Dataset<I>, Error> {
        let declaration = declaration.into();
        let name = declaration.name();
        if self.datasets.iter().any(|declared| declared.name == name) {
            return Err(Error::of_sdk(
                &DATASET_DUPLICATE,
                &format!("the crawl already declares the Dataset `{name}`"),
                "Declare each Dataset once, and use the Dataset the first `crawl.dataset` returned.",
                &DatasetDuplicateDetails {
                    dataset: name.to_owned(),
                },
            ));
        }
        let (wire, encoder) = declaration.into_parts()?;
        let name = Arc::from(wire.name.as_str());
        self.datasets.push(wire);
        Ok(Dataset {
            name,
            crawl: self.id,
            encoder,
            record: PhantomData,
        })
    }

    /// Declares a `before_request` Hook in code on this crawl (ADR 0104):
    /// runs before each fetch attempt (including retries), after any
    /// settings-named `before_request` Hooks, in declaration order.
    ///
    /// Every Hook in code is a round trip per Crawl request counted in
    /// `crawl.handler.concurrency` (16 by default), bounded by `timeout.hook`
    /// (10 s, settable per Label), and makes the Run non-detachable; declare a
    /// Script Hook in settings instead to avoid the round trip (ADR 0080).
    /// There is no `request_ended` Hook or failed-request handler in code:
    /// read endings from committed state with [`CrawlRun::outcomes`] and
    /// [`CrawlRun::failed_requests`] (ADRs 0102, 0104).
    ///
    /// Name the Hook explicitly with [`HookOn::named`] so `hook_failed`, the
    /// Run trace and `runHook` identify it clearly; closures without one get
    /// `before_request#position`.
    ///
    /// ```compile_fail
    /// use goodfetch_foxhound::Crawl;
    /// let mut crawl = Crawl::new();
    /// let _ = crawl.request_ended(|_| async { Ok(()) });
    /// ```
    ///
    /// ```compile_fail
    /// use goodfetch_foxhound::Crawl;
    /// let mut crawl = Crawl::new();
    /// let _ = crawl.on_failed_request(|_| async { Ok(()) });
    /// ```
    ///
    /// # Errors
    ///
    /// `hook_ineffective` for an empty Label scope, `label_unknown` for a
    /// Label of another crawl, and `hook_duplicate` for a second Hook of one
    /// name on this crawl.
    pub fn before_request<P, F, Fut>(
        &mut self,
        on: impl Into<HookOn<P>>,
        hook: F,
    ) -> Result<(), Error>
    where
        P: DeserializeOwned + Send + 'a,
        F: FnOnce(BeforeRequestContext<P>) -> Fut + Clone + Send + Sync + 'a,
        Fut: Future<Output = Result<RequestChange, BoxError>> + Send + 'a,
    {
        let (labels, name) = on.into().into_parts();
        let wire = build_declaration(
            self.id,
            &self.declared(),
            &self.declared_datasets(),
            &self.hooks,
            CrawlHookStage::BeforeRequest,
            labels,
            None,
            name,
        )?;
        let run = Arc::new(move |delivered: DeliveredHook| {
            let payload = decode_payload::<P>(delivered.payload.clone())?;
            let hook = hook.clone();
            let future: HookFuture<'a> = Box::pin(async move {
                let change = hook(BeforeRequestContext::new(delivered, payload)).await?;
                Ok(change.into_handled())
            });
            Ok(future)
        });
        self.hooks.push(DeclaredHook { wire, run });
        Ok(())
    }

    /// Declares an `after_response` Hook in code on this crawl (ADR 0104):
    /// runs after the final response arrives, before status rules, after any
    /// settings-named `after_response` Hooks, in declaration order.
    ///
    /// # Errors
    ///
    /// `hook_ineffective` for an empty Label scope, `label_unknown` for a
    /// Label of another crawl, and `hook_duplicate` for a second Hook of one
    /// name on this crawl.
    pub fn after_response<P, F, Fut>(
        &mut self,
        on: impl Into<HookOn<P>>,
        hook: F,
    ) -> Result<(), Error>
    where
        P: DeserializeOwned + Send + 'a,
        F: FnOnce(AfterResponseContext<P>) -> Fut + Clone + Send + Sync + 'a,
        Fut: Future<Output = Result<ResponseChange, BoxError>> + Send + 'a,
    {
        let (labels, name) = on.into().into_parts();
        let wire = build_declaration(
            self.id,
            &self.declared(),
            &self.declared_datasets(),
            &self.hooks,
            CrawlHookStage::AfterResponse,
            labels,
            None,
            name,
        )?;
        let run = Arc::new(move |delivered: DeliveredHook| {
            let payload = decode_payload::<P>(delivered.payload.clone())?;
            let ctx = AfterResponseContext::new(delivered, payload)?;
            let hook = hook.clone();
            let future: HookFuture<'a> = Box::pin(async move {
                let change = hook(ctx).await?;
                Ok(change.into_handled())
            });
            Ok(future)
        });
        self.hooks.push(DeclaredHook { wire, run });
        Ok(())
    }

    /// Declares a `before_navigation` Hook in code on this crawl (ADR 0104):
    /// runs before main-frame navigation on navigating tiers (`browser`,
    /// `light_browser`), after any settings-named `before_navigation` Hooks,
    /// in declaration order.
    ///
    /// # Errors
    ///
    /// `hook_ineffective` for an empty Label scope (or at Run start when all
    /// target Labels force a non-navigating tier), `label_unknown` for a
    /// Label of another crawl, and `hook_duplicate` for a second Hook of one
    /// name on this crawl.
    pub fn before_navigation<P, F, Fut>(
        &mut self,
        on: impl Into<HookOn<P>>,
        hook: F,
    ) -> Result<(), Error>
    where
        P: DeserializeOwned + Send + 'a,
        F: FnOnce(PageHookContext<P>) -> Fut + Clone + Send + Sync + 'a,
        Fut: Future<Output = Result<(), BoxError>> + Send + 'a,
    {
        self.page_hook(CrawlHookStage::BeforeNavigation, on, hook)
    }

    /// Declares an `after_navigation` Hook in code on this crawl (ADR 0104):
    /// runs after main-frame navigation on navigating tiers (`browser`,
    /// `light_browser`), after any settings-named `after_navigation` Hooks,
    /// in declaration order.
    ///
    /// # Errors
    ///
    /// `hook_ineffective` for an empty Label scope (or at Run start when all
    /// target Labels force a non-navigating tier), `label_unknown` for a
    /// Label of another crawl, and `hook_duplicate` for a second Hook of one
    /// name on this crawl.
    pub fn after_navigation<P, F, Fut>(
        &mut self,
        on: impl Into<HookOn<P>>,
        hook: F,
    ) -> Result<(), Error>
    where
        P: DeserializeOwned + Send + 'a,
        F: FnOnce(PageHookContext<P>) -> Fut + Clone + Send + Sync + 'a,
        Fut: Future<Output = Result<(), BoxError>> + Send + 'a,
    {
        self.page_hook(CrawlHookStage::AfterNavigation, on, hook)
    }

    /// Declares a `page_ready` Hook in code on this crawl (ADR 0104):
    /// runs on every tier just before the handler, with its page, after any
    /// settings-named `page_ready` Hooks, in declaration order.
    ///
    /// # Errors
    ///
    /// `hook_ineffective` for an empty Label scope, `label_unknown` for a
    /// Label of another crawl, and `hook_duplicate` for a second Hook of one
    /// name on this crawl.
    pub fn page_ready<P, F, Fut>(&mut self, on: impl Into<HookOn<P>>, hook: F) -> Result<(), Error>
    where
        P: DeserializeOwned + Send + 'a,
        F: FnOnce(PageHookContext<P>) -> Fut + Clone + Send + Sync + 'a,
        Fut: Future<Output = Result<(), BoxError>> + Send + 'a,
    {
        self.page_hook(CrawlHookStage::PageReady, on, hook)
    }

    fn page_hook<P, F, Fut>(
        &mut self,
        stage: CrawlHookStage,
        on: impl Into<HookOn<P>>,
        hook: F,
    ) -> Result<(), Error>
    where
        P: DeserializeOwned + Send + 'a,
        F: FnOnce(PageHookContext<P>) -> Fut + Clone + Send + Sync + 'a,
        Fut: Future<Output = Result<(), BoxError>> + Send + 'a,
    {
        let (labels, name) = on.into().into_parts();
        let wire = build_declaration(
            self.id,
            &self.declared(),
            &self.declared_datasets(),
            &self.hooks,
            stage,
            labels,
            None,
            name,
        )?;
        let run = Arc::new(move |delivered: DeliveredHook| {
            let payload = decode_payload::<P>(delivered.payload.clone())?;
            let ctx = PageHookContext::new(delivered, payload)?;
            let hook = hook.clone();
            let future: HookFuture<'a> = Box::pin(async move {
                hook(ctx).await?;
                Ok(CrawlHookHandled::default())
            });
            Ok(future)
        });
        self.hooks.push(DeclaredHook { wire, run });
        Ok(())
    }

    /// Declares a `before_record_commit` Hook in code on this crawl
    /// (ADR 0104): runs before each staged Record commits, after any
    /// settings-named `before_record_commit` Hooks, in declaration order.
    ///
    /// # Errors
    ///
    /// `hook_ineffective` for an empty Dataset or Label scope,
    /// `dataset_unknown` / `label_unknown` for another crawl's handle, and
    /// `hook_duplicate` for a second Hook of one name on this crawl.
    pub fn before_record_commit<T, F, Fut>(
        &mut self,
        on: impl Into<RecordHookOn<T>>,
        hook: F,
    ) -> Result<(), Error>
    where
        T: DeserializeOwned + Serialize + Send + 'a,
        F: FnOnce(BeforeRecordCommitContext<T>) -> Fut + Clone + Send + Sync + 'a,
        Fut: Future<Output = Result<T, BoxError>> + Send + 'a,
    {
        let (datasets, labels, name) = on.into().into_parts();
        let wire = build_declaration(
            self.id,
            &self.declared(),
            &self.declared_datasets(),
            &self.hooks,
            CrawlHookStage::BeforeRecordCommit,
            labels,
            datasets,
            name,
        )?;
        let run = Arc::new(move |mut delivered: DeliveredHook| {
            let dataset = delivered.record_dataset.take().unwrap_or_default();
            let original = delivered.record_raw.take();
            let record = decode_record::<T>(delivered.record_value.take())?;
            let ctx = BeforeRecordCommitContext::new(delivered, dataset, record);
            let hook = hook.clone();
            let future: HookFuture<'a> = Box::pin(async move {
                let updated = hook(ctx).await?;
                encode_hook_record(&updated, original.as_ref())
            });
            Ok(future)
        });
        self.hooks.push(DeclaredHook { wire, run });
        Ok(())
    }

    /// Serves `run`, a Run this crawl started: answers each of the Run's
    /// Crawl requests with its Label's handler, as many at once as the
    /// engine sends, each polled inside this future and caught at a panic,
    /// which fails its attempt with `handler_failed` while the serve goes
    /// on; returns the Run's report once the Run ends (`run.report`).
    ///
    /// # Errors
    ///
    /// What `run.report` fails with, such as `closed` once the connection
    /// has ended.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future stops the serve: each attempt it was running,
    /// and each request of the Run the connection kept aside for it, is
    /// given back to the engine, which delivers it again, uncounted, to
    /// the Run's next serve, on this connection or on one that resumes the
    /// Run.
    pub async fn serve(&self, run: &CrawlRun) -> Result<CrawlRunReport, Error> {
        if let Some(error) = self.unhandled() {
            return Err(error);
        }
        let run_id = run.id().clone();
        let _reader = run.requests.enter(&run_id);
        let declared: Arc<[String]> = self.declared().into();
        let mut report = run.report().no_timeout().into_future();
        let mut extra_serves = FuturesUnordered::new();
        for _ in 1..run.workers {
            let connection = run.connection.clone();
            let params = RunParams {
                run_id: run_id.clone(),
            };
            extra_serves.push(async move {
                let _result: Result<CrawlRunReport, Error> =
                    connection.call(CRAWL_SERVE.name, &params).await;
            });
        }
        let mut loops = FuturesUnordered::new();
        for _ in 0..run.workers {
            loops.push(self.serve_loop(&run_id, run, &declared));
        }
        let ended = loop {
            tokio::select! {
                biased;
                ended = &mut report => break ended,
                Some(()) = extra_serves.next(), if !extra_serves.is_empty() => {}
                Some(()) = loops.next(), if !loops.is_empty() => {}
            }
        };
        drop(loops);
        drop(extra_serves);
        ended.map(Answer::into_inner)
    }

    /// One serving loop polling `run.requests` (both handler requests and Hook
    /// calls) and driving attempts until both streams close.
    async fn serve_loop(&self, run_id: &RunId, run: &CrawlRun, declared: &Arc<[String]>) {
        let mut attempts: FuturesUnordered<Pin<Box<dyn Future<Output = ()> + Send + '_>>> =
            FuturesUnordered::new();
        let mut reading_requests = true;
        let mut reading_hooks = true;
        while reading_requests || reading_hooks || !attempts.is_empty() {
            tokio::select! {
                biased;
                Some(()) = attempts.next(), if !attempts.is_empty() => {}
                call = run.requests.next(run_id), if reading_requests => match call {
                    Some(call) => attempts.push(Box::pin(self.attempt(call, run, declared))),
                    None => reading_requests = false,
                },
                call = run.requests.next_hook(run_id), if reading_hooks => match call {
                    Some(call) => attempts.push(Box::pin(self.hook_call(call, run, declared))),
                    None => reading_hooks = false,
                },
            }
        }
    }

    /// Runs one `crawl_hook.handle` call with its declared Hook and answers
    /// the engine, catching panics as `hook_failed` (ADRs 0104 and 0109).
    async fn hook_call(&self, call: HandlerCall, run: &CrawlRun, declared: &Arc<[String]>) {
        self.hook_call_on(call, &run.connection, &run.run, declared)
            .await;
    }

    /// Runs one ephemeral `crawl.run_hook` call on `run` (ADR 0105).
    #[cfg(feature = "test-util")]
    pub(crate) async fn hook_ephemeral(
        &self,
        call: HandlerCall,
        connection: &ClientConnection,
        run: &Run,
        declared: &Arc<[String]>,
    ) {
        self.hook_call_on(call, connection, run, declared).await;
    }

    /// Shared Hook executor for both `Crawl::serve` and `TestEngine::run_hook`.
    async fn hook_call_on(
        &self,
        call: HandlerCall,
        connection: &ClientConnection,
        run: &Run,
        declared: &Arc<[String]>,
    ) {
        let params: CrawlHookHandleParams = match call.deserialize_params() {
            Ok(params) => params,
            Err(error) => {
                sent(call.fail(hook_params_unread(&error), ErrorCode::HOOK_FAILED));
                return;
            }
        };
        let stage = params.stage.clone();
        let hook_name = params.hook.clone();
        let label = params.crawl_request.label.clone();
        let Some(declared_hook) = self
            .hooks
            .iter()
            .find(|candidate| candidate.wire.name == hook_name)
        else {
            let error = Error::refused(
                goodfetch_protocol::foxhound::hook::CRAWL_HOOK_HANDLE.name,
                &format!("the crawl declares no Hook named `{hook_name}`"),
                "Declare every Hook on the Crawl before starting and serving its Run.",
            );
            sent(call.fail(error, ErrorCode::HOOK_FAILED));
            return;
        };
        let hook_fn = Arc::clone(&declared_hook.run);
        let delivered = DeliveredHook::new(
            connection.clone(),
            run,
            params,
            self.id,
            Arc::clone(declared),
        );
        let finisher = delivered.finisher();
        let outcome = tokio::select! {
            biased;
            () = call.cancelled() => return,
            outcome = AssertUnwindSafe(async move { hook_fn(delivered)?.await }).catch_unwind() => {
                outcome.unwrap_or_else(|panic| {
                    Err(Box::new(hook_panicked(&stage, &hook_name, &label, &*panic)) as BoxError)
                })
            }
        };
        match finisher.resolve(outcome) {
            Ok(handled) => sent(call.answer(
                serde_json::to_value(handled).expect("invariant: a Hook answer serializes"),
            )),
            Err(error) => sent(call.fail(error, ErrorCode::HOOK_FAILED)),
        }
    }

    /// Runs one attempt with its Label's handler and answers the engine:
    /// a `ctx.skip` or `ctx.retry` the handler called ends the attempt as
    /// it asked, whatever the handler then returned (ADR 0109).
    async fn attempt(&self, call: HandlerCall, run: &CrawlRun, declared: &Arc<[String]>) {
        self.attempt_on(call, &run.connection, &run.run, declared)
            .await;
    }

    /// Runs one ephemeral `crawl.run_handler` attempt on `run` (ADR 0105).
    #[cfg(feature = "test-util")]
    pub(crate) async fn attempt_ephemeral(
        &self,
        call: HandlerCall,
        connection: &ClientConnection,
        run: &Run,
        declared: &Arc<[String]>,
    ) {
        self.attempt_on(call, connection, run, declared).await;
    }

    /// Shared attempt executor for both `Crawl::serve` and `TestEngine::run_handler`.
    async fn attempt_on(
        &self,
        call: HandlerCall,
        connection: &ClientConnection,
        run: &Run,
        declared: &Arc<[String]>,
    ) {
        match self.handler_of(&call, connection, run, declared) {
            Ok((label, handler, delivered)) => {
                let finisher = delivered.finisher();
                let outcome = AssertUnwindSafe(async move { handler(delivered)?.await })
                    .catch_unwind()
                    .await;
                let outcome = outcome
                    .unwrap_or_else(|panic| Err(Box::new(panicked(&label, &*panic)) as BoxError));
                sent(finisher.answer(call, outcome));
            }
            Err(error) => sent(call.fail(Box::new(error), error_code::HANDLER_FAILED)),
        }
    }

    /// The Label of `call`, its handler and the attempt it is handed, which
    /// the serve starts inside its caught future, so a panic while the
    /// handler's future is built is caught too.
    fn handler_of(
        &self,
        call: &HandlerCall,
        connection: &ClientConnection,
        run: &Run,
        declared: &Arc<[String]>,
    ) -> Result<(Arc<str>, &Handler<'a>, Delivered), Error> {
        let delivered = delivered(call, connection, run, self.id, declared)
            .map_err(|error| params_unread(&error))?;
        let label = delivered.label();
        let Some(Declared {
            name,
            handler: Some(handler),
            ..
        }) = self.labels.iter().find(|declared| *declared.name == *label)
        else {
            return Err(label_unknown(label, declared.to_vec()));
        };
        Ok((Arc::clone(name), handler, delivered))
    }

    /// Validates that `label_name` belongs to this crawl and has an attached
    /// handler, and returns the wire Label/Dataset maps for `crawl.run_handler`.
    #[cfg(feature = "test-util")]
    pub(crate) fn run_handler_declarations(
        &self,
        label_name: &str,
        label_crawl: CrawlId,
    ) -> Result<RunHandlerDeclarations, Error> {
        if label_crawl != self.id {
            return Err(self.label_unknown(label_name));
        }
        let Some(target) = self
            .labels
            .iter()
            .find(|declared| *declared.name == *label_name)
        else {
            return Err(self.label_unknown(label_name));
        };
        if target.handler.is_none() {
            return Err(Error::of_sdk(
                &LABEL_UNHANDLED,
                &format!("the crawl attaches no handler to the Label `{label_name}`"),
                "Attach one with `crawl.handle(label, handler)`, or stop declaring the Label.",
                &json!({ "label": label_name }),
            ));
        }
        let labels = self
            .labels
            .iter()
            .map(|declared| (declared.name.to_string(), declared.wire.clone()))
            .collect();
        let datasets = self
            .datasets
            .iter()
            .map(|dataset| (dataset.name.clone(), dataset.clone()))
            .collect();
        let declared: Arc<[String]> = self.declared().into();
        Ok((self.id, labels, datasets, declared))
    }

    /// Validates that `hook_name` exists on this crawl, resolves the target
    /// Label and optional Dataset, and returns wire declarations for
    /// `crawl.run_hook` (ADR 0105).
    #[cfg(feature = "test-util")]
    pub(crate) fn run_hook_declarations(
        &self,
        hook_name: &str,
        label: Option<(&str, CrawlId)>,
        dataset: Option<(&str, CrawlId)>,
    ) -> Result<RunHookDeclarations, Error> {
        let target = self
            .hooks
            .iter()
            .find(|declared| declared.wire.name == hook_name)
            .ok_or_else(|| self.hook_unknown(hook_name))?;

        let resolved_label = self.resolve_hook_label(hook_name, &target.wire, label)?;
        let resolved_dataset = self.resolve_hook_dataset(hook_name, &target.wire, dataset)?;

        let labels = self
            .labels
            .iter()
            .map(|declared| (declared.name.to_string(), declared.wire.clone()))
            .collect();
        let datasets = self
            .datasets
            .iter()
            .map(|dataset| (dataset.name.clone(), dataset.clone()))
            .collect();
        let hooks = self.hooks.iter().map(|hook| hook.wire.clone()).collect();
        let declared: Arc<[String]> = self.declared().into();
        Ok(RunHookDeclarations {
            crawl_id: self.id,
            labels,
            datasets,
            hooks,
            label: resolved_label,
            dataset: resolved_dataset,
            declared,
        })
    }

    #[cfg(feature = "test-util")]
    fn hook_unknown(&self, hook_name: &str) -> Error {
        let closest = closest_hook_name(
            hook_name,
            self.hooks
                .iter()
                .map(|declared| declared.wire.name.as_str()),
        )
        .map(str::to_owned);
        let message = match closest.as_deref() {
            Some(suggestion) => {
                format!("the crawl holds no Hook named `{hook_name}`; did you mean `{suggestion}`?")
            }
            None => {
                format!("the crawl holds no Hook named `{hook_name}` (the crawl declares no Hooks)")
            }
        };
        let fix = match closest.as_deref() {
            Some(suggestion) => {
                format!("Pass `{suggestion}` or name the Hook explicitly with `.named(...)`.")
            }
            None => "Declare a Hook on the Crawl before calling `run_hook`.".to_owned(),
        };
        Error::of_sdk(
            &HOOK_UNKNOWN,
            &message,
            &fix,
            &HookUnknownDetails {
                hook: hook_name.to_owned(),
                closest,
            },
        )
    }

    #[cfg(feature = "test-util")]
    fn resolve_hook_label(
        &self,
        hook_name: &str,
        wire: &CrawlHookDeclaration,
        label: Option<(&str, CrawlId)>,
    ) -> Result<String, Error> {
        match label {
            Some((name, crawl_id)) => {
                if crawl_id != self.id
                    || !self.labels.iter().any(|declared| *declared.name == *name)
                {
                    return Err(self.label_unknown(name));
                }
                if let Some(scoped) = &wire.labels
                    && !scoped.iter().any(|allowed| allowed == name)
                {
                    return Err(Error::of_sdk(
                        &goodfetch_protocol::key_value_store::VALUE_INVALID,
                        &format!("Hook `{hook_name}` is scoped to Labels {scoped:?}, not `{name}`"),
                        "Pass a Label that this Hook is scoped to.",
                        &json!({ "field": "label", "hook": hook_name, "label": name }),
                    ));
                }
                Ok(name.to_owned())
            }
            None => match wire.labels.as_deref() {
                Some([single]) => Ok(single.clone()),
                _ if self.labels.len() == 1 => Ok(self.labels[0].name.to_string()),
                _ => Err(Error::of_sdk(
                    &goodfetch_protocol::key_value_store::VALUE_INVALID,
                    &format!(
                        "`run_hook` for `{hook_name}` requires a `.label(&label)` when multiple or no Labels match"
                    ),
                    "Pass `.label(&label)` on `HookInput` naming one of the Labels this Hook is scoped to.",
                    &json!({ "field": "label", "hook": hook_name }),
                )),
            },
        }
    }

    #[cfg(feature = "test-util")]
    fn resolve_hook_dataset(
        &self,
        hook_name: &str,
        wire: &CrawlHookDeclaration,
        dataset: Option<(&str, CrawlId)>,
    ) -> Result<Option<String>, Error> {
        match dataset {
            Some((name, crawl_id)) => {
                if crawl_id != self.id
                    || !self.datasets.iter().any(|declared| declared.name == name)
                {
                    return Err(Error::of_sdk(
                        &DATASET_UNKNOWN,
                        &format!("the crawl does not declare the Dataset `{name}`"),
                        "Use a Dataset declared on the same Crawl passed to `run_hook`.",
                        &DatasetUnknownDetails {
                            dataset: name.to_owned(),
                            declared: self.declared_datasets(),
                        },
                    ));
                }
                if let Some(scoped) = &wire.datasets
                    && !scoped.iter().any(|allowed| allowed == name)
                {
                    return Err(Error::of_sdk(
                        &goodfetch_protocol::key_value_store::VALUE_INVALID,
                        &format!(
                            "Hook `{hook_name}` is scoped to Datasets {scoped:?}, not `{name}`"
                        ),
                        "Pass a Dataset that this Hook is scoped to.",
                        &json!({ "field": "dataset", "hook": hook_name, "dataset": name }),
                    ));
                }
                Ok(Some(name.to_owned()))
            }
            None if wire.stage == CrawlHookStage::BeforeRecordCommit => {
                match wire.datasets.as_deref() {
                    Some([single]) => Ok(Some(single.clone())),
                    _ if self.datasets.len() == 1 => Ok(Some(self.datasets[0].name.clone())),
                    _ => Ok(None),
                }
            }
            None => Ok(None),
        }
    }

    /// The `label_unhandled` of the crawl's first Label with no handler,
    /// if it has one.
    fn unhandled(&self) -> Option<Error> {
        let Declared { name, .. } = self
            .labels
            .iter()
            .find(|declared| declared.handler.is_none())?;
        Some(Error::of_sdk(
            &LABEL_UNHANDLED,
            &format!("the crawl attaches no handler to the Label `{name}`"),
            "Attach one with `crawl.handle(label, handler)`, or stop declaring the Label.",
            &json!({ "label": &**name }),
        ))
    }

    /// The names of the Labels the crawl declares, in order.
    fn declared(&self) -> Vec<String> {
        self.labels
            .iter()
            .map(|declared| declared.name.to_string())
            .collect()
    }

    /// The names of the Datasets the crawl declares, in order.
    fn declared_datasets(&self) -> Vec<String> {
        self.datasets
            .iter()
            .map(|declared| declared.name.clone())
            .collect()
    }

    /// The `label_unknown` of `label`, which the crawl does not declare.
    fn label_unknown(&self, label: &str) -> Error {
        label_unknown(label, self.declared())
    }

    /// What `crawl.start` takes to start the crawl from `seeds`. A crawl
    /// that attaches a handler to some Labels attaches one to each; one
    /// that attaches none is answered by the program itself, through
    /// [`CrawlRun::crawl_requests`].
    fn start_params(&self, seeds: Vec<Seed>) -> Result<CrawlStartParams, Error> {
        if self
            .labels
            .iter()
            .any(|declared| declared.handler.is_some())
            && let Some(error) = self.unhandled()
        {
            return Err(error);
        }
        let mut requests = Vec::with_capacity(seeds.len());
        for seed in seeds {
            requests.push(self.own_seed(seed)?);
        }
        Ok(CrawlStartParams {
            labels: self
                .labels
                .iter()
                .map(|declared| (declared.name.to_string(), declared.wire.clone()))
                .collect(),
            datasets: self.datasets.clone(),
            hooks: self.hooks.iter().map(|hook| hook.wire.clone()).collect(),
            ..start_params(requests)?
        })
    }

    /// `seed` as `crawl.start` takes it, or `label_unknown` for a Label of
    /// another crawl, or one named by name that it does not declare, the
    /// `payload_invalid` of its Payload, or the refusal of a request option
    /// given to a sitemap seed.
    fn own_seed(&self, seed: Seed) -> Result<SeedRequest, Error> {
        own_seed(self.id, &self.declared(), seed)
    }
}

/// Validates and lowers `seed` against a crawl's `crawl_id` and `declared`
/// Label names for `crawl.start`, `run.add_seed`, and `run.add_seeds`.
pub(super) fn own_seed(
    crawl_id: CrawlId,
    declared: &[String],
    seed: Seed,
) -> Result<SeedRequest, Error> {
    let has_label = |name: &str| declared.iter().any(|known| known == name);
    match seed.seeded {
        Seeded::Request {
            mut request,
            crawl,
            payload,
        } => {
            if crawl != crawl_id {
                return Err(label_unknown(&request.label, declared.to_vec()));
            }
            request.payload = Some(payload?);
            Ok(SeedRequest::Request(request))
        }
        Seeded::Named(request) => {
            if !has_label(&request.label) {
                return Err(label_unknown(&request.label, declared.to_vec()));
            }
            Ok(SeedRequest::Request(request))
        }
        Seeded::Sitemap {
            sitemap,
            crawls,
            refused,
        } => {
            if let Some(option) = refused {
                return Err(sitemap_option_refused(&sitemap, option));
            }
            let foreign = match &crawls {
                Some(crawls) => sitemap
                    .rules
                    .iter()
                    .zip(crawls)
                    .find_map(|(rule, crawl)| (*crawl != crawl_id).then_some(rule)),
                None => sitemap.rules.iter().find(|rule| !has_label(&rule.label)),
            };
            if let Some(rule) = foreign {
                return Err(label_unknown(&rule.label, declared.to_vec()));
            }
            Ok(SeedRequest::Sitemap(sitemap))
        }
        Seeded::Syndication {
            syndication,
            crawls,
            refused,
        } => {
            if let Some(option) = refused {
                return Err(source_option_refused(
                    "syndication",
                    &syndication.syndication,
                    option,
                ));
            }
            let foreign = match &crawls {
                Some(crawls) => syndication
                    .rules
                    .iter()
                    .zip(crawls)
                    .find_map(|(rule, crawl)| (*crawl != crawl_id).then_some(rule)),
                None => syndication
                    .rules
                    .iter()
                    .find(|rule| !has_label(&rule.label)),
            };
            if let Some(rule) = foreign {
                return Err(label_unknown(&rule.label, declared.to_vec()));
            }
            Ok(SeedRequest::Syndication(syndication))
        }
    }
}

/// The refusal of `option`, a request's, given to the sitemap seed
/// `sitemap`.
fn sitemap_option_refused(sitemap: &SitemapSeed, option: &str) -> Error {
    source_option_refused("sitemap", &sitemap.sitemap, option)
}

fn source_option_refused(kind: &str, url: &str, option: &str) -> Error {
    Error::refused(
        CRAWL_START.name,
        &format!("the {kind} seed `{url}` was given `{option}`, which only a request seed takes"),
        "Give the request options to `Seed::new`'s seeds; a source's entries are each a `GET` of their Label's.",
    )
}

/// What `crawl.start` takes to start a crawl from `seeds`, with no Label,
/// no Dataset and no code-free crawl of its own, or `invalid_params` with
/// no seed.
fn start_params(seeds: Vec<SeedRequest>) -> Result<CrawlStartParams, Error> {
    let Some(seeds) = Seeds::new(seeds) else {
        return Err(Error::refused(
            CRAWL_START.name,
            "a crawl starts from at least one seed",
            "Give `start_crawl` one seed or more.",
        ));
    };
    Ok(CrawlStartParams {
        run_id: None,
        checkpoint: None,
        tags: Tags::default(),
        seeds,
        labels: BTreeMap::new(),
        datasets: Vec::new(),
        extraction: None,
        declaration: None,
        hooks: Vec::new(),
        settings: serde_json::Map::new(),
        project: None,
        limits: Vec::new(),
        timeout: None,
        recording: None,
        recording_bytes: None,
        detached: false,
        group_member: None,
        partitions: None,
    })
}

/// What `crawl.start` takes to start a code-free crawl from `seeds`, each
/// naming its Label by name, before its declaration or extraction is set;
/// a seed holding a [`Label`], of a crawl the program declares, is
/// refused.
fn code_free_params(seeds: Vec<Seed>) -> Result<CrawlStartParams, Error> {
    let mut requests = Vec::with_capacity(seeds.len());
    for seed in seeds {
        let request = match seed.seeded {
            Seeded::Named(request) => SeedRequest::Request(request),
            Seeded::Sitemap {
                sitemap,
                crawls: None,
                refused,
            } => match refused {
                Some(option) => return Err(sitemap_option_refused(&sitemap, option)),
                None => SeedRequest::Sitemap(sitemap),
            },
            Seeded::Syndication {
                syndication,
                crawls: None,
                refused,
            } => match refused {
                Some(option) => {
                    return Err(source_option_refused(
                        "syndication",
                        &syndication.syndication,
                        option,
                    ));
                }
                None => SeedRequest::Syndication(syndication),
            },
            Seeded::Request { .. } | Seeded::Sitemap { .. } | Seeded::Syndication { .. } => {
                return Err(Error::refused(
                    CRAWL_START.name,
                    "a code-free crawl's seed names its Label by name",
                    "Give `Seed::named`, `Seed::named_sitemap` or `Seed::named_syndication` seeds; a `Label` belongs to a `Crawl` the program declares.",
                ));
            }
        };
        requests.push(request);
    }
    start_params(requests)
}

/// The `label_unknown` of `label`, among the Labels `declared`.
fn label_unknown(label: &str, declared: Vec<String>) -> Error {
    Error::of_sdk(
        &LABEL_UNKNOWN,
        &format!("the crawl does not declare the Label `{label}`"),
        "Use a Label this crawl's `crawl.label` returned, or declare it on this crawl.",
        &LabelUnknownDetails {
            label: label.to_owned(),
            declared,
        },
    )
}

/// The `payload_invalid` of a Payload that does not serialize, or of a
/// delivered one that does not read as its Label's type.
fn payload_invalid(error: serde_json::Error) -> Error {
    Error::of_program(Box::new(error), error_code::PAYLOAD_INVALID)
}

/// The attempt `call` delivers on `connection`, of `run`, whose page it
/// reads, and of the crawl `crawl` whose Labels are `declared`, with its
/// request's Payload, `null` when it has none.
///
/// # Errors
///
/// Why its params do not read as this SDK's, which [`params_unread`]
/// refuses.
fn delivered(
    call: &HandlerCall,
    connection: &ClientConnection,
    run: &Run,
    crawl: CrawlId,
    declared: &Arc<[String]>,
) -> Result<Delivered, serde_json::Error> {
    let params: CrawlRequestHandleParams = call.deserialize_params()?;
    Ok(Delivered::new(
        connection.clone(),
        run,
        params,
        crawl,
        Arc::clone(declared),
    ))
}

/// Logs an answer to a Crawl request that did not reach the engine, whose
/// connection has ended: nothing waits for it.
fn sent(answered: Result<(), Error>) {
    if let Err(error) = answered {
        tracing::debug!(
            target: goodfetch_collie_client::logging::CLIENT,
            %error,
            "A Crawl request's answer did not reach the engine: its connection has ended."
        );
    }
}

/// The `invalid_params` of a Crawl request whose params do not read as
/// this SDK's, for `error`.
fn params_unread(error: &serde_json::Error) -> Error {
    Error::refused(
        CRAWL_REQUEST_HANDLE.name,
        &format!("its params do not read as this SDK's: {error}"),
        "Use an engine of this SDK's own version.",
    )
}

/// The `handler_failed` of a handler of the Label `label` that panicked
/// with `panic` (ADR 0109).
fn panicked(label: &str, panic: &(dyn Any + Send)) -> Error {
    let message = panic
        .downcast_ref::<&str>()
        .map(|message| (*message).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic of no message".to_owned());
    Error::of_sdk(
        &HANDLER_FAILED,
        &format!("the handler of the Label `{label}` panicked: {message}"),
        "Fix the handler's panic, or return an error from it instead.",
        &HandlerFailedDetails {
            exception_type: "panic".to_owned(),
            exception_message: message,
            exception_stack: String::new(),
        },
    )
}

impl Foxhound {
    /// Starts a crawl from its seeds, and answers once its Run is started.
    /// The engine then leases each work item to the program's handler as a
    /// `crawl_request.handle` request, and the crawl's Run finishes once
    /// every work item is done, or, with `crawl.keep_alive`, once
    /// `run.finish` lets it and every work item is done. A Run ID works as
    /// `run.start`'s.
    ///
    /// Experimental: outside semver until it is promoted (ADR 0030).
    ///
    /// Awaiting sends it; [`Crawl::serve`] then serves the Run. The crawl's
    /// declarations are checked before anything is sent.
    ///
    /// A code-free crawl, a [`CrawlDeclaration`] or a [`CrawlExtraction`],
    /// starts the same way with no handler: its seeds name their Labels by
    /// name ([`Seed::named`]), the program reads its Datasets by name with
    /// the raw call `dataset.page` ([`Foxhound::call`]), and
    /// [`StartCrawl::detached`] lets its Run outlive the Connection on a
    /// Daemon (ADRs 0093 and 0102).
    ///
    /// ```no_run
    /// use goodfetch_foxhound::{ConnectOptions, Crawl, CrawlContext, Foxhound, Seed};
    ///
    /// # async fn crawl() -> Result<(), goodfetch_foxhound::Error> {
    /// let foxhound = Foxhound::connect(ConnectOptions::default()).await?;
    /// let mut crawl = Crawl::new();
    /// let page = crawl.label::<()>("page")?;
    /// crawl.handle(&page, |_ctx: CrawlContext<()>| async { Ok(()) })?;
    /// let run = foxhound
    ///     .start_crawl(&crawl, [Seed::new("https://shop.test/", &page, ())])
    ///     .await?;
    /// crawl.serve(&run).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Awaiting it fails with `label_unhandled` for a Label with no
    /// handler, `label_unknown` for a seed of another crawl's Label,
    /// `payload_invalid` for a Payload that does not serialize, or that
    /// its Label's schema refuses, naming each issue, `invalid_params`
    /// with no seed, `invalid_params` for a code-free crawl's seed that
    /// holds a [`Label`], and what `crawl.start` fails with, such as
    /// `detach_unsupported` for a detached crawl the program serves.
    ///
    /// With nothing set, a crawl obeys `robots.txt`, keeps one request in
    /// flight per domain (`politeness.domain.concurrency: 1`) and waits at
    /// least one second between starts (`politeness.domain.delay: 1s`);
    /// pressing harder is set explicitly and recorded in the Run report's
    /// `weakened` and a warning (ADR 0086).
    ///
    /// Close the Run on `SIGINT` and `SIGTERM` so the engine checkpoints in-flight
    /// work cleanly instead of losing the process mid-attempt. If a process dies
    /// before closing, leased attempts are marked `handler_lost` and retried on
    /// resume against `crawl.retry.max`; raise `crawl.retry.max` or call
    /// [`CrawlRun::retry_failed`] to retry items that hit the cap.
    pub fn start_crawl(
        &self,
        crawl: impl CrawlTarget,
        seeds: impl IntoIterator<Item = Seed>,
    ) -> StartCrawl {
        StartCrawl::new(self.as_ref(), self.crawl_requests(), crawl, seeds)
    }

    pub(crate) fn start_crawl_from_started(&self, started: target::Started) -> StartCrawl {
        StartCrawl::from_started(self.as_ref(), self.crawl_requests(), started)
    }
}

/// C-SEND-SYNC: a crawl is shared with the futures that serve it, and its
/// Run, its start and its handles move between threads (ADRs 0081 and
/// 0112).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    const fn send_static<T: Send + 'static>() {}
    send_sync_static::<Crawl<'static>>();
    send_sync_static::<CrawlRun>();
    send_sync_static::<CrawlCall>();
    send_sync_static::<EventStream<CrawlCall>>();
    send_sync_static::<Label<()>>();
    send_sync_static::<LabelDeclaration<'static, ()>>();
    send_sync_static::<Dataset<()>>();
    send_sync_static::<Export>();
    send_static::<ExportDataset>();
    send_static::<<ExportDataset as IntoFuture>::IntoFuture>();
    send_sync_static::<ReadOutcomes>();
    send_static::<ReadFailedRequests>();
    send_static::<<ReadFailedRequests as IntoFuture>::IntoFuture>();
    send_static::<RetryFailed>();
    send_static::<<RetryFailed as IntoFuture>::IntoFuture>();
    send_static::<Seed>();
    send_static::<StartCrawl>();
    send_static::<<StartCrawl as IntoFuture>::IntoFuture>();
    send_static::<Enqueue>();
    send_static::<<Enqueue as IntoFuture>::IntoFuture>();
    send_static::<EnqueueLinks>();
    send_static::<<EnqueueLinks as IntoFuture>::IntoFuture>();
    send_static::<LinkPayload<()>>();
    send_sync_static::<HookOn<serde_json::Value>>();
    send_sync_static::<RecordHookOn<serde_json::Value>>();
    send_sync_static::<BeforeRequestContext<serde_json::Value>>();
    send_sync_static::<AfterResponseContext<serde_json::Value>>();
    send_sync_static::<PageHookContext<serde_json::Value>>();
    send_sync_static::<BeforeRecordCommitContext<serde_json::Value>>();
};
