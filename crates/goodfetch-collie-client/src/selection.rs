//! Multi-Run review, start, inspection, stopping, and Needs you ordering
//! (ADR 0081, #4832, #4833).
//!
//! Composes existing catalog operations (`run.start`, `recipe.start`,
//! `catalog_run.start`, `run.list`, `run.report`, `run.stop`) without hidden
//! transport retries on selected starts or stops and without leaking
//! inaccessible Run data.

mod plan;
mod start;

use std::collections::HashMap;
use std::future::IntoFuture;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::needs_you::NeedsYouItem;
use goodfetch_protocol::run::{
    Lifecycle, RUN_LIST, RunId, RunIndexRow, RunInstance, RunList, RunListParams, RunReport,
};
use serde_json::Value;
use tokio::sync::Notify;

pub use plan::{
    PlannedRun, RunSelection, SelectedRunKind, SelectedRunSpec, SelectionCore, SelectionReview,
    new_planned_run_id, verify_review_header,
};
pub use start::{
    DispatchDecision, StartFailureKind, StartOutcome, StartRunOutcome, StartSelectionOptions,
    UnsentReason, classify_start_error,
};
pub(crate) use start::{configure_handlerless, configure_start};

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
    /// Also read each ended Run's [`RunReport`] through [`RunView::report`].
    pub include_report: bool,
    /// Cooperative cancellation handle; remaining IDs are classified as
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

pub(crate) fn inspect_list_failure(
    run_ids: &[RunId],
    cancel: Option<&SelectionCancel>,
    error: &Error,
) -> Vec<InspectRunOutcome> {
    if is_cancelled(cancel) {
        return run_ids
            .iter()
            .cloned()
            .map(|run_id| InspectRunOutcome::Cancelled { run_id })
            .collect();
    }
    if is_authorization_refusal(error) {
        return run_ids
            .iter()
            .cloned()
            .map(|run_id| InspectRunOutcome::Denied {
                run_id,
                error: error.clone_without_source(),
            })
            .collect();
    }
    run_ids
        .iter()
        .cloned()
        .map(|run_id| InspectRunOutcome::Failed {
            run_id,
            error: error.clone_without_source(),
        })
        .collect()
}

pub(crate) fn index_rows_by_id(listed: RunList) -> HashMap<RunId, RunIndexRow> {
    listed
        .runs
        .into_iter()
        .map(|row| (row.run_id.clone(), row))
        .collect()
}

pub(crate) fn inspect_step_before_report(
    run_id: &RunId,
    cancel: Option<&SelectionCancel>,
    rows_by_id: &HashMap<RunId, RunIndexRow>,
    include_report: bool,
    outcomes: &mut Vec<InspectRunOutcome>,
) -> Option<RunIndexRow> {
    if is_cancelled(cancel) {
        outcomes.push(InspectRunOutcome::Cancelled {
            run_id: run_id.clone(),
        });
        return None;
    }
    let Some(row) = rows_by_id.get(run_id).cloned() else {
        outcomes.push(InspectRunOutcome::NotFound {
            run_id: run_id.clone(),
        });
        return None;
    };
    if !include_report || row.lifecycle == Lifecycle::Running {
        outcomes.push(InspectRunOutcome::Inspected {
            run_id: run_id.clone(),
            row,
            report: None,
            report_error: None,
        });
        return None;
    }
    Some(row)
}

pub(crate) fn classify_inspect_report(
    run_id: RunId,
    row: RunIndexRow,
    cancel: Option<&SelectionCancel>,
    result: Result<Answer<RunReport>, Error>,
) -> InspectRunOutcome {
    match result {
        Ok(report) => InspectRunOutcome::Inspected {
            run_id,
            row,
            report: Some(report),
            report_error: None,
        },
        Err(report_error) => {
            if is_cancelled(cancel) {
                InspectRunOutcome::Cancelled { run_id }
            } else if is_authorization_refusal(&report_error) {
                InspectRunOutcome::Denied {
                    run_id,
                    error: report_error,
                }
            } else {
                InspectRunOutcome::Inspected {
                    run_id,
                    row,
                    report: None,
                    report_error: Some(report_error),
                }
            }
        }
    }
}

