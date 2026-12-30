//! The files themselves, in the Run's folder, and their records in its run
//! state. Its calls block: run them under the owner's blocking policy.

use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};

use goodfetch_protocol::download::DownloadState;
use goodfetch_saved_file::{os_code, reason_of};
use rusqlite::{Connection, OptionalExtension as _};
use sha2::{Digest as _, Sha256};

use crate::run_state::RunStateError;
use crate::sqlite_store::has_table;

/// The folder of a Run's kept files, inside its folder.
const FILES: &str = "files";

/// The folder of a Run's Exports, inside its folder: files no record of
/// its run state names, each named by its SHA-256 (ADR 0116).
const EXPORTS: &str = "exports";

/// The folder of a Run's trace copies, inside its folder: complete ZIP
/// snapshots of `trace/`, each named by its SHA-256 (ADRs 0102 and 0116).
const TRACE_COPIES: &str = "trace-copies";

/// What a kept file is to the program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileKind {
    /// A Download's file (ADR 0085).
    Download,
    /// Bytes over 1 MiB a Key-value store keeps (ADR 0103), named by their
    /// key.
    KeyValue,
}

impl FileKind {
    /// Its name in run state.
    fn as_str(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::KeyValue => "key_value",
        }
    }
}

/// A file the Run keeps, as `Run::keep_file` answers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Kept {
    /// Its position in the Run, from 1.
    pub position: u64,
    /// The SHA-256 of its bytes, in lowercase hexadecimal.
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
}

/// An Export a Run keeps, as `Runs::keep_export` answers it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeptExport {
    /// The SHA-256 of its bytes, in lowercase hexadecimal, which names it.
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
}

/// What a Run's run state records of a file it keeps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    /// Whether it is a Download's file.
    pub kind: String,
    /// The name it was kept under, such as a Download's suggested file
    /// name.
    pub name: String,
    /// The SHA-256 of its bytes, in lowercase hexadecimal.
    pub sha256: String,
    /// Its size in bytes.
    pub size: u64,
}

