//! Blocking twins of [`crate::RunSelection::start`], [`crate::inspect_runs`],
//! and [`crate::stop_runs`] (ADR 0081, #4832, #4833).

use goodfetch_protocol::run::{RUN_LIST, RUN_LIST_REPORT_LIMIT, RunId, RunList, RunListParams};

use super::{ClientConnection, Connection, Run, RunView};
use crate::answer::Answer;
use crate::error::Error;
use crate::selection::{
    InspectBatchState, InspectRunOutcome, InspectRunsOptions, RunSelection, SelectedRunKind,
    SelectionReview, StartOutcome, StartSelectionOptions, StopRunOutcome, StopRunTarget,
    StopRunsOptions, UnsentReason, classify_stop_outcome, dedup_run_ids, is_cancelled, race_cancel,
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
    let Some(first) = review.planned().first() else {
        return Ok(Vec::new());
    };
    if is_cancelled(options.cancel.as_ref()) {
        return Ok(review
            .planned()
            .iter()
            .map(|planned| BlockingStartRunOutcome::Unsent {
                position: planned.position,
                run_id: planned.run_id.clone(),
                reason: UnsentReason::Cancelled,
                error: None,
            })
            .collect());
    }
    let core = match &first.spec.kind {
        SelectedRunKind::Run { .. } => connection.start().1,
        SelectedRunKind::Recipe { recipe, .. } => connection.start_recipe(recipe).1,
        SelectedRunKind::Catalog { target, .. } => connection.start_catalog_run(target.clone()).1,
    };
    let client = crate::ClientConnection::from_core(core);
    run_blocking_selection(client, selection, review, options)
}

/// Inspects each Run ID in `run_ids`, blocking the calling thread (blocking
/// twin of [`crate::inspect_runs`]).
#[expect(
    clippy::needless_pass_by_value,
    reason = "matches the async inspect_runs owned-options signature"
)]
pub fn inspect_runs(
    connection: &impl Connection,
    run_ids: &[RunId],
    options: InspectRunsOptions,
) -> Vec<InspectRunOutcome> {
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

    let unique = dedup_run_ids(run_ids);
    let mut state = InspectBatchState::new(unique.len());
    let mut offset = 0;
    while offset < unique.len() {
        let remaining = &unique[offset..];
        if is_cancelled(cancel) {
            state.cancel_remaining(remaining);
            break;
        }
        let end = (offset + RUN_LIST_REPORT_LIMIT).min(unique.len());
        let chunk = &unique[offset..end];
        let params = RunListParams {
            run_ids: chunk.to_vec(),
            include_report: options.include_report,
            ..RunListParams::default()
        };
        let result: Result<Answer<RunList>, Error> = match serde_json::to_value(params)
            .map_err(Error::shape)
        {
            Ok(value) => {
                let (raw_call, runtime) = connection.call(RUN_LIST.name).params(value).into_parts();
                let cancel_cloned = options.cancel.clone();
                let raw = runtime
                    .wait(async move { race_cancel(cancel_cloned.as_ref(), raw_call).await });
                raw.and_then(|value| serde_json::from_value(value).map_err(Error::shape))
            }
            Err(error) => Err(error),
        };
        if !state.record_batch_result(chunk, remaining, options.include_report, cancel, result) {
            break;
        }
        offset = end;
    }
    state.finish(run_ids)
}

/// Stops each selected Run in `targets`, blocking the calling thread (blocking
/// twin of [`crate::stop_runs`]).
#[expect(
    clippy::needless_pass_by_value,
    reason = "matches the async stop_runs owned-options signature"
)]
pub fn stop_runs<T: Into<StopRunTarget>>(
    connection: &impl Connection,
    targets: impl IntoIterator<Item = T>,
    options: StopRunsOptions,
) -> Vec<StopRunOutcome> {
    let targets: Vec<StopRunTarget> = targets.into_iter().map(Into::into).collect();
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
        let view: RunView = match connection.open_run(&target.run_id) {
            Ok(view) => view,
            Err(error) => {
                outcomes.push(StopRunOutcome::Failed {
                    run_id: target.run_id,
                    error,
                });
                continue;
            }
        };
        let async_view = view.into_inner();
        let runtime = async_view.runtime();
        let (run_id, call) = target.into_stop_call(&async_view);
        let cancel_cloned = options.cancel.clone();
        let outcome = runtime.wait(async move {
            let result = race_cancel(cancel_cloned.as_ref(), call).await;
            async_view.close();
            result
        });
        outcomes.push(classify_stop_outcome(run_id, outcome));
    }
    outcomes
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
