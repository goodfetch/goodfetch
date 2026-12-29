//! Review and start of a selection of independent crawl Runs (`crawl.start`,
//! ADR 0081, #4832).
//!
//! Mirrors [`goodfetch_collie_client::RunSelection`] for Foxhound crawls:
//! pre-assigns distinct 26-character lowercase Crockford Base32 ULID [`RunId`]s
//! per position, snapshots `(selection_id, revision)` in
//! [`CrawlSelectionReview`] so any mutation rejects stale reviews unsent with
//! zero wire calls, preserves `detached` eligibility on code-free crawls,
//! isolates per-entry `settings`, `tags`, `limits`, `credentials`,
//! `session_name`, and `effect_approvals`, rechecks authorization right before
//! dispatch, and suppresses automatic transport replay (`no_resend`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use goodfetch_collie_client::{
    ClientConnection, DispatchDecision, DispatchEvidence, Error, Limits, PlannedEntry,
    SelectionCancel, SelectionCore, StartOutcome, dispatch_planned_starts, verify_review_header,
};
use goodfetch_protocol::foxhound::crawl::CrawlStartParams;
use goodfetch_protocol::run::{Recording, RunId, Tags};

use crate::crawl::{CrawlId, StartCrawl, target};
use crate::crawl_requests::CrawlRequests;
use crate::settings::Settings;
use crate::{CrawlRun, CrawlTarget, Foxhound, Seed};

/// Isolated configuration for one independent crawl Run inside a
/// [`CrawlSelection`].
#[derive(Clone, Debug)]
pub struct SelectedCrawlSpec {
    pub(crate) crawl_id: CrawlId,
    pub(crate) declared: Vec<String>,
    pub(crate) params: CrawlStartParams,
    /// Optional human-readable label displayed during review.
    pub label: Option<String>,
    /// Whether the crawl Run outlives the Connection (`detached` on a Daemon).
    pub detached: bool,
    /// Optional Checkpoint path on the engine's machine.
    pub checkpoint: Option<String>,
    /// Tags carried by this crawl Run.
    pub tags: Tags,
    /// Limits applied to this crawl Run.
    pub limits: Limits,
    /// Isolated per-Run settings.
    pub settings: Settings,
    /// Optional Response recording mode and path.
    pub recording: Option<Recording>,
    /// Run lifetime timeout: `None` inherits `timeout.run`, `Some(None)` sets
    /// `no_timeout()`, and `Some(Some(d))` sets `timeout(d)`.
    pub timeout: Option<Option<Duration>>,
    /// Isolated Session name bound to this entry.
    pub session_name: Option<String>,
    /// Isolated per-entry credential bindings or references.
    pub credentials: BTreeMap<String, String>,
    /// Isolated set of approved Effect names/scopes for this entry.
    pub effect_approvals: BTreeSet<String>,
}

impl SelectedCrawlSpec {
    /// Builds an isolated crawl entry from `crawl` (`&Crawl`,
    /// `CrawlDeclaration`, or `CrawlExtraction`) and `seeds`.
    ///
    /// # Errors
    ///
    /// Returns the same local validation error `start_crawl` would raise (for
    /// example, empty seeds or an unknown Label).
    pub fn new(
        crawl: impl CrawlTarget,
        seeds: impl IntoIterator<Item = Seed>,
    ) -> Result<Self, Error> {
        let target::Started {
            id,
            declared,
            params,
        } = target::Parts::parts(crawl, seeds.into_iter().collect());
        let params = params?;
        Ok(Self {
            crawl_id: id,
            declared,
            params,
            label: None,
            detached: false,
            checkpoint: None,
            tags: Tags::default(),
            limits: Limits::new(),
            settings: Settings::new(),
            recording: None,
            timeout: None,
            session_name: None,
            credentials: BTreeMap::new(),
            effect_approvals: BTreeSet::new(),
        })
    }

    /// Sets a review display label for this entry.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    /// Preserves `detached` eligibility on `crawl.start`.
    #[must_use]
    pub fn detached(mut self, detached: bool) -> Self {
        self.detached = detached;
        self
    }

    /// Sets the Checkpoint path to resume from on the engine's machine.
    #[must_use]
    pub fn checkpoint(mut self, path: impl Into<String>) -> Self {
        self.checkpoint = Some(path.into());
        self
    }

