//! Folder syncs that keep a name through a power cut (ADR 0002): a file's
//! own sync keeps its bytes, and only its folder's sync keeps the entry
//! that names them, as a file created or renamed into it, or a folder made
//! in it. Each call blocks: run it under its owner's blocking policy.

use std::fs::DirBuilder;
use std::io::{self, Write as _};
use std::path::Path;

/// Replaces the file at `path` with `bytes`, through a synced temporary
/// file renamed over it, so a reader never sees half of one, then syncs its
/// folder, so the file survives a power cut once this answers. The file is
/// its owner's alone (`0600`) on Unix, from its creation on. Its folder
/// must exist ([`create_folder`] makes one).
///
/// # Errors
///
/// When the file cannot be written, renamed into place, or its parent folder
/// cannot be synchronized.
pub fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let folder = parent_folder(path);
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    persist(file, path)?;
    sync_folder(folder)?;
    Ok(())
}

/// Replaces `target` with `file` by keeping the temporary path and renaming it
/// with [`std::fs::rename`], removing the temporary file if the rename fails.
///
/// Keeping the temporary path clears its Windows temporary attribute at its
/// own path, and [`std::fs::rename`] replaces with POSIX semantics on Windows
/// (`FILE_RENAME_FLAG_POSIX_SEMANTICS`), so another process holding `target`
/// open does not block the rename where `NamedTempFile::persist`'s plain
/// `MoveFileExW` is refused with `Access is denied` (#3515).
///
/// Callers sync `file` before calling this and sync `target`'s parent folder
/// afterwards where durability requires it.
///
/// # Errors
///
/// When the temporary path cannot be kept or renamed over `target`.
pub fn persist(file: tempfile::NamedTempFile, target: &Path) -> io::Result<()> {
    let kept = file.into_temp_path().keep().map_err(|error| error.error)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "it blocks: its callers run it under their owner's blocking policy"
    )]
    let renamed = std::fs::rename(&kept, target);
    if let Err(error) = renamed {
        // The rename's error is the one to report; remove the kept temporary
        // file so a failed replace never leaves an orphan beside `target`.
        #[expect(
            clippy::disallowed_methods,
            reason = "cleanup of the kept temporary file after a failed rename, under the caller's blocking policy"
        )]
        let _ = std::fs::remove_file(&kept);
        return Err(error);
    }
    Ok(())
}

/// Syncs the folder `folder`, where the OS allows it, so a file created or
/// renamed into it survives a power cut.
///
/// # Errors
///
/// When `folder` cannot be opened or its synchronization fails with a real I/O
/// or durability error. On Unix, filesystems or special files that report
/// `EINVAL` (`ErrorKind::InvalidInput`) or `ENOTSUP`/`EOPNOTSUPP`/`ENOSYS`
/// (`ErrorKind::Unsupported`) on directory `fsync(2)` are treated as
/// unsupported no-ops; `File::open` failures and real durability failures
/// (`EIO`, `ENOSPC`, `EDQUOT`, `EROFS`, `EACCES`, `EBADF`, …) always
/// propagate.
pub(crate) fn sync_folder(folder: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        #[expect(
            clippy::disallowed_methods,
            reason = "it blocks: its callers run it under their owner's blocking policy"
        )]
        let file = std::fs::File::open(folder)?;
        ignore_unsupported_dir_sync(file.sync_all())
    }
    #[cfg(not(unix))]
    {
        let _ = folder;
        Ok(())
    }
}

/// Filters `fsync(2)` results on a directory descriptor, accepting only the
/// documented unsupported-filesystem error kinds (`EINVAL` and
/// `ENOTSUP`/`EOPNOTSUPP`/`ENOSYS`) and propagating every real durability
/// error.
#[cfg(any(unix, test))]
fn ignore_unsupported_dir_sync(result: io::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
            ) =>
        {
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// Creates `folder` and each missing folder above it, then syncs the folder
/// above each one it made, so the new folders survive a power cut as the
/// files written in them do.
///
/// # Errors
///
/// When a folder cannot be created or a parent folder cannot be synchronized.
pub(crate) fn create_folder(folder: &Path) -> io::Result<()> {
    let missing: Vec<&Path> = folder
        .ancestors()
        .take_while(|level| !level.as_os_str().is_empty() && !level.is_dir())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    DirBuilder::new().recursive(true).create(folder)?;
    for made in missing.iter().rev() {
        if let Some(above) = made.parent() {
            let above = if above.as_os_str().is_empty() {
                Path::new(".")
            } else {
                above
            };
            sync_folder(above)?;
        }
    }
    Ok(())
}

/// The parent folder of `path`, falling back to `.` for bare file names.
pub(crate) fn parent_folder(path: &Path) -> &Path {
    path.parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

#[cfg(test)]
mod tests;