/// Why a file was not kept.
#[derive(Debug, thiserror::Error)]
pub enum KeepError {
    /// The Run's folder could not take it: nothing of it is left there.
    #[error("{message}")]
    Storage {
        /// Why, as `io::ErrorKind`'s name in `snake_case`.
        reason: &'static str,
        /// The OS's own name for it, when known.
        os_code: Option<&'static str>,
        /// What failed.
        message: String,
    },
    /// Its record could not be committed to the Run's state.
    #[error(transparent)]
    State(#[from] RunStateError),
}

impl KeepError {
    /// The failure of `doing` with `error`.
    pub(crate) fn io(error: &io::Error, doing: &str) -> Self {
        let (reason, os_code) = io_error_fields(error);
        Self::Storage {
            reason,
            os_code,
            message: format!("could not {doing}: {error}"),
        }
    }
}

/// Maps an [`io::Error`] to its ADR 0116 `(reason, os_code)` pair through
/// `goodfetch-saved-file`'s canonical tables.
#[must_use]
pub fn io_error_fields(error: &io::Error) -> (&'static str, Option<&'static str>) {
    (
        reason_of(error.kind()),
        error.raw_os_error().and_then(os_code),
    )
}

/// The file of the bytes whose SHA-256 is `sha256` in the Run folder
/// `folder`, or `None` when `sha256` is no SHA-256 in lowercase hex.
pub(crate) fn file(folder: &Path, sha256: &str) -> Option<PathBuf> {
    is_digest(sha256).then(|| folder.join(FILES).join(sha256))
}

/// The Export written under the run epoch `run_epoch` whose bytes' SHA-256
/// is `sha256` in the Run folder `folder`, or `None` when `sha256` is no
/// SHA-256 in lowercase hex.
pub fn export_file(folder: &Path, run_epoch: u64, sha256: &str) -> Option<PathBuf> {
    is_digest(sha256).then(|| exports_of(folder, run_epoch).join(sha256))
}

/// The trace copy whose bytes' SHA-256 is `sha256` in the Run folder
/// `folder`, or `None` when `sha256` is no SHA-256 in lowercase hex.
pub(crate) fn trace_copy_file(folder: &Path, sha256: &str) -> Option<PathBuf> {
    is_digest(sha256).then(|| folder.join(TRACE_COPIES).join(sha256))
}

/// The folder of the Exports written under the run epoch `run_epoch` in
/// the Run folder `folder`, which its name carries (ADR 0003).
fn exports_of(folder: &Path, run_epoch: u64) -> PathBuf {
    folder.join(EXPORTS).join(run_epoch.to_string())
}

/// Deletes every Export of the Run folder `folder`, of every run epoch,
/// as when one of the Run's Datasets is erased (ADR 0031): no record says
/// which Dataset an Export holds.
///
/// # Errors
///
/// When the OS refuses a file or folder; none there is no error.
#[expect(
    clippy::disallowed_methods,
    reason = "its caller runs it under its owner's blocking policy"
)]
pub(crate) fn forget_exports(folder: &Path) -> io::Result<()> {
    match std::fs::remove_dir_all(folder.join(EXPORTS)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

/// Whether `sha256` is a SHA-256 in lowercase hexadecimal.
fn is_digest(sha256: &str) -> bool {
    sha256.len() == 64
        && sha256
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// A file's bytes written whole and synced under a hidden name in a Run
/// folder's kept files, not yet under the SHA-256 that names them: its
/// record's write places it, so that a [`forget`] of the same bytes
/// ordered before the record can never delete the file the record names.
/// Dropped unplaced, it leaves nothing.
#[derive(Debug)]
pub(crate) struct Staged {
    partial: tempfile::NamedTempFile,
    files: PathBuf,
    /// The SHA-256 of its bytes, in lowercase hex.
    pub(crate) sha256: String,
    /// Its size, in bytes.
    pub(crate) size: u64,
}

impl Staged {
    /// Renames it to the SHA-256 of its bytes, over a file of the same
    /// bytes when one is there. Run it in the writer's order, in the write
    /// that records it: a [`forget`] ordered before has then deleted only
    /// the file it replaces.
    ///
    /// # Errors
    ///
    /// When the rename fails; the hidden file then goes.
    pub(crate) fn place(self) -> io::Result<()> {
        let kept = self.files.join(&self.sha256);
        crate::durable::persist(self.partial, &kept)?;
        crate::durable::sync_folder(&self.files)?;
        Ok(())
    }

    /// [`Staged::place`], answering its SHA-256 and size.
    fn placed(self) -> io::Result<(String, u64)> {
        let (sha256, size) = (self.sha256.clone(), self.size);
        self.place()?;
        Ok((sha256, size))
    }
}

/// Writes what `source` reads as a kept file of the Run folder `folder`,
/// whole and synced, for its record's write to place.
///
/// # Errors
///
/// When `source` cannot be read or the file cannot be written; no partial
/// file is left.
pub(crate) fn stage(folder: &Path, source: &mut dyn Read) -> io::Result<Staged> {
    stage_in(&folder.join(FILES), source)
}

/// Writes what `source` reads as a kept file of the Run folder `folder`
/// and places it at once, answering its SHA-256 and size: for a write the
/// writer runs, whose record commits in the same order as any forget.
///
/// # Errors
///
/// As [`stage`]'s and [`Staged::place`]'s.
pub(crate) fn store(folder: &Path, source: &mut dyn Read) -> io::Result<(String, u64)> {
    stage(folder, source)?.placed()
}

/// Writes what `source` reads as an Export of the Run folder `folder`
/// written under the run epoch `run_epoch`, whole before its name appears,
/// under `exports/<run_epoch>/`, and answers its SHA-256 and size. No
/// record names an Export, so nothing forgets it.
///
/// # Errors
///
/// When `source` cannot be read or the file cannot be written; no partial
/// file is left under its name.
pub(crate) fn store_export(
    folder: &Path,
    run_epoch: u64,
    source: &mut dyn Read,
) -> io::Result<(String, u64)> {
    stage_in(&exports_of(folder, run_epoch), source)?.placed()
}

/// Writes what `source` reads as a Run trace copy in `folder`, whole before
/// its name appears, under `trace-copies/`, and answers its SHA-256 and size.
///
/// # Errors
///
/// When `source` cannot be read or the file cannot be written; no partial
/// file is left under its name.
pub(crate) fn store_trace(folder: &Path, source: &mut dyn Read) -> io::Result<(String, u64)> {
    stage_in(&folder.join(TRACE_COPIES), source)?.placed()
}

/// Writes what `source` reads into the folder `files`, through a hidden
/// temporary file, synced, which [`Staged::place`] renames to the SHA-256
/// of its bytes.
fn stage_in(files: &Path, source: &mut dyn Read) -> io::Result<Staged> {
    std::fs::DirBuilder::new().recursive(true).create(files)?;
    let mut partial = tempfile::Builder::new()
        .prefix(".")
        .suffix(".partial")
        .tempfile_in(files)?;
    let mut hasher = Sha256::new();
    let mut size: u64 = 0;
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let read = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        hasher.update(&buffer[..read]);
        // Through the raw file, whose error keeps its OS code; the
        // temporary file's own writer wraps it with its path.
        partial.as_file_mut().write_all(&buffer[..read])?;
        size += u64::try_from(read).unwrap_or(u64::MAX);
    }
    partial.as_file().sync_all()?;
    Ok(Staged {
        partial,
        files: files.to_owned(),
        sha256: data_encoding::HEXLOWER.encode(&hasher.finalize()),
        size,
    })
}

/// Records the kept file `name`, of `kind`, in the run state `connection`
/// holds, and answers its position.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn record(
    connection: &Connection,
    kind: FileKind,
    name: &str,
    sha256: &str,
    size: u64,
) -> rusqlite::Result<u64> {
    connection
        .prepare_cached("INSERT INTO run_files (kind, name, sha256, size) VALUES (?1, ?2, ?3, ?4)")?
        .execute((
            kind.as_str(),
            name,
            sha256,
            i64::try_from(size).unwrap_or(i64::MAX),
        ))?;
    Ok(u64::try_from(connection.last_insert_rowid()).unwrap_or_default())
}

/// What the run state `connection` holds records of the file at
/// `position`, if any.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn find(connection: &Connection, position: u64) -> rusqlite::Result<Option<Record>> {
    let Ok(position) = i64::try_from(position) else {
        return Ok(None);
    };
    connection
        .prepare_cached("SELECT kind, name, sha256, size FROM run_files WHERE position = ?1")?
        .query_row([position], |row| {
            Ok(Record {
                kind: row.get(0)?,
                name: row.get(1)?,
                sha256: row.get(2)?,
                size: u64::try_from(row.get::<_, i64>(3)?).unwrap_or_default(),
            })
        })
        .optional()
}