    /// Sets the crawl Run's tags.
    #[must_use]
    pub fn tags(mut self, tags: Tags) -> Self {
        self.tags = tags;
        self
    }

    /// Sets the crawl Run's Limits.
    #[must_use]
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Sets the crawl Run's isolated settings.
    #[must_use]
    pub fn settings(mut self, settings: Settings) -> Self {
        self.settings = settings;
        self
    }

    /// Sets the Response recording for this crawl Run.
    #[must_use]
    pub fn recording(mut self, recording: Recording) -> Self {
        self.recording = Some(recording);
        self
    }

    /// Bounds how long the crawl Run may last (`timeout.run`).
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(Some(timeout));
        self
    }

    /// Lets the crawl Run last as long as it takes (`timeout: null`).
    #[must_use]
    pub fn no_timeout(mut self) -> Self {
        self.timeout = Some(None);
        self
    }

    /// Binds an isolated Session name to this entry.
    #[must_use]
    pub fn session_name(mut self, session_name: impl Into<String>) -> Self {
        self.session_name = Some(session_name.into());
        self
    }

    /// Sets the isolated credentials map and inserts one binding if desired.
    #[must_use]
    pub fn credentials(mut self, credentials: BTreeMap<String, String>) -> Self {
        self.credentials = credentials;
        self
    }

    /// Inserts one isolated credential binding on this entry.
    #[must_use]
    pub fn credential(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.credentials.insert(key.into(), value.into());
        self
    }

    /// Replaces the isolated set of approved Effects for this entry.
    #[must_use]
    pub fn effect_approvals(
        mut self,
        approvals: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.effect_approvals = approvals.into_iter().map(Into::into).collect();
        self
    }

    /// Approves one Effect identifier/scope for this entry.
    #[must_use]
    pub fn approve_effect(mut self, effect: impl Into<String>) -> Self {
        self.effect_approvals.insert(effect.into());
        self
    }

    pub(crate) fn to_started(&self) -> target::Started {
        target::Started {
            id: self.crawl_id,
            declared: self.declared.clone(),
            params: Ok(self.params.clone()),
        }
    }
}

/// One selected crawl Run snapshot inside a [`CrawlSelectionReview`].
#[derive(Clone, Debug)]
pub struct PlannedCrawl {
    /// Zero-based position in the [`CrawlSelection`] when reviewed.
    pub position: usize,
    /// Distinct pre-assigned [`RunId`] shown before dispatch.
    pub run_id: RunId,
    /// Isolated crawl specification snapshotted at review time.
    pub spec: SelectedCrawlSpec,
}

impl PlannedEntry for PlannedCrawl {
    fn position(&self) -> usize {
        self.position
    }

    fn run_id(&self) -> &RunId {
        &self.run_id
    }
}

/// Immutable review snapshot of the selected entries in a [`CrawlSelection`].
#[derive(Clone, Debug)]
pub struct CrawlSelectionReview {
    selection_id: String,
    revision: u64,
    planned: Vec<PlannedCrawl>,
}

impl CrawlSelectionReview {
    /// Identifier of the [`CrawlSelection`] this review came from.
    #[must_use]
    pub fn selection_id(&self) -> &str {
        &self.selection_id
    }

    /// Revision of the [`CrawlSelection`] when this review was created.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Selected entries in position order, each with its distinct planned
    /// [`RunId`] and isolated [`SelectedCrawlSpec`].
    #[must_use]
    pub fn planned(&self) -> &[PlannedCrawl] {
        &self.planned
    }

    /// Number of selected entries in this review.
    #[must_use]
    pub fn len(&self) -> usize {
        self.planned.len()
    }

    /// Whether zero entries are selected in this review.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.planned.is_empty()
    }
}

/// Editable selection of independent Foxhound crawl Runs reviewed before
/// dispatch (ADR 0081).
#[derive(Clone, Debug, Default)]
pub struct CrawlSelection {
    core: SelectionCore<SelectedCrawlSpec>,
}

goodfetch_collie_client::__impl_selection_core!(CrawlSelection, SelectedCrawlSpec);

impl CrawlSelection {
    /// Snapshots all currently selected crawl entries with
    /// `(selection_id, revision)` and their distinct planned [`RunId`]s.
    #[must_use]
    pub fn review(&self) -> CrawlSelectionReview {
        let planned = self
            .core
            .selected_entries()
            .map(|(position, run_id, spec)| PlannedCrawl {
                position,
                run_id: run_id.clone(),
                spec: spec.clone(),
            })
            .collect();
        CrawlSelectionReview {
            selection_id: self.core.selection_id().to_owned(),
            revision: self.core.revision(),
            planned,
        }
    }

