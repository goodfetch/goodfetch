//! Blocking twins of [`crate::RunSelection::start`], [`crate::inspect_runs`],
//! and [`crate::stop_runs`] (ADR 0081, #4832, #4833).

use std::collections::HashMap;
use std::future::IntoFuture as _;

use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::run::{Lifecycle, RUN_LIST, RunId, RunIndexRow, RunList, RunListParams};
use serde_json::Value;

use super::{ClientConnection, Connection, Run, RunView};
use crate::error::Error;
use crate::run::DispatchFlag;
use crate::selection::{
    DispatchDecision, InspectRunOutcome, InspectRunsOptions, PlannedRun, RunSelection,
    SelectedRunKind, SelectionCancel, SelectionReview, StartOutcome, StartSelectionOptions,
    StopRunOutcome, StopRunTarget, StopRunsOptions, UnsentReason, configure_handlerless,
    configure_start,
};

/// Blocking twin of [`crate::StartRunOutcome`].
pub type BlockingStartRunOutcome = StartOutcome<Run>;

fn wait_future(
    core: &crate::connection::Core,
    fut: impl std::future::Future<Output = Result<crate::Run, Error>> + Send + 'static,
    cancel: Option<SelectionCancel>,
) -> Result<Run, Error> {
    core.wait(async move {
        match cancel {
            Some(cancel) => tokio::select! {
                biased;
                () = cancel.wait() => Err(Error::cancelled_by_program()),
                outcome = fut => outcome,
            },
            None => fut.await,
        }
    })
    .map(Run::from)
}

fn send_blocking_start(
    connection: &impl Connection,
    planned: &PlannedRun,
    options: &StartSelectionOptions,
) -> BlockingStartRunOutcome {
    if is_cancelled(options.cancel.as_ref()) {
        return BlockingStartRunOutcome::Unsent {
            position: planned.position,
            run_id: planned.run_id.clone(),
            reason: UnsentReason::Cancelled,
            error: None,
        };
    }
    if let DispatchDecision::Deny(reason) = options.check_authorize(planned) {
        return BlockingStartRunOutcome::Unsent {
            position: planned.position,
            run_id: planned.run_id.clone(),
            reason,
            error: None,
        };
    }
    let dispatched = DispatchFlag::new();
    let cancel = options.cancel.clone();
    let result = match &planned.spec.kind {
        SelectedRunKind::Run { .. } => {
            let super::Start(inner, core) = connection.start();
            let configured =
                configure_start(inner, planned, options.dispatch_timeout, dispatched.clone());
            wait_future(&core, configured.into_future(), cancel)
        }
        SelectedRunKind::Recipe { recipe, detached } => {
            let super::HandlerlessStart(inner, core) = connection.start_recipe(recipe);
            let configured = configure_handlerless(
                inner,
                planned,
                *detached,
                options.dispatch_timeout,
                dispatched.clone(),
            );
            wait_future(&core, configured.into_future(), cancel)
        }
        SelectedRunKind::Catalog { target, detached } => {
            let super::HandlerlessStart(inner, core) = connection.start_catalog_run(target.clone());
            let configured = configure_handlerless(
                inner,
                planned,
                *detached,
                options.dispatch_timeout,
                dispatched.clone(),
            );
            wait_future(&core, configured.into_future(), cancel)
        }
    };
    BlockingStartRunOutcome::from_result(
        planned.position,
        planned.run_id.clone(),
        result,
        dispatched.is_marked(),
    )
}

/// Starts every selected Run in `review` over a blocking [`Connection`] with
/// automatic transport replay suppressed (`no_resend`), blocking the calling
/// thread until every reviewed entry settles.
///
/// # Errors
///
/// `invalid_params` (with zero wire calls) if `review` is stale or does not
/// belong to `selection`.
#[expect(
    clippy::needless_pass_by_value,
    reason = "matches the async RunSelection::start owned-options signature"
)]
pub fn start_selection(
    connection: &impl Connection,
    selection: &RunSelection,
    review: &SelectionReview,
    options: StartSelectionOptions,
) -> Result<Vec<BlockingStartRunOutcome>, Error> {
    selection.verify_review(review)?;
    if review.is_empty() {
        return Ok(Vec::new());
    }
    let mut outcomes = Vec::with_capacity(review.len());
    for planned in review.planned() {
        outcomes.push(send_blocking_start(connection, planned, &options));
    }
    Ok(outcomes)
}