/// Removes the record of the kept file at `position` from the run state
/// `connection` holds, and answers the SHA-256 it named, if any. The file
/// stays until [`forget`] finds no record naming it.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn unrecord(connection: &Connection, position: u64) -> rusqlite::Result<Option<String>> {
    let Ok(position) = i64::try_from(position) else {
        return Ok(None);
    };
    connection
        .prepare_cached("DELETE FROM run_files WHERE position = ?1 RETURNING sha256")?
        .query_row([position], |row| row.get(0))
        .optional()
}

/// Deletes the kept file whose SHA-256 is `sha256` from the Run folder
/// `folder` once no record of the run state `connection` holds names it:
/// files are content-addressed, so another record may share it. Run it in
/// the writer's order, after the commit that removed the last record, so
/// that a record of the same bytes written beside it, which places its
/// [`Staged`] file in the same write, keeps the file. A file that cannot be deleted is
/// left in the Run's folder, which a discard removes.
///
/// # Errors
///
/// SQLite's.
#[expect(
    clippy::disallowed_methods,
    reason = "it runs in the run state's writer, a blocking actor of its own"
)]
pub(crate) fn forget(connection: &Connection, folder: &Path, sha256: &str) -> rusqlite::Result<()> {
    let named_in_files: bool = connection
        .prepare_cached("SELECT EXISTS (SELECT 1 FROM run_files WHERE sha256 = ?1)")?
        .query_row([sha256], |row| row.get(0))?;
    let named_in_downloads = if named_in_files || !has_table(connection, "run_downloads")? {
        false
    } else {
        connection
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM run_downloads WHERE state = 'complete' AND sha256 = ?1)",
            )?
            .query_row([sha256], |row| row.get(0))?
    };
    if let (false, Some(kept)) = (named_in_files || named_in_downloads, file(folder, sha256)) {
        match std::fs::remove_file(&kept) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(file = %kept.display(), %error, "a kept file no record names could not be deleted");
            }
        }
    }
    Ok(())
}

