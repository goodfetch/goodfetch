//! Filesystem staging, storage-pressure checks, atomic partial-file finalization,
//! and directory cleanup for Run uploads (ADRs 0001, 0067, and 0116).

use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};

use goodfetch_engine::CallError;
use goodfetch_engine::run_files::{KeepError, RunFiles};
use goodfetch_engine::run_files_operations::keep_error;
use goodfetch_engine::run_identity::RunIdentity;
use goodfetch_protocol::storage::StorageLevel;
use tokio_util::sync::CancellationToken;

use super::UploadLimits;

/// Target paths and cancellation signal for a blocking batch staging write or
/// local-file copy.
pub(super) struct StagedTarget<'a> {
    pub(super) batch_root: &'a Path,
    pub(super) dir: &'a Path,
    pub(super) path: &'a Path,
    pub(super) final_name: &'a str,
    pub(super) cancelled: &'a CancellationToken,
}

/// Error kind returned while copying an engine-local upload file into the Run's
/// staging directory.
pub(super) enum LocalCopyError {
    Source(io::Error),
    ExceedsFileLimit(u64),
    ExceedsRunLimit(u64),
    Staging(io::Error),
}

/// Picks a fixed partial filename inside a unique staging directory so valid
/// filenames up to `NAME_MAX` (255 bytes) never overflow on `.partial`
/// suffixes, avoiding collision even when the target filename itself is
/// `.staging.partial`.
pub(super) fn staging_partial_path(dir: &Path, final_name: &str) -> PathBuf {
    const PRIMARY: &str = ".staging.partial";
    const FALLBACK: &str = ".staging.partial.tmp";
    dir.join(if final_name == PRIMARY {
        FALLBACK
    } else {
        PRIMARY
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
pub(super) fn max_existing_seq(uploads_dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(uploads_dir) else {
        return 0;
    };
    let mut max_seq = 0_u64;
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        let suffix = name
            .strip_prefix("stream-")
            .or_else(|| name.strip_prefix("batch-"));
        if let Some(seq) = suffix.and_then(|digits| digits.parse::<u64>().ok()) {
            max_seq = max_seq.max(seq);
        }
    }
    max_seq
}

pub(super) fn check_storage_not_critical(
    identity: &RunIdentity,
    files: &RunFiles,
) -> Result<(), CallError> {
    if files.storage_level() == Some(StorageLevel::Critical) {
        return Err(keep_error(
            identity.id(),
            identity.folder(),
            KeepError::Storage {
                reason: "storage_full",
                os_code: None,
                message: format!(
                    "the filesystem of `{}` is at the critical storage level",
                    identity.folder().display()
                ),
            },
        ));
    }
    Ok(())
}

fn io_reason(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::StorageFull => "storage_full",
        io::ErrorKind::PermissionDenied => "permission_denied",
        io::ErrorKind::ReadOnlyFilesystem => "read_only_filesystem",
        io::ErrorKind::NotFound => "not_found",
        io::ErrorKind::IsADirectory => "is_a_directory",
        io::ErrorKind::InvalidInput => "invalid_input",
        _ => "io_error",
    }
}

pub(super) fn storage_io_error(
    identity: &RunIdentity,
    error: &io::Error,
    doing: &str,
) -> CallError {
    keep_error(
        identity.id(),
        identity.folder(),
        KeepError::Storage {
            reason: io_reason(error.kind()),
            os_code: None,
            message: format!("could not {doing}: {error}"),
        },
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
pub(super) fn create_partial_file(dir: &Path, partial: &Path) -> io::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(partial)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
pub(super) fn finalize_partial_file(
    mut file: std::fs::File,
    partial: &Path,
    final_path: &Path,
) -> io::Result<()> {
    let flush_result = file.flush().and_then(|()| file.sync_all());
    drop(file);
    if let Err(error) = flush_result {
        let _ = std::fs::remove_file(partial);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(partial, final_path) {
        let _ = std::fs::remove_file(partial);
        return Err(error);
    }
    Ok(())
}

impl StagedTarget<'_> {
    fn cancelled_io(&self) -> io::Error {
        remove_dir_best_effort(self.batch_root);
        io::Error::new(io::ErrorKind::Interrupted, "upload cancelled")
    }

    fn check_cancelled(&self) -> io::Result<()> {
        if self.cancelled.is_cancelled() {
            return Err(self.cancelled_io());
        }
        Ok(())
    }

    fn io_or_cancelled(&self, error: io::Error) -> io::Error {
        if self.cancelled.is_cancelled() {
            self.cancelled_io()
        } else {
            error
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
pub(super) fn write_staged_bytes(target: &StagedTarget<'_>, bytes: &[u8]) -> io::Result<()> {
    target.check_cancelled()?;
    std::fs::create_dir_all(target.dir).map_err(|error| target.io_or_cancelled(error))?;
    let partial = staging_partial_path(target.dir, target.final_name);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|error| target.io_or_cancelled(error))?;
    let write_result = file.write_all(bytes).and_then(|()| file.flush());
    drop(file);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&partial);
        return Err(target.io_or_cancelled(error));
    }
    target.check_cancelled()?;
    if let Err(error) = std::fs::rename(&partial, target.path) {
        let _ = std::fs::remove_file(&partial);
        return Err(target.io_or_cancelled(error));
    }
    target.check_cancelled()?;
    Ok(())
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
fn open_verified_local_source(
    source: &Path,
    limits: UploadLimits,
    remaining_run_bytes: u64,
) -> Result<std::fs::File, LocalCopyError> {
    // Check metadata before `File::open` so FIFOs/sockets/directories fail at
    // once without blocking in `open`, then re-verify on the opened handle.
    let pre_meta = std::fs::metadata(source).map_err(LocalCopyError::Source)?;
    if !pre_meta.is_file() {
        return Err(LocalCopyError::Source(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        )));
    }
    let reader = std::fs::File::open(source).map_err(LocalCopyError::Source)?;
    let metadata = reader.metadata().map_err(LocalCopyError::Source)?;
    if !metadata.is_file() {
        return Err(LocalCopyError::Source(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        )));
    }
    let declared_len = metadata.len();
    if declared_len > limits.file_bytes {
        return Err(LocalCopyError::ExceedsFileLimit(limits.file_bytes));
    }
    if declared_len > remaining_run_bytes {
        return Err(LocalCopyError::ExceedsRunLimit(limits.run_bytes));
    }
    Ok(reader)
}

fn copy_chunks_into_partial(
    reader: &mut std::fs::File,
    writer: &mut std::fs::File,
    target: &StagedTarget<'_>,
    limits: UploadLimits,
    remaining_run_bytes: u64,
) -> Result<u64, LocalCopyError> {
    const COPY_BUF_BYTES: usize = 64 * 1024;
    let mut buf = vec![0_u8; COPY_BUF_BYTES];
    let mut copied: u64 = 0;
    loop {
        target.check_cancelled().map_err(LocalCopyError::Staging)?;
        let read = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(LocalCopyError::Source(error)),
        };
        let next_copied = copied.saturating_add(u64::try_from(read).unwrap_or(u64::MAX));
        if next_copied > limits.file_bytes {
            return Err(LocalCopyError::ExceedsFileLimit(limits.file_bytes));
        }
        if next_copied > remaining_run_bytes {
            return Err(LocalCopyError::ExceedsRunLimit(limits.run_bytes));
        }
        writer
            .write_all(&buf[..read])
            .map_err(|error| LocalCopyError::Staging(target.io_or_cancelled(error)))?;
        copied = next_copied;
    }
    writer
        .flush()
        .map_err(|error| LocalCopyError::Staging(target.io_or_cancelled(error)))?;
    Ok(copied)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
pub(super) fn copy_local_upload(
    source: &Path,
    target: &StagedTarget<'_>,
    limits: UploadLimits,
    remaining_run_bytes: u64,
) -> Result<u64, LocalCopyError> {
    target.check_cancelled().map_err(LocalCopyError::Staging)?;
    let mut reader = open_verified_local_source(source, limits, remaining_run_bytes)?;
    target.check_cancelled().map_err(LocalCopyError::Staging)?;

    std::fs::create_dir_all(target.dir)
        .map_err(|error| LocalCopyError::Staging(target.io_or_cancelled(error)))?;
    let partial = staging_partial_path(target.dir, target.final_name);
    let mut writer = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
        .map_err(|error| LocalCopyError::Staging(target.io_or_cancelled(error)))?;

    let copy_result = copy_chunks_into_partial(
        &mut reader,
        &mut writer,
        target,
        limits,
        remaining_run_bytes,
    );
    drop(writer);
    let copied = match copy_result {
        Ok(copied) => copied,
        Err(error) => {
            let _ = std::fs::remove_file(&partial);
            if target.cancelled.is_cancelled() {
                remove_dir_best_effort(target.batch_root);
            }
            return Err(error);
        }
    };
    target.check_cancelled().map_err(LocalCopyError::Staging)?;
    if let Err(error) = std::fs::rename(&partial, target.path) {
        let _ = std::fs::remove_file(&partial);
        return Err(LocalCopyError::Staging(target.io_or_cancelled(error)));
    }
    target.check_cancelled().map_err(LocalCopyError::Staging)?;
    Ok(copied)
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs under the Run owner's blocking policy"
)]
pub(super) fn remove_dir_best_effort(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

pub(super) async fn cleanup_dir(identity: &RunIdentity, dir: PathBuf) {
    identity
        .owner()
        .blocking(move || remove_dir_best_effort(&dir))
        .await;
}
