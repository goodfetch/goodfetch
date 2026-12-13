//! The program's side of file saving (ADR 0116): a file written to the
//! program's path whole or not at all. Its bytes go into a hidden temporary
//! file beside the path, `.<name>.<random>.partial`, which is synced, then
//! renamed over the path, missing folders made first and a file there
//! replaced; a failure, and a [`FileSaving`] dropped before it finishes,
//! removes the temporary file, so the path holds the whole file or what it
//! held before. A failure the path causes (`path_not_writable`) is
//! told from one of the storage (`file_write_failed`) by its
//! `io::ErrorKind`, and the OS's error is kept as the source. The engine
//! writes a kept file under the same rule; this one writes the bytes a
//! Daemon streams. Its calls block: [`crate::ClientConnection::save_file`] runs
//! them on the Connection's tracker.
#![expect(
    clippy::disallowed_methods,
    reason = "its calls block: the Connection runs them as blocking tasks on its tracker"
)]

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use goodfetch_protocol::checkpoint::{FileWriteFailedDetails, PathNotWritableDetails, WriteSide};
use goodfetch_saved_file::{
    PathShape, blames_path, check_path, create_hidden, os_code, reason_of, unhide, unix_code,
};

use crate::error::Error;

/// A file on its way to the program's path: its bytes go into the hidden
/// temporary file beside the path, which [`FileSaving::finish`] syncs and
/// renames over it. Dropped before then, it removes the temporary file, so
/// the path holds what it held before.
#[derive(Debug)]
pub struct FileSaving {
    partial: tempfile::NamedTempFile,
    given: PathBuf,
    path: PathBuf,
    folder: PathBuf,
    call: String,
}

impl FileSaving {
    /// Starts the file for `path`, resolved against the working directory
    /// when it is relative: its missing folders made, then its hidden
    /// temporary file created beside it. `call` is the call that writes
    /// it, which a failure's fix names.
    ///
    /// # Errors
    ///
    /// `path_not_writable` when the path cannot hold a file, such
    /// as a folder or a path through a file, and `file_write_failed`
    /// when its storage fails. Either names the path as given.
    pub fn create(path: &Path, call: &str) -> Result<Self, Error> {
        Self::create_at(path, absolute(path, call)?, call)
    }

    /// Starts the file for `given`, which resolves to the absolute `path`,
    /// as [`FileSaving::create`] does.
    pub(crate) fn create_at(given: &Path, path: PathBuf, call: &str) -> Result<Self, Error> {
        if let Err(issue) = check_path(given, PathShape::SavePath) {
            return Err(failure(
                "invalid_filename",
                None,
                given,
                call,
                &issue.to_string(),
                None,
            ));
        }
        let named_folder = given
            .as_os_str()
            .to_string_lossy()
            .ends_with(std::path::is_separator);
        let name = match path.file_name() {
            Some(name) if !named_folder => name.to_owned(),
            _ => {
                return Err(failure(
                    "invalid_filename",
                    None,
                    given,
                    call,
                    "it names no file",
                    None,
                ));
            }
        };
        if std::fs::metadata(&path).is_ok_and(|found| found.is_dir()) {
            return Err(failure(
                "is_a_directory",
                unix_code("EISDIR"),
                given,
                call,
                "it is a folder",
                None,
            ));
        }
        let folder = path.parent().unwrap_or(Path::new("/")).to_owned();
        std::fs::create_dir_all(&folder).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                failure(
                    "not_a_directory",
                    unix_code("ENOTDIR"),
                    given,
                    call,
                    &format!(
                        "a file is where the folder `{}` should be",
                        folder.display()
                    ),
                    Some(error),
                )
            } else {
                classify(error, given, call, "make its folder")
            }
        })?;
        let mut prefix = std::ffi::OsString::from(".");
        prefix.push(&name);
        prefix.push(".");
        let partial = tempfile::Builder::new()
            .prefix(&prefix)
            .suffix(".partial")
            .make_in(&folder, create_hidden)
            .map_err(|error| classify(error, given, call, "create the temporary file"))?;
        Ok(Self {
            partial,
            given: given.to_owned(),
            path,
            folder,
            call: call.to_owned(),
        })
    }

    /// Writes `bytes` after those written before.
    ///
    /// # Errors
    ///
    /// `file_write_failed` when the storage fails, such as when it
    /// is full, or `path_not_writable` for a file too large for it.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.partial
            .as_file_mut()
            .write_all(bytes)
            .map_err(|error| classify(error, &self.given, &self.call, "write the file"))
    }

    /// Syncs the file, then renames it over the path, and syncs its folder.
    ///
    /// # Errors
    ///
    /// As [`FileSaving::write`]'s; the path then holds what it held before.
    pub fn finish(self) -> Result<(), Error> {
        let Self {
            partial,
            given,
            path,
            folder,
            call,
        } = self;
        partial
            .as_file()
            .sync_all()
            .map_err(|error| classify(error, &given, &call, "sync the file"))?;
        unhide(partial.path()).map_err(|error| classify(error, &given, &call, "show the file"))?;
        persist_replacing(partial, &path)
            .map_err(|error| classify(error, &given, &call, "rename it over the path"))?;
        sync_folder(&folder);
        Ok(())
    }
}

