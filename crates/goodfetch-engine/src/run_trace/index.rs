//! Run-state SQLite index for Run trace Timeline segments and `no_trace`
//! metadata (ADR 0031, ADR 0140).
//!
//! Segments are indexed only when a segment rolls over or inside the Run's
//! existing end transaction — never per action, and never adding a new Run
//! start/end SQLite transaction (`F2.syncs.run`).

use goodfetch_protocol::run_trace::{NoTraceMark, TraceKeep};
use rusqlite::{Connection, OptionalExtension as _, params};

use super::segments::SegmentMeta;
use crate::run_state::RunStateTables;
use crate::sqlite_store::has_table;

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
            no_trace_stopped_at TEXT
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS trace_failures (
            id INTEGER NOT NULL PRIMARY KEY AUTOINCREMENT,
            step_seq INTEGER,
            timestamp TEXT NOT NULL,
            error_code TEXT NOT NULL,
            operation TEXT NOT NULL,
            target TEXT,
            url_pattern TEXT
        ) STRICT",
    ],
};

/// Privacy-safe failure summary persisted in `trace_failures` at Run end so
/// `error_group.list` preserves failure counts, causes, and first/last Run even
/// when trace segments are later evicted by retention, expired, or never
/// recorded (`trace.keep: never` / `no_trace`, #1059, #4761). Stores zero raw
/// URLs, query strings, messages, exceptions, or artifact bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredFailureSummary {
    /// Monotonic Timeline sequence number if recorded in a Timeline segment.
    pub step_seq: Option<u64>,
    /// RFC 3339 UTC timestamp of the failure.
    pub timestamp: String,
    /// Canonical Error code.
    pub error_code: String,
    /// Canonical catalog operation name.
    pub operation: String,
    /// Optional canonical target (e.g. canonical locator or crawl Label).
    pub target: Option<String>,
    /// Normalized page address pattern (`scheme://host/path`, query/fragment/userinfo stripped).
    pub url_pattern: Option<String>,
}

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

/// Writes final segment rows and `trace_meta` inside the Run's existing end
/// transaction so `F2.syncs.run` stays unchanged.
///
/// # Errors
///
/// Returns a SQLite error if any statement fails.
pub fn write_run_end_index(
    connection: &Connection,
    segments: &[SegmentMeta],
    keep: TraceKeep,
    no_trace: Option<&NoTraceMark>,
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
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_meta (
             id, trace_keep, no_trace_mark, no_trace_reason, no_trace_folder, no_trace_stopped_at
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(id) DO UPDATE SET
             trace_keep = excluded.trace_keep,
             no_trace_mark = excluded.no_trace_mark,
             no_trace_reason = excluded.no_trace_reason,
             no_trace_folder = excluded.no_trace_folder,
             no_trace_stopped_at = excluded.no_trace_stopped_at",
    )?;
    statement.execute(params![
        keep.as_str(),
        no_trace.map(|mark| mark.mark.as_str()),
        no_trace.map(|mark| mark.reason.as_str()),
        no_trace.and_then(|mark| mark.folder.as_deref()),
        no_trace.and_then(|mark| mark.stopped_at.as_deref()),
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

/// Reads `trace_meta` (`trace.keep` and optional `NoTraceMark`) from the run
/// file if present.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn read_meta(
    connection: &Connection,
) -> rusqlite::Result<Option<(TraceKeep, Option<NoTraceMark>)>> {
    if !has_table(connection, "trace_meta")? {
        return Ok(None);
    }
    let mut statement = connection.prepare_cached(
        "SELECT trace_keep, no_trace_mark, no_trace_reason, no_trace_folder, no_trace_stopped_at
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
            let no_trace = mark.map(|mark| NoTraceMark {
                mark,
                reason: reason.unwrap_or_default(),
                folder,
                stopped_at,
            });
            Ok((keep, no_trace))
        })
        .optional()
}

/// Persists failure summaries inside the Run's existing end transaction
/// (`F2.syncs.run` unchanged; zero statements on clean Runs).
///
/// # Errors
///
/// Returns a SQLite error if inserting rows fails.
pub fn write_run_end_failures(
    connection: &Connection,
    failures: &[StoredFailureSummary],
) -> rusqlite::Result<()> {
    if failures.is_empty() || !has_table(connection, "trace_failures")? {
        return Ok(());
    }
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_failures (
             step_seq, timestamp, error_code, operation, target, url_pattern
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for failure in failures {
        statement.execute(params![
            failure
                .step_seq
                .map(|seq| i64::try_from(seq).unwrap_or(i64::MAX)),
            &failure.timestamp,
            &failure.error_code,
            &failure.operation,
            failure.target.as_deref(),
            failure.url_pattern.as_deref(),
        ])?;
    }
    Ok(())
}

/// Reads persisted failure summaries from `trace_failures` in insertion order.
/// Returns an empty list if an older run file lacks the table.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn read_failures(connection: &Connection) -> rusqlite::Result<Vec<StoredFailureSummary>> {
    if !has_table(connection, "trace_failures")? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare_cached(
        "SELECT step_seq, timestamp, error_code, operation, target, url_pattern
         FROM trace_failures
         ORDER BY id ASC",
    )?;
    let rows = statement.query_map([], |row| {
        let step_seq: Option<i64> = row.get(0)?;
        Ok(StoredFailureSummary {
            step_seq: step_seq.and_then(|v| u64::try_from(v).ok()),
            timestamp: row.get(1)?,
            error_code: row.get(2)?,
            operation: row.get(3)?,
            target: row.get(4)?,
            url_pattern: row.get(5)?,
        })
    })?;
    rows.collect()
}
