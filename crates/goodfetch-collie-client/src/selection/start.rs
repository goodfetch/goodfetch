//! Dispatch and outcome classification for a reviewed [`RunSelection`]
//! (ADR 0081, #4832).
//!
//! Rechecks permission and every Effect approval right when each entry becomes
//! eligible (after any `max_concurrency` wait), suppresses automatic transport
//! replay (`no_resend`) so lost replies preserve explicit uncertainty without
//! resubmission, and keeps unsent planned Run IDs strictly distinct from proof
//! of acceptance.

use std::fmt;
use std::future::IntoFuture;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use goodfetch_protocol::connection::WaitedFor;
use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::run::{CatalogTarget, RunId};
use tokio::sync::Semaphore;

use super::plan::{PlannedRun, RunSelection, SelectedRunKind, SelectionReview};
use crate::connection::ClientConnection;
use crate::connection_type::Connection;
use crate::error::Error;
use crate::generated::handles::Run;
use crate::handlerless::HandlerlessStart;
use crate::run::{DispatchEvidence, Start};
use crate::selection::{SelectionCancel, is_cancelled, race_cancel};

/// Why a planned Run was never sent to the engine; its planned [`RunId`] is
/// strictly distinct from proof of acceptance (ADR 0081).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnsentReason {
    /// Cooperative cancellation stopped this entry before it was written to the
    /// connection.
    Cancelled,
    /// Pre-dispatch authorization recheck reported missing or revoked
    /// permission.
    PermissionRevoked {
        /// Why permission no longer holds.
        reason: String,
    },
    /// Pre-dispatch authorization recheck reported a missing or revoked Effect
    /// approval.
    EffectApprovalRevoked {
        /// The Effect whose approval was revoked or missing.
        effect: String,
        /// Why the approval no longer holds.
        reason: String,
    },
    /// The Connection's own pending-call or queued-byte bound rejected the
    /// start before sending (`connection_overloaded`).
    Overloaded,
    /// The queued start's deadline elapsed before dispatch (`deadline_exceeded`
    /// with `waited_for = calls_in_flight` or `hello`).
    QueueExpired {
        /// What the start waited for (`calls_in_flight` or `hello`).
        waited_for: String,
    },
    /// Client-side input validation failed before sending the start.
    InvalidInput,
}

/// Result of a pre-dispatch authorization and Effect-approval recheck.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DispatchDecision {
    /// Permission and every Effect approval still hold; send the start.
    Allow,
    /// Do not send the start; record [`StartRunOutcome::Unsent`] with this
    /// reason.
    Deny(UnsentReason),
}

impl DispatchDecision {
    /// Allows the start to be dispatched.
    #[must_use]
    pub fn allow() -> Self {
        Self::Allow
    }

    /// Blocks dispatch due to revoked or missing permission.
    #[must_use]
    pub fn permission_revoked(reason: impl Into<String>) -> Self {
        Self::Deny(UnsentReason::PermissionRevoked {
            reason: reason.into(),
        })
    }

    /// Blocks dispatch due to a revoked or missing Effect approval.
    #[must_use]
    pub fn effect_approval_revoked(effect: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Deny(UnsentReason::EffectApprovalRevoked {
            effect: effect.into(),
            reason: reason.into(),
        })
    }
}

type AuthorizeHook = Arc<dyn Fn(&PlannedRun) -> DispatchDecision + Send + Sync>;

/// Options governing dispatch of a reviewed [`RunSelection`].
#[derive(Clone)]
pub struct StartSelectionOptions {
    /// Maximum number of start calls dispatched concurrently (clamped to at
    /// least `1`; default `1`).
    pub max_concurrency: usize,
    /// Cooperative cancellation handle.
    pub cancel: Option<SelectionCancel>,
    /// Optional client-side wait/dispatch timeout for each start RPC call
    /// (exercises `#4870` `waited_for = calls_in_flight | hello` when queued).
    pub dispatch_timeout: Option<Duration>,
    authorize: Option<AuthorizeHook>,
}

impl Default for StartSelectionOptions {
    fn default() -> Self {
        Self {
            max_concurrency: 1,
            cancel: None,
            dispatch_timeout: None,
            authorize: None,
        }
    }
}

impl fmt::Debug for StartSelectionOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StartSelectionOptions")
            .field("max_concurrency", &self.max_concurrency)
            .field("cancel", &self.cancel)
            .field("dispatch_timeout", &self.dispatch_timeout)
            .field("has_authorize", &self.authorize.is_some())
            .finish()
    }
}

impl StartSelectionOptions {
    /// Creates default start options (`max_concurrency = 1`, uncancelled, no
    /// custom authorization hook).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets maximum concurrent start calls (`0` is clamped to `1`).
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

