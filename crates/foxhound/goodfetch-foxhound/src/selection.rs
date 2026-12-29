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

    struct FoxhoundDuplexDial(Mutex<Option<DuplexStream>>);

    impl Dial for FoxhoundDuplexDial {
        fn dial(&self) -> Pin<Box<dyn Future<Output = io::Result<Link>> + Send + '_>> {
            let taken = self.0.lock().take();
            Box::pin(async move {
                let duplex =
                    taken.ok_or_else(|| io::Error::other("single-use duplex exhausted"))?;
                let (rx, tx) = tokio::io::split(duplex);
                Ok(Link::new(rx, tx))
            })
        }
    }

    async fn send_json_frame(tx: &mut tokio::io::WriteHalf<DuplexStream>, payload: &Value) {
        let mut encoded = serde_json::to_vec(payload).expect("serialize test JSON-RPC frame");
        encoded.push(b'\n');
        let _ = tx.write_all(&encoded).await;
        let _ = tx.flush().await;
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
        let mut params: HelloParams = serde_json::from_value(json!({
            "protocol_version": PROTOCOL_VERSION,
            "surface": "rust",
            "product_version": "0.1.0",
            "needs": "foxhound",
        }))
        .unwrap();
        params.log_level = Some(engine_log_level());
        ClientConnection::open(
            ConnectionRuntime::driven(tokio::runtime::Handle::current()),
            &Network::in_memory(FoxhoundDuplexDial(Mutex::new(Some(client_end)))),
            &Endpoint::InMemory,
            params,
        )
        .await
        .expect("connect over in-memory duplex")
        .0
    }

    async fn spawn_foxhound_peer(
        max_calls_in_flight: u64,
        mut on_crawl_start: impl FnMut(Value, String) -> Option<Value> + Send + 'static,
    ) -> (ClientConnection, tokio::task::JoinHandle<()>) {
        let (client_end, server_end) = tokio::io::duplex(64 * 1024);
        let peer = tokio::spawn(async move {
            let (rx, mut tx) = tokio::io::split(server_end);
            let mut lines = BufReader::new(rx).lines();
            while let Ok(Some(raw)) = lines.next_line().await {
                let frame: Value = serde_json::from_str(&raw).unwrap();
                let id = frame.get("id").cloned().unwrap_or(Value::Null);
                match frame["method"].as_str() {
                    Some("hello") => {
                        send_json_frame(&mut tx, &hello_reply(&id, max_calls_in_flight)).await;
                    }
                    Some("crawl.start") => {
                        let run_id = frame["params"]["run_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned();
                        if let Some(reply) = on_crawl_start(id, run_id) {
                            send_json_frame(&mut tx, &reply).await;
                        }
                    }
                    Some("engine.info") => {
                        send_json_frame(
                            &mut tx,
                            &json!({"jsonrpc": "2.0", "id": id, "result": {}}),
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        });
        let connection = open_in_memory_connection(client_end).await;
        (connection, peer)
    }

    async fn verify_unpolled_crawl_cancel_is_uncertain(reply_before_cancel: bool) {
        let dispatched_signal = Arc::new(Notify::new());
        let signal = Arc::clone(&dispatched_signal);
        let (connection, peer) = spawn_foxhound_peer(4, move |id, run_id| {
            if reply_before_cancel {
                Some(crawl_started_reply(&id, &run_id))
            } else {
                signal.notify_one();
                None
            }
        })
        .await;

        let mut selection = CrawlSelection::new();
        selection.add(code_free_spec());
        let review = selection.review();
        let cancel = SelectionCancel::new();
        let crawl_requests = Arc::new(CrawlRequests::default());
        let options = StartCrawlSelectionOptions::new().cancel(cancel.clone());

        let mut pending = Box::pin(dispatch_crawls(
            review.planned(),
            &connection,
            &crawl_requests,
            &options,
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(pending.as_mut().poll(&mut cx), Poll::Pending));

        if reply_before_cancel {
            connection
                .call::<Value>("engine.info", &json!({}))
                .await
                .expect("barrier RPC succeeds");
        } else {
            dispatched_signal.notified().await;
        }
        cancel.cancel();

        let outcomes = pending.await;
        assert_eq!(outcomes.len(), 1);
        assert!(
            matches!(
                &outcomes[0],
                StartCrawlOutcome::Uncertain { position: 0, .. }
            ),
            "reply_before_cancel={reply_before_cancel} must yield Uncertain, got {:?}",
            outcomes[0]
        );
        drop(connection);
        peer.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_after_dispatch_without_caller_poll_and_after_reply_yields_uncertain() {
        verify_unpolled_crawl_cancel_is_uncertain(false).await;
        verify_unpolled_crawl_cancel_is_uncertain(true).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancel_races_semaphore_wait_queue_wait_and_in_flight_crawl_start() {
        let crawl_starts_sent: Arc<Mutex<Vec<String>>> = Arc::default();
        let second_arrived = Arc::new(Notify::new());
        let peer_sent = Arc::clone(&crawl_starts_sent);
        let peer_notify = Arc::clone(&second_arrived);
        let mut start_count = 0usize;
        let (connection, peer) = spawn_foxhound_peer(1, move |id, run_id| {
            peer_sent.lock().push(run_id.clone());
            start_count += 1;
            if start_count == 1 {
                Some(crawl_started_reply(&id, &run_id))
            } else {
                peer_notify.notify_one();
                None
            }
        })
        .await;

        let mut selection = CrawlSelection::new();
        for _ in 0..4 {
            selection.add(code_free_spec());
        }
        let review = selection.review();
        let cancel = SelectionCancel::new();
        let third_authorized = Arc::new(Notify::new());
        let auth_count = Arc::new(Mutex::new(0usize));

        let cancel_trigger = cancel.clone();
        let wait_second = Arc::clone(&second_arrived);
        let wait_third = Arc::clone(&third_authorized);
        let cancel_task = tokio::spawn(async move {
            let _ = tokio::join!(wait_second.notified(), wait_third.notified());
            cancel_trigger.cancel();
        });

        let crawl_requests = Arc::new(CrawlRequests::default());
        let notify_on_third = Arc::clone(&third_authorized);
        let outcomes = dispatch_crawls(
            review.planned(),
            &connection,
            &crawl_requests,
            &StartCrawlSelectionOptions::new()
                .max_concurrency(2)
                .cancel(cancel)
                .authorize(move |_| {
                    let mut count = auth_count.lock();
                    let seen = *count;
                    *count += 1;
                    drop(count);
                    if seen == 2 {
                        notify_on_third.notify_one();
                    }
                    DispatchDecision::allow()
                }),
        )
        .await;
        cancel_task.await.unwrap();

        let counts = outcomes
            .iter()
            .fold((0, 0, 0), |(st, unc, uns), item| match item {
                StartCrawlOutcome::Started { .. } => (st + 1, unc, uns),
                StartCrawlOutcome::Uncertain { .. } => (st, unc + 1, uns),
                StartCrawlOutcome::Unsent {
                    reason: UnsentReason::Cancelled,
                    ..
                } => (st, unc, uns + 1),
                _ => (st, unc, uns),
            });
        assert_eq!(outcomes.len(), 4);
        assert_eq!(
            counts,
            (1, 1, 2),
            "expected 1 started, 1 uncertain in-flight, 2 unsent cancelled; got {outcomes:?}"
        );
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
                    "hello" => send_json_frame(&mut writer, &hello_reply(&id, 4)).await,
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
                                send_json_frame(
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

    #[test]
    fn foxhound_pre_send_validation_errors_classify_as_unsent_invalid_input() {
        use goodfetch_collie_client::{StartFailureKind, classify_start_error};
        use goodfetch_protocol::foxhound::error_code;

        use crate::Crawl;

        struct FailingPayload;
        impl serde::Serialize for FailingPayload {
            fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
                Err(serde::ser::Error::custom("cannot serialize"))
            }
        }
        impl<'de> serde::Deserialize<'de> for FailingPayload {
            fn deserialize<D: serde::Deserializer<'de>>(_d: D) -> Result<Self, D::Error> {
                Ok(Self)
            }
        }

        // 1. Unhandled Label (`label_unhandled`) produced before crawl.start is sent.
        let mut crawl = Crawl::new();
        let handled = crawl.label::<()>("handled").expect("declare handled label");
        crawl
            .handle(&handled, |_| async { Ok(()) })
            .expect("attach handler");
        let _unhandled = crawl
            .label::<()>("unhandled")
            .expect("declare unhandled label");
        let unhandled_err =
            SelectedCrawlSpec::new(&crawl, [Seed::new("https://example.test/", &handled, ())])
                .unwrap_err();
        assert_eq!(unhandled_err.code(), error_code::LABEL_UNHANDLED);
        assert!(matches!(
            classify_start_error(&unhandled_err, false),
            StartFailureKind::Unsent(UnsentReason::InvalidInput)
        ));

        // 2. Unknown Label (`label_unknown`) from another crawl.
        let mut other = Crawl::new();
        let foreign = other.label::<()>("foreign").expect("declare foreign label");
        let unknown_err = crawl.handle(&foreign, |_| async { Ok(()) }).unwrap_err();
        assert_eq!(unknown_err.code(), error_code::LABEL_UNKNOWN);
        assert!(matches!(
            classify_start_error(&unknown_err, false),
            StartFailureKind::Unsent(UnsentReason::InvalidInput)
        ));

        // 3. Local Payload refusal (`payload_invalid`) on pre-send serialization.
        let mut payload_crawl = Crawl::new();
        let payload_label = payload_crawl
            .label::<FailingPayload>("with-payload")
            .expect("declare payload label");
        payload_crawl
            .handle(&payload_label, |_| async { Ok(()) })
            .expect("attach handler");
        let payload_err = SelectedCrawlSpec::new(
            &payload_crawl,
            [Seed::new(
                "https://example.test/",
                &payload_label,
                FailingPayload,
            )],
        )
        .unwrap_err();
        assert_eq!(payload_err.code(), error_code::PAYLOAD_INVALID);
        assert!(matches!(
            classify_start_error(&payload_err, false),
            StartFailureKind::Unsent(UnsentReason::InvalidInput)
        ));
    }
}