/// Replaces `target` with `partial` by keeping the temporary path and
/// renaming it with [`std::fs::rename`], removing the temporary file if the
/// rename fails.
///
/// Keeping the temporary path clears its Windows temporary attribute at its
/// own path, and [`std::fs::rename`] replaces with POSIX semantics on Windows
/// (`FILE_RENAME_FLAG_POSIX_SEMANTICS`), so another process holding `target`
/// open does not block the rename (#3515).
fn persist_replacing(partial: tempfile::NamedTempFile, target: &Path) -> io::Result<()> {
    let kept = partial
        .into_temp_path()
        .keep()
        .map_err(|error| error.error)?;
    if let Err(error) = std::fs::rename(&kept, target) {
        let _ = std::fs::remove_file(&kept);
        return Err(error);
    }
    Ok(())
}

/// `path`, resolved against the working directory when it is relative.
///
/// # Errors
///
/// When the working directory cannot be read, as `call`'s failure.
pub(crate) fn absolute(path: &Path, call: &str) -> Result<PathBuf, Error> {
    if let Err(issue) = check_path(path, PathShape::SavePath) {
        return Err(failure(
            "invalid_filename",
            None,
            path,
            call,
            &issue.to_string(),
            None,
        ));
    }
    std::path::absolute(path).map_err(|error| {
        classify(
            error,
            path,
            call,
            "resolve it against the working directory",
        )
    })
}

/// Syncs `folder`, where the OS allows it, so the renamed file survives a
/// power cut; one that cannot be synced is left as it is, the file itself
/// written already.
fn sync_folder(folder: &Path) {
    #[cfg(unix)]
    if let Ok(folder) = std::fs::File::open(folder) {
        let _ = folder.sync_all();
    }
    #[cfg(not(unix))]
    let _ = folder;
}

/// The failure `error` of `doing` while `call` wrote `path`, the path's or
/// the storage's by its kind.
fn classify(error: io::Error, path: &Path, call: &str, doing: &str) -> Error {
    let reason = reason_of(error.kind());
    let os_code = error.raw_os_error().and_then(os_code);
    let detail = format!("could not {doing}: {error}");
    failure(reason, os_code, path, call, &detail, Some(error))
}

/// The error of `reason` while `call` wrote `path`, which `detail` tells.
fn failure(
    reason: &'static str,
    os_code: Option<&'static str>,
    path: &Path,
    call: &str,
    detail: &str,
    cause: Option<io::Error>,
) -> Error {
    let shown = path.display();
    if blames_path(reason) {
        let fix = match reason {
            "is_a_directory" => format!("Give `{call}` a file name, not a folder."),
            "not_a_directory" => {
                format!("Give `{call}` a path whose parent folders are folders, not files.")
            }
            "invalid_filename" => format!("Give `{call}` a file name this filesystem accepts."),
            "file_too_large" => {
                format!("Give `{call}` a path on a filesystem that holds a file this size.")
            }
            _ => format!("Give `{call}` a path in a folder this user can write."),
        };
        Error::path_not_writable(
            &PathNotWritableDetails {
                reason: reason.to_owned(),
                os_code: os_code.map(str::to_owned),
                path: shown.to_string(),
                fix,
            },
            format!("The path `{shown}` cannot be written ({detail}); nothing was written there."),
            cause,
        )
    } else {
        Error::file_write_failed(
            &FileWriteFailedDetails {
                reason: reason.to_owned(),
                os_code: os_code.map(str::to_owned),
                path: Some(shown.to_string()),
                side: WriteSide::Program,
            },
            format!(
                "The file could not be written at `{shown}` ({detail}); the path holds what it held before."
            ),
            format!("Free space where `{shown}` is, then call `{call}` again."),
            cause,
        )
    }
}
