//! Fallible offline snapshot export and post-ack cleanup for a Partition whose
//! live Run ended before `partition.drain_domains` or `on_removal_drain`
//! executed (ADRs 0002, 0003, 0052, 0054 and 0140).
//!
//! Size: one concern, all offline Partition SQLite read/write helpers
//! (`with_offline_read`/`with_offline_write` with `per_install` VFS support,
//! Run-index folder lookup, ended-source snapshot export/cleanup, offline
//! Dataset/report archival, and kept-Partition adoption markers) kept together
//! so every offline open shares the same WAL recovery and VFS boundary.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use goodfetch_crawl::partition::{
    ADOPTED_DOMAIN_STATE_AREA, ARCHIVED_DOMAIN_STATE_AREA, DRAINING_OUT_DOMAIN_STATE_AREA,
    DomainHandoffSnapshot, HELD_INCOMING_DOMAIN_STATE_AREA, PARTITION_SENTINEL_DOMAIN_KEY,
    collect_domain_seen_fingerprints, ensure_handoff_visit_index, handoff_visit_tag,
    purge_seen_pending_work_items,
};
use goodfetch_dataset::Query;
use goodfetch_engine::StoredTime;
use goodfetch_engine::run_state::install::{INSTALL_FILE, InstallDatabase};
use goodfetch_engine::run_state::{RunStateError, RunStateOptions, run_row};
use goodfetch_engine::runs::{Writer, test_writer};
use goodfetch_engine::sync::StaticMutex;
use goodfetch_protocol::foxhound::dataset::DatasetRecord;
use goodfetch_protocol::foxhound::usage::PAID_FETCH;
use goodfetch_protocol::home::{RUN_FILE, RUN_INDEX};
use goodfetch_protocol::page::proxy::PROXY_KINDS;
use goodfetch_protocol::run::{
    Completeness, KindUsage, Lifecycle, PluginStreamUsage, PluginUnitUsage, PluginUsage,
    ProxyKindBytes, RunId, RunReport, RunUsage, UsageAmount,
};
use goodfetch_protocol::usage::{
    BROWSER_TIME, CACHE_HITS, MODEL_CALLS, MODEL_TOKENS, PAID_SOLVES, PLUGIN_CALLS,
    PLUGIN_STREAM_BYTES, PLUGIN_STREAM_TIME, PLUGIN_TIME, PLUGIN_UNITS, PROXY_BYTES, REQUESTS,
};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _};
use serde_json::Value;

use super::{TransferredRefetchStop, has_sqlite_table};
use crate::store::ArchivedPartition;

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const INSTALL_VFS_NAME: &str = "goodfetch-install";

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
    /// Only a live activation can clear this domain's durable fences.
    #[error("Partition has an unfinished transfer for domain `{0}`")]
    FencedDomain(String),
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

fn scoped_install_lock() -> &'static StaticMutex<()> {
    static SCOPED_INSTALL: StaticMutex<()> = StaticMutex::new(());
    &SCOPED_INSTALL
}

/// Locates `<per_major>/run-state.sqlite` and its served `runs` directory for
/// an offline `per_install` run file (`<runs_dir>/<run_id>/run.sqlite`).
fn resolve_install_target(run_file: &Path, per_major: Option<&Path>) -> Option<(PathBuf, PathBuf)> {
    let runs_dir = run_file.parent()?.parent()?;
    if let Some(pm) = per_major {
        let candidate = pm.join(INSTALL_FILE);
        if candidate.is_file() {
            return Some((candidate, runs_dir.to_path_buf()));
        }
    }
    if let Some(parent_pm) = runs_dir.parent() {
        let candidate = parent_pm.join(INSTALL_FILE);
        if candidate.is_file() {
            return Some((candidate, runs_dir.to_path_buf()));
        }
    }
    let in_runs = runs_dir.join(INSTALL_FILE);
    if in_runs.is_file() {
        return Some((in_runs, runs_dir.to_path_buf()));
    }
    None
}

enum ScopedInstall {
    Opened(InstallDatabase),
    AlreadyRegistered,
    Failed(rusqlite::Error),
}

fn open_install_scoped(install_path: &Path, runs_dir: &Path) -> ScopedInstall {
    match InstallDatabase::open(install_path, runs_dir, &RunStateOptions::default()) {
        Ok(install) => ScopedInstall::Opened(install),
        Err(RunStateError::AlreadyServedInProcess { .. }) => ScopedInstall::AlreadyRegistered,
        Err(error) => ScopedInstall::Failed(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
            Some(error.to_string()),
        )),
    }
}

fn run_read_with_vfs<T, E>(
    run_file: &Path,
    vfs: Option<&str>,
    work: &impl Fn(&Connection) -> Result<T, E>,
    is_recovery: &impl Fn(&E) -> bool,
) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    match open_read_only(run_file, vfs) {
        Ok(conn) => match work(&conn) {
            Err(ref error) if is_recovery(error) => {
                drop(conn);
                let rw_conn = open_read_write_no_create(run_file, vfs)?;
                work(&rw_conn)
            }
            outcome => outcome,
        },
        Err(ref error) if is_readonly_recovery(error) => {
            let rw_conn = open_read_write_no_create(run_file, vfs)?;
            work(&rw_conn)
        }
        Err(error) => Err(error.into()),
    }
}