    /// Bounds the client wait for each start RPC call (including queued wait
    /// behind `max_calls_in_flight` or `hello`, #4870).
    #[must_use]
    pub fn dispatch_timeout(mut self, timeout: Duration) -> Self {
        self.dispatch_timeout = Some(timeout);
        self
    }

    /// Registers a pre-dispatch hook invoked right when each queued entry
    /// becomes eligible (after any `max_concurrency` wait) to recheck
    /// permission and every Effect approval before sending.
    #[must_use]
    pub fn authorize<F>(mut self, authorize: F) -> Self
    where
        F: Fn(&PlannedRun) -> DispatchDecision + Send + Sync + 'static,
    {
        self.authorize = Some(Arc::new(authorize));
        self
    }

    /// Runs the configured authorization hook, returning
    /// [`DispatchDecision::Allow`] when none is set.
    #[doc(hidden)]
    #[must_use]
    pub fn check_authorize(&self, planned: &PlannedRun) -> DispatchDecision {
        match &self.authorize {
            Some(hook) => hook(planned),
            None => DispatchDecision::Allow,
        }
    }
}

/// Independent per-entry outcome reported by starting a reviewed selection
/// (shared across Collie and Foxhound, async and blocking).
#[derive(Debug)]
#[non_exhaustive]
pub enum StartOutcome<R> {
    /// The engine accepted the start and opened the Run handle.
    Started {
        /// Zero-based position from the review.
        position: usize,
        /// The planned (and accepted) Run ID.
        run_id: RunId,
        /// Opened Run handle (`detached` preserved where eligible).
        run: R,
    },
    /// The start was never sent to the engine; `run_id` is only the planned ID
    /// and must not be treated as proof of acceptance.
    Unsent {
        /// Zero-based position from the review.
        position: usize,
        /// The planned Run ID that was not sent.
        run_id: RunId,
        /// Why this entry was not sent.
        reason: UnsentReason,
        /// Underlying client error when rejected locally or expired in queue.
        error: Option<Error>,
    },
    /// The engine explicitly refused the start.
    Refused {
        /// Zero-based position from the review.
        position: usize,
        /// The planned Run ID that was refused.
        run_id: RunId,
        /// The refusal returned by the engine.
        error: Error,
    },
    /// The start was sent with automatic transport replay suppressed and its
    /// reply was lost, timed out, or cancelled in flight; reconcile through
    /// authorized reads without automatic resubmission.
    Uncertain {
        /// Zero-based position from the review.
        position: usize,
        /// The planned Run ID whose outcome is uncertain.
        run_id: RunId,
        /// The error that left the outcome uncertain.
        error: Error,
    },
}

impl<R> StartOutcome<R> {
    /// Zero-based position of this entry in the reviewed selection.
    #[must_use]
    pub fn position(&self) -> usize {
        match self {
            Self::Started { position, .. }
            | Self::Unsent { position, .. }
            | Self::Refused { position, .. }
            | Self::Uncertain { position, .. } => *position,
        }
    }

    /// Planned Run ID of this entry.
    #[must_use]
    pub fn run_id(&self) -> &RunId {
        match self {
            Self::Started { run_id, .. }
            | Self::Unsent { run_id, .. }
            | Self::Refused { run_id, .. }
            | Self::Uncertain { run_id, .. } => run_id,
        }
    }

    /// Maps the opened Run handle (e.g., async to blocking) while preserving
    /// every other variant unchanged.
    #[doc(hidden)]
    pub fn map_run<T>(self, map: impl FnOnce(R) -> T) -> StartOutcome<T> {
        match self {
            Self::Started {
                position,
                run_id,
                run,
            } => StartOutcome::Started {
                position,
                run_id,
                run: map(run),
            },
            Self::Unsent {
                position,
                run_id,
                reason,
                error,
            } => StartOutcome::Unsent {
                position,
                run_id,
                reason,
                error,
            },
            Self::Refused {
                position,
                run_id,
                error,
            } => StartOutcome::Refused {
                position,
                run_id,
                error,
            },
            Self::Uncertain {
                position,
                run_id,
                error,
            } => StartOutcome::Uncertain {
                position,
                run_id,
                error,
            },
        }
    }