/// One row of the `run_downloads` ledger.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DownloadRow {
    pub(crate) position: u64,
    pub(crate) page_id: Option<String>,
    pub(crate) url: String,
    pub(crate) suggested_filename: String,
    pub(crate) state: DownloadState,
    pub(crate) size: Option<u64>,
    pub(crate) sha256: Option<String>,
    pub(crate) failure_code: Option<String>,
    pub(crate) failure_reason: Option<String>,
    pub(crate) failure_io_reason: Option<String>,
    pub(crate) failure_os_code: Option<String>,
}

/// One bounded page read from `run_downloads`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DownloadsPage {
    pub(crate) downloads: Vec<DownloadRow>,
    pub(crate) next: Option<u64>,
    pub(crate) upper_bound: u64,
    pub(crate) has_more: bool,
}

fn read_download_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRow> {
    let position = u64::try_from(row.get::<_, i64>(0)?).unwrap_or_default();
    let state_raw: String = row.get(4)?;
    let state = DownloadState::parse(&state_raw).unwrap_or(DownloadState::Failed);
    let size = row
        .get::<_, Option<i64>>(5)?
        .and_then(|value| u64::try_from(value).ok());
    Ok(DownloadRow {
        position,
        page_id: row.get(1)?,
        url: row.get(2)?,
        suggested_filename: row.get(3)?,
        state,
        size,
        sha256: row.get(6)?,
        failure_code: row.get(7)?,
        failure_reason: row.get(8)?,
        failure_io_reason: row.get(9)?,
        failure_os_code: row.get(10)?,
    })
}

/// Allocates a stable monotonic `position` in `run_downloads` for a newly
/// begun Download, keeping `size` and `sha256` null until completion.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn begin_download(
    connection: &Connection,
    page_id: Option<&str>,
    url: &str,
    suggested_filename: &str,
) -> rusqlite::Result<u64> {
    connection
        .prepare_cached(
            "INSERT INTO run_downloads (page_id, url, suggested_filename, state) VALUES (?1, ?2, ?3, 'active')",
        )?
        .execute((page_id, url, suggested_filename))?;
    Ok(u64::try_from(connection.last_insert_rowid()).unwrap_or_default())
}

/// Marks the active Download at `position` complete with its verified content
/// `sha256` and `size`, returning whether an active row transitioned.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn complete_download(
    connection: &Connection,
    position: u64,
    sha256: &str,
    size: u64,
) -> rusqlite::Result<bool> {
    let Ok(position) = i64::try_from(position) else {
        return Ok(false);
    };
    let updated = connection
        .prepare_cached(
            "UPDATE run_downloads SET state = 'complete', size = ?2, sha256 = ?3, failure_code = NULL, failure_reason = NULL, failure_io_reason = NULL, failure_os_code = NULL WHERE position = ?1 AND state = 'active'",
        )?
        .execute((position, i64::try_from(size).unwrap_or(i64::MAX), sha256))?;
    Ok(updated > 0)
}

