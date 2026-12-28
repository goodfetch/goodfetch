//! A live Run's warnings, `nothingDone`, and `redone` counters (ADRs 0102,
//! 0122, 0142 and 0145): extracted as a top-level Run power module so callers
//! such as `plugin_host::spend` and `runs` record warnings through
//! [`ReportWarnings`] without depending on the Runs registry.

use std::borrow::Cow;

use goodfetch_protocol::run::{NothingDone, RedoneReport, RunWarning};
use rusqlite::{Connection, OptionalExtension as _};

use crate::mask::{Mask, Masks, Scope};
use crate::run_state::{RunState, RunStateError, Syncing};
use crate::run_trace::TraceMirror;

/// JSON-RPC notification method carrying one Run warning from a Browser host
/// back to its driving engine's Run report (ticket #753).
pub const RUN_WARNING_NOTIFICATION: &str = "$/run_warning";

/// A live Run's warnings for its report, and the record of why it did
/// nothing (ADR 0102), each written to its run state: a value a function
/// takes in place of the Run's handle (ADR 0145). Clones share it.
#[derive(Clone, Debug)]
pub struct ReportWarnings {
    state: RunState,
    /// The Run's mask, which every warning's message is masked by first.
    mask: Mask,
    /// Optional Browser-host mirror forwarding warnings back to the driving engine.
    mirror: Option<TraceMirror>,
}

impl ReportWarnings {
    /// The warnings of the Run whose run state `state` writes, masked by
    /// its `mask`, optionally mirroring warnings over a Browser host's
    /// connection.
    pub(crate) fn new(state: RunState, mask: Mask, mirror: Option<TraceMirror>) -> Self {
        Self {
            state,
            mask,
            mirror,
        }
    }

    /// Hands `warning` over to the Run's report (ADR 0102): kept in its run
    /// state, in the order handed over, so a resume keeps it. A code of the
    /// warning table, or any other, is kept as it is.
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued still writes it.
    pub async fn warn(&self, warning: RunWarning) -> Result<(), RunStateError> {
        let warning = self.masked(warning);
        let mirrored = self.mirror.is_some().then(|| warning.clone());
        self.state
            .write(move |connection| warn(connection, &warning))
            .await?;
        if let (Some(mirror), Some(warning)) = (&self.mirror, mirrored) {
            mirror
                .send_notification(
                    RUN_WARNING_NOTIFICATION,
                    &serde_json::json!({ "warning": warning, "once": false }),
                )
                .await;
        }
        Ok(())
    }

    /// `warning` with every value a Run resolved masked, as what the engine
    /// keeps.
    fn masked(&self, mut warning: RunWarning) -> RunWarning {
        let masks = self.mask.masks();
        if let Cow::Owned(message) = masks.apply(&warning.message, Scope::Kept) {
            warning.message = message;
        }
        if let Some(path) = &mut warning.path
            && let Cow::Owned(masked) = masks.apply(path, Scope::Kept)
        {
            *path = masked;
        }
        if let Some(details) = &mut warning.details {
            let mut value = serde_json::Value::Object(std::mem::take(details));
            masks.apply_value(&mut value, Scope::Kept);
            if let serde_json::Value::Object(map) = value {
                *details = map;
            }
        }
        warning
    }

    /// Hands `warning` over to the Run's report unless it holds a warning
    /// of the same code for the same folder, or with no folder, already,
    /// such as one an earlier run epoch handed over before a resume.
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future does not withdraw a write already queued: the
    /// warning may still be handed over.
    pub async fn warn_once(&self, warning: RunWarning) -> Result<(), RunStateError> {
        self.warn_once_with(Syncing::Required, warning).await
    }

    /// Hands `warning` over as [`ReportWarnings::warn_once`] does, in the
    /// open batch, with no sync of its own: for a warning the Run hands
    /// over again each time it opens, such as one its settings decide,
    /// which a crash that loses it loses only until the resume (ADR 0142).
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// As [`ReportWarnings::warn_once`]'s.
    pub async fn warn_once_deferred(&self, warning: RunWarning) -> Result<(), RunStateError> {
        self.warn_once_with(Syncing::Deferred { charged: 0 }, warning)
            .await
    }

