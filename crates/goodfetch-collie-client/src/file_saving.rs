//! The program's side of file saving (ADR 0116): a file written to the
//! program's path whole or not at all. Its bytes go into a hidden temporary
//! file beside the path, `.<name>.<random>.partial`, which is synced, then
//! renamed over the path, missing folders made first and a file there
//! replaced; a failure, and a [`FileSaving`] dropped before it finishes,
//! removes the temporary file, so the path holds the whole file or what it
//! held before. A failure the path causes (`path_not_writable`) is
//! told from one of the storage (`file_write_failed`) by its
//! `io::ErrorKind`, and the OS's error is kept as the source. The engine
//! writes a kept file through the same [`PartialSave`]; this one writes the
//! bytes a Daemon streams. Its calls block:
//! [`crate::ClientConnection::save_file`] runs them on the Connection's
//! tracker.
#![expect(
    clippy::disallowed_methods,
    reason = "its calls block: the Connection runs them as blocking tasks on its tracker"
)]

use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::checkpoint::{FileWriteFailedDetails, PathNotWritableDetails, WriteSide};
use goodfetch_saved_file::{
    PartialSave, PathShape, blames_path, check_path, os_code, reason_of, sync_folder, unix_code,
};

use crate::error::Error;

/// A file on its way to the program's path: its bytes go into the hidden
/// temporary file beside the path, which [`FileSaving::finish`] syncs and
/// renames over it. Dropped before then, it removes the temporary file, so
/// the path holds what it held before.
#[derive(Debug)]
pub struct FileSaving {
    partial: PartialSave,
    given: PathBuf,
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
        // It names a file, so what is left is the file's folder.
        let mut folder = path;
        folder.pop();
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
        let partial = PartialSave::create(&folder, &name)
            .map_err(|error| classify(error, given, call, "create the temporary file"))?;
        Ok(Self {
            partial,
            given: given.to_owned(),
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
            .write(bytes)
            .map_err(|error| classify(error, &self.given, &self.call, "write the file"))
    }

    /// Syncs the file, then renames it over the path, and syncs its folder.
    ///
    /// # Errors
    ///
    /// Before replacement, as [`FileSaving::write`]'s, with the path holding
    /// what it held before. If syncing the destination folder fails after the
    /// rename installed the file, fails with nonretryable `file_write_failed`
    /// carrying `side = program`, `replaced = true`, and
    /// `durability = uncertain`, without rolling back the installed file.
    pub fn finish(self) -> Result<(), Error> {
        self.partial
            .install(|error, doing| classify(error, &self.given, &self.call, doing))?;
        sync_folder(&self.folder)
            .map_err(|error| replaced_durability_uncertain(error, &self.given, &self.call))
    }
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

/// The failure `error` of `doing` while `call` wrote `path`, the path's or
/// the storage's by its kind.
fn classify(error: io::Error, path: &Path, call: &str, doing: &str) -> Error {
    let reason = reason_of(error.kind());
    let os_code = error.raw_os_error().and_then(os_code);
    let detail = format!("could not {doing}: {error}");
    failure(reason, os_code, path, call, &detail, Some(error))
}

/// A failure syncing `path`'s folder after the file already replaced `path`:
/// always `file_write_failed` with `side = program`, `replaced = true`, and
/// `durability = uncertain` (never `path_not_writable`, even on `EACCES`).
fn replaced_durability_uncertain(error: io::Error, path: &Path, call: &str) -> Error {
    let reason = reason_of(error.kind());
    let os_code = error.raw_os_error().and_then(os_code);
    let shown = path.display();
    let message = format!(
        "The file replaced `{shown}`, but synchronizing its folder failed (could not sync the folder: {error}); survival of a power cut is not confirmed, and a later writer may have changed that path since."
    );
    let fix = format!("Inspect `{shown}` or issue an explicit new `{call}` call.");
    Error::file_write_failed(
        &FileWriteFailedDetails::after_replacement(
            reason,
            os_code.map(str::to_owned),
            Some(shown.to_string()),
            WriteSide::Program,
        ),
        message,
        fix,
        Some(error),
    )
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
            &FileWriteFailedDetails::before_replacement(
                reason,
                os_code.map(str::to_owned),
                Some(shown.to_string()),
                WriteSide::Program,
            ),
            format!(
                "The file could not be written at `{shown}` ({detail}); the path holds what it held before."
            ),
            format!("Free space where `{shown}` is, then call `{call}` again."),
            cause,
        )
    }
}
