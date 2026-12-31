//! Blocking twins of [`crate::RunSelection::start`], [`crate::inspect_runs`],
//! and [`crate::stop_runs`] (ADR 0081, #4832, #4833).

use goodfetch_protocol::run::{RUN_LIST, RunId};

use super::{ClientConnection, Connection, Run, RunView};
use crate::error::Error;
use crate::selection::{
    InspectBatchPlan, InspectRunOutcome, InspectRunsOptions, PendingStart, PreparedStart,
    ReadyStop, RunSelection, SelectedRunKind, SelectionReview, StartOutcome, StartSelectionOptions,
    StopRunOutcome, StopRunPlan, StopRunTarget, StopRunsOptions, UnsentReason, decode_run_list,
    encode_run_list_params, is_cancelled, race_cancel, start_prepared,
};

/// Blocking twin of [`crate::StartRunOutcome`].
pub type BlockingStartRunOutcome = StartOutcome<Run>;

fn run_blocking_selection(
    client: crate::ClientConnection,
    selection: &RunSelection,
    review: &SelectionReview,
    options: StartSelectionOptions,
) -> Result<Vec<BlockingStartRunOutcome>, Error> {
    let selection = selection.clone();
    let review = review.clone();
    let core = client.core().clone();
    let outcomes =
        core.wait(async move { selection.start_on_client(&review, &client, options).await })?;
    Ok(outcomes
        .into_iter()
        .map(|outcome| outcome.map_run(Run::from))
        .collect())
}

/// Starts every selected Run in `review` over a blocking [`Connection`] with
/// automatic transport replay suppressed (`no_resend`), blocking the calling
/// thread until every reviewed entry settles.
///
/// # Errors
///
/// `invalid_params` (with zero wire calls) if `review` is stale or does not
/// belong to `selection`.
pub fn start_selection(
    connection: &impl Connection,
    selection: &RunSelection,
    review: &SelectionReview,
    options: StartSelectionOptions,
) -> Result<Vec<BlockingStartRunOutcome>, Error> {
    selection.verify_review(review)?;
    let planned = review.planned();
    if planned.is_empty() {
        return Ok(Vec::new());
    }
    if is_cancelled(options.cancel.as_ref()) {
        return Ok(planned
            .iter()
            .map(|entry| BlockingStartRunOutcome::Unsent {
                position: entry.position,
                run_id: entry.run_id.clone(),
                reason: UnsentReason::Cancelled,
                error: None,
            })
            .collect());
    }
    let mut runtime = None;
    let mut prepared = Vec::with_capacity(planned.len());
    for entry in planned {
        let (starter, entry_runtime) = match &entry.spec.kind {
            SelectedRunKind::Run { .. } => {
                let (start, rt) = connection.start().into_parts();
                (PendingStart::Run(start), rt)
            }
            SelectedRunKind::Recipe { recipe, .. } => {
                let (start, rt) = connection.start_recipe(recipe).into_parts();
                (PendingStart::Handlerless(start), rt)
            }
            SelectedRunKind::Catalog { target, .. } => {
                let (start, rt) = connection.start_catalog_run(target.clone()).into_parts();
                (PendingStart::Handlerless(start), rt)
            }
        };
        runtime.get_or_insert(entry_runtime);
        prepared.push(PreparedStart::new(entry.clone(), starter));
    }
    let runtime = runtime.expect("invariant: planned is non-empty");
    let outcomes = runtime.wait(async move { Ok(start_prepared(&prepared, &options).await) })?;
    Ok(outcomes
        .into_iter()
        .map(|outcome| outcome.map_run(Run::from))
        .collect())
}

/// Inspects each Run ID in `run_ids`, blocking the calling thread (blocking
/// twin of [`crate::inspect_runs`]).
pub fn inspect_runs(
    connection: &impl Connection,
    run_ids: &[RunId],
    options: InspectRunsOptions,
) -> Vec<InspectRunOutcome> {
    let mut plan = match InspectBatchPlan::start(run_ids, options) {
        Ok(plan) => plan,
        Err(early) => return early,
    };
    while let Some(params) = plan.next_batch() {
        let result = encode_run_list_params(&params).and_then(|value| {
            let (raw_call, runtime) = connection.call(RUN_LIST.name).params(value).into_parts();
            let cancel_cloned = plan.cancel().cloned();
            let raw =
                runtime.wait(async move { race_cancel(cancel_cloned.as_ref(), raw_call).await })?;
            decode_run_list(raw)
        });
        if !plan.record(result) {
            break;
        }
    }
    plan.finish(run_ids)
}

/// Stops each selected Run in `targets`, blocking the calling thread (blocking
/// twin of [`crate::stop_runs`]).
pub fn stop_runs<T: Into<StopRunTarget>>(
    connection: &impl Connection,
    targets: impl IntoIterator<Item = T>,
    options: StopRunsOptions,
) -> Vec<StopRunOutcome> {
    let targets: Vec<StopRunTarget> = targets.into_iter().map(Into::into).collect();
    let mut plan = StopRunPlan::new(targets, options);
    while let Some(ReadyStop {
        run_id,
        view,
        target,
    }) = plan.next_ready(|id| connection.open_run(id).map(RunView::into_inner))
    {
        let runtime = view.runtime();
        let (_, call) = target.into_stop_call(&view);
        let cancel_cloned = plan.cancel().cloned();
        let outcome = runtime.wait(async move {
            let result = race_cancel(cancel_cloned.as_ref(), call).await;
            view.close();
            result
        });
        plan.record(run_id, outcome);
    }
    plan.finish()
}

impl ClientConnection {
    /// Blocking twin of [`crate::ClientConnection::inspect_runs`].
    ///
    /// # Errors
    ///
    /// Returns a client error only if the underlying blocking runtime cannot
    /// execute the call; per-Run inspection failures are returned inside the
    /// [`InspectRunOutcome`] entries.
    pub fn inspect_runs(
        &self,
        run_ids: &[RunId],
        options: InspectRunsOptions,
    ) -> Result<Vec<InspectRunOutcome>, Error> {
        let connection = self.0.clone();
        let run_ids = run_ids.to_vec();
        self.0
            .wait(async move { Ok(connection.inspect_runs(&run_ids, options).await) })
    }

    /// Blocking twin of [`crate::ClientConnection::stop_runs`].
    ///
    /// # Errors
    ///
    /// Returns a client error only if the underlying blocking runtime cannot
    /// execute the call; per-Run stop refusals and failures are returned inside
    /// the [`StopRunOutcome`] entries.
    pub fn stop_runs<T: Into<StopRunTarget>>(
        &self,
        targets: impl IntoIterator<Item = T>,
        options: StopRunsOptions,
    ) -> Result<Vec<StopRunOutcome>, Error> {
        let connection = self.0.clone();
        let targets: Vec<StopRunTarget> = targets.into_iter().map(Into::into).collect();
        self.0
            .wait(async move { Ok(connection.stop_runs(targets, options).await) })
    }

    /// Blocking twin of [`crate::ClientConnection::start_selection`].
    ///
    /// # Errors
    ///
    /// `invalid_params` (with zero wire calls) if `review` is stale or does not
    /// belong to `selection`.
    pub fn start_selection(
        &self,
        selection: &RunSelection,
        review: &SelectionReview,
        options: StartSelectionOptions,
    ) -> Result<Vec<BlockingStartRunOutcome>, Error> {
        selection.verify_review(review)?;
        run_blocking_selection(self.0.clone(), selection, review, options)
    }
}