fn is_cancelled(cancel: Option<&SelectionCancel>) -> bool {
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

fn blocking_inspect_list_failure(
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

    let params = RunListParams {
        run_ids: run_ids.to_vec(),
        ..RunListParams::default()
    };
    let listed: Result<RunList, Error> = (|| {
        let value = serde_json::to_value(params).map_err(Error::shape)?;
        let raw: Value = connection.call(RUN_LIST.name).params(value).send()?;
        serde_json::from_value(raw).map_err(Error::shape)
    })();
    let listed = match listed {
        Ok(listed) => listed,
        Err(error) => return blocking_inspect_list_failure(run_ids, cancel, &error),
    };

    let mut rows_by_id: HashMap<RunId, RunIndexRow> = listed
        .runs
        .into_iter()
        .map(|row| (row.run_id.clone(), row))
        .collect();

    let mut outcomes = Vec::with_capacity(run_ids.len());
    for run_id in run_ids {
        if is_cancelled(cancel) {
            outcomes.push(InspectRunOutcome::Cancelled {
                run_id: run_id.clone(),
            });
            continue;
        }
        let Some(row) = rows_by_id.remove(run_id) else {
            outcomes.push(InspectRunOutcome::NotFound {
                run_id: run_id.clone(),
            });
            continue;
        };
        if !options.include_report || row.lifecycle == Lifecycle::Running {
            outcomes.push(InspectRunOutcome::Inspected {
                run_id: run_id.clone(),
                row,
                report: None,
                report_error: None,
            });
            continue;
        }
        let view = match connection.open_run(run_id) {
            Ok(view) => view,
            Err(error) => {
                outcomes.push(InspectRunOutcome::Failed {
                    run_id: run_id.clone(),
                    error,
                });
                continue;
            }
        };
        match view.report().send() {
            Ok(report) => outcomes.push(InspectRunOutcome::Inspected {
                run_id: run_id.clone(),
                row,
                report: Some(report),
                report_error: None,
            }),
            Err(report_error) => {
                if is_cancelled(cancel) {
                    outcomes.push(InspectRunOutcome::Cancelled {
                        run_id: run_id.clone(),
                    });
                } else if is_authorization_refusal(&report_error) {
                    outcomes.push(InspectRunOutcome::Denied {
                        run_id: run_id.clone(),
                        error: report_error,
                    });
                } else {
                    outcomes.push(InspectRunOutcome::Inspected {
                        run_id: run_id.clone(),
                        row,
                        report: None,
                        report_error: Some(report_error),
                    });
                }
            }
        }
        view.close();
    }
    outcomes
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
        let mut call = async_view.stop().no_resend();
        if let Some(expected_instance) = target.expected_instance {
            call = call.expected_instance(expected_instance);
        }
        match target.timeout {
            Some(Some(timeout)) => call = call.timeout(timeout),
            Some(None) => call = call.no_timeout(),
            None => {}
        }
        let cancel_cloned = options.cancel.clone();
        let outcome = runtime.wait(async move {
            let result = match cancel_cloned {
                Some(cancel) => tokio::select! {
                    biased;
                    () = cancel.wait() => Err(Error::cancelled_by_program()),
                    answer = call => answer,
                },
                None => call.await,
            };
            async_view.close();
            result
        });
        match outcome {
            Ok(report) => outcomes.push(StopRunOutcome::Stopped {
                run_id: target.run_id,
                report,
            }),
            Err(error) => {
                if is_stop_uncertain(&error) {
                    outcomes.push(StopRunOutcome::Uncertain {
                        run_id: target.run_id,
                        error,
                    });
                } else if is_stop_refusal(&error) {
                    let continuity_failed = error.code() == ErrorCode::RUN_CONFLICT;
                    outcomes.push(StopRunOutcome::Refused {
                        run_id: target.run_id,
                        error,
                        continuity_failed,
                    });
                } else {
                    outcomes.push(StopRunOutcome::Failed {
                        run_id: target.run_id,
                        error,
                    });
                }
            }
        }
    }
    outcomes
}

impl ClientConnection {
    /// Blocking twin of [`crate::ClientConnection::inspect_runs`].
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
        let connection = self.0.clone();
        let selection = selection.clone();
        let review = review.clone();
        let outcomes = self.0.wait(async move {
            selection
                .start_on_client(&review, &connection, options)
                .await
        })?;
        Ok(outcomes
            .into_iter()
            .map(|outcome| outcome.map_run(Run::from))
            .collect())
    }
}