fn is_vfs_unregistered_or_cantopen(error: &rusqlite::Error) -> bool {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen) {
        return true;
    }
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(msg))
            if msg.to_ascii_lowercase().contains("no such vfs")
    )
}

/// Checks read-only whether `run_file` has a stored entry inside
/// `install_path`'s `files` table (`<run_id>/run.sqlite`), without opening a
/// competing RW `InstallDatabase` connection (which runs DDL and
/// `WalOnClose::Checkpointed`). Returns `Ok(true)` if the entry exists OR if
/// `install_path` needs WAL recovery (meaning no live Daemon currently holds
/// `-shm` for it), and `Ok(false)` when `install_path` is readable and has no
/// such entry (#4504).
fn install_db_has_run_entry(
    install_path: &Path,
    runs_dir: &Path,
    run_file: &Path,
) -> rusqlite::Result<bool> {
    let Ok(rel) = run_file.strip_prefix(runs_dir) else {
        return Ok(false);
    };
    let entry_name = rel.to_string_lossy().replace('\\', "/");
    let conn = match open_read_only(install_path, None) {
        Ok(conn) => conn,
        Err(ref err) if is_readonly_recovery(err) => return Ok(true),
        Err(err) => return Err(err),
    };
    let query = in_cached_txn(&conn, "BEGIN DEFERRED", |conn| {
        if !has_sqlite_table(conn, "files")? {
            return Ok(false);
        }
        Ok(conn
            .prepare_cached("SELECT 1 FROM files WHERE name = ?1 LIMIT 1")?
            .query_row([entry_name.as_str()], |_| Ok(()))
            .optional()?
            .is_some())
    });
    match query {
        Ok(exists) => Ok(exists),
        Err(ref err) if is_readonly_recovery(err) => Ok(true),
        Err(err) => Err(err),
    }
}

fn try_live_vfs_read<T, E>(
    run_file: &Path,
    work: &impl Fn(&Connection) -> Result<T, E>,
    is_recovery: &impl Fn(&E) -> bool,
) -> Result<T, Result<rusqlite::Error, E>>
where
    E: From<rusqlite::Error>,
{
    match open_read_only(run_file, Some(INSTALL_VFS_NAME)) {
        Ok(conn) => match work(&conn) {
            Ok(value) => Ok(value),
            Err(ref error) if is_recovery(error) => {
                drop(conn);
                let rw_conn = open_read_write_no_create(run_file, Some(INSTALL_VFS_NAME))
                    .map_err(|err| Err(err.into()))?;
                work(&rw_conn).map_err(Err)
            }
            Err(error) => Err(Err(error)),
        },
        Err(ref error) if is_readonly_recovery(error) => {
            let rw_conn = open_read_write_no_create(run_file, Some(INSTALL_VFS_NAME))
                .map_err(|err| Err(err.into()))?;
            work(&rw_conn).map_err(Err)
        }
        Err(error) => Err(Ok(error)),
    }
}

/// Opens `run_file` read-only and executes `work`, falling back to a read-write
/// handle without `CREATE` and with `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` when
/// SQLite reports `SQLITE_READONLY_RECOVERY` (uncheckpointed WAL without `-shm`).
///
/// When `run_file` is absent on disk (`per_install` layout, ADR 0002 / #4504),
/// holds `scoped_install_lock()` across BOTH the live `"goodfetch-install"`
/// VFS probe and any scoped [`InstallDatabase`] fallback so concurrent threads
/// never latch onto an ephemeral `InstallDatabase` handle, and only falls back
/// to `InstallDatabase::open` when no live VFS registration serves `runs_dir`
/// and the entry exists in `<per_major>/run-state.sqlite`.
pub(super) fn with_offline_read<T, E>(
    run_file: &Path,
    per_major: Option<&Path>,
    work: impl Fn(&Connection) -> Result<T, E>,
    is_recovery: impl Fn(&E) -> bool,
) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    if run_file.is_file() {
        return run_read_with_vfs(run_file, None, &work, &is_recovery);
    }
    let guard = scoped_install_lock().lock();
    let probe_err = match try_live_vfs_read(run_file, &work, &is_recovery) {
        Ok(value) => return Ok(value),
        Err(Err(error)) => return Err(error),
        Err(Ok(open_err)) => open_err,
    };
    if !is_vfs_unregistered_or_cantopen(&probe_err) {
        return Err(probe_err.into());
    }
    if let Some((install_path, runs_dir)) = resolve_install_target(run_file, per_major) {
        if !install_db_has_run_entry(&install_path, &runs_dir, run_file)? {
            return Err(probe_err.into());
        }
        let install = match open_install_scoped(&install_path, &runs_dir) {
            ScopedInstall::Opened(install) => Some(install),
            ScopedInstall::AlreadyRegistered => None,
            ScopedInstall::Failed(error) => return Err(error.into()),
        };
        let outcome = run_read_with_vfs(run_file, Some(INSTALL_VFS_NAME), &work, &is_recovery);
        drop(install);
        return outcome;
    }
    drop(guard);
    run_read_with_vfs(run_file, None, &work, &is_recovery)
}

