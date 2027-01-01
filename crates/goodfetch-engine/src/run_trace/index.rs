//! Run-state SQLite index for Run trace Timeline segments, eviction/storage
//! gaps, and `no_trace` / retention metadata (ADR 0031, ADR 0122, ADR 0140).
//!
//! Segments and gaps are indexed only when a segment rolls over or inside the
//! Run's existing end transaction — never per action, and never adding a new
//! Run start/end SQLite transaction (`F2.syncs.run`).

use std::path::Path;

use goodfetch_protocol::run_trace::{
    NoTraceMark, TraceGap, TraceGapReason, TraceKeep, TraceMaskingStatus,
};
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
            closed INTEGER NOT NULL,
            has_frames INTEGER NOT NULL DEFAULT 0
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS trace_gaps (
            gap_id INTEGER PRIMARY KEY AUTOINCREMENT,
            from_seq INTEGER NOT NULL,
            to_seq INTEGER NOT NULL,
            reason TEXT NOT NULL,
            dropped_entries INTEGER,
            evicted_bytes INTEGER,
            recorded_at TEXT
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS trace_meta (
            id INTEGER NOT NULL PRIMARY KEY CHECK (id = 1),
            trace_keep TEXT NOT NULL,
            no_trace_mark TEXT,
            no_trace_reason TEXT,
            no_trace_folder TEXT,
            no_trace_stopped_at TEXT,
            had_takeover INTEGER NOT NULL DEFAULT 0,
            had_effect INTEGER NOT NULL DEFAULT 0,
            retained INTEGER NOT NULL DEFAULT 1,
            redaction_enabled INTEGER NOT NULL DEFAULT 1,
            mask_map_digest TEXT
        ) STRICT",
        "CREATE TABLE IF NOT EXISTS trace_mask_map (
            path TEXT NOT NULL PRIMARY KEY,
            masking_status TEXT NOT NULL,
            sha256 TEXT NOT NULL,
            bytes INTEGER NOT NULL,
            scope TEXT NOT NULL
        ) STRICT",
    ],
};

/// Durable capture-time masking attestation for one file under `trace/`
/// persisted in `trace_mask_map` (ADRs 0014, 0016, 0031 and 0102).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceMaskEntry {
    /// POSIX path relative to `trace/` (for example `segment-000001.jsonl`).
    pub path: String,
    /// Capture-time masking status (`CaptureMasked` or `UnmaskedRaw`).
    pub masking_status: TraceMaskingStatus,
    /// Lowercase SHA-256 hex digest of the attested file bytes.
    pub sha256: String,
    /// Exact byte length of the attested file.
    pub bytes: u64,
    /// Masking scope applied when captured (`"kept_output"` or `"unmasked"`).
    pub scope: String,
}

/// Full metadata persisted in `trace_meta`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TraceMetaRecord {
    /// Configured `trace.keep` policy.
    pub keep: TraceKeep,
    /// Optional `no_trace` mark (`never`, `not_needed`, `storage_critical`, `write_failed`).
    pub no_trace: Option<NoTraceMark>,
    /// Whether this Run recorded a Live view takeover in any epoch.
    pub had_takeover: bool,
    /// Whether this Run declared an Effect in any epoch.
    pub had_effect: bool,
    /// Whether diagnostic trace segments were retained at Run end.
    pub retained: bool,
    /// Whether `security.redaction` stayed enabled across every epoch of the Run.
    pub redaction_enabled: bool,
    /// Lowercase SHA-256 hex digest of the canonical sorted `trace_mask_map`
    /// entries attested at Run end, or `None` when not attested / unmasked.
    pub mask_map_digest: Option<String>,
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
             segment_id, filename, first_seq, last_seq, entry_count, bytes, closed, has_frames
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT(segment_id) DO UPDATE SET
             filename = excluded.filename,
             first_seq = excluded.first_seq,
             last_seq = excluded.last_seq,
             entry_count = excluded.entry_count,
             bytes = excluded.bytes,
             closed = excluded.closed,
             has_frames = excluded.has_frames",
    )?;
    statement.execute(params![
        i64::try_from(meta.segment_id).unwrap_or(i64::MAX),
        &meta.filename,
        i64::try_from(meta.first_seq).unwrap_or(i64::MAX),
        i64::try_from(meta.last_seq).unwrap_or(i64::MAX),
        i64::try_from(meta.entry_count).unwrap_or(i64::MAX),
        i64::try_from(meta.bytes).unwrap_or(i64::MAX),
        i64::from(meta.closed),
        i64::from(meta.has_frames),
    ])?;
    Ok(())
}

