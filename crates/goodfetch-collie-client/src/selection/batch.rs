//! Batching and per-target state machines shared by async and blocking
//! [`super::inspect_runs`] and [`super::stop_runs`] (ADR 0081).

use std::collections::HashMap;

use goodfetch_protocol::error_code::ErrorCode;
use goodfetch_protocol::run::{
    Lifecycle, RUN_LIST_REPORT_LIMIT, RunId, RunIndexRow, RunList, RunListParams, RunListReport,
    RunReport,
};
use serde_json::Value;

use super::{
    InspectRunOutcome, InspectRunsOptions, SelectionCancel, StopRunOutcome, StopRunTarget,
    StopRunsOptions, dedup_run_ids, is_authorization_refusal, is_cancelled, is_stop_refusal,
    is_stop_uncertain,
};
use crate::answer::Answer;
use crate::error::Error;
use crate::run_view::RunView;

struct InspectedRun {
    row: RunIndexRow,
    report: Option<Answer<RunReport>>,
    report_error: Option<Error>,
}

enum ResolvedInspect {
    Inspected(Box<InspectedRun>),
    NotFound,
    Denied(Error),
    Cancelled,
    Failed(Error),
}

impl ResolvedInspect {
    fn inspected(
        row: RunIndexRow,
        report: Option<Answer<RunReport>>,
        report_error: Option<Error>,
    ) -> Self {
        Self::Inspected(Box::new(InspectedRun {
            row,
            report,
            report_error,
        }))
    }

    fn clone_for(&self, run_id: RunId) -> InspectRunOutcome {
        match self {
            Self::Inspected(inspected) => InspectRunOutcome::Inspected {
                run_id,
                row: inspected.row.clone(),
                report: inspected.report.clone(),
                report_error: inspected
                    .report_error
                    .as_ref()
                    .map(Error::clone_without_source),
            },
            Self::NotFound => InspectRunOutcome::NotFound { run_id },
            Self::Denied(error) => InspectRunOutcome::Denied {
                run_id,
                error: error.clone_without_source(),
            },
            Self::Cancelled => InspectRunOutcome::Cancelled { run_id },
            Self::Failed(error) => InspectRunOutcome::Failed {
                run_id,
                error: error.clone_without_source(),
            },
        }
    }

    fn into_outcome(self, run_id: RunId) -> InspectRunOutcome {
        match self {
            Self::Inspected(inspected) => {
                let InspectedRun {
                    row,
                    report,
                    report_error,
                } = *inspected;
                InspectRunOutcome::Inspected {
                    run_id,
                    row,
                    report,
                    report_error,
                }
            }
            Self::NotFound => InspectRunOutcome::NotFound { run_id },
            Self::Denied(error) => InspectRunOutcome::Denied { run_id, error },
            Self::Cancelled => InspectRunOutcome::Cancelled { run_id },
            Self::Failed(error) => InspectRunOutcome::Failed { run_id, error },
        }
    }
}

pub(crate) struct InspectBatchState {
    resolved: HashMap<RunId, ResolvedInspect>,
}

impl InspectBatchState {
    pub(crate) fn new(unique_len: usize) -> Self {
        Self {
            resolved: HashMap::with_capacity(unique_len),
        }
    }

    pub(crate) fn cancel_remaining(&mut self, remaining: &[RunId]) {
        for run_id in remaining {
            self.resolved
                .insert(run_id.clone(), ResolvedInspect::Cancelled);
        }
    }

    pub(crate) fn record_batch_result(
        &mut self,
        chunk: &[RunId],
        remaining_from_chunk: &[RunId],
        include_report: bool,
        cancel: Option<&SelectionCancel>,
        result: Result<Answer<RunList>, Error>,
    ) -> bool {
        match result {
            Ok(listed) => {
                self.record_batch_ok(chunk, include_report, listed);
                true
            }
            Err(error) => {
                self.record_batch_err(remaining_from_chunk, cancel, error);
                false
            }
        }
    }

