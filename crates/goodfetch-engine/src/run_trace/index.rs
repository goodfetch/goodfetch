//! Run-state SQLite index for Run trace Timeline segments and `no_trace`
//! metadata (ADR 0031, ADR 0140).
//!
//! Segments are indexed only when a segment rolls over or inside the Run's
//! existing end transaction — never per action, and never adding a new Run
//! start/end SQLite transaction (`F2.syncs.run`).

use goodfetch_protocol::run_trace::{NoTraceMark, TraceKeep};
use rusqlite::{Connection, OptionalExtension as _, params};

use super::segments::{SegmentMeta, TraceMaskingScope};
use crate::run_state::RunStateTables;
use crate::sqlite_store::has_table;

/// Persisted `trace_meta` row in a Run's SQLite state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceMeta {
    /// Retention policy (`trace.keep`).
    pub keep: TraceKeep,
    /// Optional `no_trace` stop mark.
    pub no_trace: Option<NoTraceMark>,
    /// Capture-time masking scope proven by the Run when recording its trace.
    pub masking_scope: Option<TraceMaskingScope>,
    /// Whether `trace.mask_typed_input` was enabled at capture time.
    pub mask_typed_input: Option<bool>,
}

/// Run-state tables owned by `run_trace`, registered in `info.rs`.
pub const TABLES: RunStateTables = RunStateTables {
    name: "run-trace",
    statements: &[
        "CREATE TABLE IF NOT EXISTS trace_segments (
            segment_id INTEGER NOT NULL PRIMARY KEY,
            filename TEXT NOT NULL,
            first_seq INTEGER NOT NULL,
            last_seq INTEGER NOT NULL,
            entry_count INTEGER NOT NULL,
            bytes INTEGER NOT NULL,
            closed INTEGER NOT NULL
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS trace_meta (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            trace_keep TEXT NOT NULL,
            no_trace_mark TEXT,
            no_trace_reason TEXT,
            no_trace_folder TEXT,
            no_trace_stopped_at TEXT,
            masking_scope TEXT,
            mask_typed_input INTEGER
        ) STRICT",
    ],
};

/// Inserts or updates one segment row in `trace_segments`.
///
/// # Errors
///
/// Returns a SQLite error if the statement fails.
pub fn upsert_segment(connection: &Connection, meta: &SegmentMeta) -> rusqlite::Result<()> {
    if !has_table(connection, "trace_segments")? {
        return Ok(());
    }
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_segments (
             segment_id, filename, first_seq, last_seq, entry_count, bytes, closed
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(segment_id) DO UPDATE SET
             filename = excluded.filename,
             first_seq = excluded.first_seq,
             last_seq = excluded.last_seq,
             entry_count = excluded.entry_count,
             bytes = excluded.bytes,
             closed = excluded.closed",
    )?;
    statement.execute(params![
        i64::try_from(meta.segment_id).unwrap_or(i64::MAX),
        &meta.filename,
        i64::try_from(meta.first_seq).unwrap_or(i64::MAX),
        i64::try_from(meta.last_seq).unwrap_or(i64::MAX),
        i64::try_from(meta.entry_count).unwrap_or(i64::MAX),
        i64::try_from(meta.bytes).unwrap_or(i64::MAX),
        i64::from(meta.closed),
    ])?;
    Ok(())
}

/// Records initial `trace_meta` capture-time masking metadata inside the Run's
/// existing start transaction so even live or interrupted Runs carry persisted
/// capture-time scope proof without adding any SQLite transaction (`F2.syncs.run`).
///
/// # Errors
///
/// Returns a SQLite error if the statement fails.
pub fn write_run_start_meta(
    connection: &Connection,
    keep: TraceKeep,
    masking_scope: TraceMaskingScope,
    mask_typed_input: bool,
) -> rusqlite::Result<()> {
    if !has_table(connection, "trace_meta")? {
        return Ok(());
    }
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_meta (
             id, trace_keep, masking_scope, mask_typed_input
         ) VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET
             trace_keep = excluded.trace_keep,
             masking_scope = excluded.masking_scope,
             mask_typed_input = excluded.mask_typed_input",
    )?;
    statement.execute(params![
        keep.as_str(),
        masking_scope.as_str(),
        i64::from(mask_typed_input),
    ])?;
    Ok(())
}