    /// Hands `warning` over as [`ReportWarnings::warn_once`] does, skipping
    /// the write without panicking if the engine's masks were interrupted
    /// (ADR 0148). Used when the engine's registry stops live Runs on a shared
    /// part's panic.
    pub(crate) async fn warn_once_if_masks_live(
        &self,
        mut warning: RunWarning,
    ) -> Result<(), RunStateError> {
        if !mask_warning_if_live(&mut warning, self.mask.masks()) {
            return Ok(());
        }
        self.write_once_masked(Syncing::Required, warning).await
    }

    async fn warn_once_with(
        &self,
        syncing: Syncing,
        warning: RunWarning,
    ) -> Result<(), RunStateError> {
        let warning = self.masked(warning);
        self.write_once_masked(syncing, warning).await
    }

    async fn write_once_masked(
        &self,
        syncing: Syncing,
        warning: RunWarning,
    ) -> Result<(), RunStateError> {
        let mirrored = self.mirror.is_some().then(|| warning.clone());
        let inserted = self
            .state
            .write_with(syncing, move |connection| {
                if warned(connection, &warning.code, warning.folder.as_deref())? {
                    return Ok(false);
                }
                warn(connection, &warning)?;
                Ok(true)
            })
            .await?;
        if inserted && let (Some(mirror), Some(warning)) = (&self.mirror, mirrored) {
            mirror
                .send_notification(
                    RUN_WARNING_NOTIFICATION,
                    &serde_json::json!({ "warning": warning, "once": true }),
                )
                .await;
        }
        Ok(())
    }

    /// Records why the Run did nothing (ADR 0102), as its driver found it:
    /// no seed reached a handler, or a resume found nothing left. Its
    /// report says so.
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued still writes it.
    pub async fn nothing_done(&self, nothing_done: NothingDone) -> Result<(), RunStateError> {
        self.state
            .write(move |connection| record_nothing_done(connection, &nothing_done))
            .await
    }

    /// Adds `more` to how much work this resumed Run redid (ADRs 0122 and
    /// 0142), persisted in run state so its final report states the total.
    ///
    /// # Errors
    ///
    /// When its run state cannot be written.
    ///
    /// # Cancel safety
    ///
    /// Dropping the future after the write was queued still writes it.
    pub async fn record_redone(&self, more: RedoneReport) -> Result<(), RunStateError> {
        if more.is_empty() {
            return Ok(());
        }
        self.state
            .write(move |connection| add_redone(connection, more))
            .await
    }
}

/// Masks `warning`'s `message`, `path`, and `details` in place as `Scope::Kept`,
/// returning `false` without panicking if an earlier panic interrupted `masks`
/// (ADR 0148).
pub(crate) fn mask_warning_if_live(warning: &mut RunWarning, masks: &Masks) -> bool {
    if masks.is_interrupted() {
        return false;
    }
    let Some(message) = masks.apply_if_live(&warning.message, Scope::Kept) else {
        return false;
    };
    if let Cow::Owned(message) = message {
        warning.message = message;
    }
    if let Some(path) = &mut warning.path {
        let Some(masked) = masks.apply_if_live(path, Scope::Kept) else {
            return false;
        };
        if let Cow::Owned(masked) = masked {
            *path = masked;
        }
    }
    if let Some(details) = &mut warning.details {
        let mut value = serde_json::Value::Object(std::mem::take(details));
        if !masks.apply_value_if_live(&mut value, Scope::Kept) {
            return false;
        }
        if let serde_json::Value::Object(map) = value {
            *details = map;
        }
    }
    true
}