    /// Checks that `review` matches this selection's `(selection_id, revision)`
    /// and carries distinct planned Run IDs.
    ///
    /// # Errors
    ///
    /// `invalid_params` when `review` is stale, from another selection, or
    /// contains duplicate planned Run IDs.
    pub fn verify_review(&self, review: &CrawlSelectionReview) -> Result<(), Error> {
        verify_review_header(
            self.core.selection_id(),
            self.core.revision(),
            &review.selection_id,
            review.revision,
            review.planned.iter().map(|entry| &entry.run_id),
        )
    }

    /// Starts every selected crawl Run in `review` over `foxhound` with
    /// automatic transport replay suppressed (`no_resend`).
    ///
    /// # Errors
    ///
    /// `invalid_params` (with zero wire calls) if `review` is stale or does not
    /// belong to this selection.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future drops every pending `crawl.start` future
    /// (unqueuing unsent calls and sending `$/cancel` for dispatched calls)
    /// and discards already-started [`CrawlRun`] handles; inspect the planned
    /// Run IDs from `review` to reconcile. Use
    /// [`StartCrawlSelectionOptions::cancel`] to cancel cooperatively and
    /// retain every per-entry outcome.
    pub async fn start(
        &self,
        review: &CrawlSelectionReview,
        foxhound: &Foxhound,
        options: StartCrawlSelectionOptions,
    ) -> Result<Vec<StartCrawlOutcome>, Error> {
        self.verify_review(review)?;
        Ok(dispatch_crawls(
            &review.planned,
            foxhound.as_ref(),
            foxhound.crawl_requests(),
            &options,
        )
        .await)
    }
}

type CrawlAuthorizeHook = Arc<dyn Fn(&PlannedCrawl) -> DispatchDecision + Send + Sync>;

/// Options governing dispatch of a reviewed [`CrawlSelection`].
#[derive(Clone)]
pub struct StartCrawlSelectionOptions {
    /// Maximum number of `crawl.start` calls dispatched concurrently (default
    /// `1`).
    pub max_concurrency: usize,
    /// Cooperative cancellation handle.
    pub cancel: Option<SelectionCancel>,
    /// Optional client-side wait/dispatch timeout for each `crawl.start` call.
    pub dispatch_timeout: Option<Duration>,
    authorize: Option<CrawlAuthorizeHook>,
}

impl Default for StartCrawlSelectionOptions {
    fn default() -> Self {
        Self {
            max_concurrency: 1,
            cancel: None,
            dispatch_timeout: None,
            authorize: None,
        }
    }
}

impl fmt::Debug for StartCrawlSelectionOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StartCrawlSelectionOptions")
            .field("max_concurrency", &self.max_concurrency)
            .field("cancel", &self.cancel)
            .field("dispatch_timeout", &self.dispatch_timeout)
            .field("has_authorize", &self.authorize.is_some())
            .finish()
    }
}

impl StartCrawlSelectionOptions {
    /// Creates default start options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets maximum concurrent `crawl.start` calls (`0` is clamped to `1`).
    #[must_use]
    pub fn max_concurrency(mut self, max_concurrency: usize) -> Self {
        self.max_concurrency = max_concurrency.max(1);
        self
    }

    /// Attaches a cooperative cancellation handle.
    #[must_use]
    pub fn cancel(mut self, cancel: SelectionCancel) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Bounds the client wait for each `crawl.start` call.
    #[must_use]
    pub fn dispatch_timeout(mut self, timeout: Duration) -> Self {
        self.dispatch_timeout = Some(timeout);
        self
    }

    /// Registers a pre-dispatch authorization and Effect-approval recheck hook.
    #[must_use]
    pub fn authorize<F>(mut self, authorize: F) -> Self
    where
        F: Fn(&PlannedCrawl) -> DispatchDecision + Send + Sync + 'static,
    {
        self.authorize = Some(Arc::new(authorize));
        self
    }

    pub(crate) fn check_authorize(&self, planned: &PlannedCrawl) -> DispatchDecision {
        match &self.authorize {
            Some(hook) => hook(planned),
            None => DispatchDecision::Allow,
        }
    }
}