/// Reconciles `trace_meta` on Run resume (B5 / I4): cross-checks prior
/// `trace_meta` against pre-resume `run.weakened` via
/// [`verified_persisted_scope`], never silently upgrades `redaction_off` to
/// `masked` or `mask_typed_input = false` to `true`, and clears tampered or
/// unproven `masking_scope` / `mask_typed_input` columns to `NULL` so later
/// `applied()` writes or crashes can never resurrect invalid scope proof.
/// Downgrades `masked` -> `redaction_off` (or `mask_typed_input`: `true` ->
/// `false`) immediately when the resumed settings weaken masking.
///
/// Returns the reconciled `(masking_scope, mask_typed_input)` if a valid prior
/// scope proof existed, or `None` if capture-time scope proof is missing or
/// failed verification.
///
/// # Errors
///
/// Returns a SQLite error if querying or updating fails.
pub fn reconcile_resume_meta(
    connection: &Connection,
    keep: TraceKeep,
    resumed_scope: TraceMaskingScope,
    resumed_mask_typed_input: bool,
) -> rusqlite::Result<Option<(TraceMaskingScope, bool)>> {
    if !has_table(connection, "trace_meta")? {
        return Ok(None);
    }
    let Some(existing) = read_meta(connection)? else {
        return Ok(None);
    };
    let verified_prior = verified_persisted_scope(connection, Some(&existing))?;
    let (Some(prior_scope), Some(prior_mask_typed)) = (verified_prior, existing.mask_typed_input)
    else {
        if has_trace_meta_scope_columns(connection)? {
            connection
                .prepare_cached(
                    "UPDATE trace_meta
                     SET trace_keep = ?1,
                         masking_scope = NULL,
                         mask_typed_input = NULL
                     WHERE id = 1",
                )?
                .execute(params![keep.as_str()])?;
        }
        return Ok(None);
    };
    let effective_scope = match (prior_scope, resumed_scope) {
        (TraceMaskingScope::RedactionOff, _) | (_, TraceMaskingScope::RedactionOff) => {
            TraceMaskingScope::RedactionOff
        }
        (TraceMaskingScope::Masked, TraceMaskingScope::Masked) => TraceMaskingScope::Masked,
    };
    let effective_mask_typed = prior_mask_typed && resumed_mask_typed_input;
    let mut statement = connection.prepare_cached(
        "UPDATE trace_meta
         SET trace_keep = ?1,
             masking_scope = ?2,
             mask_typed_input = ?3
         WHERE id = 1",
    )?;
    statement.execute(params![
        keep.as_str(),
        effective_scope.as_str(),
        i64::from(effective_mask_typed),
    ])?;
    Ok(Some((effective_scope, effective_mask_typed)))
}