/// Records `warning` among the Run's warnings, in the order handed over.
///
/// # Errors
///
/// When its run state cannot be written.
pub(crate) fn warn(connection: &Connection, warning: &RunWarning) -> rusqlite::Result<()> {
    let sessions =
        serde_json::to_string(&warning.sessions).expect("invariant: Session names encode");
    let details = warning
        .details
        .as_ref()
        .map(|details| serde_json::to_string(details).expect("invariant: warning details encode"));
    connection
        .prepare_cached(
            "INSERT INTO warnings (code, message, sessions, folder, path, details) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )
        .and_then(|mut cached| {
            cached.execute((
                &warning.code,
                &warning.message,
                sessions,
                &warning.folder,
                &warning.path,
                details,
            ))
        })?;
    Ok(())
}

/// Whether the Run's report holds a warning of `code` for `folder`, or
/// with no folder when `folder` is none.
fn warned(connection: &Connection, code: &str, folder: Option<&str>) -> rusqlite::Result<bool> {
    connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM warnings WHERE code = ?1 AND folder IS ?2)")
        .and_then(|mut cached| cached.query_row((code, folder), |row| row.get(0)))
}

/// The Run's warnings, in the order handed over.
pub(crate) fn warnings(connection: &Connection) -> rusqlite::Result<Vec<RunWarning>> {
    let mut statement = connection.prepare_cached(
        "SELECT code, message, sessions, folder, path, details FROM warnings ORDER BY position",
    )?;
    let warnings = statement.query_map([], |row| {
        let sessions: String = row.get(2)?;
        let details: Option<String> = row.get(5)?;
        Ok(RunWarning {
            code: row.get(0)?,
            message: row.get(1)?,
            sessions: serde_json::from_str(&sessions)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?,
            folder: row.get(3)?,
            path: row.get(4)?,
            details: details
                .map(|raw| {
                    serde_json::from_str(&raw)
                        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
                })
                .transpose()?,
        })
    })?;
    warnings.collect()
}

/// Records why the Run did nothing, as its driver found it.
///
/// # Errors
///
/// When its run state cannot be written.
fn record_nothing_done(
    connection: &Connection,
    nothing_done: &NothingDone,
) -> rusqlite::Result<()> {
    let text = serde_json::to_string(nothing_done).expect("invariant: `nothingDone` encodes");
    connection
        .prepare_cached("UPDATE run SET nothing_done = ?1")
        .and_then(|mut cached| cached.execute([text]))?;
    Ok(())
}

/// Reads why the Run did nothing, if recorded.
pub(crate) fn nothing_done(connection: &Connection) -> rusqlite::Result<Option<NothingDone>> {
    let text: Option<String> = connection
        .prepare_cached("SELECT nothing_done FROM run")
        .and_then(|mut cached| cached.query_row([], |row| row.get(0)))
        .optional()?
        .flatten();
    text.map(|text| {
        serde_json::from_str(&text)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    })
    .transpose()
}

/// Adds `more` to the Run's persisted `redone` counters.
pub(crate) fn add_redone(connection: &Connection, more: RedoneReport) -> rusqlite::Result<()> {
    if more.is_empty() {
        return Ok(());
    }
    let existing = redone(connection)?.unwrap_or_default();
    let combined = RedoneReport {
        attempts: existing.attempts.saturating_add(more.attempts),
        batch_writes: existing.batch_writes.saturating_add(more.batch_writes),
    };
    let text = serde_json::to_string(&combined).expect("invariant: `redone` encodes");
    connection
        .prepare_cached("UPDATE run SET redone = ?1")
        .and_then(|mut cached| cached.execute([text]))?;
    Ok(())
}

/// Reads the Run's persisted `redone` counters, if non-empty.
pub(crate) fn redone(connection: &Connection) -> rusqlite::Result<Option<RedoneReport>> {
    let text: Option<String> = connection
        .prepare_cached("SELECT redone FROM run")
        .and_then(|mut cached| cached.query_row([], |row| row.get(0)))
        .optional()?
        .flatten();
    text.map(|text| {
        serde_json::from_str::<RedoneReport>(&text)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    })
    .transpose()
    .map(|opt| opt.filter(|r| !r.is_empty()))
}