    /// Converts a start call's `Result<R, Error>` into a [`StartOutcome`] using
    /// [`classify_start_error`].
    #[doc(hidden)]
    pub fn from_result(
        position: usize,
        run_id: RunId,
        result: Result<R, Error>,
        was_dispatched: bool,
    ) -> Self {
        match result {
            Ok(run) => Self::Started {
                position,
                run_id,
                run,
            },
            Err(error) => match classify_start_error(&error, was_dispatched) {
                StartFailureKind::Unsent(reason) => Self::Unsent {
                    position,
                    run_id,
                    reason,
                    error: Some(error),
                },
                StartFailureKind::Refused => Self::Refused {
                    position,
                    run_id,
                    error,
                },
                StartFailureKind::Uncertain => Self::Uncertain {
                    position,
                    run_id,
                    error,
                },
            },
        }
    }
}

/// Independent per-entry outcome reported by starting a reviewed
/// [`RunSelection`].
pub type StartRunOutcome = StartOutcome<Run>;

/// Classification of a failed start call, shared with Foxhound's
/// `CrawlSelection`.
#[doc(hidden)]
#[derive(Debug)]
#[non_exhaustive]
pub enum StartFailureKind {
    /// Guaranteed unsent before the wire.
    Unsent(UnsentReason),
    /// Engine answered with an explicit refusal.
    Refused,
    /// Dispatched (or may have been dispatched) with no reply received.
    Uncertain,
}

/// Classifies a start error using the internal local-validation origin marker
/// (ADR 0095), protocol error codes, `waited_for`, and whether the request had
/// already been written to the wire.
#[doc(hidden)]
#[must_use]
pub fn classify_start_error(error: &Error, dispatched: bool) -> StartFailureKind {
    if error.code() == ErrorCode::CONNECTION_OVERLOADED {
        return StartFailureKind::Unsent(UnsentReason::Overloaded);
    }
    if error.code() == ErrorCode::DEADLINE_EXCEEDED
        && let Some(waited_for) = error.detail_text("waited_for")
        && (waited_for == WaitedFor::CALLS_IN_FLIGHT.as_str()
            || waited_for == WaitedFor::HELLO.as_str())
    {
        return StartFailureKind::Unsent(UnsentReason::QueueExpired {
            waited_for: waited_for.to_owned(),
        });
    }
    if !dispatched && !error.is_answer() && error.is_local_validation() {
        return StartFailureKind::Unsent(UnsentReason::InvalidInput);
    }
    if !dispatched && error.code() == ErrorCode::CALL_CANCELLED && !error.is_answer() {
        return StartFailureKind::Unsent(UnsentReason::Cancelled);
    }
    if error.is_answer() {
        return StartFailureKind::Refused;
    }
    StartFailureKind::Uncertain
}

/// Minimal planned-entry view consumed by [`dispatch_planned_starts`].
#[doc(hidden)]
pub trait PlannedEntry {
    /// Zero-based position of this entry in the reviewed selection.
    fn position(&self) -> usize;

    /// Distinct pre-assigned [`RunId`] for this entry.
    fn run_id(&self) -> &RunId;
}

impl PlannedEntry for PlannedRun {
    fn position(&self) -> usize {
        self.position
    }

    fn run_id(&self) -> &RunId {
        &self.run_id
    }
}

/// Dispatches a slice of reviewed planned entries through one shared
/// concurrency-bounded, cancellation-aware start loop (ADR 0081).
///
/// Owns the empty-selection fast path, `max_concurrency` semaphore bounding,
/// biased [`SelectionCancel`] racing on semaphore waits and in-flight opens,
/// post-slot pre-dispatch authorization rechecks, [`DispatchEvidence`] tracking,
/// and [`StartOutcome`] classification.
///
/// # Cancel safety
///
/// Dropping the returned future drops every pending opener future (unqueuing
/// unsent calls and sending `$/cancel` for dispatched calls) and discards
/// already-started handles; pass `cancel` to stop cooperatively while
/// retaining every per-entry outcome.
#[doc(hidden)]
pub async fn dispatch_planned_starts<P, R, Fut, Auth, Open>(
    planned: &[P],
    max_concurrency: usize,
    cancel: Option<&SelectionCancel>,
    authorize: Auth,
    open: Open,
) -> Vec<StartOutcome<R>>
where
    P: PlannedEntry,
    Fut: IntoFuture<Output = Result<R, Error>>,
    Auth: Fn(&P) -> DispatchDecision,
    Open: Fn(&P, DispatchEvidence) -> Fut,
{
    if planned.is_empty() {
        return Vec::new();
    }
    let concurrency = max_concurrency.clamp(1, planned.len().min(Semaphore::MAX_PERMITS));
    if concurrency == 1 {
        let mut outcomes = Vec::with_capacity(planned.len());
        for entry in planned {
            outcomes.push(dispatch_one(entry, cancel, &authorize, &open).await);
        }
        return outcomes;
    }

    let semaphore = Arc::new(Semaphore::new(concurrency));
    let authorize_ref = &authorize;
    let open_ref = &open;
    let futures = planned.iter().map(|entry| {
        let semaphore = Arc::clone(&semaphore);
        async move {
            let permit = match cancel {
                Some(cancel) => tokio::select! {
                    biased;
                    () = cancel.wait() => None,
                    permit = semaphore.acquire_owned() => permit.ok(),
                },
                None => semaphore.acquire_owned().await.ok(),
            };
            let Some(_permit) = permit else {
                return StartOutcome::Unsent {
                    position: entry.position(),
                    run_id: entry.run_id().clone(),
                    reason: UnsentReason::Cancelled,
                    error: None,
                };
            };
            dispatch_one(entry, cancel, authorize_ref, open_ref).await
        }
    });
    join_all(futures).await
}