/// Independent per-entry outcome reported by starting a reviewed
/// [`CrawlSelection`].
pub type StartCrawlOutcome = StartOutcome<CrawlRun>;

fn open_planned_crawl(
    planned: &PlannedCrawl,
    connection: &ClientConnection,
    crawl_requests: &Arc<CrawlRequests>,
    dispatch_timeout: Option<Duration>,
    dispatched: DispatchEvidence,
) -> StartCrawl {
    let mut builder =
        StartCrawl::from_started(connection, crawl_requests, planned.spec.to_started())
            .run_id(&planned.run_id)
            .tags(planned.spec.tags.clone())
            .limits(planned.spec.limits.clone())
            .settings(planned.spec.settings.clone())
            .no_resend()
            .dispatch_evidence(dispatched);
    if planned.spec.detached {
        builder = builder.detached();
    }
    if let Some(checkpoint) = &planned.spec.checkpoint {
        builder = builder.checkpoint(checkpoint.clone());
    }
    if let Some(recording) = &planned.spec.recording {
        builder = builder.recording(recording.clone());
    }
    match planned.spec.timeout {
        Some(Some(timeout)) => builder = builder.timeout(timeout),
        Some(None) => builder = builder.no_timeout(),
        None => {}
    }
    if let Some(timeout) = dispatch_timeout {
        builder = builder.dispatch_timeout(timeout);
    }
    builder
}

async fn dispatch_crawls(
    planned: &[PlannedCrawl],
    connection: &ClientConnection,
    crawl_requests: &Arc<CrawlRequests>,
    options: &StartCrawlSelectionOptions,
) -> Vec<StartCrawlOutcome> {
    dispatch_planned_starts(
        planned,
        options.max_concurrency,
        options.cancel.as_ref(),
        |entry| options.check_authorize(entry),
        |entry, dispatched| {
            open_planned_crawl(
                entry,
                connection,
                crawl_requests,
                options.dispatch_timeout,
                dispatched,
            )
        },
    )
    .await
}

