//! Multi-Run review, start, inspection, stopping, and Needs you ordering
//! (ADR 0081, #4832, #4833).
//!
//! Composes existing catalog operations (`run.start`, `recipe.start`,
//! `catalog_run.start`, `run.list`, `run.report`, `run.stop`) without hidden
//! transport retries on selected starts or stops and without leaking
//! inaccessible Run data.

mod batch;
mod plan;
mod start;

use std::collections::HashSet;
use std::future::IntoFuture;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::needs_you::NeedsYouItem;
use goodfetch_protocol::run::{
    RUN_LIST, RunId, RunIndexRow, RunInstance, RunList, RunListParams, RunReport,
};
use serde_json::Value;
use tokio::sync::Notify;

pub(crate) use batch::{
    InspectBatchPlan, ReadyStop, StopRunPlan, decode_run_list, encode_run_list_params,
};

pub use plan::{
    PlannedRun, RunSelection, SelectedRunKind, SelectedRunSpec, SelectionCore, SelectionReview,
    new_planned_run_id, verify_review_header,
};
pub use start::{
    DispatchDecision, PlannedEntry, StartFailureKind, StartOutcome, StartRunOutcome,
    StartSelectionOptions, UnsentReason, classify_start_error, dispatch_planned_starts,
};
pub(crate) use start::{PendingStart, PreparedStart, start_prepared};

use crate::answer::Answer;
use crate::connection::ClientConnection;
use crate::connection_type::Connection;
use crate::error::Error;
use crate::run_view::RunView;
use crate::sync::AtomicBool;

/// Cooperative cancellation handle for multi-Run operations ([`inspect_runs`],
/// [`stop_runs`]).
///
/// Calling [`Self::cancel`] stops remaining unsent items without wire sends and
/// aborts any in-flight call so callers can distinguish unsent targets from
/// acknowledged or uncertain outcomes.
#[derive(Clone, Debug, Default)]
pub struct SelectionCancel(Arc<CancelState>);

#[derive(Debug, Default)]
struct CancelState {
    cancelled: AtomicBool,
    notify: Notify,
}

impl SelectionCancel {
    /// Creates a new uncancelled handle.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Signals cancellation to every operation sharing this handle.
    pub fn cancel(&self) {
        if !self.0.cancelled.swap(true, Ordering::AcqRel) {
            self.0.notify.notify_waiters();
        }
    }

    /// Returns whether cancellation has been signalled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// Waits until [`Self::cancel`] is called.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future loses no state; the handle remains
    /// reusable and any later call returns immediately once [`Self::cancel`]
    /// has been invoked.
    #[doc(hidden)]
    pub async fn wait(&self) {
        if self.is_cancelled() {
            return;
        }
        let notified = self.0.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }

    /// Races `future` against [`Self::wait`], returning a client-side
    /// `call_cancelled` [`Error`] if cancellation wins.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future drops `future`; any wire request already
    /// written follows its own cancellation contract (`Waiting::drop` unqueues
    /// unsent calls or sends `$/cancel` for dispatched calls).
    #[doc(hidden)]
    pub async fn race<T>(
        &self,
        future: impl IntoFuture<Output = Result<T, Error>>,
    ) -> Result<T, Error> {
        tokio::select! {
            biased;
            () = self.wait() => Err(Error::cancelled_by_program()),
            outcome = future.into_future() => outcome,
        }
    }
}

/// Options for inspecting a list of Run IDs ([`inspect_runs`]).
#[derive(Clone, Debug, Default)]
pub struct InspectRunsOptions {
    /// Also request each ended Run's stored [`RunReport`] in the batched
    /// `run.list` calls (ADR 0102).
    pub include_report: bool,
    /// Cooperative cancellation handle; remaining batches are classified as
    /// [`InspectRunOutcome::Cancelled`] without sending more calls.
    pub cancel: Option<SelectionCancel>,
}

impl InspectRunsOptions {
    /// Creates default inspection options (Run index rows only, uncancelled).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets whether to also read each ended Run's [`RunReport`].
    #[must_use]
    pub fn include_report(mut self, include_report: bool) -> Self {
        self.include_report = include_report;
        self
    }