async fn dispatch_one<P, R, Fut, Auth, Open>(
    planned: &P,
    cancel: Option<&SelectionCancel>,
    authorize: &Auth,
    open: &Open,
) -> StartOutcome<R>
where
    P: PlannedEntry,
    Fut: IntoFuture<Output = Result<R, Error>>,
    Auth: Fn(&P) -> DispatchDecision,
    Open: Fn(&P, DispatchEvidence) -> Fut,
{
    if is_cancelled(cancel) {
        return StartOutcome::Unsent {
            position: planned.position(),
            run_id: planned.run_id().clone(),
            reason: UnsentReason::Cancelled,
            error: None,
        };
    }
    if let DispatchDecision::Deny(reason) = authorize(planned) {
        return StartOutcome::Unsent {
            position: planned.position(),
            run_id: planned.run_id().clone(),
            reason,
            error: None,
        };
    }

    let dispatched = DispatchEvidence::new();
    let result = race_cancel(cancel, open(planned, dispatched.clone())).await;

    StartOutcome::from_result(
        planned.position(),
        planned.run_id().clone(),
        result,
        dispatched.is_dispatched(),
    )
}

impl RunSelection {
    /// Starts every selected Run in `review` over `connection` with automatic
    /// transport replay suppressed (`no_resend`), returning one
    /// [`StartRunOutcome`] per reviewed entry in position order.
    ///
    /// # Errors
    ///
    /// `invalid_params` (with zero wire calls) if `review` is stale or does not
    /// belong to this selection.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future drops every pending start future (unqueuing
    /// unsent calls and sending `$/cancel` for dispatched calls) and discards
    /// already-started [`Run`] handles; inspect the planned Run IDs from
    /// `review` to reconcile. Use [`StartSelectionOptions::cancel`] to cancel
    /// cooperatively and retain every per-entry outcome.
    pub async fn start(
        &self,
        review: &SelectionReview,
        connection: &impl Connection,
        options: StartSelectionOptions,
    ) -> Result<Vec<StartRunOutcome>, Error> {
        self.verify_review(review)?;
        Ok(start_planned_with(
            review.planned(),
            &options,
            || connection.start(),
            |recipe| connection.start_recipe(recipe),
            |target| connection.start_catalog_run(target),
        )
        .await)
    }

    /// Starts every selected Run in `review` directly over a
    /// [`ClientConnection`], as [`Self::start`] does.
    ///
    /// # Errors
    ///
    /// `invalid_params` (with zero wire calls) if `review` is stale or does not
    /// belong to this selection.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future drops every pending start future (unqueuing
    /// unsent calls and sending `$/cancel` for dispatched calls) and discards
    /// already-started [`Run`] handles; inspect the planned Run IDs from
    /// `review` to reconcile. Use [`StartSelectionOptions::cancel`] to cancel
    /// cooperatively and retain every per-entry outcome.
    pub async fn start_on_client(
        &self,
        review: &SelectionReview,
        connection: &ClientConnection,
        options: StartSelectionOptions,
    ) -> Result<Vec<StartRunOutcome>, Error> {
        self.verify_review(review)?;
        Ok(start_planned_with(
            review.planned(),
            &options,
            || connection.start(),
            |recipe| connection.start_recipe(recipe),
            |target| connection.start_catalog_run(target),
        )
        .await)
    }
}

macro_rules! apply_common_start_fields {
    ($builder:expr, $planned:expr, $dispatch_timeout:expr, $dispatched:expr) => {{
        let mut builder = $builder
            .run_id(&$planned.run_id)
            .tags($planned.spec.tags.clone())
            .limits($planned.spec.limits.clone())
            .settings($planned.spec.settings.clone())
            .no_resend()
            .dispatch_evidence($dispatched);
        if let Some(recording) = &$planned.spec.recording {
            builder = builder.recording(recording.clone());
        }
        match $planned.spec.timeout {
            Some(Some(timeout)) => builder = builder.timeout(timeout),
            Some(None) => builder = builder.no_timeout(),
            None => {}
        }
        if let Some(member) = &$planned.spec.group_member {
            builder = builder.group_member(member.clone());
        }
        if let Some(timeout) = $dispatch_timeout {
            builder = builder.dispatch_timeout(timeout);
        }
        builder
    }};
}