/// Marks the active Download at `position` `failed` or `cancelled` with its
/// error code, human-readable reason, and optional ADR 0116 `(io_reason, os_code)`,
/// returning whether an active row transitioned.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn fail_download(
    connection: &Connection,
    position: u64,
    state: DownloadState,
    failure_code: Option<&str>,
    failure_reason: &str,
    failure_io_reason: Option<&str>,
    failure_os_code: Option<&str>,
) -> rusqlite::Result<bool> {
    let Ok(position) = i64::try_from(position) else {
        return Ok(false);
    };
    let updated = connection
        .prepare_cached(
            "UPDATE run_downloads SET state = ?2, failure_code = ?3, failure_reason = ?4, failure_io_reason = ?5, failure_os_code = ?6 WHERE position = ?1 AND state = 'active'",
        )?
        .execute((
            position,
            state.as_str(),
            failure_code,
            failure_reason,
            failure_io_reason,
            failure_os_code,
        ))?;
    Ok(updated > 0)
}

/// Reads the Download row at `position`, if `run_downloads` holds one.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn find_download(
    connection: &Connection,
    position: u64,
) -> rusqlite::Result<Option<DownloadRow>> {
    if !has_table(connection, "run_downloads")? {
        return Ok(None);
    }
    let Ok(position) = i64::try_from(position) else {
        return Ok(None);
    };
    connection
        .prepare_cached(
            "SELECT position, page_id, url, suggested_filename, state, size, sha256, failure_code, failure_reason, failure_io_reason, failure_os_code FROM run_downloads WHERE position = ?1",
        )?
        .query_row([position], read_download_row)
        .optional()
}

/// Lists one bounded page of `run_downloads` in ascending `position` order,
/// snapshotting `upper_bound` when absent.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn list_downloads(
    connection: &Connection,
    after: u64,
    upper_bound: Option<u64>,
    limit: u32,
) -> rusqlite::Result<DownloadsPage> {
    if !has_table(connection, "run_downloads")? {
        return Ok(DownloadsPage {
            downloads: Vec::new(),
            next: None,
            upper_bound: upper_bound.unwrap_or(0),
            has_more: false,
        });
    }
    let resolved_upper = if let Some(bound) = upper_bound {
        bound
    } else {
        let max_pos: i64 = connection
            .prepare_cached("SELECT COALESCE(MAX(position), 0) FROM run_downloads")?
            .query_row([], |row| row.get(0))?;
        u64::try_from(max_pos).unwrap_or_default()
    };
    if after >= resolved_upper || resolved_upper == 0 {
        return Ok(DownloadsPage {
            downloads: Vec::new(),
            next: None,
            upper_bound: resolved_upper,
            has_more: false,
        });
    }
    let after_i64 = i64::try_from(after).unwrap_or(i64::MAX);
    let upper_i64 = i64::try_from(resolved_upper).unwrap_or(i64::MAX);
    let fetch = i64::from(limit).saturating_add(1);
    let mut statement = connection.prepare_cached(
        "SELECT position, page_id, url, suggested_filename, state, size, sha256, failure_code, failure_reason, failure_io_reason, failure_os_code FROM run_downloads WHERE position > ?1 AND position <= ?2 ORDER BY position ASC LIMIT ?3",
    )?;
    let mut downloads: Vec<DownloadRow> = statement
        .query_map((after_i64, upper_i64, fetch), read_download_row)?
        .collect::<rusqlite::Result<_>>()?;
    let limit_usize = usize::try_from(limit).unwrap_or(usize::MAX);
    let has_more = downloads.len() > limit_usize;
    if has_more {
        downloads.truncate(limit_usize);
    }
    let next = if has_more {
        downloads.last().map(|row| row.position)
    } else {
        None
    };
    Ok(DownloadsPage {
        downloads,
        next,
        upper_bound: resolved_upper,
        has_more,
    })
}