/// Inserts one [`TraceGap`] row into `trace_gaps`.
///
/// # Errors
///
/// Returns a SQLite error if the statement fails.
pub fn insert_gap(connection: &Connection, gap: &TraceGap) -> rusqlite::Result<()> {
    if !has_table(connection, "trace_gaps")? {
        return Ok(());
    }
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_gaps (
             from_seq, to_seq, reason, dropped_entries, evicted_bytes, recorded_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    statement.execute(params![
        i64::try_from(gap.from_seq).unwrap_or(i64::MAX),
        i64::try_from(gap.to_seq).unwrap_or(i64::MAX),
        gap.reason.as_str(),
        gap.dropped_entries
            .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
        gap.evicted_bytes
            .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
        gap.recorded_at.as_deref(),
    ])?;
    Ok(())
}

/// Applies one segment-close update (upserting closed/rewritten segments,
/// deleting evicted segments, and replacing or appending `trace_gaps`) in one
/// deferred write transaction (ADR 0140's E5).
///
/// # Errors
///
/// Returns a SQLite error if any statement fails.
pub fn apply_segment_update(
    connection: &Connection,
    upserted: &[SegmentMeta],
    removed_ids: &[u64],
    gaps: &[TraceGap],
    replace_gaps: bool,
) -> rusqlite::Result<()> {
    if has_table(connection, "trace_segments")? {
        for segment in upserted {
            upsert_segment(connection, segment)?;
        }
        if !removed_ids.is_empty() {
            let mut delete =
                connection.prepare_cached("DELETE FROM trace_segments WHERE segment_id = ?1")?;
            for &id in removed_ids {
                delete.execute([i64::try_from(id).unwrap_or(i64::MAX)])?;
            }
        }
    }
    if has_table(connection, "trace_gaps")? {
        if replace_gaps {
            let has_critical = gaps
                .iter()
                .any(|g| g.reason == TraceGapReason::CriticalStorage);
            let has_write_failed = gaps.iter().any(|g| g.reason == TraceGapReason::WriteFailed);
            match (has_critical, has_write_failed) {
                (true, true) => {
                    connection
                        .prepare_cached("DELETE FROM trace_gaps")?
                        .execute([])?;
                }
                (true, false) => {
                    connection
                        .prepare_cached("DELETE FROM trace_gaps WHERE reason != 'write_failed'")?
                        .execute([])?;
                }
                (false, true) => {
                    connection
                        .prepare_cached(
                            "DELETE FROM trace_gaps WHERE reason != 'critical_storage'",
                        )?
                        .execute([])?;
                }
                (false, false) => {
                    connection
                        .prepare_cached(
                            "DELETE FROM trace_gaps WHERE reason NOT IN ('critical_storage', 'write_failed')",
                        )?
                        .execute([])?;
                }
            }
        }
        for gap in gaps {
            insert_gap(connection, gap)?;
        }
    }
    Ok(())
}

/// Records initial `trace_meta` at Run start or when `trace.keep` /
/// `security.redaction` changes on resume (preserving any existing
/// `had_takeover`, `had_effect`, or permanent mid-Run `storage_critical` /
/// `write_failed` stop reason, and keeping `redaction_enabled` false-sticky
/// if any epoch ran with `security.redaction = false`).
///
/// # Errors
///
/// Returns a SQLite error if the statement fails.
pub fn record_initial_meta(
    connection: &Connection,
    keep: TraceKeep,
    no_trace: Option<&NoTraceMark>,
    redaction_enabled: bool,
) -> rusqlite::Result<()> {
    if !has_table(connection, "trace_meta")? {
        return Ok(());
    }
    let retained = keep != TraceKeep::Never;
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_meta (
             id, trace_keep, no_trace_mark, no_trace_reason, no_trace_folder,
             no_trace_stopped_at, had_takeover, had_effect, retained,
             redaction_enabled, mask_map_digest
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, 0, 0, ?6, ?7, NULL)
         ON CONFLICT(id) DO UPDATE SET
             trace_keep = excluded.trace_keep,
             no_trace_mark = CASE
                 WHEN trace_meta.no_trace_reason IN ('storage_critical', 'write_failed')
                     THEN trace_meta.no_trace_mark
                 ELSE excluded.no_trace_mark
             END,
             no_trace_reason = CASE
                 WHEN trace_meta.no_trace_reason IN ('storage_critical', 'write_failed')
                     THEN trace_meta.no_trace_reason
                 ELSE excluded.no_trace_reason
             END,
             no_trace_folder = CASE
                 WHEN trace_meta.no_trace_reason IN ('storage_critical', 'write_failed')
                     THEN trace_meta.no_trace_folder
                 ELSE excluded.no_trace_folder
             END,
             no_trace_stopped_at = CASE
                 WHEN trace_meta.no_trace_reason IN ('storage_critical', 'write_failed')
                     THEN trace_meta.no_trace_stopped_at
                 ELSE excluded.no_trace_stopped_at
             END,
             retained = excluded.retained,
             redaction_enabled = MIN(trace_meta.redaction_enabled, excluded.redaction_enabled)",
    )?;
    statement.execute(params![
        keep.as_str(),
        no_trace.map(|mark| mark.mark.as_str()),
        no_trace.map(|mark| mark.reason.as_str()),
        no_trace.and_then(|mark| mark.folder.as_deref()),
        no_trace.and_then(|mark| mark.stopped_at.as_deref()),
        i64::from(retained),
        i64::from(redaction_enabled),
    ])?;
    Ok(())
}