fn configure_start(
    builder: Start,
    planned: &PlannedRun,
    dispatch_timeout: Option<Duration>,
    dispatched: DispatchEvidence,
) -> Start {
    let mut builder = apply_common_start_fields!(builder, planned, dispatch_timeout, dispatched);
    if let SelectedRunKind::Run {
        plan,
        accept_plugin_change,
    } = &planned.spec.kind
    {
        if let Some(plan) = plan {
            builder = builder.plan(plan.clone());
        }
        for plugin in accept_plugin_change {
            builder = builder.accept_plugin_change(plugin.clone());
        }
    }
    builder
}

fn configure_handlerless(
    builder: HandlerlessStart,
    planned: &PlannedRun,
    detached: bool,
    dispatch_timeout: Option<Duration>,
    dispatched: DispatchEvidence,
) -> HandlerlessStart {
    let mut builder = apply_common_start_fields!(builder, planned, dispatch_timeout, dispatched);
    if detached {
        builder = builder.detached();
    }
    builder
}

async fn start_planned_with<FS, FR, FC>(
    planned: &[PlannedRun],
    options: &StartSelectionOptions,
    make_start: FS,
    make_recipe: FR,
    make_catalog: FC,
) -> Vec<StartRunOutcome>
where
    FS: Fn() -> Start,
    FR: Fn(&str) -> HandlerlessStart,
    FC: Fn(CatalogTarget) -> HandlerlessStart,
{
    dispatch_planned_starts(
        planned,
        options.max_concurrency,
        options.cancel.as_ref(),
        |entry| options.check_authorize(entry),
        |entry, dispatched| match &entry.spec.kind {
            SelectedRunKind::Run { .. } => {
                configure_start(make_start(), entry, options.dispatch_timeout, dispatched)
                    .into_future()
            }
            SelectedRunKind::Recipe { recipe, detached } => configure_handlerless(
                make_recipe(recipe),
                entry,
                *detached,
                options.dispatch_timeout,
                dispatched,
            )
            .into_future(),
            SelectedRunKind::Catalog { target, detached } => configure_handlerless(
                make_catalog(target.clone()),
                entry,
                *detached,
                options.dispatch_timeout,
                dispatched,
            )
            .into_future(),
        },
    )
    .await
}