/// Marks any `active` rows in `run_downloads` as `failed` after a Checkpoint
/// restore or local resume so a resumed Run never claims a dangling staging
/// transfer is live.
///
/// # Errors
///
/// SQLite's.
pub(crate) fn mark_active_downloads_interrupted(
    connection: &Connection,
    reason: &str,
) -> rusqlite::Result<usize> {
    if !has_table(connection, "run_downloads")? {
        return Ok(0);
    }
    connection
        .prepare_cached(
            "UPDATE run_downloads SET state = 'failed', failure_code = 'download_failed', failure_reason = ?1, failure_io_reason = NULL, failure_os_code = NULL WHERE state = 'active'",
        )?
        .execute([reason])
}

/// Verifies `staged_path` is a regular (non-symlink) file strictly confined
/// inside `staging_dir` before opening or unlinking it.
///
/// # Errors
///
/// `InvalidInput` when `staged_path` escapes `staging_dir` or is a symlink or
/// directory, or the underlying OS error when `staging_dir` / `staged_path`
/// cannot be inspected.
pub(crate) fn validate_staged_download_path(
    staging_dir: &Path,
    staged_path: &Path,
) -> io::Result<PathBuf> {
    let meta = std::fs::symlink_metadata(staged_path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged download path must be a regular file inside the Run's staging folder",
        ));
    }
    let canonical_dir = std::fs::canonicalize(staging_dir)?;
    let canonical_file = std::fs::canonicalize(staged_path)?;
    if !canonical_file.starts_with(&canonical_dir) || canonical_file == canonical_dir {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged download path escapes the Run's downloads staging folder",
        ));
    }
    Ok(canonical_file)
}

/// Removes `staged_path` and any sibling `.crdownload` partial file only if
/// strictly confined inside `staging_dir` and not a symlink.
pub(crate) fn remove_confined_staging_file(staging_dir: &Path, staged_path: &Path) {
    let Ok(canonical_dir) = std::fs::canonicalize(staging_dir) else {
        return;
    };
    let Some(parent) = staged_path.parent() else {
        return;
    };
    let Some(file_name) = staged_path.file_name() else {
        return;
    };
    let Ok(canonical_parent) = std::fs::canonicalize(parent) else {
        return;
    };
    if !canonical_parent.starts_with(&canonical_dir) {
        return;
    }
    let target = canonical_parent.join(file_name);
    remove_regular_if_present(&target);
    let mut crdownload = file_name.to_os_string();
    crdownload.push(".crdownload");
    remove_regular_if_present(&canonical_parent.join(crdownload));
}

#[expect(
    clippy::disallowed_methods,
    reason = "its caller runs it under its owner's blocking policy"
)]
fn remove_regular_if_present(path: &Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_symlink()
        && meta.file_type().is_file()
    {
        let _ = std::fs::remove_file(path);
    }
}

/// Removes any leftover files (including Chromium `.crdownload` partials) in
/// `<folder>/downloads/staging` when a Run ends or resumes.
#[expect(
    clippy::disallowed_methods,
    reason = "its callers run it under their owner's blocking policy"
)]
pub(crate) fn clear_downloads_staging(folder: &Path) {
    let staging = folder.join("downloads").join("staging");
    match std::fs::remove_dir_all(&staging) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                dir = %staging.display(),
                %error,
                "could not clear orphaned downloads staging directory"
            );
        }
    }
}

/// The bytes of the kept file whose SHA-256 is `sha256` in the Run folder
/// `folder`.
///
/// # Errors
///
/// When the file cannot be read: `NotFound` once it was forgotten, and
/// `InvalidInput` when `sha256` is no SHA-256 in lowercase hex.
#[expect(
    clippy::disallowed_methods,
    reason = "its callers run it under their owner's blocking policy"
)]
pub(crate) fn read(folder: &Path, sha256: &str) -> io::Result<Vec<u8>> {
    let kept = file(folder, sha256)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no SHA-256 names the file"))?;
    std::fs::read(kept)
}