    fn record_batch_ok(&mut self, chunk: &[RunId], include_report: bool, listed: Answer<RunList>) {
        let (mut listed, mut raw_list) = listed.into_parts();
        let mut raw_reports = raw_list
            .as_object_mut()
            .and_then(|obj| obj.remove("reports"))
            .and_then(|val| match val {
                Value::Object(map) => Some(map),
                _ => None,
            });
        let mut rows_by_id: HashMap<RunId, RunIndexRow> = listed
            .runs
            .into_iter()
            .map(|row| (row.run_id.clone(), row))
            .collect();

        for run_id in chunk {
            let Some(row) = rows_by_id.remove(run_id) else {
                self.resolved
                    .insert(run_id.clone(), ResolvedInspect::NotFound);
                continue;
            };
            if !include_report || row.lifecycle == Lifecycle::Running {
                self.resolved
                    .insert(run_id.clone(), ResolvedInspect::inspected(row, None, None));
                continue;
            }
            let outcome = match listed.reports.remove(run_id) {
                Some(RunListReport::Available { report }) => {
                    let raw_report = raw_reports
                        .as_mut()
                        .and_then(|map| map.remove(run_id.as_str()))
                        .and_then(|mut entry| {
                            entry.as_object_mut().and_then(|obj| obj.remove("report"))
                        })
                        .unwrap_or_else(|| serde_json::to_value(&*report).unwrap_or(Value::Null));
                    ResolvedInspect::inspected(
                        row,
                        Some(Answer::from_parts(*report, raw_report)),
                        None,
                    )
                }
                Some(RunListReport::Unavailable { error }) => {
                    let decoded = Error::answered(error);
                    if is_authorization_refusal(&decoded) {
                        ResolvedInspect::Denied(decoded)
                    } else {
                        ResolvedInspect::inspected(row, None, Some(decoded))
                    }
                }
                None => ResolvedInspect::inspected(row, None, None),
            };
            self.resolved.insert(run_id.clone(), outcome);
        }
    }

    fn record_batch_err(
        &mut self,
        remaining: &[RunId],
        cancel: Option<&SelectionCancel>,
        error: Error,
    ) {
        if is_cancelled(cancel) {
            self.cancel_remaining(remaining);
            return;
        }
        let denied = is_authorization_refusal(&error);
        let Some((last, rest)) = remaining.split_last() else {
            return;
        };
        for run_id in rest {
            let entry = if denied {
                ResolvedInspect::Denied(error.clone_without_source())
            } else {
                ResolvedInspect::Failed(error.clone_without_source())
            };
            self.resolved.insert(run_id.clone(), entry);
        }
        let last_entry = if denied {
            ResolvedInspect::Denied(error)
        } else {
            ResolvedInspect::Failed(error)
        };
        self.resolved.insert(last.clone(), last_entry);
    }

    pub(crate) fn finish(mut self, run_ids: &[RunId]) -> Vec<InspectRunOutcome> {
        let mut remaining_counts: HashMap<&RunId, usize> =
            HashMap::with_capacity(self.resolved.len());
        for run_id in run_ids {
            *remaining_counts.entry(run_id).or_insert(0) += 1;
        }
        let mut outcomes = Vec::with_capacity(run_ids.len());
        for run_id in run_ids {
            let is_last = match remaining_counts.get_mut(run_id) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(count) => {
                    *count = 0;
                    true
                }
                None => true,
            };
            let outcome = if is_last {
                match self.resolved.remove(run_id) {
                    Some(entry) => entry.into_outcome(run_id.clone()),
                    None => InspectRunOutcome::Cancelled {
                        run_id: run_id.clone(),
                    },
                }
            } else {
                match self.resolved.get(run_id) {
                    Some(entry) => entry.clone_for(run_id.clone()),
                    None => InspectRunOutcome::Cancelled {
                        run_id: run_id.clone(),
                    },
                }
            };
            outcomes.push(outcome);
        }
        outcomes
    }
}

pub(crate) struct InspectBatchPlan {
    unique: Vec<RunId>,
    offset: usize,
    options: InspectRunsOptions,
    state: InspectBatchState,
}

