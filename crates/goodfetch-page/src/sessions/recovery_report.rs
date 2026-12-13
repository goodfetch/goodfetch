//! Session persistence failure classification, unconfirmed recovery ledger,
//! Run recovery [`ReportPart`](goodfetch_engine::runs::ReportPart), and
//! non-sensitive Provenance entries (ADRs 0048, 0092 and 0142; Spec #4748 /
//! #4785).

use std::collections::BTreeMap;
use std::sync::Arc;

use goodfetch_engine::CallError;
use goodfetch_protocol::page::SessionId;
use goodfetch_protocol::page::session::{
    SESSION_PERSISTENCE_FAILED, SessionPersistenceFailedDetails, SessionPersistenceStage,
    SessionRecoveryReport,
};
use goodfetch_protocol::run::warning::SESSION_RECOVERY_UNCONFIRMED;
use goodfetch_protocol::run::{AxisReason, RunId, RunKind, RunReport, RunWarning};
use serde_json::{Value, json};

/// Upper bound on distinct Runs tracked in memory by [`SessionRecoveryLedger`]
/// so long-lived Daemons never accumulate unbounded recovery metadata.
const MAX_TRACKED_RUNS: usize = 512;

/// Describes the caller operation invoking Session state persistence so
/// failures report truthful delivery evidence without automatic retry (#4785).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PersistContext {
    /// Operation name (for example `"page.click"` or `"session.save_identity"`).
    pub(crate) operation: &'static str,
    /// Whether input or a site-reaching action had already been dispatched.
    pub(crate) input_dispatched: bool,
}

impl PersistContext {
    /// Post-input / post-action persistence context (`input_dispatched: true`).
    pub(crate) const fn after_input(operation: &'static str) -> Self {
        Self {
            operation,
            input_dispatched: true,
        }
    }

    /// Pre-input or explicit persistence context (`input_dispatched: false`).
    pub(crate) const fn without_input(operation: &'static str) -> Self {
        Self {
            operation,
            input_dispatched: false,
        }
    }
}

/// Per-Run, per-Session ledger of unconfirmed recovery records emitted into
/// `RunReport.kind_parts["session_recovery"]` by [`SessionRecoveryReportPart`].
/// Keeping this ledger in memory alongside sealed `page_sessions.source`
/// guarantees that recovery reports and `needs_review` verdicts survive even
/// when SQLite run-state writes themselves failed at `Stage::Storage` (#4785).
#[derive(Clone, Default)]
pub(crate) struct SessionRecoveryLedger {
    runs: Arc<crate::sync::Mutex<BTreeMap<RunId, BTreeMap<SessionId, SessionRecoveryReport>>>>,
}

impl SessionRecoveryLedger {
    /// Records an unconfirmed recovery outcome for `(run_id, entry.session_id)`.
    /// Preserves prior `input_dispatched: true` delivery evidence and any prior
    /// `saved_identity_retained` name so later non-input failures or reads
    /// never downgrade original delivery evidence (#4785).
    pub(crate) fn record(&self, run_id: &RunId, mut entry: SessionRecoveryReport) {
        let mut runs = self.runs.lock();
        if !runs.contains_key(run_id)
            && runs.len() >= MAX_TRACKED_RUNS
            && let Some(oldest) = runs.keys().next().cloned()
        {
            runs.remove(&oldest);
        }
        let per_run = runs.entry(run_id.clone()).or_default();
        if let Some(previous) = per_run.get(&entry.session_id) {
            if previous.input_dispatched {
                entry.input_dispatched = true;
            }
            if entry.saved_identity_retained.is_none() {
                entry
                    .saved_identity_retained
                    .clone_from(&previous.saved_identity_retained);
            }
        }
        per_run.insert(entry.session_id.clone(), entry);
    }

    /// Returns all recorded unconfirmed recovery entries for `run_id`, sorted
    /// deterministically by [`SessionId`].
    pub(crate) fn for_run(&self, run_id: &RunId) -> Vec<SessionRecoveryReport> {
        self.runs
            .lock()
            .get(run_id)
            .map(|per_run| per_run.values().cloned().collect())
            .unwrap_or_default()
    }
}

/// Adds `session_recovery`, the `session_recovery_unconfirmed` warning, and a
/// `needs_review` Verdict reason to a Run's report whenever one or more
/// Sessions suffered a persistence failure or withheld unsafe save (#4785).
pub(crate) struct SessionRecoveryReportPart(pub(crate) SessionRecoveryLedger);