pub(crate) fn classify_stop_outcome(
    run_id: RunId,
    result: Result<Answer<RunReport>, Error>,
) -> StopRunOutcome {
    match result {
        Ok(report) => StopRunOutcome::Stopped { run_id, report },
        Err(error) => {
            if is_stop_uncertain(&error) {
                StopRunOutcome::Uncertain { run_id, error }
            } else if is_stop_refusal(&error) {
                let continuity_failed = error.code() == ErrorCode::RUN_CONFLICT;
                StopRunOutcome::Refused {
                    run_id,
                    error,
                    continuity_failed,
                }
            } else {
                StopRunOutcome::Failed { run_id, error }
            }
        }
    }
}

async fn inspect_runs_with<F, Fut, O>(
    run_ids: &[RunId],
    options: InspectRunsOptions,
    list_runs: F,
    open_run: O,
) -> Vec<InspectRunOutcome>
where
    F: FnOnce(RunListParams) -> Fut,
    Fut: IntoFuture<Output = Result<RunList, Error>>,
    O: Fn(&RunId) -> Result<RunView, Error>,
{
    if run_ids.is_empty() {
        return Vec::new();
    }
    let cancel = options.cancel.as_ref();
    if is_cancelled(cancel) {
        return run_ids
            .iter()
            .cloned()
            .map(|run_id| InspectRunOutcome::Cancelled { run_id })
            .collect();
    }

    let params = RunListParams {
        run_ids: run_ids.to_vec(),
        ..RunListParams::default()
    };
    let listed = match race_cancel(cancel, list_runs(params)).await {
        Ok(listed) => listed,
        Err(error) => return inspect_list_failure(run_ids, cancel, &error),
    };

    let rows_by_id = index_rows_by_id(listed);
    let mut outcomes = Vec::with_capacity(run_ids.len());
    for run_id in run_ids {
        let Some(row) = inspect_step_before_report(
            run_id,
            cancel,
            &rows_by_id,
            options.include_report,
            &mut outcomes,
        ) else {
            continue;
        };
        let view = match open_run(run_id) {
            Ok(view) => view,
            Err(error) => {
                outcomes.push(InspectRunOutcome::Failed {
                    run_id: run_id.clone(),
                    error,
                });
                continue;
            }
        };
        let report_result = race_cancel(cancel, view.report()).await;
        outcomes.push(classify_inspect_report(
            run_id.clone(),
            row,
            cancel,
            report_result,
        ));
        view.close();
    }
    outcomes
}

async fn stop_runs_with<O>(
    targets: Vec<StopRunTarget>,
    options: StopRunsOptions,
    open_run: O,
) -> Vec<StopRunOutcome>
where
    O: Fn(&RunId) -> Result<RunView, Error>,
{
    if targets.is_empty() {
        return Vec::new();
    }
    let cancel = options.cancel.as_ref();
    let mut outcomes = Vec::with_capacity(targets.len());
    for target in targets {
        if is_cancelled(cancel) {
            outcomes.push(StopRunOutcome::Unsent {
                run_id: target.run_id,
            });
            continue;
        }
        let view = match open_run(&target.run_id) {
            Ok(view) => view,
            Err(error) => {
                outcomes.push(StopRunOutcome::Failed {
                    run_id: target.run_id,
                    error,
                });
                continue;
            }
        };
        let (run_id, call) = target.into_stop_call(&view);
        let outcome = race_cancel(cancel, call).await;
        outcomes.push(classify_stop_outcome(run_id, outcome));
        view.close();
    }
    outcomes
}