    /// Attaches a cooperative cancellation handle.
    #[must_use]
    pub fn cancel(mut self, cancel: SelectionCancel) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Per-Run outcome reported by [`inspect_runs`].
#[derive(Debug)]
#[non_exhaustive]
#[expect(
    clippy::large_enum_variant,
    reason = "Inspected is the primary variant; keeping Row and Answer inline avoids double indirection for callers"
)]
pub enum InspectRunOutcome {
    /// The authorized Run index returned a row (including `missing` or `erased`
    /// rows, keeping `lifecycle`, `verdict`, and `completeness` separate).
    Inspected {
        /// The Run's ID.
        run_id: RunId,
        /// The authorized Run index row.
        row: RunIndexRow,
        /// The Run's report when `include_report` was requested for an ended Run.
        report: Option<Answer<RunReport>>,
        /// Non-authorization error from reading the report, when requested.
        report_error: Option<Error>,
    },
    /// The Run ID was absent from the authorized Run index.
    NotFound {
        /// The Run's ID.
        run_id: RunId,
    },
    /// The caller lacked permission to inspect this Run (without leaking data).
    Denied {
        /// The Run's ID.
        run_id: RunId,
        /// The authorization refusal from the engine.
        error: Error,
    },
    /// Inspection was cancelled before this Run ID finished.
    Cancelled {
        /// The Run's ID.
        run_id: RunId,
    },
    /// Another error prevented inspecting this Run ID.
    Failed {
        /// The Run's ID.
        run_id: RunId,
        /// The error returned.
        error: Error,
    },
}

impl InspectRunOutcome {
    /// The Run ID this outcome describes.
    #[must_use]
    pub fn run_id(&self) -> &RunId {
        match self {
            Self::Inspected { run_id, .. }
            | Self::NotFound { run_id }
            | Self::Denied { run_id, .. }
            | Self::Cancelled { run_id }
            | Self::Failed { run_id, .. } => run_id,
        }
    }
}

/// One selected Run target for [`stop_runs`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StopRunTarget {
    /// The Run ID to stop.
    pub run_id: RunId,
    /// Optional continuity token (`run_instance`) checked atomically at the
    /// applying owner so discard-and-reuse leaves any replacement Run untouched.
    pub expected_instance: Option<RunInstance>,
    /// Optional safe-point stop timeout: `None` uses the Run's `timeout.close`,
    /// `Some(None)` disables the timeout, and `Some(Some(d))` bounds the wait.
    pub timeout: Option<Option<Duration>>,
}

impl StopRunTarget {
    /// Targets `run_id` with default timeout and no continuity guard.
    #[must_use]
    pub fn new(run_id: RunId) -> Self {
        Self {
            run_id,
            expected_instance: None,
            timeout: None,
        }
    }

    /// Requires the applying owner to verify `expected_instance` atomically
    /// with the stop.
    #[must_use]
    pub fn expected_instance(mut self, expected_instance: RunInstance) -> Self {
        self.expected_instance = Some(expected_instance);
        self
    }

    /// Bounds the stop wait to `timeout`.
    #[must_use]
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(Some(timeout));
        self
    }

    /// Waits for the stop as long as the Connection lasts (`timeout: null`).
    #[must_use]
    pub fn no_timeout(mut self) -> Self {
        self.timeout = Some(None);
        self
    }

    pub(crate) fn into_stop_call(
        self,
        view: &RunView,
    ) -> (
        RunId,
        impl IntoFuture<Output = Result<Answer<RunReport>, Error>, IntoFuture: Send> + use<>,
    ) {
        let mut call = view.stop().no_resend();
        if let Some(expected_instance) = self.expected_instance {
            call = call.expected_instance(expected_instance);
        }
        let call = match self.timeout {
            Some(Some(timeout)) => call.timeout(timeout),
            Some(None) => call.no_timeout(),
            None => call,
        };
        (self.run_id, call)
    }
}

impl From<RunId> for StopRunTarget {
    fn from(run_id: RunId) -> Self {
        Self::new(run_id)
    }
}

/// Options for stopping selected Runs ([`stop_runs`]).
#[derive(Clone, Debug, Default)]
pub struct StopRunsOptions {
    /// Cancels remaining unsent stops and any stop currently in flight.
    pub cancel: Option<SelectionCancel>,
}

impl StopRunsOptions {
    /// Creates default stop options (uncancelled).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches a cooperative cancellation handle.
    #[must_use]
    pub fn cancel(mut self, cancel: SelectionCancel) -> Self {
        self.cancel = Some(cancel);
        self
    }
}

/// Per-Run outcome reported by [`stop_runs`].
#[derive(Debug)]
#[non_exhaustive]
#[expect(
    clippy::large_enum_variant,
    reason = "Stopped is the primary variant; keeping Answer inline matches the RunReport API"
)]
pub enum StopRunOutcome {
    /// The applying owner acknowledged the stop (or returned the finished report).
    Stopped {
        /// The Run's ID.
        run_id: RunId,
        /// The stopped or finished Run report.
        report: Answer<RunReport>,
    },
    /// Cancelled before any `run.stop` request was sent for this Run ID.
    Unsent {
        /// The Run's ID.
        run_id: RunId,
    },
    /// Sent with automatic replay suppressed, and the reply was lost, timed
    /// out, or cancelled in flight; reconcile through authorized reads.
    Uncertain {
        /// The Run's ID.
        run_id: RunId,
        /// The error that left the outcome uncertain.
        error: Error,
    },
    /// The engine refused the stop (authorization, missing Run, or continuity).
    Refused {
        /// The Run's ID.
        run_id: RunId,
        /// The refusal from the engine.
        error: Error,
        /// True when `run_conflict` rejected stale or unproved Run continuity.
        continuity_failed: bool,
    },
    /// Another error prevented stopping this Run.
    Failed {
        /// The Run's ID.
        run_id: RunId,
        /// The error returned.
        error: Error,
    },
}

