//! Blocking twins of [`crate::inspect_runs`] and [`crate::stop_runs`]
//! (ADR 0081, #4833).

use std::collections::HashMap;

use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::run::{Lifecycle, RUN_LIST, RunId, RunIndexRow, RunList, RunListParams};
use serde_json::Value;

use super::{ClientConnection, Connection, RunView};
use crate::error::Error;
use crate::selection::{
    InspectRunOutcome, InspectRunsOptions, SelectionCancel, StopRunOutcome, StopRunTarget,
    StopRunsOptions,
};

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

/// Inspects each Run ID in `run_ids`, blocking the calling thread (blocking
/// twin of [`crate::inspect_runs`]).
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
        Err(error) => {
            if is_cancelled(cancel) {
                return run_ids
                    .iter()
                    .cloned()
                    .map(|run_id| InspectRunOutcome::Cancelled { run_id })
                    .collect();
            }
            if is_authorization_refusal(&error) {
                return run_ids
                    .iter()
                    .cloned()
                    .map(|run_id| InspectRunOutcome::Denied {
                        run_id,
                        error: error.clone_without_source(),
                    })
                    .collect();
            }
            return run_ids
                .iter()
                .cloned()
                .map(|run_id| InspectRunOutcome::Failed {
                    run_id,
                    error: error.clone_without_source(),
                })
                .collect();
        }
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
}