/// C-SEND-SYNC: multi-Run selection types move across threads freely (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<SelectedRunKind>();
    send_sync_static::<super::plan::SelectedRunSpec>();
    send_sync_static::<PlannedRun>();
    send_sync_static::<SelectionReview>();
    send_sync_static::<RunSelection>();
    send_sync_static::<UnsentReason>();
    send_sync_static::<DispatchDecision>();
    send_sync_static::<StartSelectionOptions>();
    send_sync_static::<StartRunOutcome>();
};

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};
    use std::future::Future;
    use std::io;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Waker};
    use std::time::Duration;

    use goodfetch_protocol::catalog::PROTOCOL_VERSION;
    use goodfetch_protocol::connection::HelloParams;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};
    use tokio::sync::{Barrier, Notify};

    use super::super::SelectionCancel;
    use super::super::plan::{RunSelection, SelectedRunKind, SelectedRunSpec, new_planned_run_id};
    use super::{
        DispatchDecision, StartOutcome, StartRunOutcome, StartSelectionOptions, UnsentReason,
        dispatch_planned_starts,
    };
    use crate::connection::{ClientConnection, ConnectionRuntime};
    use crate::logging::engine_log_level;
    use crate::sync::Mutex;
    use crate::transport::{Dial, Endpoint, Link, Network};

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

    fn hello_reply(id: &Value, max_calls_in_flight: u64) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocol_version": PROTOCOL_VERSION,
                "product": "collie",
                "product_version": "0.1.0",
                "engine_instance": "test-engine",
                "max_calls_in_flight": max_calls_in_flight,
            }
        })
    }

    fn run_started_reply(id: &Value, run_id: &str) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "run_id": run_id,
                "lifecycle": "running",
                "started_as": "new",
                "needs": "collie",
            }
        })
    }

    async fn open_in_memory_connection(client_end: DuplexStream) -> ClientConnection {
        let dial = OnceDial(Mutex::new(Some(client_end)));
        let mut hello: HelloParams = serde_json::from_value(json!({
            "protocol_version": PROTOCOL_VERSION,
            "surface": "rust",
            "product_version": "0.1.0",
            "needs": "collie",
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

    #[expect(
        clippy::disallowed_methods,
        reason = "unit test spawns an in-memory JSON-RPC peer task"
    )]
    async fn assert_cancelled_unpolled_start_is_uncertain<F, Fut>(
        label: &str,
        message: &str,
        answer_start_immediately: bool,
        before_cancel: F,
    ) where
        F: FnOnce(ClientConnection, Arc<Notify>) -> Fut,
        Fut: Future<Output = ClientConnection>,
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
                    "run.start" => {
                        if answer_start_immediately {
                            let run_id = msg["params"]["run_id"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            write_line(&mut writer, &run_started_reply(&id, &run_id)).await;
                        } else {
                            peer_arrived.notify_one();
                        }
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
        let mut selection = RunSelection::new();
        selection.add(SelectedRunSpec::run().label(label));
        let review = selection.review();
        let cancel = SelectionCancel::new();

        let mut start_fut = Box::pin(selection.start_on_client(
            &review,
            &connection,
            StartSelectionOptions::new().cancel(cancel.clone()),
        ));
        let mut noop_cx = Context::from_waker(Waker::noop());
        assert!(
            matches!(start_fut.as_mut().poll(&mut noop_cx), Poll::Pending),
            "first poll submits run.start and suspends"
        );

        let connection = before_cancel(connection.clone(), start_arrived).await;
        cancel.cancel();

        let outcomes = start_fut.await.expect("valid review");
        assert_eq!(outcomes.len(), 1);
        assert!(
            matches!(&outcomes[0], StartRunOutcome::Uncertain { position: 0, .. }),
            "{message}, got {:?}",
            outcomes[0]
        );

        drop(connection);
        peer.abort();
    }

    #[test]
    fn cancel_after_dispatch_without_caller_poll_and_after_reply_yields_uncertain() {
        goodfetch_test_support::real_time_runtime().block_on(async {
            // Case 1: cancel after RPC actor dispatches `run.start` onto the wire
            // without polling the caller future in between (reply held open).
            assert_cancelled_unpolled_start_is_uncertain(
                "unpolled-in-flight",
                "dispatched start cancelled without caller poll must be Uncertain",
                false,
                |connection, start_arrived| async move {
                    start_arrived.notified().await;
                    connection
                },
            )
            .await;

            // Case 2: engine already replied (and RPC actor removed Pending/Permit) before
            // biased `SelectionCancel::race` drops the unpolled caller future.
            assert_cancelled_unpolled_start_is_uncertain(
                "already-answered",
                "already-answered start dropped by biased cancel must be Uncertain",
                true,
                |connection, _| async move {
                    connection
                        .call::<Value>("engine.info", &json!({}))
                        .await
                        .expect("sync barrier call succeeds");
                    connection
                },
            )
            .await;
        });
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "unit test spawns an in-memory JSON-RPC peer and cancellation trigger task"
    )]
    fn cancel_before_dispatch_on_semaphore_and_calls_in_flight_writes_zero_frames_and_yields_unsent()
     {
        goodfetch_test_support::real_time_runtime().block_on(async {
            let (client_end, server_end) = tokio::io::duplex(64 * 1024);
            let run_starts_sent: Arc<Mutex<Vec<String>>> = Arc::default();
            let second_arrived = Arc::new(Notify::new());

            let peer_sent = Arc::clone(&run_starts_sent);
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
                        "run.start" => {
                            let run_id = msg["params"]["run_id"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            peer_sent.lock().push(run_id.clone());
                            start_count += 1;
                            if start_count == 1 {
                                write_line(&mut writer, &run_started_reply(&id, &run_id)).await;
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

            let mut selection = RunSelection::new();
            for _ in 0..4 {
                selection.add(SelectedRunSpec::run());
            }
            let review = selection.review();
            let cancel = SelectionCancel::new();
            let third_authorized = Arc::new(Notify::new());
            let auth_count = Arc::new(Mutex::new(0usize));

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

            let auth_notify = Arc::clone(&third_authorized);
            let outcomes = selection
                .start_on_client(
                    &review,
                    &connection,
                    StartSelectionOptions::new()
                        .max_concurrency(2)
                        .cancel(cancel)
                        .authorize(move |_| {
                            let mut count = auth_count.lock();
                            *count += 1;
                            if *count == 3 {
                                auth_notify.notify_one();
                            }
                            DispatchDecision::allow()
                        }),
                )
                .await
                .expect("valid review");
            trigger.await.unwrap();

            assert_eq!(outcomes.len(), 4);
            let started = outcomes
                .iter()
                .filter(|o| matches!(o, StartRunOutcome::Started { .. }))
                .count();
            let uncertain = outcomes
                .iter()
                .filter(|o| matches!(o, StartRunOutcome::Uncertain { .. }))
                .count();
            let unsent_cancelled = outcomes
                .iter()
                .filter(|o| {
                    matches!(
                        o,
                        StartRunOutcome::Unsent {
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
            assert_eq!(run_starts_sent.lock().len(), 2);

            drop(connection);
            peer.abort();
        });
    }

    #[test]
    fn dispatch_planned_starts_clamps_usize_max_concurrency_without_panicking() {
        let mut selection = RunSelection::new();
        selection.add(SelectedRunSpec::run().label("first"));
        selection.add(SelectedRunSpec::run().label("second"));
        let review = selection.review();

        let barrier = Arc::new(Barrier::new(2));
        let outcomes = goodfetch_test_support::real_time_runtime().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                dispatch_planned_starts(
                    review.planned(),
                    usize::MAX,
                    None,
                    |_| DispatchDecision::allow(),
                    |entry, dispatched| {
                        dispatched.mark_dispatched();
                        let run_id = entry.run_id.clone();
                        let barrier = Arc::clone(&barrier);
                        async move {
                            barrier.wait().await;
                            Ok(run_id)
                        }
                    },
                ),
            )
            .await
            .expect("usize::MAX concurrency must dispatch both entries concurrently within 2s")
        });

        assert_eq!(outcomes.len(), 2);
        assert!(matches!(
            &outcomes[0],
            StartOutcome::Started { position: 0, run_id, run }
            if run_id == &review.planned()[0].run_id && run == run_id
        ));
        assert!(matches!(
            &outcomes[1],
            StartOutcome::Started { position: 1, run_id, run }
            if run_id == &review.planned()[1].run_id && run == run_id
        ));

        let mut single = RunSelection::new();
        single.add(SelectedRunSpec::run().label("only"));
        let single_review = single.review();
        let single_outcomes =
            goodfetch_test_support::real_time_runtime().block_on(dispatch_planned_starts(
                single_review.planned(),
                usize::MAX,
                None,
                |_| DispatchDecision::allow(),
                |entry, dispatched| {
                    dispatched.mark_dispatched();
                    let run_id = entry.run_id.clone();
                    async move { Ok(run_id) }
                },
            ));
        assert_eq!(single_outcomes.len(), 1);
        assert!(matches!(
            &single_outcomes[0],
            StartOutcome::Started { position: 0, run_id, run }
            if run_id == &single_review.planned()[0].run_id && run == run_id
        ));
    }

    #[test]
    fn planned_run_ids_are_distinct_26_char_lowercase_crockford_ulids() {
        let mut seen = HashSet::new();
        for _ in 0..128 {
            let id = new_planned_run_id();
            let raw = id.as_str();
            assert_eq!(raw.len(), 26);
            assert!(
                raw.bytes()
                    .all(|byte| b"0123456789abcdefghjkmnpqrstvwxyz".contains(&byte)),
                "unexpected character in ULID `{raw}`"
            );
            assert!(seen.insert(id));
        }
    }

    #[test]
    fn selection_mutations_bump_revision_and_invalidate_stale_reviews() {
        let mut selection = RunSelection::new();
        let p0 = selection.add(
            SelectedRunSpec::run()
                .label("account-a")
                .session_name("sess-a")
                .credential("account", "a")
                .approve_effect("submit-order"),
        );
        let p1 = selection.add(
            SelectedRunSpec::recipe("checkout")
                .detached(true)
                .label("account-b")
                .session_name("sess-b")
                .credential("account", "b")
                .approve_effect("submit-order"),
        );
        let p2 = selection.add(SelectedRunSpec::run().label("account-c"));
        selection.deselect(p2).unwrap();

        let review = selection.review();
        assert_eq!(review.len(), 2);
        assert_eq!(review.planned()[0].position, p0);
        assert_eq!(review.planned()[1].position, p1);
        assert_ne!(review.planned()[0].run_id, review.planned()[1].run_id);
        assert_eq!(
            review.planned()[0].spec.session_name.as_deref(),
            Some("sess-a")
        );
        assert_eq!(
            review.planned()[1].spec.session_name.as_deref(),
            Some("sess-b")
        );
        assert_eq!(
            review.planned()[1].spec.kind,
            SelectedRunKind::Recipe {
                recipe: "checkout".to_owned(),
                detached: true,
            }
        );
        assert!(selection.verify_review(&review).is_ok());

        selection
            .set_effect_approvals(p0, ["submit-order", "send-receipt"])
            .unwrap();
        let err = selection.verify_review(&review).unwrap_err();
        assert_eq!(err.code().as_str(), "invalid_params");

        let refreshed = selection.review();
        assert!(selection.verify_review(&refreshed).is_ok());
        assert_ne!(refreshed.revision(), review.revision());

        selection
            .set_credentials(
                p0,
                BTreeMap::from([("account".to_owned(), "a-rotated".to_owned())]),
            )
            .unwrap();
        let after_creds = selection.review();
        assert_eq!(
            after_creds.planned()[0]
                .spec
                .credentials
                .get("account")
                .map(String::as_str),
            Some("a-rotated")
        );
        assert_eq!(
            after_creds.planned()[1]
                .spec
                .credentials
                .get("account")
                .map(String::as_str),
            Some("b")
        );
        assert_eq!(
            DispatchDecision::effect_approval_revoked("submit-order", "revoked"),
            DispatchDecision::Deny(UnsentReason::EffectApprovalRevoked {
                effect: "submit-order".to_owned(),
                reason: "revoked".to_owned(),
            })
        );
    }

    #[test]
    fn classify_start_error_uses_local_validation_origin_marker_and_preserves_across_transforms() {
        use goodfetch_protocol::catalog::SettingScope;
        use goodfetch_protocol::jsonrpc::{ErrorData, ErrorObject};
        use goodfetch_protocol::settings::{
            SETTING_INVALID, SettingInvalidDetails, SettingUnknownDetails,
        };

        use super::{StartFailureKind, classify_start_error};
        use crate::error::Error;
        use crate::settings::{Settings, timeout};

        let local_invalid = Error::setting_invalid(
            "bad setting".to_owned(),
            &SettingInvalidDetails {
                key: "timeout".to_owned(),
                layer: None,
                reason: "invalid".to_owned(),
                limit: None,
                fix: None,
            },
        )
        .in_call("run.start")
        .with_fix("use a positive timeout")
        .clone_without_source();
        assert!(matches!(
            classify_start_error(&local_invalid, false),
            StartFailureKind::Unsent(UnsentReason::InvalidInput)
        ));

        let local_unknown = Error::setting_unknown(
            "unknown var".to_owned(),
            &SettingUnknownDetails {
                key: "GOODFETCH_EXTRA".to_owned(),
                layer: Some(goodfetch_protocol::settings::SettingsLayer::Run),
                closest: None,
            },
            "remove it".to_owned(),
        );
        assert!(matches!(
            classify_start_error(&local_unknown, false),
            StartFailureKind::Unsent(UnsentReason::InvalidInput)
        ));

        let local_refused = Error::refused("run.start", "missing seed", "add a seed");
        assert!(matches!(
            classify_start_error(&local_refused, false),
            StartFailureKind::Unsent(UnsentReason::InvalidInput)
        ));

        let not_applicable = Settings::new()
            .set(timeout::RUN, Duration::from_secs(1))
            .within(SettingScope::Page)
            .unwrap_err();
        assert!(!not_applicable.is_answer());
        assert!(matches!(
            classify_start_error(&not_applicable, false),
            StartFailureKind::Unsent(UnsentReason::InvalidInput)
        ));

        let marked_sdk = Error::of_sdk(
            &goodfetch_protocol::key_value_store::VALUE_INVALID,
            "local sdk validation",
            "fix input",
            &json!({ "key": "k" }),
        )
        .mark_local_validation()
        .in_call("crawl.start")
        .with_fix("fix it")
        .clone_without_source();
        assert!(matches!(
            classify_start_error(&marked_sdk, false),
            StartFailureKind::Unsent(UnsentReason::InvalidInput)
        ));
        assert!(matches!(
            classify_start_error(&marked_sdk, true),
            StartFailureKind::Uncertain
        ));

        let unmarked_sdk = Error::of_sdk(
            &goodfetch_protocol::key_value_store::VALUE_INVALID,
            "runtime sdk error",
            "retry",
            &json!({ "key": "k" }),
        );
        assert!(matches!(
            classify_start_error(&unmarked_sdk, false),
            StartFailureKind::Uncertain
        ));

        let engine_answered_invalid = Error::answered(ErrorObject {
            code: SETTING_INVALID.group.json_rpc_class(),
            message: "engine refused setting".to_owned(),
            data: ErrorData {
                code: SETTING_INVALID.name.to_owned(),
                retryable: false,
                details: serde_json::Map::new(),
            },
        });
        assert!(matches!(
            classify_start_error(&engine_answered_invalid, true),
            StartFailureKind::Refused
        ));
    }
}