impl StopRunOutcome {
    /// The Run ID this outcome describes.
    #[must_use]
    pub fn run_id(&self) -> &RunId {
        match self {
            Self::Stopped { run_id, .. }
            | Self::Unsent { run_id }
            | Self::Uncertain { run_id, .. }
            | Self::Refused { run_id, .. }
            | Self::Failed { run_id, .. } => run_id,
        }
    }
}

pub(crate) fn is_cancelled(cancel: Option<&SelectionCancel>) -> bool {
    cancel.is_some_and(SelectionCancel::is_cancelled)
}

fn is_authorization_refusal(error: &Error) -> bool {
    let code = error.code();
    code == ErrorCode::TOKEN_NOT_AUTHORIZED
        || code.as_str() == "unauthorized"
        || code.as_str() == "permission_denied"
}

fn is_stop_uncertain(error: &Error) -> bool {
    matches!(
        error.code(),
        ErrorCode::CONNECTION_LOST | ErrorCode::DEADLINE_EXCEEDED | ErrorCode::CALL_CANCELLED
    )
}

fn is_stop_refusal(error: &Error) -> bool {
    error.code() == ErrorCode::RUN_CONFLICT
        || error.code() == ErrorCode::RUN_NOT_FOUND
        || is_authorization_refusal(error)
}

pub(crate) async fn race_cancel<T>(
    cancel: Option<&SelectionCancel>,
    future: impl IntoFuture<Output = Result<T, Error>>,
) -> Result<T, Error> {
    match cancel {
        Some(cancel) => cancel.race(future).await,
        None => future.into_future().await,
    }
}

pub(crate) fn dedup_run_ids(run_ids: &[RunId]) -> Vec<RunId> {
    let mut seen = HashSet::with_capacity(run_ids.len());
    let mut unique = Vec::with_capacity(run_ids.len());
    for run_id in run_ids {
        if seen.insert(run_id) {
            unique.push(run_id.clone());
        }
    }
    unique
}

async fn inspect_runs_with<F, Fut>(
    run_ids: &[RunId],
    options: InspectRunsOptions,
    mut list_runs: F,
) -> Vec<InspectRunOutcome>
where
    F: FnMut(RunListParams) -> Fut,
    Fut: IntoFuture<Output = Result<Answer<RunList>, Error>>,
{
    let mut plan = match InspectBatchPlan::start(run_ids, options) {
        Ok(plan) => plan,
        Err(early) => return early,
    };
    while let Some(params) = plan.next_batch() {
        let result = race_cancel(plan.cancel(), list_runs(params)).await;
        if !plan.record(result) {
            break;
        }
    }
    plan.finish(run_ids)
}

async fn stop_runs_with<O>(
    targets: Vec<StopRunTarget>,
    options: StopRunsOptions,
    mut open_run: O,
) -> Vec<StopRunOutcome>
where
    O: FnMut(&RunId) -> Result<RunView, Error>,
{
    let mut plan = StopRunPlan::new(targets, options);
    while let Some(ReadyStop {
        run_id,
        view,
        target,
    }) = plan.next_ready(&mut open_run)
    {
        let (_, call) = target.into_stop_call(&view);
        let outcome = race_cancel(plan.cancel(), call).await;
        view.close();
        plan.record(run_id, outcome);
    }
    plan.finish()
}

/// Inspects each Run ID in `run_ids` using bounded, authorized,
/// filter-independent `run.list` batches (at most 256 deduplicated IDs per
/// batch, ADR 0102) — preserving caller order, duplicate IDs, `missing` and
/// `erased` rows, and reporting `lifecycle`, `verdict`, and `completeness`
/// separately with zero Run starts and zero `run.report` calls. Empty input
/// sends zero wire calls.
///
/// # Cancel safety
///
/// Dropping the returned future cancels any in-flight `run.list` batch and
/// discards outcomes already collected for earlier batches; no Run state is
/// mutated. Use [`InspectRunsOptions::cancel`] to stop between or during
/// batches and keep outcomes for completed batches.
pub async fn inspect_runs(
    connection: &impl Connection,
    run_ids: &[RunId],
    options: InspectRunsOptions,
) -> Vec<InspectRunOutcome> {
    inspect_runs_with(run_ids, options, |params| async move {
        let value = encode_run_list_params(&params)?;
        let raw: Value = connection.call(RUN_LIST.name).params(value).await?;
        decode_run_list(raw)
    })
    .await
}

