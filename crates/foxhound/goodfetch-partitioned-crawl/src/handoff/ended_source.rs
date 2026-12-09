//! Fallible offline snapshot export and post-ack cleanup for a Partition whose
//! live Run ended before `partition.drain_domains` or `on_removal_drain`
//! executed (ADRs 0002, 0003, 0052, 0054 and 0140).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use goodfetch_crawl::partition::{
    ADOPTED_DOMAIN_STATE_AREA, DomainHandoffSnapshot, collect_domain_seen_fingerprints,
};
use goodfetch_engine::run_state::run_row;
use goodfetch_protocol::home::RUN_FILE;
use goodfetch_protocol::run::Lifecycle;
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-domain snapshots and run epoch exported from an ended Partition's
/// `run.sqlite` file.
#[derive(Debug)]
pub(crate) struct EndedSourceExport {
    /// Sender run epoch recorded in the Partition's `run` row (ADR 0003).
    pub(crate) run_epoch: u64,
    /// One snapshot per requested domain (with empty `pending`).
    pub(crate) snapshots: Vec<DomainHandoffSnapshot>,
}

/// Failure reading or cleaning up an ended Partition's `run.sqlite` file.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub(crate) enum EndedSourceError {
    /// SQLite failed to open, recover, query, or update the run file.
    #[error("SQLite error on ended Partition run file: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// The run row still reports `Lifecycle::Running`.
    #[error("Partition run file is still live (lifecycle: {lifecycle:?})")]
    NotEnded {
        /// Lifecycle value read from the `run` table.
        lifecycle: Lifecycle,
    },
    /// At least one moving domain still holds unfinished work items; leave it
    /// for offline `runs adopt` instead of synthesizing an empty `pending` set.
    #[error("ended Partition still has {count} unfinished work item(s) for domain `{domain_key}`")]
    UnfinishedWorkItems {
        /// Domain key containing unfinished items.
        domain_key: String,
        /// Count of `pending` or `leased` rows found for `domain_key`.
        count: u64,
    },
    /// A `partition_domain_state.state_json` row could not be decoded as JSON.
    #[error(
        "invalid `partition_domain_state.state_json` for domain `{domain_key}` area `{area}`: {source}"
    )]
    InvalidDomainStateJson {
        /// Domain key of the malformed row.
        domain_key: String,
        /// Area name of the malformed row.
        area: String,
        /// Underlying JSON parser failure.
        #[source]
        source: serde_json::Error,
    },
    /// The Partition was resumed (incrementing its run epoch) between export
    /// and post-ack cleanup.
    #[error("ended Partition run epoch changed from {expected} to {found}")]
    EpochMismatch {
        /// Run epoch observed when exporting the snapshot.
        expected: u64,
        /// Run epoch found in the run file during cleanup.
        found: u64,
    },
}

pub(super) fn is_readonly_recovery(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if ffi_err.extended_code == rusqlite::ffi::SQLITE_READONLY_RECOVERY
    )
}

/// Opens `run_file` read-only and executes `work`, falling back to a read-write
/// handle without `CREATE` and with `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` when
/// SQLite reports `SQLITE_READONLY_RECOVERY` (uncheckpointed WAL without `-shm`).
pub(super) fn with_offline_read<T, E>(
    run_file: &Path,
    work: impl Fn(&Connection) -> Result<T, E>,
    is_recovery: impl Fn(&E) -> bool,
) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    match open_read_only(run_file) {
        Ok(conn) => match work(&conn) {
            Err(ref error) if is_recovery(error) => {
                drop(conn);
                let rw_conn = open_read_write_no_create(run_file)?;
                work(&rw_conn)
            }
            outcome => outcome,
        },
        Err(ref error) if is_readonly_recovery(error) => {
            let rw_conn = open_read_write_no_create(run_file)?;
            work(&rw_conn)
        }
        Err(error) => Err(error.into()),
    }
}