/// Opens `run_file` read-write without `CREATE` and with
/// `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`, supporting both per-run files and
/// `per_install` VFS `"goodfetch-install"` (live or scoped [`InstallDatabase`])
/// while holding `scoped_install_lock()` across both the live probe and scoped
/// fallback (#4504).
pub(super) fn with_offline_write<T, E>(
    run_file: &Path,
    per_major: Option<&Path>,
    work: impl FnOnce(&Connection) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    if run_file.is_file() {
        let conn = open_read_write_no_create(run_file, None)?;
        return work(&conn);
    }
    let guard = scoped_install_lock().lock();
    let probe_err = match open_read_write_no_create(run_file, Some(INSTALL_VFS_NAME)) {
        Ok(conn) => {
            let outcome = work(&conn);
            drop(conn);
            return outcome;
        }
        Err(error) => error,
    };
    if !is_vfs_unregistered_or_cantopen(&probe_err) {
        return Err(probe_err.into());
    }
    if let Some((install_path, runs_dir)) = resolve_install_target(run_file, per_major) {
        if !install_db_has_run_entry(&install_path, &runs_dir, run_file)? {
            return Err(probe_err.into());
        }
        let install = match open_install_scoped(&install_path, &runs_dir) {
            ScopedInstall::Opened(install) => Some(install),
            ScopedInstall::AlreadyRegistered => None,
            ScopedInstall::Failed(error) => return Err(error.into()),
        };
        let conn = open_read_write_no_create(run_file, Some(INSTALL_VFS_NAME))?;
        let outcome = work(&conn);
        drop(conn);
        drop(install);
        return outcome;
    }
    drop(guard);
    let conn = open_read_write_no_create(run_file, None)?;
    work(&conn)
}

fn open_read_only(run_file: &Path, vfs: Option<&str>) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match vfs {
        #[expect(
            clippy::disallowed_methods,
            reason = "canonical read-only VFS opener for offline partition handoff stores; applies BUSY_TIMEOUT"
        )]
        Some(vfs) => Connection::open_with_flags_and_vfs(run_file, flags, vfs)?,
        #[expect(
            clippy::disallowed_methods,
            reason = "canonical read-only opener for offline partition handoff stores; applies BUSY_TIMEOUT"
        )]
        None => Connection::open_with_flags(run_file, flags)?,
    };
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

