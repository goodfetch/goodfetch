//! Cleanup must not discard a measured attempt or turn an unknown count into a leak.

use super::{AdapterError, AdapterTrialExecution, WarmAdapterSession};
use crate::container_pod::{BENCH_POD_RUN_LABEL, ContainerPodError, ContainerRunLabelGuard};

pub(crate) fn append_failed_reason(slot: &mut Option<String>, addition: &str) {
    match slot {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(addition);
        }
        None => *slot = Some(addition.to_owned()),
    }
}

/// A dispatched job may have usable evidence even when its driver could not
/// shut down cleanly. The caller must record the job and abort further work.
pub(crate) struct MeasuredTrial {
    pub execution: AdapterTrialExecution,
    pub teardown_error: Option<String>,
}

impl MeasuredTrial {
    pub(crate) fn retain(
        trial: Result<AdapterTrialExecution, AdapterError>,
    ) -> Result<Self, AdapterError> {
        let (execution, mut teardown_error) = match trial {
            Ok(execution) => (execution, None),
            Err(AdapterError::Teardown { execution, source }) => {
                (*execution, Some(source.to_string()))
            }
            Err(error) => return Err(error),
        };
        // For a completed cold run and an aborted warm job the driver
        // supplies the count *after* forced cleanup.
        if let Some(failure) = TeardownFailure::remaining(execution.surviving_children) {
            append_failed_reason(&mut teardown_error, &failure.detail);
        }
        let reported = reported_containers(&execution);
        if reported > 0 {
            append_failed_reason(
                &mut teardown_error,
                &format!("{reported} surviving container(s) reported by the driver"),
            );
        }
        Ok(Self {
            execution,
            teardown_error,
        })
    }
}

fn reported_containers(execution: &AdapterTrialExecution) -> u32 {
    execution
        .output
        .as_ref()
        .and_then(|output| output.container_pod.as_ref())
        .map_or(0, |pod| pod.surviving_containers)
}

/// One cold attempt or one warm session. Without driver-reported identities
/// the two observations of this service can overlap completely.
pub(crate) struct ServiceScope {
    guard: Option<ContainerRunLabelGuard>,
    reported: u32,
}

impl ServiceScope {
    pub(crate) fn new(guard: Option<ContainerRunLabelGuard>) -> Self {
        Self { guard, reported: 0 }
    }

    pub(crate) fn observe(&mut self, execution: &AdapterTrialExecution) {
        self.reported = self.reported.max(reported_containers(execution));
    }

    pub(crate) fn finish(self) -> Option<ServiceInspection> {
        let failure = self.guard.and_then(TeardownFailure::containers);
        if self.reported == 0 && failure.is_none() {
            return None;
        }
        let observed = failure.as_ref().map_or(0, |failure| failure.survivors);
        Some(ServiceInspection {
            survivors: self.reported.max(observed),
            // MeasuredTrial recorded the driver's own diagnostic at dispatch.
            detail: failure.map(|f| f.detail),
        })
    }
}

pub(crate) struct ServiceInspection {
    survivors: u32,
    pub detail: Option<String>,
}

impl ServiceInspection {
    pub(crate) fn account(&self, processes: &mut u32) {
        *processes = processes.saturating_add(self.survivors);
    }
}

/// A failed final check. Only observed survivors contribute to the count.
pub(crate) struct TeardownFailure {
    pub survivors: u32,
    pub detail: String,
}

impl TeardownFailure {
    pub(crate) fn account(&self, total: &mut u32) {
        *total = total.saturating_add(self.survivors);
    }

    pub(crate) fn containers(guard: ContainerRunLabelGuard) -> Option<Self> {
        let label = format!("{BENCH_POD_RUN_LABEL}={}", guard.run_label());
        match guard.verify_and_cleanup() {
            Ok(0) => None,
            Ok(survivors) => Some(Self {
                survivors,
                detail: format!(
                    "container scaffold left {survivors} surviving container(s) matching {label}"
                ),
            }),
            Err(error) => Some(Self {
                survivors: match &error {
                    ContainerPodError::InspectionFailed { survivors, .. } => *survivors,
                    _ => 0,
                },
                detail: format!("failed verifying surviving containers for {label}: {error}"),
            }),
        }
    }

    pub(crate) fn warm(session: WarmAdapterSession) -> Option<Self> {
        match session.close() {
            Ok(0) => None,
            Ok(survivors) => Some(Self::after_quit(survivors)),
            Err(AdapterError::Shutdown {
                surviving_children,
                detail,
            }) => Some(Self {
                survivors: surviving_children,
                detail,
            }),
            Err(error) => Some(Self {
                survivors: 0,
                detail: error.to_string(),
            }),
        }
    }

    pub(super) fn remaining(survivors: u32) -> Option<Self> {
        (survivors > 0).then(|| Self {
            survivors,
            detail: format!("{survivors} surviving child process(es) after cleanup"),
        })
    }

    pub(crate) fn after_quit(survivors: u32) -> Self {
        Self {
            survivors,
            detail: format!("warm session left {survivors} surviving child process(es) after quit"),
        }
    }
}

impl AdapterError {
    /// Preserve the typed primary error unless another cleanup failure must
    /// be reported alongside it.
    pub(super) fn with_cleanup(
        self,
        secondary: Option<Self>,
        residual: Option<TeardownFailure>,
    ) -> Self {
        if secondary.is_none() && residual.is_none() {
            return self;
        }
        let mut detail = self.to_string();
        if let Some(error) = secondary {
            detail.push_str("; ");
            detail.push_str(&error.to_string());
        }
        let mut surviving_children = 0;
        if let Some(failure) = residual {
            detail.push_str("; ");
            detail.push_str(&failure.detail);
            surviving_children = failure.survivors;
        }
        Self::Shutdown {
            surviving_children,
            detail,
        }
    }
}

pub(super) fn shutdown_result(
    survivors: u32,
    cause: Option<AdapterError>,
    cleanup: Result<(), AdapterError>,
) -> Result<u32, AdapterError> {
    let (first, second) = match (cause, cleanup) {
        (None, Ok(())) => return Ok(survivors),
        (Some(error), Ok(())) | (None, Err(error)) => (error, None),
        (Some(first), Err(second)) => (first, Some(second)),
    };
    let residual = (survivors > 0).then(|| TeardownFailure::after_quit(survivors));
    Err(first.with_cleanup(second, residual))
}