impl SessionRecoveryReportPart {
    fn apply(&self, report: &mut RunReport) {
        let entries = self.0.for_run(&report.run_id);
        if entries.is_empty() {
            return;
        }
        let sessions: Vec<String> = entries.iter().map(|e| e.session_id.0.clone()).collect();
        let count = entries.len();
        let value = serde_json::to_value(&entries)
            .expect("invariant: SessionRecoveryReport always serializes to JSON");
        report
            .kind_parts
            .insert("session_recovery".to_owned(), value);
        if !report
            .warnings
            .iter()
            .any(|warning| warning.code == SESSION_RECOVERY_UNCONFIRMED)
        {
            report.warnings.push(RunWarning {
                code: SESSION_RECOVERY_UNCONFIRMED.to_owned(),
                message: format!(
                    "{count} Session(s) failed post-action persistence or had an unsafe save withheld; recovery is unconfirmed and last durable state may differ from the latest observation."
                ),
                sessions,
                folder: None,
            });
        }
        report.needs_review(AxisReason {
            code: SESSION_RECOVERY_UNCONFIRMED.to_owned(),
            message: format!(
                "{count} Session(s) left with unconfirmed recovery after persistence failure or withheld consent-scope save."
            ),
            count: Some(u64::try_from(count).expect("invariant: count fits in u64")),
            call_id: None,
        });
    }
}

impl goodfetch_engine::runs::ReportPart for SessionRecoveryReportPart {
    fn fill(
        &self,
        _connection: &rusqlite::Connection,
        report: &mut RunReport,
    ) -> rusqlite::Result<()> {
        self.apply(report);
        Ok(())
    }

    fn fill_without_state(&self, _kind: RunKind, report: &mut RunReport) {
        self.apply(report);
    }
}

/// Builds the typed non-retryable `session_persistence_failed` [`CallError`],
/// never interpolating raw cookie, storage, or credential values (#4785).
pub(crate) fn persistence_failed_error(
    session_id: &SessionId,
    operation: &str,
    stage: SessionPersistenceStage,
    input_dispatched: bool,
    saved_identity_retained: Option<String>,
) -> CallError {
    let stage_name = stage.as_str();
    let message = match (stage, input_dispatched) {
        (SessionPersistenceStage::ConsentScope, true) => format!(
            "Withheld saving Session state after `{operation}` because consent-scope evidence is unconfirmed; recovery is unconfirmed and input may already have reached the site."
        ),
        (SessionPersistenceStage::ConsentScope, false) => format!(
            "Withheld `{operation}` because consent-scope evidence is unconfirmed; saving would risk persisting unapproved consent state."
        ),
        (_, true) => format!(
            "Session state persistence failed at stage `{stage_name}` after `{operation}`; recovery is unconfirmed and input may already have reached the site."
        ),
        (_, false) => format!(
            "Session state persistence failed at stage `{stage_name}` during `{operation}`; recovery is unconfirmed."
        ),
    };
    let fix = if input_dispatched {
        format!(
            "Input or a site action may already have reached the site while Session persistence failed at stage `{stage_name}`. Do not automatically repeat `{operation}`; verify the outcome at the site and inspect the Run recovery report and Timeline before continuing."
        )
    } else if stage == SessionPersistenceStage::ConsentScope {
        match &saved_identity_retained {
            Some(name) => format!(
                "Consent-scope evidence is incomplete or was lost across restart, so saving was withheld; previous Saved identity `{name}` was retained intact. Re-verify consent scope or open a fresh Session before saving again."
            ),
            None => "Consent-scope evidence is incomplete or was lost across restart, so saving was withheld to avoid persisting unapproved consent state. Re-verify consent scope or open a fresh Session before saving again.".to_owned(),
        }
    } else {
        match &saved_identity_retained {
            Some(name) => format!(
                "Session state could not be persisted at stage `{stage_name}`; previous Saved identity `{name}` was retained intact. Verify browser connectivity, encryption key access, and storage health before retrying `{operation}`."
            ),
            None => format!(
                "Session state could not be persisted at stage `{stage_name}`. Verify browser connectivity, encryption key access, and storage health before retrying `{operation}`."
            ),
        }
    };
    let details = SessionPersistenceFailedDetails {
        session_id: session_id.clone(),
        operation: operation.to_owned(),
        stage,
        input_dispatched,
        recovery_confirmed: false,
        saved_identity_retained,
        fix,
    };
    CallError::new(&SESSION_PERSISTENCE_FAILED, message, &details)
}

/// Builds a non-sensitive Timeline / Provenance entry (`trace/provenance.jsonl`)
/// distinguishing `last_durable` from `latest_observation` with zero raw
/// credentials (ADRs 0048, 0092 and 0142; #4785).
pub(crate) fn provenance_entry(report: &SessionRecoveryReport) -> Value {
    let mut entry = json!({
        "action": "session_persistence_failed",
        "session_id": report.session_id,
        "operation": report.operation,
        "stage": report.stage,
        "input_dispatched": report.input_dispatched,
        "recovery_confirmed": report.recovery_confirmed,
        "last_durable": report.last_durable,
        "latest_observation": report.latest_observation,
    });
    if let Some(retained) = &report.saved_identity_retained {
        entry["saved_identity_retained"] = json!(retained);
    }
    entry
}