/// Writes final segment rows and `trace_meta` inside the Run's existing end
/// transaction so `F2.syncs.run` stays unchanged. Preserves monotonic
/// capture-time scope downgrade (never upgrading `redaction_off` -> `masked`,
/// `mask_typed_input = false` -> `true`, or a missing `None` scope -> `masked`).
///
/// # Errors
///
/// Returns a SQLite error if any statement fails.
pub fn write_run_end_index(
    connection: &Connection,
    segments: &[SegmentMeta],
    keep: TraceKeep,
    no_trace: Option<&NoTraceMark>,
    masking_scope: Option<TraceMaskingScope>,
    mask_typed_input: bool,
) -> rusqlite::Result<()> {
    if has_table(connection, "trace_segments")? {
        for segment in segments {
            let mut closed_meta = segment.clone();
            closed_meta.closed = true;
            upsert_segment(connection, &closed_meta)?;
        }
    }
    if !has_table(connection, "trace_meta")? {
        return Ok(());
    }
    let existing = read_meta(connection)?;
    let (final_scope, final_mask_typed) = match existing {
        Some(prior) => {
            let scope = match (prior.masking_scope, masking_scope) {
                (None, _) | (_, None) => None,
                (Some(TraceMaskingScope::RedactionOff), _)
                | (_, Some(TraceMaskingScope::RedactionOff)) => {
                    Some(TraceMaskingScope::RedactionOff)
                }
                (Some(TraceMaskingScope::Masked), Some(TraceMaskingScope::Masked)) => {
                    Some(TraceMaskingScope::Masked)
                }
            };
            let typed = prior
                .mask_typed_input
                .map(|prior_typed| prior_typed && mask_typed_input);
            (scope, typed)
        }
        None => (masking_scope, masking_scope.map(|_| mask_typed_input)),
    };
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_meta (
             id, trace_keep, no_trace_mark, no_trace_reason, no_trace_folder, no_trace_stopped_at,
             masking_scope, mask_typed_input
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
             trace_keep = excluded.trace_keep,
             no_trace_mark = excluded.no_trace_mark,
             no_trace_reason = excluded.no_trace_reason,
             no_trace_folder = excluded.no_trace_folder,
             no_trace_stopped_at = excluded.no_trace_stopped_at,
             masking_scope = excluded.masking_scope,
             mask_typed_input = excluded.mask_typed_input",
    )?;
    statement.execute(params![
        keep.as_str(),
        no_trace.map(|mark| mark.mark.as_str()),
        no_trace.map(|mark| mark.reason.as_str()),
        no_trace.and_then(|mark| mark.folder.as_deref()),
        no_trace.and_then(|mark| mark.stopped_at.as_deref()),
        final_scope.map(TraceMaskingScope::as_str),
        final_mask_typed.map(i64::from),
    ])?;
    Ok(())
}

/// Returns the highest `last_seq` indexed in `trace_segments`, or `0` when no
/// segments have been indexed yet (used on Run resume so segment sequence
/// ranges stay strictly monotonic across epochs).
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn max_last_seq(connection: &Connection) -> rusqlite::Result<u64> {
    if !has_table(connection, "trace_segments")? {
        return Ok(0);
    }
    let max_seq: Option<i64> = connection
        .prepare_cached("SELECT MAX(last_seq) FROM trace_segments")?
        .query_row([], |row| row.get(0))?;
    Ok(max_seq.and_then(|v| u64::try_from(v).ok()).unwrap_or(0))
}

/// Reads indexed segments from `trace_segments` in segment order.
/// Returns an empty list if an older run file lacks the table.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn read_segments(connection: &Connection) -> rusqlite::Result<Vec<SegmentMeta>> {
    if !has_table(connection, "trace_segments")? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare_cached(
        "SELECT segment_id, filename, first_seq, last_seq, entry_count, bytes, closed
         FROM trace_segments
         ORDER BY segment_id ASC",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(SegmentMeta {
            segment_id: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
            filename: row.get(1)?,
            first_seq: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
            last_seq: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
            entry_count: u64::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
            bytes: u64::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
            closed: row.get::<_, i64>(6)? != 0,
        })
    })?;
    rows.collect()
}