impl InspectBatchPlan {
    pub(crate) fn start(
        run_ids: &[RunId],
        options: InspectRunsOptions,
    ) -> Result<Self, Vec<InspectRunOutcome>> {
        if run_ids.is_empty() {
            return Err(Vec::new());
        }
        if is_cancelled(options.cancel.as_ref()) {
            return Err(run_ids
                .iter()
                .cloned()
                .map(|run_id| InspectRunOutcome::Cancelled { run_id })
                .collect());
        }
        let unique = dedup_run_ids(run_ids);
        let state = InspectBatchState::new(unique.len());
        Ok(Self {
            unique,
            offset: 0,
            options,
            state,
        })
    }

    pub(crate) fn cancel(&self) -> Option<&SelectionCancel> {
        self.options.cancel.as_ref()
    }

    pub(crate) fn next_batch(&mut self) -> Option<RunListParams> {
        if self.offset >= self.unique.len() {
            return None;
        }
        let remaining = &self.unique[self.offset..];
        if is_cancelled(self.options.cancel.as_ref()) {
            self.state.cancel_remaining(remaining);
            self.offset = self.unique.len();
            return None;
        }
        let end = (self.offset + RUN_LIST_REPORT_LIMIT).min(self.unique.len());
        let chunk = &self.unique[self.offset..end];
        Some(RunListParams {
            run_ids: chunk.to_vec(),
            include_report: self.options.include_report,
            ..RunListParams::default()
        })
    }

    pub(crate) fn record(&mut self, result: Result<Answer<RunList>, Error>) -> bool {
        let end = (self.offset + RUN_LIST_REPORT_LIMIT).min(self.unique.len());
        let remaining = &self.unique[self.offset..];
        let chunk = &self.unique[self.offset..end];
        let keep_going = self.state.record_batch_result(
            chunk,
            remaining,
            self.options.include_report,
            self.options.cancel.as_ref(),
            result,
        );
        self.offset = if keep_going { end } else { self.unique.len() };
        keep_going
    }

    pub(crate) fn finish(self, run_ids: &[RunId]) -> Vec<InspectRunOutcome> {
        self.state.finish(run_ids)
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

pub(crate) struct StopRunPlan {
    targets: std::vec::IntoIter<StopRunTarget>,
    options: StopRunsOptions,
    outcomes: Vec<StopRunOutcome>,
}

pub(crate) struct ReadyStop {
    pub(crate) run_id: RunId,
    pub(crate) view: RunView,
    pub(crate) target: StopRunTarget,
}

impl StopRunPlan {
    pub(crate) fn new(targets: Vec<StopRunTarget>, options: StopRunsOptions) -> Self {
        let cap = targets.len();
        Self {
            targets: targets.into_iter(),
            options,
            outcomes: Vec::with_capacity(cap),
        }
    }

    pub(crate) fn cancel(&self) -> Option<&SelectionCancel> {
        self.options.cancel.as_ref()
    }

    pub(crate) fn next_ready<O>(&mut self, mut open_run: O) -> Option<ReadyStop>
    where
        O: FnMut(&RunId) -> Result<RunView, Error>,
    {
        let cancel = self.options.cancel.as_ref();
        for target in self.targets.by_ref() {
            if is_cancelled(cancel) {
                self.outcomes.push(StopRunOutcome::Unsent {
                    run_id: target.run_id,
                });
                continue;
            }
            match open_run(&target.run_id) {
                Ok(view) => {
                    return Some(ReadyStop {
                        run_id: target.run_id.clone(),
                        view,
                        target,
                    });
                }
                Err(error) => {
                    self.outcomes.push(StopRunOutcome::Failed {
                        run_id: target.run_id,
                        error,
                    });
                }
            }
        }
        None
    }

    pub(crate) fn record(&mut self, run_id: RunId, result: Result<Answer<RunReport>, Error>) {
        self.outcomes.push(classify_stop_outcome(run_id, result));
    }

    pub(crate) fn finish(self) -> Vec<StopRunOutcome> {
        self.outcomes
    }
}

pub(crate) fn encode_run_list_params(params: &RunListParams) -> Result<Value, Error> {
    serde_json::to_value(params).map_err(Error::shape)
}

pub(crate) fn decode_run_list(raw: Value) -> Result<Answer<RunList>, Error> {
    serde_json::from_value(raw).map_err(Error::shape)
}
