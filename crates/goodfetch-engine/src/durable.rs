//! Folder syncs that keep a name through a power cut (ADR 0002): a file's
//! own sync keeps its bytes, and only its folder's sync keeps the entry
//! that names them, as a file created or renamed into it, or a folder made
//! in it. Each call blocks: run it under its owner's blocking policy.

use std::fs::DirBuilder;
use std::io::{self, Write as _};
use std::path::Path;

pub use goodfetch_saved_file::persist;
pub(crate) use goodfetch_saved_file::sync_folder;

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

/// Replaces the file at `path` with `bytes`, creating any missing parent
/// folders first, through a synced temporary file renamed over it, and syncs
/// its folder. The file is its owner's alone (`0600`) on Unix.
///
/// # Errors
///
/// When a parent folder cannot be created or synchronized, or the file cannot
/// be written or renamed into place.
pub fn create_and_replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    create_folder(parent_folder(path))?;
    replace(path, bytes)
}

/// Replaces the file at `path` with `bytes`, creating any missing parent
/// folders first, and sets its Unix permission bits to `mode & 0o0777`
/// (stripping setuid/setgid/sticky bits defensively, ADR 0033) before syncing
/// and renaming it into place.
///
/// # Errors
///
/// When a parent folder cannot be created or synchronized, or the file cannot
/// be written, chmodded, synced, or renamed into place.
pub fn replace_with_mode(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let folder = parent_folder(path);
    create_folder(folder)?;
    let safe_mode = mode & 0o0777;
    let mut file = tempfile::NamedTempFile::new_in(folder)?;
    file.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(safe_mode))?;
    }
    #[cfg(not(unix))]
    let _ = safe_mode;
    file.as_file().sync_all()?;
    persist(file, path)?;
    sync_folder(folder)?;
    Ok(())
}

/// Copies `source` to `target` atomically through a synced temporary file
/// beside `target`, creating any missing parent folders first, without
/// modifying `source`.
///
/// # Errors
///
/// When `source` cannot be read, a parent folder cannot be created or
/// synchronized, or the temporary file cannot be written, synced, or renamed
/// into place.
pub fn copy_atomic(source: &Path, target: &Path) -> io::Result<()> {
    let folder = parent_folder(target);
    create_folder(folder)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "durable::copy_atomic blocks by contract; callers run it under their blocking policy"
    )]
    let mut input = std::fs::File::open(source)?;
    let mut temp = tempfile::NamedTempFile::new_in(folder)?;
    io::copy(&mut input, temp.as_file_mut())?;
    temp.as_file().sync_all()?;
    persist(temp, target)?;
    sync_folder(folder)?;
    Ok(())
}

/// Creates `folder` and each missing folder above it, then syncs the folder
/// above each one it made, so the new folders survive a power cut as the
/// files written in them do.
///
/// # Errors
///
/// When a folder cannot be created or a parent folder cannot be synchronized.
pub fn create_folder(folder: &Path) -> io::Result<()> {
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