/// Inspects each Run ID in `run_ids` using an authorized, filter-independent
/// `run.list` lookup (`run_ids`) — preserving `missing` and `erased` rows and
/// reporting `lifecycle`, `verdict`, and `completeness` separately with zero
/// Run starts. Empty input sends zero wire calls.
///
/// # Cancel safety
///
/// Dropping the returned future cancels any in-flight `run.list` or
/// `run.report` read and discards outcomes already collected for earlier IDs;
/// no Run state is mutated. Use [`InspectRunsOptions::cancel`] to stop midway
/// and keep outcomes for completed IDs.
pub async fn inspect_runs(
    connection: &impl Connection,
    run_ids: &[RunId],
    options: InspectRunsOptions,
) -> Vec<InspectRunOutcome> {
    inspect_runs_with(
        run_ids,
        options,
        |params| async move {
            let value = serde_json::to_value(params).map_err(Error::shape)?;
            let raw: Value = connection.call(RUN_LIST.name).params(value).await?;
            serde_json::from_value(raw).map_err(Error::shape)
        },
        |run_id| connection.open_run(run_id),
    )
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
    /// Dropping the returned future cancels any in-flight `run.list` or
    /// `run.report` read and discards outcomes collected for earlier IDs; no
    /// Run state is mutated. Use [`InspectRunsOptions::cancel`] to stop midway
    /// and retain outcomes.
    pub async fn inspect_runs(
        &self,
        run_ids: &[RunId],
        options: InspectRunsOptions,
    ) -> Vec<InspectRunOutcome> {
        inspect_runs_with(
            run_ids,
            options,
            |params| self.call::<RunList>(RUN_LIST.name, &params),
            |run_id| self.open_run(run_id),
        )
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
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use goodfetch_protocol::needs_you::NeedsYouItem;
    use serde_json::Map;

    use super::{SelectionCancel, sort_needs_you_items};

    fn item(id: &str, secs: u64, nanos: u32) -> NeedsYouItem {
        NeedsYouItem {
            id: id.to_owned(),
            kind: "run_stopped_by_limit".to_owned(),
            since: UNIX_EPOCH + Duration::new(secs, nanos),
            run: None,
            schedule: None,
            summary: format!("item {id}"),
            actions: Vec::new(),
            details: Map::new(),
        }
    }

    #[test]
    fn sort_needs_you_items_orders_by_parsed_time_then_id() {
        let items = vec![
            item("b", 1_700_000_010, 0),
            item("a", 1_700_000_010, 0),
            item("late-subsec", 1_700_000_005, 500_000_000),
            item("early-subsec", 1_700_000_005, 50_000_000),
        ];
        let ordered = sort_needs_you_items(&items);
        let ids: Vec<&str> = ordered.iter().map(|entry| entry.id.as_str()).collect();
        assert_eq!(ids, vec!["early-subsec", "late-subsec", "a", "b"]);
    }

    #[test]
    fn selection_cancel_signals_and_wakes() {
        goodfetch_test_support::runtime().block_on(async {
            let cancel = SelectionCancel::new();
            assert!(!cancel.is_cancelled());
            let cloned = cancel.clone();
            tokio::join!(cloned.wait(), async {
                tokio::task::yield_now().await;
                cancel.cancel();
            });
            assert!(cancel.is_cancelled());
        });
    }

    #[test]
    fn duplicate_run_ids_in_inspect_both_resolve_to_row() {
        use std::collections::HashMap;
        use std::time::SystemTime;

        use goodfetch_protocol::catalog::Product;
        use goodfetch_protocol::run::{Lifecycle, Presence, RunId, RunIndexRow, RunKind, Tags};

        let run_id = RunId::parse("run-dup").unwrap();
        let row = RunIndexRow {
            run_id: run_id.clone(),
            location: "runs/run-dup".to_owned(),
            kind: RunKind::Collie,
            needs: Product::Collie,
            tags: Tags::default(),
            lifecycle: Lifecycle::Running,
            verdict: None,
            completeness: None,
            started_at: SystemTime::UNIX_EPOCH,
            ended_at: None,
            owner: None,
            presence: Presence::Present,
            progress_message: None,
            stop_reason: None,
            replayed: false,
            run_instance: None,
        };
        assert_eq!(row.presence, Presence::Present);
        let rows_by_id = HashMap::from([(run_id.clone(), row)]);
        let mut outcomes = Vec::new();
        assert!(
            super::inspect_step_before_report(&run_id, None, &rows_by_id, false, &mut outcomes)
                .is_none()
        );
        assert!(
            super::inspect_step_before_report(&run_id, None, &rows_by_id, false, &mut outcomes)
                .is_none()
        );
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome, super::InspectRunOutcome::Inspected { .. }))
        );
    }
}