/// Durably marks `trace_meta.had_takeover = 1` when a person takes over a Live
/// view page so crash + resume + clean `verified` finish under
/// `trace.keep: when_needed` still retains the Run's trace (ADR 0031).
///
/// # Errors
///
/// Returns a SQLite error if the statement fails.
pub fn record_takeover(
    connection: &Connection,
    keep: TraceKeep,
    trace_folder: &Path,
) -> rusqlite::Result<()> {
    if !has_table(connection, "trace_meta")? {
        return Ok(());
    }
    let retained = keep != TraceKeep::Never;
    let folder = trace_folder.display().to_string();
    let (mark, reason, mark_folder) = if keep == TraceKeep::Never {
        (Some("no_trace"), Some("never"), Some(folder.as_str()))
    } else {
        (None, None, None)
    };
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_meta (
             id, trace_keep, no_trace_mark, no_trace_reason, no_trace_folder,
             no_trace_stopped_at, had_takeover, had_effect, retained
         ) VALUES (1, ?1, ?2, ?3, ?4, NULL, 1, 0, ?5)
         ON CONFLICT(id) DO UPDATE SET
             had_takeover = 1",
    )?;
    statement.execute(params![
        keep.as_str(),
        mark,
        reason,
        mark_folder,
        i64::from(retained),
    ])?;
    Ok(())
}