fn has_trace_meta_scope_columns(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(connection
        .prepare_cached("PRAGMA table_info(trace_meta)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .filter_map(Result::ok)
        .any(|name| name == "masking_scope"))
}

/// Reads `trace_meta` (`trace.keep`, optional `NoTraceMark`, and capture-time
/// masking metadata) from the run file if present. Older or altered tables
/// lacking `masking_scope` return `masking_scope: None` so readers fail closed
/// when trace files exist.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn read_meta(connection: &Connection) -> rusqlite::Result<Option<TraceMeta>> {
    if !has_table(connection, "trace_meta")? {
        return Ok(None);
    }
    if !has_trace_meta_scope_columns(connection)? {
        let mut statement = connection.prepare_cached(
            "SELECT trace_keep, no_trace_mark, no_trace_reason, no_trace_folder, no_trace_stopped_at
             FROM trace_meta
             WHERE id = 1",
        )?;
        return statement
            .query_row([], |row| {
                let keep_raw: String = row.get(0)?;
                let keep = TraceKeep::parse(&keep_raw).unwrap_or(TraceKeep::WhenNeeded);
                let mark: Option<String> = row.get(1)?;
                let reason: Option<String> = row.get(2)?;
                let folder: Option<String> = row.get(3)?;
                let stopped_at: Option<String> = row.get(4)?;
                let no_trace = mark.map(|mark| NoTraceMark {
                    mark,
                    reason: reason.unwrap_or_default(),
                    folder,
                    stopped_at,
                });
                Ok(TraceMeta {
                    keep,
                    no_trace,
                    masking_scope: None,
                    mask_typed_input: None,
                })
            })
            .optional();
    }
    let mut statement = connection.prepare_cached(
        "SELECT trace_keep, no_trace_mark, no_trace_reason, no_trace_folder, no_trace_stopped_at,
                masking_scope, mask_typed_input
         FROM trace_meta
         WHERE id = 1",
    )?;
    statement
        .query_row([], |row| {
            let keep_raw: String = row.get(0)?;
            let keep = TraceKeep::parse(&keep_raw).unwrap_or(TraceKeep::WhenNeeded);
            let mark: Option<String> = row.get(1)?;
            let reason: Option<String> = row.get(2)?;
            let folder: Option<String> = row.get(3)?;
            let stopped_at: Option<String> = row.get(4)?;
            let scope_raw: Option<String> = row.get(5)?;
            let mask_typed_raw: Option<i64> = row.get(6)?;
            let no_trace = mark.map(|mark| NoTraceMark {
                mark,
                reason: reason.unwrap_or_default(),
                folder,
                stopped_at,
            });
            Ok(TraceMeta {
                keep,
                no_trace,
                masking_scope: scope_raw.as_deref().and_then(TraceMaskingScope::parse),
                mask_typed_input: mask_typed_raw.map(|v| v != 0),
            })
        })
        .optional()
}

/// Returns whether the Run's committed `run.weakened` column explicitly lists
/// `setting_key = false`.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn run_weakened_false(connection: &Connection, setting_key: &str) -> rusqlite::Result<bool> {
    if !has_table(connection, "run")? {
        return Ok(false);
    }
    let raw: Option<String> = connection
        .prepare_cached("SELECT weakened FROM run")?
        .query_row([], |row| row.get(0))
        .optional()?;
    let Some(raw) = raw else {
        return Ok(false);
    };
    let Ok(items) =
        serde_json::from_str::<Vec<goodfetch_protocol::settings::WeakenedSetting>>(&raw)
    else {
        return Ok(false);
    };
    Ok(items
        .iter()
        .any(|item| item.key == setting_key && item.value == serde_json::Value::Bool(false)))
}

/// Resolves the proven [`TraceMaskingScope`] for an ended or reopened Run from
/// `trace_meta` cross-checked against `run.weakened`. Returns `None` if the
/// scope or `mask_typed_input` flag is absent or inconsistent
/// (`redaction_off` without `security.redaction = false` in `run.weakened`, or
/// `mask_typed_input = 0` without `trace.mask_typed_input = false` in
/// `run.weakened`), causing readers and exporters to fail closed.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn verified_persisted_scope(
    connection: &Connection,
    meta: Option<&TraceMeta>,
) -> rusqlite::Result<Option<TraceMaskingScope>> {
    let Some(meta) = meta else {
        return Ok(None);
    };
    let Some(scope) = meta.masking_scope else {
        return Ok(None);
    };
    let Some(mask_typed_input) = meta.mask_typed_input else {
        return Ok(None);
    };
    if !mask_typed_input
        && !run_weakened_false(
            connection,
            goodfetch_protocol::run_trace::TRACE_MASK_TYPED_INPUT.name,
        )?
    {
        return Ok(None);
    }
    match scope {
        TraceMaskingScope::Masked => Ok(Some(TraceMaskingScope::Masked)),
        TraceMaskingScope::RedactionOff => {
            if run_weakened_false(
                connection,
                goodfetch_protocol::security::SECURITY_REDACTION.name,
            )? {
                Ok(Some(TraceMaskingScope::RedactionOff))
            } else {
                Ok(None)
            }
        }
    }
}

/// Reads `trace_meta` and resolves its verified persisted [`TraceMaskingScope`].
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn read_verified_scope(connection: &Connection) -> rusqlite::Result<Option<TraceMaskingScope>> {
    let meta = read_meta(connection)?;
    verified_persisted_scope(connection, meta.as_ref())
}
