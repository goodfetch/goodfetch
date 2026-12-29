//! Raw CDP attach records stored in a Run's SQLite run file (ADR 0003;
//! issue 254).
//!
//! Each open attach (`page.lend()`) writes a row with `cut_reason IS NULL`.
//! When the attach ends normally or by lease cut, the row's `cut_reason` is
//! filled and the cut is recorded in the Audit log. If the engine crashes
//! before the cut is recorded (or a Checkpoint taken while an attach was open
//! is later restored), a read-only reader that finds no live writer shows the
//! unclosed attach as `unconfirmed` without writing, and the next engine that
//! takes the writer role records `unconfirmed` in the Audit log and closes
//! the row.

use std::time::SystemTime;

use goodfetch_protocol::audit::{Actor, LENT_PAGE_ENDED};
use goodfetch_protocol::page::lend::AttachCutReason;
use goodfetch_protocol::run::{RawCdpAttachView, RunId};
use jiff::Timestamp;
use rusqlite::{Connection, params, types::Type};
use serde_json::json;

use crate::audit::{AuditLog, Origin};
use crate::run_state::RunState;
use crate::stored_time::StoredTime;

/// SQLite table storing raw CDP attaches in every Run's run file (ADR 0003).
pub(crate) const TABLE: &str = "CREATE TABLE IF NOT EXISTS raw_cdp_attaches (
    attach_id TEXT NOT NULL PRIMARY KEY,
    page_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    work_item_id TEXT,
    opened_at TEXT NOT NULL,
    cut_reason TEXT,
    cut_at TEXT
) STRICT";

/// Records an opened raw CDP attach in the Run's run file.
///
/// # Errors
///
/// SQLite errors while inserting the row.
pub fn record_open(
    connection: &Connection,
    attach_id: &str,
    page_id: &str,
    session_id: &str,
    work_item_id: Option<&str>,
    opened_at: SystemTime,
) -> rusqlite::Result<()> {
    connection.execute_batch(TABLE)?;
    let opened = StoredTime(opened_at);
    connection
        .prepare_cached(
            "INSERT OR REPLACE INTO raw_cdp_attaches
             (attach_id, page_id, session_id, work_item_id, opened_at, cut_reason, cut_at)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
        )?
        .execute(params![
            attach_id,
            page_id,
            session_id,
            work_item_id,
            opened
        ])
        .map(drop)
}

/// Records the cut of an existing raw CDP attach in the Run's run file.
///
/// # Errors
///
/// SQLite errors while updating the row.
pub fn record_cut(
    connection: &Connection,
    attach_id: &str,
    reason: AttachCutReason,
    cut_at: SystemTime,
) -> rusqlite::Result<()> {
    if !table_exists(connection)? {
        return Ok(());
    }
    let cut = StoredTime(cut_at);
    connection
        .prepare_cached(
            "UPDATE raw_cdp_attaches
             SET cut_reason = ?1, cut_at = ?2
             WHERE attach_id = ?3 AND cut_reason IS NULL",
        )?
        .execute(params![reason.as_str(), cut, attach_id])
        .map(drop)
}

/// Reads all raw CDP attaches recorded in `connection` for display.
///
/// When `writer_live` is `false` (no live writer holds the Run's lock), any
/// attach with no recorded cut is returned with `cut_reason = Some(AttachCutReason::Unconfirmed)`
/// without writing to the database or the Audit log (ADR 0003).
///
/// # Errors
///
/// SQLite errors while querying the table.
pub(crate) fn read_views(
    connection: &Connection,
    writer_live: bool,
) -> rusqlite::Result<Vec<RawCdpAttachView>> {
    if !table_exists(connection)? {
        return Ok(Vec::new());
    }
    let mut statement = connection.prepare_cached(
        "SELECT attach_id, page_id, session_id, work_item_id, cut_reason
         FROM raw_cdp_attaches
         ORDER BY opened_at, attach_id",
    )?;
    let rows = statement.query_map([], |row| {
        let recorded_cut: Option<String> = row.get(4)?;
        let cut_reason = match recorded_cut {
            Some(reason) => Some(AttachCutReason::parse(&reason).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    4,
                    Type::Text,
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("unknown raw CDP attach cut reason `{reason}`"),
                    )),
                )
            })?),
            None if !writer_live => Some(AttachCutReason::Unconfirmed),
            None => None,
        };
        Ok(RawCdpAttachView {
            attach_id: row.get(0)?,
            page_id: row.get(1)?,
            session_id: row.get(2)?,
            work_item_id: row.get(3)?,
            cut_reason,
        })
    })?;
    rows.collect()
}

/// Reconciles any raw CDP attaches left open in `state` (after a crash or
/// Checkpoint restore) when an engine takes the writer role on `run_id`:
/// appends `lent_page_ended` with reason `unconfirmed` to `audit` and marks
/// each row `unconfirmed` in `state` (ADR 0003).
pub(crate) async fn reconcile_unconfirmed(
    state: &RunState,
    audit: &AuditLog,
    run_id: &RunId,
    now: SystemTime,
) {
    let unclosed = match state
        .read(|connection| {
            if !table_exists(connection)? {
                return Ok(Vec::new());
            }
            let mut statement = connection.prepare_cached(
                "SELECT attach_id, page_id, session_id, work_item_id
                 FROM raw_cdp_attaches
                 WHERE cut_reason IS NULL
                 ORDER BY opened_at, attach_id",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, %run_id, "could not inspect unclosed raw CDP attaches on writer takeover");
            return;
        }
    };
    if unclosed.is_empty() {
        return;
    }

    let reason = AttachCutReason::Unconfirmed;
    let mut reconciled = Vec::with_capacity(unclosed.len());
    for (attach_id, page_id, session_id, work_item_id) in unclosed {
        let mut details = json!({
            "cdp_endpoint_id": attach_id,
            "page_id": page_id,
            "session_id": session_id,
            "reason": reason.as_str(),
        });
        if let Some(ref wid) = work_item_id
            && let Some(obj) = details.as_object_mut()
        {
            obj.insert("work_item_id".to_owned(), json!(wid));
        }
        let origin = Origin {
            actor: Actor::Engine,
            surface: None,
            layer: None,
            run_id: Some(run_id.clone()),
        };
        let timestamp = Timestamp::try_from(now).unwrap_or(Timestamp::UNIX_EPOCH);
        if let Err(error) = audit
            .record(&origin, &LENT_PAGE_ENDED, details, timestamp)
            .await
        {
            tracing::warn!(%error, %run_id, attach_id, "could not record unconfirmed raw CDP attach cut in Audit log");
            continue;
        }
        reconciled.push(attach_id);
    }

    if reconciled.is_empty() {
        return;
    }
    if let Err(error) = state
        .write(move |connection| {
            for attach_id in &reconciled {
                record_cut(connection, attach_id, reason, now)?;
            }
            Ok(())
        })
        .await
    {
        tracing::warn!(%error, %run_id, "could not mark unconfirmed raw CDP attaches in run state");
    }
}

fn table_exists(connection: &Connection) -> rusqlite::Result<bool> {
    connection
        .prepare_cached(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'raw_cdp_attaches'",
        )?
        .exists([])
}