/// Durably records a permanent mid-Run `no_trace` stop (`storage_critical` or
/// `write_failed`) in `trace_meta` and atomically inserts its deduplicated
/// stop [`TraceGap`] in `trace_gaps` in the same SQLite transaction,
/// preserving `had_takeover` and `had_effect` across crash + resume
/// (ADRs 0031 and 0122).
///
/// # Errors
///
/// Returns a SQLite error if the statement fails.
pub fn record_no_trace(
    connection: &Connection,
    keep: TraceKeep,
    mark: &NoTraceMark,
    stop_gap: Option<&TraceGap>,
) -> rusqlite::Result<()> {
    if has_table(connection, "trace_meta")? {
        let retained = keep != TraceKeep::Never;
        let mut statement = connection.prepare_cached(
            "INSERT INTO trace_meta (
                 id, trace_keep, no_trace_mark, no_trace_reason, no_trace_folder,
                 no_trace_stopped_at, had_takeover, had_effect, retained
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, 0, 0, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 no_trace_mark = excluded.no_trace_mark,
                 no_trace_reason = excluded.no_trace_reason,
                 no_trace_folder = excluded.no_trace_folder,
                 no_trace_stopped_at = excluded.no_trace_stopped_at",
        )?;
        statement.execute(params![
            keep.as_str(),
            mark.mark.as_str(),
            mark.reason.as_str(),
            mark.folder.as_deref(),
            mark.stopped_at.as_deref(),
            i64::from(retained),
        ])?;
    }
    if let Some(gap) = stop_gap
        && has_table(connection, "trace_gaps")?
    {
        let exists: i64 = connection
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM trace_gaps WHERE reason = ?1)")?
            .query_row([gap.reason.as_str()], |row| row.get(0))?;
        if exists == 0 {
            insert_gap(connection, gap)?;
        }
    }
    Ok(())
}

/// Replaces `trace_mask_map` rows with `mask_entries` and updates
/// `trace_meta.mask_map_digest` inside an existing SQLite transaction.
///
/// # Errors
///
/// Returns a SQLite error if any statement fails.
pub fn replace_mask_map(
    connection: &Connection,
    mask_entries: &[TraceMaskEntry],
    mask_map_digest: Option<&str>,
) -> rusqlite::Result<()> {
    if has_table(connection, "trace_mask_map")? {
        connection
            .prepare_cached("DELETE FROM trace_mask_map")?
            .execute([])?;
        let mut insert = connection.prepare_cached(
            "INSERT INTO trace_mask_map (path, masking_status, sha256, bytes, scope)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for entry in mask_entries {
            insert.execute(params![
                &entry.path,
                entry.masking_status.as_str(),
                &entry.sha256,
                i64::try_from(entry.bytes).unwrap_or(i64::MAX),
                &entry.scope,
            ])?;
        }
    }
    if has_table(connection, "trace_meta")? {
        connection
            .prepare_cached("UPDATE trace_meta SET mask_map_digest = ?1 WHERE id = 1")?
            .execute(params![mask_map_digest])?;
    }
    Ok(())
}

