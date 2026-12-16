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

/// Merges a newer [`SessionRecoveryReport`] onto an earlier one for the same
/// Session, preserving prior `input_dispatched: true` delivery evidence and
/// any prior `saved_identity_retained` name (#4785).
pub(crate) fn merge_recovery_report(
    previous: Option<&SessionRecoveryReport>,
    mut incoming: SessionRecoveryReport,
) -> SessionRecoveryReport {
    if let Some(previous) = previous {
        if previous.input_dispatched {
            incoming.input_dispatched = true;
        }
        if incoming.saved_identity_retained.is_none() {
            incoming
                .saved_identity_retained
                .clone_from(&previous.saved_identity_retained);
        }
    }
    incoming
}

/// Persists `report` into the lazily created `page_session_recovery` table in
/// the Run's SQLite state, merging with any existing row for the same
/// Session so prior delivery evidence is never downgraded (#4785).
pub(crate) fn upsert_recovery_report(
    connection: &rusqlite::Connection,
    report: &SessionRecoveryReport,
) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS page_session_recovery \
         (session_id TEXT NOT NULL PRIMARY KEY, report TEXT NOT NULL) STRICT",
    )?;
    let existing: Option<String> = {
        let mut stmt = connection
            .prepare_cached("SELECT report FROM page_session_recovery WHERE session_id = ?1")?;
        let mut rows = stmt.query([report.session_id.0.as_str()])?;
        match rows.next()? {
            Some(row) => Some(row.get(0)?),
            None => None,
        }
    };
    let previous = existing
        .as_deref()
        .and_then(|raw| serde_json::from_str::<SessionRecoveryReport>(raw).ok());
    let merged = merge_recovery_report(previous.as_ref(), report.clone());
    let encoded = serde_json::to_string(&merged)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    connection
        .prepare_cached(
            "INSERT INTO page_session_recovery (session_id, report) VALUES (?1, ?2) \
             ON CONFLICT(session_id) DO UPDATE SET report = excluded.report",
        )?
        .execute(rusqlite::params![merged.session_id.0, encoded])
        .map(drop)
}

/// Loads all persisted [`SessionRecoveryReport`] entries from the lazily
/// created `page_session_recovery` table if it exists in `connection` (#4785).
pub(crate) fn load_persisted_reports(
    connection: &rusqlite::Connection,
) -> rusqlite::Result<BTreeMap<SessionId, SessionRecoveryReport>> {
    let table_exists: bool = connection
        .prepare_cached(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master \
             WHERE type = 'table' AND name = 'page_session_recovery')",
        )?
        .query_row([], |row| row.get(0))?;
    if !table_exists {
        return Ok(BTreeMap::new());
    }
    let mut stmt = connection
        .prepare_cached("SELECT report FROM page_session_recovery ORDER BY session_id")?;
    let mut rows = stmt.query([])?;
    let mut reports = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let raw: String = row.get(0)?;
        match serde_json::from_str::<SessionRecoveryReport>(&raw) {
            Ok(entry) => {
                reports.insert(entry.session_id.clone(), entry);
            }
            Err(error) => {
                tracing::debug!(%error, "ignoring unreadable page_session_recovery row");
            }
        }
    }
    Ok(reports)
}

/// Per-Run, per-Session ledger of unconfirmed recovery records emitted into
/// `RunReport.kind_parts["session_recovery"]` by [`SessionRecoveryReportPart`].
/// Keeping this ledger in memory alongside SQLite `page_session_recovery` and
/// sealed `page_sessions.source` guarantees that recovery reports and
/// `needs_review` verdicts survive both when SQLite run-state writes fail at
/// `Stage::Storage` and across restarts or closed Sessions (#4785).
#[derive(Clone, Default)]
pub(crate) struct SessionRecoveryLedger {
    runs: Arc<crate::sync::Mutex<BTreeMap<RunId, BTreeMap<SessionId, SessionRecoveryReport>>>>,
}

