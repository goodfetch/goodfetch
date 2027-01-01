//! Finalize each driver and its service scope once, including early exits.

use std::collections::BTreeMap;

use super::{
    CompareRequest, Layer3TrialRecord, LifecycleKind, MicroError, WarmAdapterSession,
    interrupted_session, invalidate_delivery, invalidate_mislabeled_lifecycle_records,
    warm_session_key,
};
use crate::adapter::{AdapterTrialExecution, ServiceScope, TeardownFailure, append_failed_reason};
use crate::container_pod::ContainerRunLabelGuard;

/// Drop warm processes before their label guards even on an unwind. A label
/// may already exist when its driver's startup fails.
#[derive(Default)]
pub(super) struct Drivers {
    pub warm: BTreeMap<String, WarmAdapterSession>,
    pub services: BTreeMap<String, ServiceScope>,
    pub cold: Option<ContainerRunLabelGuard>,
}

pub(super) fn stopped(id: &str, detail: String) -> MicroError {
    MicroError::WorkerFailed {
        brick: id.to_owned(),
        detail,
    }
}

pub(super) fn reject(record: &mut Layer3TrialRecord, failure: &TeardownFailure) {
    failure.account(&mut record.surviving_children);
    invalidate_delivery(record, Some(&failure.detail));
}

fn finish_service<'a>(
    service: ServiceScope,
    records: impl IntoIterator<Item = &'a mut Layer3TrialRecord>,
) -> Option<String> {
    let inspection = service.finish()?;
    for record in records {
        inspection.account(&mut record.surviving_children);
        invalidate_delivery(record, inspection.detail.as_deref());
    }
    inspection.detail
}

fn session_records<'a>(
    records: &'a mut [Layer3TrialRecord],
    session: &'a str,
) -> impl Iterator<Item = &'a mut Layer3TrialRecord> {
    records.iter_mut().filter(move |record| {
        let key = &record.key;
        record.lifecycle == LifecycleKind::Warm
            && warm_session_key(&key.arm, key.allocator.as_deref().unwrap_or_default()) == session
    })
}

pub(super) fn reject_session(
    records: &mut [Layer3TrialRecord],
    session: &str,
    failure: &TeardownFailure,
) {
    for record in session_records(records, session) {
        reject(record, failure);
    }
}

impl Drivers {
    /// A warm service remains live until quit. A cold service belongs only
    /// to this attempt, including when another cleanup error interrupted it.
    pub(super) fn finish_job(
        &mut self,
        session: &str,
        execution: &AdapterTrialExecution,
        record: &mut Layer3TrialRecord,
        interruption: &mut Option<String>,
    ) {
        if let Some(service) = self.services.get_mut(session) {
            service.observe(execution);
            return;
        }
        let mut service = ServiceScope::new(self.cold.take());
        service.observe(execution);
        if let Some(detail) = finish_service(service, [record]) {
            append_failed_reason(interruption, &detail);
        }
    }
}

/// Keep dispatch errors until every warm process and container label is
/// accounted for. Only then can the partial ledger be written atomically.
pub(super) fn run_cell(
    req: &CompareRequest,
    records: &mut Vec<Layer3TrialRecord>,
    run: impl FnOnce(&mut Drivers, &mut Vec<Layer3TrialRecord>) -> Result<(), MicroError>,
) -> Result<(), MicroError> {
    let start = records.len();
    let mut drivers = Drivers::default();
    let mut error = run(&mut drivers, records).err();
    let cell = &mut records[start..];
    let mut failed = |id: &str, detail: String| {
        error = Some(match error.take() {
            None => stopped(id, detail),
            Some(cause) => stopped(id, format!("{cause}; {detail}")),
        });
    };
    for (id, session) in drivers.warm {
        if let Some(failure) = TeardownFailure::warm(session) {
            reject_session(cell, &id, &failure);
            failed(&id, failure.detail);
        }
    }
    for (id, service) in drivers.services {
        if let Some(detail) = finish_service(service, session_records(cell, &id)) {
            failed(&id, detail);
        }
    }
    // A cold dispatch that did not produce a measurement still owns its
    // service label. It cannot contribute a synthetic trial.
    if let Some(guard) = drivers.cold {
        let id = guard.run_label().to_owned();
        if let Some(failure) = TeardownFailure::containers(guard) {
            failed(&id, failure.detail);
        }
    }

    match error {
        Some(MicroError::WorkerFailed { brick, detail }) => {
            Err(interrupted_session(req, records, &brick, detail))
        }
        Some(error) => Err(error),
        None => {
            invalidate_mislabeled_lifecycle_records(cell);
            Ok(())
        }
    }
}