/// Writes final segment rows (optionally replacing `trace_segments` when
/// retention or cap eviction changed them), replaces `trace_gaps` with the
/// merged deduplicated `gaps`, replaces `trace_mask_map` with `mask_entries`,
/// and updates full `trace_meta` inside the Run's existing end transaction so
/// `F2.syncs.run` stays unchanged.
///
/// # Errors
///
/// Returns a SQLite error if any statement fails.
pub fn write_run_end_index(
    connection: &Connection,
    segments: &[SegmentMeta],
    gaps: &[TraceGap],
    meta: &TraceMetaRecord,
    mask_entries: &[TraceMaskEntry],
    replace_segments: bool,
) -> rusqlite::Result<()> {
    if has_table(connection, "trace_segments")? {
        if replace_segments {
            connection
                .prepare_cached("DELETE FROM trace_segments")?
                .execute([])?;
        }
        for segment in segments {
            let mut closed_meta = segment.clone();
            closed_meta.closed = true;
            upsert_segment(connection, &closed_meta)?;
        }
    }
    if has_table(connection, "trace_gaps")? {
        if replace_segments || !gaps.is_empty() {
            connection
                .prepare_cached("DELETE FROM trace_gaps")?
                .execute([])?;
        }
        for gap in gaps {
            insert_gap(connection, gap)?;
        }
    }
    if has_table(connection, "trace_mask_map")? {
        connection
            .prepare_cached("DELETE FROM trace_mask_map")?
            .execute([])?;
        let mut insert = connection.prepare_cached(
            "INSERT INTO trace_mask_map (path, masking_status, sha256, bytes, scope)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for entry in mask_entries {
            insert.execute(params![
                &entry.path,
                entry.masking_status.as_str(),
                &entry.sha256,
                i64::try_from(entry.bytes).unwrap_or(i64::MAX),
                &entry.scope,
            ])?;
        }
    }
    if !has_table(connection, "trace_meta")? {
        return Ok(());
    }
    let no_trace = meta.no_trace.as_ref();
    let mut statement = connection.prepare_cached(
        "INSERT INTO trace_meta (
             id, trace_keep, no_trace_mark, no_trace_reason, no_trace_folder,
             no_trace_stopped_at, had_takeover, had_effect, retained,
             redaction_enabled, mask_map_digest
         ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT(id) DO UPDATE SET
             trace_keep = excluded.trace_keep,
             no_trace_mark = excluded.no_trace_mark,
             no_trace_reason = excluded.no_trace_reason,
             no_trace_folder = excluded.no_trace_folder,
             no_trace_stopped_at = excluded.no_trace_stopped_at,
             had_takeover = excluded.had_takeover,
             had_effect = excluded.had_effect,
             retained = excluded.retained,
             redaction_enabled = excluded.redaction_enabled,
             mask_map_digest = excluded.mask_map_digest",
    )?;
    statement.execute(params![
        meta.keep.as_str(),
        no_trace.map(|mark| mark.mark.as_str()),
        no_trace.map(|mark| mark.reason.as_str()),
        no_trace.and_then(|mark| mark.folder.as_deref()),
        no_trace.and_then(|mark| mark.stopped_at.as_deref()),
        i64::from(meta.had_takeover),
        i64::from(meta.had_effect),
        i64::from(meta.retained),
        i64::from(meta.redaction_enabled),
        meta.mask_map_digest.as_deref(),
    ])?;
    Ok(())
}

/// Returns whether this Run has at least one row in `effect_journal` (used at
/// Run end inside the existing end transaction to evaluate `trace.keep: when_needed`).
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn has_effect_journal_rows(connection: &Connection) -> rusqlite::Result<bool> {
    if !has_table(connection, "effect_journal")? {
        return Ok(false);
    }
    let exists: i64 = connection
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM effect_journal)")?
        .query_row([], |row| row.get(0))?;
    Ok(exists != 0)
}

/// Returns the highest `last_seq` indexed in `trace_segments` only
/// (excluding `trace_gaps`), or `0` when none are indexed.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn max_segment_last_seq(connection: &Connection) -> rusqlite::Result<u64> {
    if !has_table(connection, "trace_segments")? {
        return Ok(0);
    }
    let max_seq: Option<i64> = connection
        .prepare_cached("SELECT MAX(last_seq) FROM trace_segments")?
        .query_row([], |row| row.get(0))?;
    Ok(max_seq.and_then(|v| u64::try_from(v).ok()).unwrap_or(0))
}

/// Returns the highest sequence position indexed in `trace_segments` or
/// `trace_gaps`, or `0` when none have been indexed yet (used on Run resume so
/// segment sequence ranges stay strictly monotonic even after eviction).
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn max_last_seq(connection: &Connection) -> rusqlite::Result<u64> {
    let mut best = max_segment_last_seq(connection)?;
    if has_table(connection, "trace_gaps")? {
        let max_gap: Option<i64> = connection
            .prepare_cached("SELECT MAX(to_seq) FROM trace_gaps")?
            .query_row([], |row| row.get(0))?;
        best = best.max(max_gap.and_then(|v| u64::try_from(v).ok()).unwrap_or(0));
    }
    Ok(best)
}