/// C-SEND-SYNC: crawl selection types move across threads freely (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<SelectedCrawlSpec>();
    send_sync_static::<PlannedCrawl>();
    send_sync_static::<CrawlSelectionReview>();
    send_sync_static::<CrawlSelection>();
    send_sync_static::<StartCrawlSelectionOptions>();
    send_sync_static::<StartCrawlOutcome>();
};

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests drive an in-memory JSON-RPC mock peer on tokio::test"
)]
mod tests {
    use std::collections::BTreeMap;
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Waker};

    use goodfetch_collie_client::logging::engine_log_level;
    use goodfetch_collie_client::transport::{Dial, Endpoint, Link, Network};
    use goodfetch_collie_client::{
        ClientConnection, ConnectionRuntime, DispatchDecision, SelectionCancel, UnsentReason,
    };
    use goodfetch_protocol::catalog::PROTOCOL_VERSION;
    use goodfetch_protocol::connection::HelloParams;
    use goodfetch_protocol::foxhound::crawl::{CrawlExtraction, ExtractionFollow};
    use goodfetch_protocol::foxhound::declaration::ExtractionFields;
    use goodfetch_protocol::page::{Asked, FormatsRequest, MarkdownFormat};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
    use tokio::sync::Notify;

    use super::{
        CrawlSelection, SelectedCrawlSpec, StartCrawlOutcome, StartCrawlSelectionOptions,
        dispatch_crawls,
    };
    use crate::Seed;
    use crate::crawl_requests::CrawlRequests;
    use crate::sync::Mutex;

    struct OnceDial(Mutex<Option<DuplexStream>>);

    impl Dial for OnceDial {
        fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
            let stream = self.0.lock().take();
            Box::pin(async move {
                let stream = stream.ok_or_else(|| io::Error::other("dialed more than once"))?;
                let (reader, writer) = tokio::io::split(stream);
                Ok(Link::new(reader, writer))
            })
        }
    }

    async fn write_line(writer: &mut tokio::io::WriteHalf<DuplexStream>, reply: &Value) {
        let mut raw = serde_json::to_vec(reply).unwrap();
        raw.push(b'\n');
        let _ = writer.write_all(&raw).await;
        let _ = writer.flush().await;
    }

    fn code_free_spec() -> SelectedCrawlSpec {
        let extraction = CrawlExtraction {
            formats: FormatsRequest {
                markdown: Some(MarkdownFormat::Asked(Asked)),
                ..FormatsRequest::default()
            },
            follow: ExtractionFollow::default(),
            fields: ExtractionFields::default(),
        };
        SelectedCrawlSpec::new(
            extraction,
            [Seed::named("https://example.test/start", "page")],
        )
        .expect("valid code-free crawl spec")
        .detached(true)
    }

    #[test]
    fn setters_bump_revision_and_invalidate_review() {
        let mut selection = CrawlSelection::new();
        let pos = selection.add(code_free_spec());
        let before_creds = selection.review();
        selection
            .set_credentials(pos, BTreeMap::from([("k".to_owned(), "v".to_owned())]))
            .expect("valid position");
        assert!(selection.verify_review(&before_creds).is_err());

        let before_session = selection.review();
        selection
            .set_session_name(pos, Some("sess-crawl".to_owned()))
            .expect("valid position");
        assert!(selection.verify_review(&before_session).is_err());

        let fresh = selection.review();
        assert_eq!(
            fresh.planned()[0].spec.session_name.as_deref(),
            Some("sess-crawl")
        );
        assert_eq!(
            fresh.planned()[0]
                .spec
                .credentials
                .get("k")
                .map(String::as_str),
            Some("v")
        );
    }

    fn hello_reply(id: &Value, max_calls_in_flight: u64) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocol_version": PROTOCOL_VERSION,
                "product": "foxhound",
                "product_version": "0.1.0",
                "engine_instance": "test-engine",
                "max_calls_in_flight": max_calls_in_flight,
            }
        })
    }

    fn crawl_started_reply(id: &Value, run_id: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "run_id": run_id,
                "lifecycle": "running",
                "started_as": "new",
                "needs": "foxhound",
            }
        })
    }

    async fn open_in_memory_connection(client_end: DuplexStream) -> ClientConnection {
        let dial = OnceDial(Mutex::new(Some(client_end)));
        let mut hello: HelloParams = serde_json::from_value(json!({
            "protocol_version": PROTOCOL_VERSION,
            "surface": "rust",
            "product_version": "0.1.0",
            "needs": "foxhound",
        }))
        .unwrap();
        hello.log_level = Some(engine_log_level());
        let (connection, _) = ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::in_memory(dial),
            &Endpoint::InMemory,
            hello,
        )
        .await
        .expect("connect over in-memory duplex");
        connection
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_after_dispatch_without_caller_poll_and_after_reply_yields_uncertain() {
        // Case 1: cancel after RPC actor dispatches `crawl.start` onto the wire
        // without polling the caller future in between (reply held open).
        {
            let (client_end, server_end) = tokio::io::duplex(64 * 1024);
            let start_arrived = Arc::new(Notify::new());
            let peer_arrived = Arc::clone(&start_arrived);
            let peer = tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(server_end);
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    let method = msg["method"].as_str().unwrap_or("");
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match method {
                        "hello" => write_line(&mut writer, &hello_reply(&id, 4)).await,
                        "crawl.start" => {
                            peer_arrived.notify_one();
                        }
                        _ => {}
                    }
                }
            });

            let connection = open_in_memory_connection(client_end).await;
            let mut selection = CrawlSelection::new();
            selection.add(code_free_spec());
            let review = selection.review();
            let cancel = SelectionCancel::new();
            let crawl_requests = Arc::new(CrawlRequests::default());
            let options = StartCrawlSelectionOptions::new().cancel(cancel.clone());

            let mut start_fut = Box::pin(dispatch_crawls(
                review.planned(),
                &connection,
                &crawl_requests,
                &options,
            ));
            let mut noop_cx = Context::from_waker(Waker::noop());
            assert!(
                matches!(start_fut.as_mut().poll(&mut noop_cx), Poll::Pending),
                "first poll submits crawl.start and suspends"
            );

            start_arrived.notified().await;
            cancel.cancel();

            let outcomes = start_fut.await;
            assert_eq!(outcomes.len(), 1);
            assert!(
                matches!(
                    &outcomes[0],
                    StartCrawlOutcome::Uncertain { position: 0, .. }
                ),
                "dispatched crawl start cancelled without caller poll must be Uncertain, got {:?}",
                outcomes[0]
            );

            drop(connection);
            peer.abort();
        }

        // Case 2: engine already replied (and RPC actor removed Pending/Permit) before
        // biased `SelectionCancel::race` drops the unpolled caller future.
        {
            let (client_end, server_end) = tokio::io::duplex(64 * 1024);
            let peer = tokio::spawn(async move {
                let (reader, mut writer) = tokio::io::split(server_end);
                let mut lines = BufReader::new(reader).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let msg: Value = serde_json::from_str(&line).unwrap();
                    let method = msg["method"].as_str().unwrap_or("");
                    let id = msg.get("id").cloned().unwrap_or(Value::Null);
                    match method {
                        "hello" => write_line(&mut writer, &hello_reply(&id, 4)).await,
                        "crawl.start" => {
                            let run_id = msg["params"]["run_id"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            write_line(&mut writer, &crawl_started_reply(&id, &run_id)).await;
                        }
                        "engine.info" => {
                            write_line(
                                &mut writer,
                                &json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                            )
                            .await;
                        }
                        _ => {}
                    }
                }
            });

            let connection = open_in_memory_connection(client_end).await;
            let mut selection = CrawlSelection::new();
            selection.add(code_free_spec());
            let review = selection.review();
            let cancel = SelectionCancel::new();
            let crawl_requests = Arc::new(CrawlRequests::default());
            let options = StartCrawlSelectionOptions::new().cancel(cancel.clone());

            let mut start_fut = Box::pin(dispatch_crawls(
                review.planned(),
                &connection,
                &crawl_requests,
                &options,
            ));
            let mut noop_cx = Context::from_waker(Waker::noop());
            assert!(
                matches!(start_fut.as_mut().poll(&mut noop_cx), Poll::Pending),
                "first poll submits crawl.start and suspends"
            );

            connection
                .call::<Value>("engine.info", &json!({}))
                .await
                .expect("sync barrier call succeeds");
            cancel.cancel();

            let outcomes = start_fut.await;
            assert_eq!(outcomes.len(), 1);
            assert!(
                matches!(
                    &outcomes[0],
                    StartCrawlOutcome::Uncertain { position: 0, .. }
                ),
                "already-answered crawl start dropped by biased cancel must be Uncertain, got {:?}",
                outcomes[0]
            );

            drop(connection);
            peer.abort();
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_races_semaphore_wait_queue_wait_and_in_flight_crawl_start() {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let crawl_starts_sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let second_arrived = Arc::new(Notify::new());

        let peer_sent = Arc::clone(&crawl_starts_sent);
        let peer_notify = Arc::clone(&second_arrived);
        let peer = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server_end);
            let mut lines = BufReader::new(reader).lines();
            let mut start_count = 0usize;
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match method {
                    "hello" => write_line(&mut writer, &hello_reply(&id, 1)).await,
                    "crawl.start" => {
                        let run_id = msg["params"]["run_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        peer_sent.lock().push(run_id.clone());
                        start_count += 1;
                        if start_count == 1 {
                            write_line(&mut writer, &crawl_started_reply(&id, &run_id)).await;
                        } else {
                            // Hold the single max_calls_in_flight=1 slot open.
                            peer_notify.notify_one();
                        }
                    }
                    _ => {}
                }
            }
        });

        let connection = open_in_memory_connection(client_end).await;

        let mut selection = CrawlSelection::new();
        for _ in 0..4 {
            selection.add(code_free_spec());
        }
        let review = selection.review();
        let cancel = SelectionCancel::new();
        let third_authorized = Arc::new(Notify::new());
        let auth_count = Arc::new(AtomicUsize::new(0));

        let cancel_trigger = cancel.clone();
        let wait_second = Arc::clone(&second_arrived);
        let wait_third = Arc::clone(&third_authorized);
        let trigger = tokio::spawn(async move {
            // Wait deterministically until entry 2 is in-flight on the wire and entry 3
            // has acquired the freed semaphore slot (submitting synchronously into the
            // max_calls_in_flight=1 queue while entry 4 waits on max_concurrency=2).
            tokio::join!(wait_second.notified(), wait_third.notified());
            cancel_trigger.cancel();
        });

        let crawl_requests = Arc::new(CrawlRequests::default());
        let auth_notify = Arc::clone(&third_authorized);
        let outcomes = dispatch_crawls(
            review.planned(),
            &connection,
            &crawl_requests,
            &StartCrawlSelectionOptions::new()
                .max_concurrency(2)
                .cancel(cancel)
                .authorize(move |_| {
                    if auth_count.fetch_add(1, Ordering::AcqRel) + 1 == 3 {
                        auth_notify.notify_one();
                    }
                    DispatchDecision::allow()
                }),
        )
        .await;
        trigger.await.unwrap();

        assert_eq!(outcomes.len(), 4);
        let started = outcomes
            .iter()
            .filter(|o| matches!(o, StartCrawlOutcome::Started { .. }))
            .count();
        let uncertain = outcomes
            .iter()
            .filter(|o| matches!(o, StartCrawlOutcome::Uncertain { .. }))
            .count();
        let unsent_cancelled = outcomes
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    StartCrawlOutcome::Unsent {
                        reason: UnsentReason::Cancelled,
                        ..
                    }
                )
            })
            .count();
        assert_eq!(
            (started, uncertain, unsent_cancelled),
            (1, 1, 2),
            "expected 1 started, 1 uncertain in-flight, 2 unsent cancelled; got {outcomes:?}"
        );
        // Only 2 crawl.start requests were ever written to the wire.
        assert_eq!(crawl_starts_sent.lock().len(), 2);

        drop(connection);
        peer.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_dispatch_honors_max_concurrency_authorize_and_detached() {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let seen: Arc<Mutex<Vec<(String, bool)>>> = Arc::default();
        let peer_seen = Arc::clone(&seen);

        let peer = tokio::spawn(async move {
            let (reader, mut writer) = tokio::io::split(server_end);
            let mut lines = BufReader::new(reader).lines();
            let mut held: Vec<(Value, String)> = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let msg: Value = serde_json::from_str(&line).unwrap();
                let method = msg["method"].as_str().unwrap_or("");
                let id = msg.get("id").cloned().unwrap_or(Value::Null);
                match method {
                    "hello" => write_line(&mut writer, &hello_reply(&id, 4)).await,
                    "crawl.start" => {
                        let run_id = msg["params"]["run_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        let detached = msg["params"]["detached"].as_bool().unwrap_or(false);
                        peer_seen.lock().push((run_id.clone(), detached));
                        // Hold the first crawl.start until a second arrives concurrently.
                        held.push((id, run_id));
                        if held.len() == 2 {
                            for (held_id, held_run_id) in held.drain(..) {
                                write_line(
                                    &mut writer,
                                    &crawl_started_reply(&held_id, &held_run_id),
                                )
                                .await;
                            }
                        }
                    }
                    _ => {}
                }
            }
        });

        let connection = open_in_memory_connection(client_end).await;

        let mut selection = CrawlSelection::new();
        selection.add(code_free_spec().label("allow-0"));
        selection.add(code_free_spec().label("allow-1"));
        selection.add(code_free_spec().label("deny-2"));
        let review = selection.review();
        let denied_id = review.planned()[2].run_id.as_str().to_owned();

        let crawl_requests = Arc::new(CrawlRequests::default());
        let outcomes = dispatch_crawls(
            review.planned(),
            &connection,
            &crawl_requests,
            &StartCrawlSelectionOptions::new()
                .max_concurrency(2)
                .dispatch_timeout(std::time::Duration::from_secs(2))
                .authorize(|planned| {
                    if planned.spec.label.as_deref() == Some("deny-2") {
                        DispatchDecision::permission_revoked("revoked before crawl dispatch")
                    } else {
                        DispatchDecision::allow()
                    }
                }),
        )
        .await;

        assert_eq!(outcomes.len(), 3);
        assert!(matches!(
            &outcomes[0],
            StartCrawlOutcome::Started { position: 0, .. }
        ));
        assert!(matches!(
            &outcomes[1],
            StartCrawlOutcome::Started { position: 1, .. }
        ));
        assert!(matches!(
            &outcomes[2],
            StartCrawlOutcome::Unsent {
                position: 2,
                reason: UnsentReason::PermissionRevoked { .. },
                error: None,
                ..
            }
        ));

        let sent = seen.lock().clone();
        assert_eq!(sent.len(), 2, "denied crawl must not be sent: {sent:?}");
        assert!(
            sent.iter()
                .all(|(id, detached)| id != &denied_id && *detached)
        );

        drop(outcomes);
        drop(connection);
        peer.abort();
    }
}