pub(super) fn open_read_write_no_create(
    run_file: &Path,
    vfs: Option<&str>,
) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = match vfs {
        #[expect(
            clippy::disallowed_methods,
            reason = "canonical read-write VFS opener for offline partition handoff stores; applies NO_CKPT_ON_CLOSE and BUSY_TIMEOUT"
        )]
        Some(vfs) => Connection::open_with_flags_and_vfs(run_file, flags, vfs)?,
        #[expect(
            clippy::disallowed_methods,
            reason = "canonical read-write opener for offline partition handoff stores; applies NO_CKPT_ON_CLOSE and BUSY_TIMEOUT"
        )]
        None => Connection::open_with_flags(run_file, flags)?,
    };
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Resolves a Run's recorded folder from `<per_major>/run-index.sqlite`
/// (`SELECT location FROM runs WHERE run_id = ?1`), joining relative paths
/// against `per_major` and keeping absolute paths intact (ADR 0031, #4504).
pub(crate) fn lookup_run_folder_in_index(per_major: &Path, run_id: &RunId) -> Option<PathBuf> {
    let index_path = per_major.join(RUN_INDEX);
    if !index_path.is_file() {
        return None;
    }
    let location: Option<String> = with_offline_read(
        &index_path,
        None,
        |conn| {
            in_cached_txn(conn, "BEGIN DEFERRED", |conn| {
                if !has_sqlite_table(conn, "runs")? {
                    return Ok(None);
                }
                conn.prepare_cached("SELECT location FROM runs WHERE run_id = ?1")?
                    .query_row([run_id.as_str()], |row| row.get::<_, String>(0))
                    .optional()
            })
        },
        is_readonly_recovery,
    )
    .ok()
    .flatten();
    location
        .filter(|loc| !loc.is_empty())
        .map(|loc| per_major.join(loc))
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
            let useful_identities =
                goodfetch_crawl::partition::read_useful_identities_for_domain(conn, domain_key)?;

            snapshots.push(DomainHandoffSnapshot {
                domain_key: domain_key.clone(),
                pending: Vec::new(),
                seen_fingerprints: seen.into_iter().collect(),
                domain_state,
                useful_identities,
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
    per_major: Option<&Path>,
    domains: &[String],
) -> Result<EndedSourceExport, EndedSourceError> {
    with_offline_read(
        run_file,
        per_major,
        |conn| export_domains_in_txn(conn, domains),
        |err| matches!(err, EndedSourceError::Sqlite(sql_err) if is_readonly_recovery(sql_err)),
    )
}

/// Runs `work` inside a `BEGIN IMMEDIATE` write transaction on an ended
/// Partition's `run.sqlite` after verifying both `run.lock` (`test_writer`) and
/// `run.lifecycle != Running` so a concurrent `run.resume` is never raced
/// (#4501).
fn with_ended_run_write_txn<T>(
    run_file: &Path,
    per_major: Option<&Path>,
    work: impl FnOnce(&Connection) -> Result<T, EndedSourceError>,
) -> Result<T, EndedSourceError> {
    with_offline_write(run_file, per_major, |conn| {
        in_cached_txn(conn, "BEGIN IMMEDIATE", |conn| {
            if let Some(folder) = run_file.parent()
                && matches!(test_writer(folder), Ok(Writer::Live))
            {
                return Err(EndedSourceError::NotEnded {
                    lifecycle: Lifecycle::Running,
                });
            }
            let lifecycle = run_row::lifecycle(conn)?;
            if lifecycle == Lifecycle::Running {
                return Err(EndedSourceError::NotEnded { lifecycle });
            }
            work(conn)
        })
    })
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
    per_major: Option<&Path>,
    expected_run_epoch: u64,
    domain_key: &str,
    areas: &[String],
) -> Result<usize, EndedSourceError> {
    if areas.is_empty() {
        return Ok(0);
    }
    with_ended_run_write_txn(run_file, per_major, |conn| {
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

pub(super) fn sibling_run_index_path(folder: &Path) -> Option<PathBuf> {
    folder
        .parent()
        .and_then(Path::parent)
        .map(|per_major| per_major.join(RUN_INDEX))
}

/// Reads Wall allowance refetch stops recorded for `run_id` from a kept
/// volume's `run-index.sqlite` via WAL-recovery [`with_offline_read`],
/// propagating SQLite errors instead of swallowing them (#4502).
pub(super) fn read_refetch_stops_offline(
    index_path: &Path,
    run_id: &RunId,
) -> rusqlite::Result<Vec<TransferredRefetchStop>> {
    with_offline_read(
        index_path,
        None,
        |conn| {
            in_cached_txn(conn, "BEGIN DEFERRED", |conn| {
                if !has_sqlite_table(conn, "refetch_stops")? {
                    return Ok(Vec::new());
                }
                let mut stmt = conn.prepare_cached(
                    "SELECT domain, stopped_at, run_id, cause, project_file
                     FROM refetch_stops
                     WHERE run_id = ?1
                     ORDER BY domain",
                )?;
                let rows = stmt.query_map([run_id.as_str()], |row| {
                    let domain: String = row.get(0)?;
                    let StoredTime(first_stopped) = row.get::<_, StoredTime>(1)?;
                    let stored_run_id: String = row.get(2)?;
                    let cause: String = row.get(3)?;
                    let project_file: Option<String> = row.get(4)?;
                    let last_run = RunId::parse(&stored_run_id).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            2,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })?;
                    let first_stopped_ms = u64::try_from(
                        first_stopped
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis(),
                    )
                    .unwrap_or(0);
                    Ok(TransferredRefetchStop {
                        domain,
                        first_stopped_ms,
                        last_run,
                        cause,
                        project_file,
                    })
                })?;
                rows.collect()
            })
        },
        is_readonly_recovery,
    )
}

/// Atomically inserts transferred Wall allowance `stops` into
/// `<per_major>/run-index.sqlite` inside a single `BEGIN IMMEDIATE` write
/// transaction, returning ONLY the domain names where `INSERT ... ON CONFLICT
/// DO NOTHING` actually inserted a new row (`changes() > 0`) so rollback never
/// deletes a pre-existing or concurrently acknowledged stop (#4502).
pub(crate) fn insert_transferred_refetch_stops_atomic(
    index_path: &Path,
    target_run_id: &RunId,
    stops: &[TransferredRefetchStop],
) -> rusqlite::Result<Vec<String>> {
    if stops.is_empty() {
        return Ok(Vec::new());
    }
    let conn = open_read_write_no_create(index_path, None)?;
    in_cached_txn(&conn, "BEGIN IMMEDIATE", |conn| {
        let mut stmt = conn.prepare_cached(
            "INSERT INTO refetch_stops (domain, run_id, cause, project_file, stopped_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (domain, run_id) DO NOTHING",
        )?;
        let mut inserted_domains = Vec::new();
        for stop in stops {
            let stopped_at = UNIX_EPOCH + Duration::from_millis(stop.first_stopped_ms);
            let changed = stmt.execute((
                stop.domain.as_str(),
                target_run_id.as_str(),
                stop.cause.as_str(),
                stop.project_file.as_deref(),
                StoredTime(stopped_at),
            ))?;
            if changed > 0 && !inserted_domains.contains(&stop.domain) {
                inserted_domains.push(stop.domain.clone());
            }
        }
        Ok(inserted_domains)
    })
}

/// Atomically deletes only the newly inserted `domains` from `refetch_stops`
/// in `<per_major>/run-index.sqlite` when handoff Step 2 fails or declines
/// (#4502).
pub(crate) fn delete_refetch_stops_atomic(
    index_path: &Path,
    target_run_id: &RunId,
    domains: &[String],
) -> rusqlite::Result<()> {
    if domains.is_empty() {
        return Ok(());
    }
    let conn = open_read_write_no_create(index_path, None)?;
    in_cached_txn(&conn, "BEGIN IMMEDIATE", |conn| {
        let mut stmt =
            conn.prepare_cached("DELETE FROM refetch_stops WHERE run_id = ?1 AND domain = ?2")?;
        for domain in domains {
            stmt.execute((target_run_id.as_str(), domain.as_str()))?;
        }
        Ok(())
    })
}

fn has_sqlite_column(conn: &Connection, table: &str, column: &str) -> rusqlite::Result<bool> {
    // Only called with static internal table names (`run`).
    let sql = format!("SELECT 1 FROM pragma_table_info('{table}') WHERE name = ?1");
    Ok(conn
        .prepare_cached(&sql)?
        .query_row([column], |_| Ok(()))
        .optional()?
        .is_some())
}

fn read_offline_report(conn: &Connection) -> rusqlite::Result<Option<RunReport>> {
    if !has_sqlite_table(conn, "run")?
        || !has_sqlite_column(conn, "run", "report")?
        || !has_sqlite_column(conn, "run", "ended_at")?
    {
        return Ok(None);
    }
    let raw: Option<String> = conn
        .prepare_cached("SELECT report FROM run WHERE ended_at IS NOT NULL")?
        .query_row([], |row| row.get(0))
        .optional()?
        .flatten();
    raw.map(|text| {
        serde_json::from_str(&text)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
    })
    .transpose()
}

fn read_offline_usage(conn: &Connection) -> rusqlite::Result<RunUsage> {
    let mut usage = RunUsage::default();
    if has_sqlite_table(conn, "run")? && has_sqlite_column(conn, "run", "uncapped")? {
        usage.uncapped = conn
            .prepare_cached("SELECT uncapped FROM run")?
            .query_row([], |row| row.get(0))
            .optional()?
            .unwrap_or(false);
    }
    if has_sqlite_table(conn, "usage_parts")? {
        populate_usage_parts(conn, &mut usage)?;
    }
    if !has_sqlite_table(conn, "usage_totals")? {
        return Ok(usage);
    }
    let rows: Vec<(String, Option<String>, u64)> = conn
        .prepare_cached(
            "SELECT usage_kind, currency, amount FROM usage_totals ORDER BY usage_kind, currency",
        )?
        .query_map([], |row| {
            let currency: String = row.get(1)?;
            let amount: i64 = row.get(2)?;
            Ok((
                row.get::<_, String>(0)?,
                (!currency.is_empty()).then_some(currency),
                u64::try_from(amount).unwrap_or(0),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (usage_kind, currency, amount) in rows {
        match (usage_kind.as_str(), currency) {
            (MODEL_CALLS, None) => usage.model.counts.calls = amount,
            (MODEL_TOKENS, None) => usage.model.counts.tokens = amount,
            (BROWSER_TIME, None) => usage.browser_time = Duration::from_millis(amount),
            (PROXY_BYTES, None) => usage.proxy_bytes = amount,
            (PROXY_BYTES, Some(currency)) => usage.proxy_price.push(UsageAmount {
                currency: Some(currency),
                amount,
            }),
            (REQUESTS, None) => usage.requests = amount,
            (CACHE_HITS, None) => usage.cache_hits = amount,
            (PAID_SOLVES, currency) => usage.paid_solves.push(UsageAmount { currency, amount }),
            (PAID_FETCH, currency) => usage.paid_fetches.push(UsageAmount { currency, amount }),
            (PLUGIN_CALLS | PLUGIN_TIME | PLUGIN_STREAM_BYTES | PLUGIN_STREAM_TIME, None)
            | (PLUGIN_UNITS, _) => {}
            (_, currency) => usage.other.push(KindUsage {
                usage_kind,
                currency,
                amount,
            }),
        }
    }
    Ok(usage)
}

fn populate_usage_parts(conn: &Connection, usage: &mut RunUsage) -> rusqlite::Result<()> {
    let rows: Vec<(String, String, u64)> = conn
        .prepare_cached("SELECT usage_kind, part, amount FROM usage_parts ORDER BY part")?
        .query_map([], |row| {
            let amount: i64 = row.get(2)?;
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                u64::try_from(amount).unwrap_or(0),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut proxy_by_kind: Vec<ProxyKindBytes> = Vec::new();
    let mut plugin_totals: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut stream_totals: BTreeMap<String, (u64, u64)> = BTreeMap::new();
    let mut unit_totals: BTreeMap<(String, String), PluginUnitUsage> = BTreeMap::new();

    for (kind, part, amount) in rows {
        match kind.as_str() {
            PROXY_BYTES => proxy_by_kind.push(ProxyKindBytes {
                kind: part,
                bytes: amount,
            }),
            PLUGIN_CALLS => plugin_totals.entry(part).or_default().0 = amount,
            PLUGIN_TIME => plugin_totals.entry(part).or_default().1 = amount,
            PLUGIN_STREAM_BYTES => stream_totals.entry(part).or_default().0 = amount,
            PLUGIN_STREAM_TIME => stream_totals.entry(part).or_default().1 = amount,
            PLUGIN_UNITS => record_plugin_unit_part(&mut unit_totals, &part, amount),
            _ => {}
        }
    }
    proxy_by_kind.sort_by_key(|entry| {
        let rank = PROXY_KINDS.iter().position(|known| *known == entry.kind);
        (rank.is_none(), rank, entry.kind.clone())
    });
    usage.proxy_bytes_by_kind = proxy_by_kind;
    usage.plugins = plugin_totals
        .into_iter()
        .map(|(plugin, (calls, time))| PluginUsage {
            plugin,
            calls,
            time,
        })
        .collect();
    usage.plugin_streams = stream_totals
        .into_iter()
        .map(|(destination, (bytes, time))| PluginStreamUsage {
            destination,
            bytes,
            time,
        })
        .collect();
    usage.plugin_units = unit_totals
        .into_values()
        .filter(|entry| entry.quantity > 0 || entry.price.as_ref().is_some_and(|p| p.amount > 0))
        .collect();
    Ok(())
}

fn record_plugin_unit_part(
    units: &mut BTreeMap<(String, String), PluginUnitUsage>,
    part: &str,
    amount: u64,
) {
    let parsed = if let Some((plugin, unit)) =
        part.strip_prefix("qty:").and_then(|s| s.split_once(':'))
    {
        Some((plugin, unit, None))
    } else if let Some((plugin, tail)) = part.strip_prefix("price:").and_then(|s| s.split_once(':'))
        && let Some((currency, unit)) = tail.split_once(':')
    {
        Some((plugin, unit, Some(currency)))
    } else {
        None
    };
    let Some((plugin, unit, currency)) = parsed else {
        return;
    };
    let entry = units
        .entry((plugin.to_owned(), unit.to_owned()))
        .or_insert_with(|| PluginUnitUsage {
            plugin: plugin.to_owned(),
            unit: unit.to_owned(),
            quantity: 0,
            price: None,
            from_plugin: true,
        });
    match currency {
        None => entry.quantity = entry.quantity.saturating_add(amount),
        Some(currency) => {
            entry.price = Some(UsageAmount {
                currency: Some(currency.to_owned()),
                amount,
            });
        }
    }
}

fn read_dataset_pages_on_conn(
    conn: &Connection,
    dataset: &str,
    after: u64,
    through: Option<u64>,
    wall: Option<bool>,
) -> rusqlite::Result<Vec<DatasetRecord>> {
    const PAGE_SIZE: usize = 512;
    let mut all = Vec::new();
    let mut cursor = after;
    loop {
        let page = goodfetch_dataset::read(
            conn,
            Query {
                dataset,
                after: cursor,
                through,
                wall,
            },
            PAGE_SIZE,
        )?;
        let page_len = page.len();
        if let Some(last) = page.last() {
            cursor = last.number;
        }
        all.extend(page);
        if page_len < PAGE_SIZE {
            break;
        }
    }
    Ok(all)
}

fn read_committed_records_on_conn(
    conn: &Connection,
    dataset_names: &[String],
) -> rusqlite::Result<BTreeMap<String, Vec<DatasetRecord>>> {
    let mut by_name = BTreeMap::new();
    if !has_sqlite_table(conn, "records")? {
        return Ok(by_name);
    }
    let names: Vec<String> = if dataset_names.is_empty() {
        conn.prepare_cached("SELECT DISTINCT dataset FROM records ORDER BY dataset")?
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        dataset_names.to_vec()
    };
    for dataset in names {
        let all = read_dataset_pages_on_conn(conn, &dataset, 0, None, None)?;
        if !all.is_empty() {
            by_name.insert(dataset, all);
        }
    }
    Ok(by_name)
}

/// Reads committed Dataset records offline from `run_file`, recovering
/// WAL-without-`-shm` and supporting `per_install` VFS via [`with_offline_read`].
pub(crate) fn read_partition_records_offline(
    run_file: &Path,
    per_major: Option<&Path>,
    dataset_names: &[String],
) -> BTreeMap<String, Vec<DatasetRecord>> {
    with_offline_read(
        run_file,
        per_major,
        |conn| {
            in_cached_txn(conn, "BEGIN DEFERRED", |conn| {
                read_committed_records_on_conn(conn, dataset_names)
            })
        },
        is_readonly_recovery,
    )
    .unwrap_or_default()
}

/// Reads at most `limit` committed Dataset records (or all when `limit` is
/// `None`) for a single `dataset` query offline from `run_file`, returning
/// `(records, has_more)`.
pub(crate) fn read_partition_dataset_records_page_offline(
    run_file: &Path,
    per_major: Option<&Path>,
    dataset: &str,
    after: u64,
    through: Option<u64>,
    wall: Option<bool>,
    limit: Option<usize>,
) -> rusqlite::Result<(Vec<DatasetRecord>, bool)> {
    with_offline_read(
        run_file,
        per_major,
        |conn| {
            in_cached_txn(conn, "BEGIN DEFERRED", |conn| {
                if !has_sqlite_table(conn, "records")? {
                    return Ok((Vec::new(), false));
                }
                match limit {
                    Some(max) => {
                        let fetch = max.saturating_add(1);
                        let mut page = goodfetch_dataset::read(
                            conn,
                            Query {
                                dataset,
                                after,
                                through,
                                wall,
                            },
                            fetch,
                        )?;
                        let has_more = page.len() > max;
                        page.truncate(max);
                        Ok((page, has_more))
                    }
                    None => Ok((
                        read_dataset_pages_on_conn(conn, dataset, after, through, wall)?,
                        false,
                    )),
                }
            })
        },
        is_readonly_recovery,
    )
}

fn normalize_adopted_report(mut report: RunReport) -> RunReport {
    // Once `runs adopt` has handed off all remaining pending work items to
    // surviving Partitions, a departed Partition's pre-adoption `Stopped`
    // status (`DaemonStop` / `Pause`) and stale `pending` count no longer mean
    // the Partitioned crawl itself stopped early or left work unfinished.
    // Preserve `Lifecycle::Failed`, `verdict`, `usage`, settled request counts,
    // and any non-`"stopped"` completeness reasons intact.
    if let Some(requests) = report
        .kind_parts
        .get_mut("requests")
        .and_then(Value::as_object_mut)
    {
        requests.remove("pending");
    }
    if report.lifecycle == Lifecycle::Stopped {
        report.lifecycle = Lifecycle::Finished;
        report.stop_reason = None;
        report
            .completeness_reasons
            .retain(|reason| reason.code != "stopped");
        if report.completeness == Completeness::Incomplete && report.completeness_reasons.is_empty()
        {
            report.completeness = Completeness::Complete;
        }
    }
    report
}

/// Reads a kept Partition's committed report, usage, Dataset summaries, and
/// Dataset records offline from `folder/run.sqlite` so `runs adopt` can
/// archive them on the Lead Daemon via `partition.archive_partition` (#4501).
pub(super) fn read_kept_partition_archive(
    folder: &Path,
    partition: u32,
    member: &str,
    run_id: &RunId,
) -> rusqlite::Result<ArchivedPartition> {
    let run_file = folder.join(RUN_FILE);
    with_offline_read(
        &run_file,
        None,
        |conn| {
            in_cached_txn(conn, "BEGIN DEFERRED", |conn| {
                let report = read_offline_report(conn)?.map(normalize_adopted_report);
                let usage = match report.as_ref() {
                    Some(parsed) => parsed.usage.clone(),
                    None => read_offline_usage(conn)?,
                };
                let datasets = if has_sqlite_table(conn, "datasets")?
                    && has_sqlite_table(conn, "request_counts")?
                    && has_sqlite_table(conn, "record_counts")?
                    && has_sqlite_table(conn, "record_drop_counts")?
                {
                    goodfetch_crawl::read_dataset_summaries(conn)?
                } else {
                    Vec::new()
                };
                let dataset_names: Vec<String> = datasets.iter().map(|d| d.name.clone()).collect();
                let records = read_committed_records_on_conn(conn, &dataset_names)?;
                Ok(ArchivedPartition {
                    partition,
                    member: member.to_owned(),
                    run_id: run_id.clone(),
                    report,
                    usage,
                    datasets,
                    records,
                })
            })
        },
        is_readonly_recovery,
    )
}

/// Installs an adopted domain's seen fingerprints (`visited` tagged with
/// `handoff:<domain_key>`) and attached `partition_domain_state` directly into
/// an ended Partition's `run.sqlite` inside a single `BEGIN IMMEDIATE`
/// transaction when `snapshot.pending` is empty (#4501).
///
/// Purges any pre-existing `pending` rows in `work_items` (along with their
/// `visited` and `payloads` rows) for `snapshot.domain_key` whose Frontier
/// identity appears in `snapshot.seen_fingerprints` before inserting
/// `handoff:<domain_key>` visits (#4512).
///
/// Does not write `__goodfetch_held_incoming` because the target Partition is
/// ended and carries no pending work items to fence.
///
/// # Errors
///
/// Returns [`EndedSourceError::NotEnded`] if the target Partition still reports
/// `Lifecycle::Running`, [`EndedSourceError::UnfinishedWorkItems`] if
/// `snapshot.pending` is non-empty, [`EndedSourceError::FencedDomain`] for a
/// paused transfer, or [`EndedSourceError::Sqlite`] on any
/// SQLite open or write error.
pub(crate) fn install_ended_domain_snapshot(
    run_file: &Path,
    per_major: Option<&Path>,
    snapshot: &DomainHandoffSnapshot,
) -> Result<(), EndedSourceError> {
    if !snapshot.pending.is_empty() {
        return Err(EndedSourceError::UnfinishedWorkItems {
            domain_key: snapshot.domain_key.clone(),
            count: u64::try_from(snapshot.pending.len()).unwrap_or(u64::MAX),
        });
    }
    with_ended_run_write_txn(run_file, per_major, |conn| {
        if has_sqlite_table(conn, "partition_domain_state")?
            && conn.prepare_cached(
                "SELECT 1 FROM partition_domain_state WHERE domain_key = ?1 AND area IN (?2, ?3)",
            )?.exists((snapshot.domain_key.as_str(), HELD_INCOMING_DOMAIN_STATE_AREA, DRAINING_OUT_DOMAIN_STATE_AREA))?
        {
            return Err(EndedSourceError::FencedDomain(snapshot.domain_key.clone()));
        }
        if !snapshot.seen_fingerprints.is_empty() {
            purge_seen_pending_work_items(
                conn,
                &snapshot.domain_key,
                &snapshot.seen_fingerprints,
                None,
            )?;
            ensure_handoff_visit_index(conn)?;
            let tag = handoff_visit_tag(&snapshot.domain_key);
            let mut stmt = conn.prepare_cached(
                "INSERT OR IGNORE INTO visited (identity, crawl_request) VALUES (?1, ?2)",
            )?;
            for identity in &snapshot.seen_fingerprints {
                stmt.execute((identity.as_str(), tag.as_str()))?;
            }
        }
        if !snapshot.domain_state.is_empty() && has_sqlite_table(conn, "partition_domain_state")? {
            let mut stmt = conn.prepare_cached(
                "INSERT INTO partition_domain_state (domain_key, area, state_json)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT (domain_key, area) DO UPDATE SET state_json = excluded.state_json",
            )?;
            for (area, val) in &snapshot.domain_state {
                let encoded = serde_json::to_string(val)
                    .expect("invariant: domain state value encodes as JSON");
                stmt.execute((snapshot.domain_key.as_str(), area.as_str(), encoded))?;
            }
        }
        if !snapshot.useful_identities.is_empty() && has_sqlite_table(conn, "useful_documents")? {
            let mut stmt = conn.prepare_cached(
                "INSERT OR IGNORE INTO useful_documents (identity, recorded_at, domain_key)
                 VALUES (?1, 0, ?2)",
            )?;
            for identity in &snapshot.useful_identities {
                stmt.execute((identity.as_str(), snapshot.domain_key.as_str()))?;
            }
        }
        Ok(())
    })
}

/// Clears handed-off pending work items & per-domain state for `acked_domains`
/// from the kept Partition `run.sqlite` and removes their `refetch_stops` rows
/// from the kept volume's sibling `run-index.sqlite` in `BEGIN IMMEDIATE`
/// transactions after `runs adopt` succeeds so repeating `runs adopt` is
/// idempotent while un-acked domains remain intact (#4500, #4501).
pub(super) fn mark_kept_partition_adopted(folder: &Path, run_id: &RunId, acked_domains: &[String]) {
    if acked_domains.is_empty() {
        return;
    }
    let run_file = folder.join(RUN_FILE);
    let outcome = with_offline_write(&run_file, None, |conn| {
        in_cached_txn(conn, "BEGIN IMMEDIATE", |conn| -> rusqlite::Result<()> {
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

    if let Some(index_path) = sibling_run_index_path(folder)
        && index_path.is_file()
    {
        let idx_outcome = open_read_write_no_create(&index_path, None).and_then(|conn| {
            in_cached_txn(&conn, "BEGIN IMMEDIATE", |conn| -> rusqlite::Result<()> {
                if !has_sqlite_table(conn, "refetch_stops")? {
                    return Ok(());
                }
                let mut stmt = conn.prepare_cached(
                    "DELETE FROM refetch_stops WHERE run_id = ?1 AND domain = ?2",
                )?;
                for domain_key in acked_domains {
                    stmt.execute((run_id.as_str(), domain_key.as_str()))?;
                }
                Ok(())
            })
        });
        if let Err(error) = idx_outcome {
            tracing::warn!(
                path = %index_path.display(),
                run_id = %run_id,
                acked_count = acked_domains.len(),
                %error,
                "failed deleting adopted refetch_stops from kept volume run-index.sqlite"
            );
        }
    }
}

/// Records the `__goodfetch_archived` sentinel in `partition_domain_state` on
/// the kept Partition `run.sqlite` once `partition.archive_partition` succeeds
/// on Lead so repeat `runs adopt` does not re-archive (#4501).
pub(super) fn mark_kept_partition_archived(folder: &Path) {
    let run_file = folder.join(RUN_FILE);
    let outcome = with_offline_write(&run_file, None, |conn| {
        in_cached_txn(conn, "BEGIN IMMEDIATE", |conn| -> rusqlite::Result<()> {
            if !has_sqlite_table(conn, "partition_domain_state")? {
                return Ok(());
            }
            conn.prepare_cached(
                "INSERT OR REPLACE INTO partition_domain_state (domain_key, area, state_json)
                 VALUES (?1, ?2, 'true')",
            )?
            .execute((PARTITION_SENTINEL_DOMAIN_KEY, ARCHIVED_DOMAIN_STATE_AREA))?;
            Ok(())
        })
    });
    if let Err(error) = outcome {
        tracing::warn!(
            path = %run_file.display(),
            %error,
            "failed marking kept Partition as archived on run file"
        );
    }
}

#[cfg(test)]
mod tests;