fn open_read_only(run_file: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        run_file,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

pub(super) fn open_read_write_no_create(run_file: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        run_file,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

fn run_cached_sql(conn: &Connection, sql: &str) -> rusqlite::Result<()> {
    conn.prepare_cached(sql)?.execute([]).map(drop)
}

pub(super) fn in_cached_txn<T, E: From<rusqlite::Error>>(
    conn: &Connection,
    begin_sql: &str,
    work: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<T, E> {
    run_cached_sql(conn, begin_sql)?;
    match work(conn) {
        Ok(value) => {
            if let Err(error) = run_cached_sql(conn, "COMMIT") {
                if !conn.is_autocommit() {
                    let _ = run_cached_sql(conn, "ROLLBACK");
                }
                return Err(error.into());
            }
            Ok(value)
        }
        Err(error) => {
            if !conn.is_autocommit() {
                let _ = run_cached_sql(conn, "ROLLBACK");
            }
            Err(error)
        }
    }
}

fn export_domains_in_txn(
    conn: &Connection,
    domains: &[String],
) -> Result<EndedSourceExport, EndedSourceError> {
    in_cached_txn(conn, "BEGIN DEFERRED", |conn| {
        let lifecycle = run_row::lifecycle(conn)?;
        if lifecycle == Lifecycle::Running {
            return Err(EndedSourceError::NotEnded { lifecycle });
        }
        let run_epoch = run_row::epoch(conn)?;

        let mut snapshots = Vec::with_capacity(domains.len());
        for domain_key in domains {
            let unfinished: i64 = conn
                .prepare_cached(
                    "SELECT COUNT(*) FROM work_items
                     WHERE domain_key = ?1 AND status IN ('pending', 'leased')",
                )?
                .query_row([domain_key.as_str()], |row| row.get(0))?;
            if unfinished > 0 {
                return Err(EndedSourceError::UnfinishedWorkItems {
                    domain_key: domain_key.clone(),
                    count: u64::try_from(unfinished)
                        .expect("invariant: positive SQLite COUNT fits in u64"),
                });
            }

            let seen = collect_domain_seen_fingerprints(conn, domain_key)?;

            let state_rows: Vec<(String, String)> = conn
                .prepare_cached(
                    "SELECT area, state_json FROM partition_domain_state
                     WHERE domain_key = ?1 AND substr(area, 1, 12) <> '__goodfetch_'",
                )?
                .query_map([domain_key.as_str()], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut domain_state = BTreeMap::new();
            for (area, state_json) in state_rows {
                let value: Value = serde_json::from_str(&state_json).map_err(|source| {
                    EndedSourceError::InvalidDomainStateJson {
                        domain_key: domain_key.clone(),
                        area: area.clone(),
                        source,
                    }
                })?;
                domain_state.insert(area, value);
            }

            snapshots.push(DomainHandoffSnapshot {
                domain_key: domain_key.clone(),
                pending: Vec::new(),
                seen_fingerprints: seen.into_iter().collect(),
                domain_state,
            });
        }
        Ok(EndedSourceExport {
            run_epoch,
            snapshots,
        })
    })
}

/// Reads ended-Partition handoff snapshots for `domains` from `run_file` in a
/// single `DEFERRED` transaction.
///
/// Opens read-only first; when a WAL file exists without its `-shm` index
/// (`SQLITE_READONLY_RECOVERY`), reopens read-write without `CREATE` and with
/// `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` so SQLite can recover the WAL without
/// checkpointing on close.
///
/// # Errors
///
/// Returns [`EndedSourceError::NotEnded`] if the `run` row still reports
/// `Lifecycle::Running`, [`EndedSourceError::UnfinishedWorkItems`] if any
/// requested domain still has `pending` or `leased` rows,
/// [`EndedSourceError::InvalidDomainStateJson`] on malformed
/// `partition_domain_state.state_json`, or [`EndedSourceError::Sqlite`] on any
/// SQLite open/query error.
pub(crate) fn read_ended_domain_snapshots(
    run_file: &Path,
    domains: &[String],
) -> Result<EndedSourceExport, EndedSourceError> {
    with_offline_read(
        run_file,
        |conn| export_domains_in_txn(conn, domains),
        |err| matches!(err, EndedSourceError::Sqlite(sql_err) if is_readonly_recovery(sql_err)),
    )
}

/// Deletes only the transferred `(domain_key, area)` rows from
/// `partition_domain_state` after a receiver acknowledges the handoff, leaving
/// `visited` and non-transferred areas intact.
///
/// Checks inside the `BEGIN IMMEDIATE` transaction that `run.lifecycle` is not
/// `Running` and `run.epoch` still matches `expected_run_epoch` so a concurrent
/// `run.resume` cannot have its fresh domain state deleted by a stale cleanup.
///
/// # Errors
///
/// Returns [`EndedSourceError::NotEnded`] if the Partition is running again,
/// [`EndedSourceError::EpochMismatch`] if `run.epoch` changed since export, or
/// [`EndedSourceError::Sqlite`] if `run_file` cannot be opened or updated.
pub(crate) fn remove_ended_domain_state(
    run_file: &Path,
    expected_run_epoch: u64,
    domain_key: &str,
    areas: &[String],
) -> Result<usize, EndedSourceError> {
    if areas.is_empty() {
        return Ok(0);
    }
    let conn = open_read_write_no_create(run_file)?;
    in_cached_txn(&conn, "BEGIN IMMEDIATE", |conn| {
        let lifecycle = run_row::lifecycle(conn)?;
        if lifecycle == Lifecycle::Running {
            return Err(EndedSourceError::NotEnded { lifecycle });
        }
        let found = run_row::epoch(conn)?;
        if found != expected_run_epoch {
            return Err(EndedSourceError::EpochMismatch {
                expected: expected_run_epoch,
                found,
            });
        }
        let mut stmt = conn.prepare_cached(
            "DELETE FROM partition_domain_state WHERE domain_key = ?1 AND area = ?2",
        )?;
        let mut removed = 0usize;
        for area in areas {
            removed += stmt.execute((domain_key, area.as_str()))?;
        }
        Ok(removed)
    })
}

/// Clears handed-off pending work items & per-domain state for `acked_domains`
/// from the kept Partition `run.sqlite` in a single `BEGIN IMMEDIATE`
/// transaction after `runs adopt` succeeds so repeating `runs adopt` is
/// idempotent while un-acked domains remain intact.
pub(super) fn mark_kept_partition_adopted(folder: &Path, acked_domains: &[String]) {
    if acked_domains.is_empty() {
        return;
    }
    let run_file = folder.join(RUN_FILE);
    let outcome = open_read_write_no_create(&run_file).and_then(|conn| {
        in_cached_txn(&conn, "BEGIN IMMEDIATE", |conn| -> rusqlite::Result<()> {
            let mut work_stmt = conn.prepare_cached(
                "DELETE FROM work_items WHERE domain_key = ?1 AND status IN ('pending', 'leased')",
            )?;
            for domain_key in acked_domains {
                work_stmt.execute([domain_key.as_str()])?;
            }
            let mut state_stmt =
                conn.prepare_cached("DELETE FROM partition_domain_state WHERE domain_key = ?1")?;
            for domain_key in acked_domains {
                state_stmt.execute([domain_key.as_str()])?;
            }
            let mut adopted_stmt = conn.prepare_cached(
                "INSERT OR REPLACE INTO partition_domain_state (domain_key, area, state_json)
                 VALUES (?1, ?2, 'true')",
            )?;
            for domain_key in acked_domains {
                adopted_stmt.execute((domain_key.as_str(), ADOPTED_DOMAIN_STATE_AREA))?;
            }
            Ok(())
        })
    });
    if let Err(error) = outcome {
        tracing::warn!(
            path = %run_file.display(),
            acked_count = acked_domains.len(),
            %error,
            "failed marking adopted domains on kept Partition run file"
        );
    }
}

#[cfg(test)]
mod tests;