/// Stops each selected Run in `targets` without automatic transport resend
/// (`no_resend`), verifying `expected_instance` atomically at the applying
/// owner when provided.
///
/// Cancelling `options.cancel` midway distinguishes [`StopRunOutcome::Unsent`]
/// targets from acknowledged [`StopRunOutcome::Stopped`] or in-flight
/// [`StopRunOutcome::Uncertain`] stops, with zero starts and zero retries.
///
/// # Cancel safety
///
/// Dropping the returned future aborts the current `run.stop` call (leaving
/// that Run's stop uncertain if already dispatched), sends no stops for
/// remaining targets, and discards outcomes collected for earlier targets. Use
/// [`StopRunsOptions::cancel`] to stop midway while retaining every outcome.
pub async fn stop_runs<T: Into<StopRunTarget>>(
    connection: &impl Connection,
    targets: impl IntoIterator<Item = T>,
    options: StopRunsOptions,
) -> Vec<StopRunOutcome> {
    let targets: Vec<StopRunTarget> = targets.into_iter().map(Into::into).collect();
    stop_runs_with(targets, options, |run_id| connection.open_run(run_id)).await
}

/// Orders Needs you items by parsed instant (`since`) ascending, then `id`
/// ascending (ADR 0031 / #4833 AC4).
#[must_use]
pub fn sort_needs_you_items(items: &[NeedsYouItem]) -> Vec<NeedsYouItem> {
    let mut ordered = items.to_vec();
    ordered.sort_by(|left, right| {
        left.since
            .cmp(&right.since)
            .then_with(|| left.id.cmp(&right.id))
    });
    ordered
}

impl ClientConnection {
    /// Inspects each Run ID in `run_ids` over this [`ClientConnection`], as
    /// [`inspect_runs`] does.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future cancels any in-flight `run.list` batch and
    /// discards outcomes already collected for earlier batches; no Run state is
    /// mutated. Use [`InspectRunsOptions::cancel`] to stop between or during
    /// batches and retain outcomes for completed batches.
    pub async fn inspect_runs(
        &self,
        run_ids: &[RunId],
        options: InspectRunsOptions,
    ) -> Vec<InspectRunOutcome> {
        inspect_runs_with(run_ids, options, |params| {
            self.call::<Answer<RunList>>(RUN_LIST.name, &params)
        })
        .await
    }

    /// Stops each selected Run in `targets` over this [`ClientConnection`], as
    /// [`stop_runs`] does.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future aborts the current `run.stop` call
    /// (leaving that stop uncertain if already dispatched), sends nothing for
    /// remaining targets, and discards outcomes already collected. Use
    /// [`StopRunsOptions::cancel`] to retain outcomes when stopping midway.
    pub async fn stop_runs<T: Into<StopRunTarget>>(
        &self,
        targets: impl IntoIterator<Item = T>,
        options: StopRunsOptions,
    ) -> Vec<StopRunOutcome> {
        let targets: Vec<StopRunTarget> = targets.into_iter().map(Into::into).collect();
        stop_runs_with(targets, options, |run_id| self.open_run(run_id)).await
    }

    /// Starts every selected Run in `review` over this [`ClientConnection`], as
    /// [`RunSelection::start_on_client`] does.
    ///
    /// # Errors
    ///
    /// `invalid_params` (with zero wire calls) if `review` is stale or does not
    /// belong to `selection`.
    ///
    /// # Cancel safety
    ///
    /// Dropping the returned future cancels queued or in-flight start calls
    /// (unqueuing unsent calls and sending `$/cancel` for dispatched calls)
    /// and drops handles for Runs that already started; inspect the planned
    /// Run IDs from `review` to reconcile. Use [`StartSelectionOptions::cancel`]
    /// to stop midway while keeping every per-entry outcome.
    pub async fn start_selection(
        &self,
        selection: &RunSelection,
        review: &SelectionReview,
        options: StartSelectionOptions,
    ) -> Result<Vec<StartRunOutcome>, Error> {
        selection.start_on_client(review, self, options).await
    }
}

/// C-SEND-SYNC: selection options, cancel handles, targets, and outcomes move
/// across threads freely (ADR 0081).
const _: () = {
    const fn send_sync_static<T: Send + Sync + 'static>() {}
    send_sync_static::<SelectionCancel>();
    send_sync_static::<InspectRunsOptions>();
    send_sync_static::<InspectRunOutcome>();
    send_sync_static::<StopRunTarget>();
    send_sync_static::<StopRunsOptions>();
    send_sync_static::<StopRunOutcome>();
};

#[cfg(test)]
mod tests;