impl SessionRecoveryLedger {
    /// Records an unconfirmed recovery outcome for `(run_id, entry.session_id)`.
    /// Preserves prior `input_dispatched: true` delivery evidence and any prior
    /// `saved_identity_retained` name so later non-input failures or reads
    /// never downgrade original delivery evidence (#4785).
    pub(crate) fn record(&self, run_id: &RunId, entry: SessionRecoveryReport) {
        let mut runs = self.runs.lock();
        if !runs.contains_key(run_id)
            && runs.len() >= MAX_TRACKED_RUNS
            && let Some(oldest) = runs.keys().next().cloned()
        {
            runs.remove(&oldest);
        }
        let per_run = runs.entry(run_id.clone()).or_default();
        let merged = merge_recovery_report(per_run.get(&entry.session_id), entry);
        per_run.insert(merged.session_id.clone(), merged);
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
    fn apply_entries(entries: &[SessionRecoveryReport], report: &mut RunReport) {
        if entries.is_empty() {
            return;
        }
        let sessions: Vec<String> = entries.iter().map(|e| e.session_id.0.clone()).collect();
        let count = entries.len();
        let value = serde_json::to_value(entries)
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
                path: None,
                details: None,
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
        connection: &rusqlite::Connection,
        report: &mut RunReport,
    ) -> rusqlite::Result<()> {
        let mut combined = load_persisted_reports(connection)?;
        for entry in self.0.for_run(&report.run_id) {
            let merged = merge_recovery_report(combined.get(&entry.session_id), entry);
            combined.insert(merged.session_id.clone(), merged);
        }
        let entries: Vec<SessionRecoveryReport> = combined.into_values().collect();
        Self::apply_entries(&entries, report);
        Ok(())
    }

    fn fill_without_state(&self, _kind: RunKind, report: &mut RunReport) {
        let entries = self.0.for_run(&report.run_id);
        Self::apply_entries(&entries, report);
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

#[cfg(test)]
mod tests {
    use goodfetch_engine::runs::ReportPart as _;
    use goodfetch_protocol::page::session::SessionStateSummary;
    use goodfetch_protocol::run::{Completeness, Lifecycle, RunUsage, Verdict};

    use super::*;

    fn sample_report(
        session_id: &str,
        stage: SessionPersistenceStage,
        operation: &str,
        input_dispatched: bool,
        saved_identity_retained: Option<&str>,
    ) -> SessionRecoveryReport {
        SessionRecoveryReport {
            session_id: SessionId(session_id.to_owned()),
            recovery_confirmed: false,
            stage,
            operation: operation.to_owned(),
            input_dispatched,
            last_durable: SessionStateSummary::default(),
            latest_observation: SessionStateSummary::default(),
            saved_identity_retained: saved_identity_retained.map(str::to_owned),
        }
    }

    fn empty_run_report(run_id: &str) -> RunReport {
        let now = std::time::UNIX_EPOCH;
        RunReport {
            run_id: RunId::parse(run_id).unwrap(),
            lifecycle: Lifecycle::Finished,
            stop_reason: None,
            verdict: Verdict::Verified,
            verdict_reasons: Vec::new(),
            completeness: Completeness::Complete,
            completeness_reasons: Vec::new(),
            started_at: now,
            ended_at: now,
            usage: RunUsage::default(),
            weakened: Vec::new(),
            plan: None,
            policy_version: None,
            settings: None,
            plugins: None,
            warnings: Vec::new(),
            recording: None,
            clean_up_rules: None,
            cache_mode: None,
            checkpoint: None,
            nothing_done: None,
            uncertain_effects: None,
            error: None,
            redone: None,
            kind_parts: serde_json::Map::new(),
        }
    }

    #[test]
    fn fill_reads_sqlite_persisted_reports_and_merges_with_in_memory_ledger() {
        #[expect(
            clippy::disallowed_methods,
            reason = "test opens SQLite directly to seed or inspect fixture database"
        )]
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        assert!(load_persisted_reports(&conn).unwrap().is_empty());

        let s1_persisted = sample_report(
            "run-1/session-1",
            SessionPersistenceStage::Capture,
            "page.click",
            true,
            None,
        );
        let s2_persisted = sample_report(
            "run-1/session-2",
            SessionPersistenceStage::Storage,
            "session.save_identity",
            false,
            Some("acct-vault"),
        );
        upsert_recovery_report(&conn, &s1_persisted).unwrap();
        upsert_recovery_report(&conn, &s2_persisted).unwrap();

        // Subsequent non-input upsert on session-1 must never downgrade input_dispatched.
        let s1_followup = sample_report(
            "run-1/session-1",
            SessionPersistenceStage::ConsentScope,
            "session.save_identity",
            false,
            Some("acct-main"),
        );
        upsert_recovery_report(&conn, &s1_followup).unwrap();

        // Fresh empty ledger (simulating restart + run.resume -> run.finish without touching sessions).
        let empty_ledger = SessionRecoveryLedger::default();
        let part = SessionRecoveryReportPart(empty_ledger);
        let mut report = empty_run_report("run-1");
        part.fill(&conn, &mut report).unwrap();

        assert_eq!(report.verdict, Verdict::NeedsReview);
        assert!(
            report
                .warnings
                .iter()
                .any(|w| w.code == SESSION_RECOVERY_UNCONFIRMED)
        );
        let entries: Vec<SessionRecoveryReport> =
            serde_json::from_value(report.kind_parts["session_recovery"].clone()).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].session_id.0, "run-1/session-1");
        assert!(entries[0].input_dispatched);
        assert_eq!(
            entries[0].saved_identity_retained.as_deref(),
            Some("acct-main")
        );
        assert_eq!(entries[1].session_id.0, "run-1/session-2");
        assert_eq!(entries[1].stage, SessionPersistenceStage::Storage);
        assert_eq!(
            entries[1].saved_identity_retained.as_deref(),
            Some("acct-vault")
        );

        // Merging an in-memory ledger entry preserves prior SQLite delivery evidence and retained identity.
        let ledger = SessionRecoveryLedger::default();
        ledger.record(
            &RunId::parse("run-1").unwrap(),
            sample_report(
                "run-1/session-1",
                SessionPersistenceStage::Storage,
                "page.goto",
                false,
                None,
            ),
        );
        let merged_part = SessionRecoveryReportPart(ledger);
        let mut merged_report = empty_run_report("run-1");
        merged_part.fill(&conn, &mut merged_report).unwrap();
        let merged_entries: Vec<SessionRecoveryReport> =
            serde_json::from_value(merged_report.kind_parts["session_recovery"].clone()).unwrap();
        assert_eq!(merged_entries.len(), 2);
        assert!(merged_entries[0].input_dispatched);
        assert_eq!(
            merged_entries[0].saved_identity_retained.as_deref(),
            Some("acct-main")
        );
        assert_eq!(merged_entries[0].stage, SessionPersistenceStage::Storage);
    }
}