/// Returns the highest `segment_id` indexed in `trace_segments`, or `0` when
/// none have been indexed yet.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn max_segment_id(connection: &Connection) -> rusqlite::Result<u64> {
    if !has_table(connection, "trace_segments")? {
        return Ok(0);
    }
    let max_id: Option<i64> = connection
        .prepare_cached("SELECT MAX(segment_id) FROM trace_segments")?
        .query_row([], |row| row.get(0))?;
    Ok(max_id.and_then(|v| u64::try_from(v).ok()).unwrap_or(0))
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
        "SELECT segment_id, filename, first_seq, last_seq, entry_count, bytes, closed, has_frames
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
            has_frames: row.get::<_, i64>(7)? != 0,
        })
    })?;
    rows.collect()
}

/// Reads indexed gaps from `trace_gaps` ordered by sequence position.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn read_gaps(connection: &Connection) -> rusqlite::Result<Vec<TraceGap>> {
    if !has_table(connection, "trace_gaps")? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare_cached(
        "SELECT from_seq, to_seq, reason, dropped_entries, evicted_bytes, recorded_at
         FROM trace_gaps
         ORDER BY from_seq ASC, to_seq ASC, gap_id ASC",
    )?;
    let rows = statement.query_map([], |row| {
        let reason_raw: String = row.get(2)?;
        Ok(TraceGap {
            from_seq: u64::try_from(row.get::<_, i64>(0)?).unwrap_or(0),
            to_seq: u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
            reason: TraceGapReason::parse(&reason_raw),
            dropped_entries: row
                .get::<_, Option<i64>>(3)?
                .and_then(|v| u64::try_from(v).ok()),
            evicted_bytes: row
                .get::<_, Option<i64>>(4)?
                .and_then(|v| u64::try_from(v).ok()),
            recorded_at: row.get(5)?,
        })
    })?;
    rows.collect()
}

fn parse_meta_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TraceMetaRecord> {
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
    Ok(TraceMetaRecord {
        keep,
        no_trace,
        had_takeover: row.get::<_, i64>(5)? != 0,
        had_effect: row.get::<_, i64>(6)? != 0,
        retained: row.get::<_, i64>(7)? != 0,
        redaction_enabled: row.get::<_, i64>(8)? != 0,
        mask_map_digest: row.get(9)?,
    })
}

/// Reads full `trace_meta` (`trace.keep`, `no_trace`, takeover/effect flags,
/// retention status, redaction status, mask-map digest) from the run file if
/// present.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn read_meta(connection: &Connection) -> rusqlite::Result<Option<TraceMetaRecord>> {
    if !has_table(connection, "trace_meta")? {
        return Ok(None);
    }
    let mut statement = connection.prepare_cached(
        "SELECT trace_keep, no_trace_mark, no_trace_reason, no_trace_folder,
                no_trace_stopped_at, had_takeover, had_effect, retained,
                redaction_enabled, mask_map_digest
         FROM trace_meta
         WHERE id = 1",
    )?;
    statement.query_row([], parse_meta_row).optional()
}

/// Reads durable capture-time masking attestations from `trace_mask_map`
/// ordered by `path` ascending. Returns an empty list if the table is absent.
///
/// # Errors
///
/// Returns a SQLite error if querying fails.
pub fn read_mask_map(connection: &Connection) -> rusqlite::Result<Vec<TraceMaskEntry>> {
    if !has_table(connection, "trace_mask_map")? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare_cached(
        "SELECT path, masking_status, sha256, bytes, scope
         FROM trace_mask_map
         ORDER BY path ASC",
    )?;
    let rows = statement.query_map([], |row| {
        let status_raw: String = row.get(1)?;
        let masking_status = if status_raw == TraceMaskingStatus::CaptureMasked.as_str() {
            TraceMaskingStatus::CaptureMasked
        } else {
            TraceMaskingStatus::UnmaskedRaw
        };
        Ok(TraceMaskEntry {
            path: row.get(0)?,
            masking_status,
            sha256: row.get(2)?,
            bytes: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
            scope: row.get(4)?,
        })
    })?;
    rows.collect()
}
