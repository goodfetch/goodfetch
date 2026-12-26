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

use std::io;
use std::path::{Path, PathBuf};

use goodfetch_protocol::checkpoint::{FileWriteFailedDetails, PathNotWritableDetails, WriteSide};
use goodfetch_saved_file::{
    FolderBundleDecoder, FolderError, PartialFolder, PartialSave, PathShape, blames_path,
    check_path, os_code, reason_of, sync_folder, unix_code,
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
        #[expect(
            clippy::disallowed_methods,
            reason = "FileSaving::create_at runs on the Connection's blocking tracker"
        )]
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
        #[expect(
            clippy::disallowed_methods,
            reason = "FileSaving::create_at runs on the Connection's blocking tracker"
        )]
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

#[derive(Clone, Copy, Debug)]
enum SaveTargetKind {
    File,
    Folder,
}

impl SaveTargetKind {
    const fn noun(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Folder => "folder",
        }
    }

    const fn sync_folder_label(self) -> &'static str {
        match self {
            Self::File => "its folder",
            Self::Folder => "its parent folder",
        }
    }

    fn path_fix(self, reason: &'static str, call: &str) -> String {
        match (self, reason) {
            (Self::File, "is_a_directory") => {
                format!("Give `{call}` a file name, not a folder.")
            }
            (Self::File, "not_a_directory") => {
                format!("Give `{call}` a path whose parent folders are folders, not files.")
            }
            (Self::Folder, "not_a_directory") => format!(
                "Give `{call}` a folder path whose target and parent folders are folders, not files or links."
            ),
            (_, "invalid_filename") => {
                format!(
                    "Give `{call}` a {} name this filesystem accepts.",
                    self.noun()
                )
            }
            (_, "file_too_large") => format!(
                "Give `{call}` a path on a filesystem that holds a {} this size.",
                self.noun()
            ),
            (Self::File, _) => {
                format!("Give `{call}` a path in a folder this user can write.")
            }
            (Self::Folder, _) => {
                format!("Give `{call}` a folder path in a parent folder this user can write.")
            }
        }
    }
}

/// Builds a `path_not_writable` client [`Error`] for either file or folder saving.
fn path_not_writable_error(
    kind: SaveTargetKind,
    reason: &'static str,
    os_code: Option<&'static str>,
    path: &Path,
    call: &str,
    detail: &str,
    cause: Option<io::Error>,
) -> Error {
    let shown = path.display();
    Error::path_not_writable(
        &PathNotWritableDetails {
            reason: reason.to_owned(),
            os_code: os_code.map(str::to_owned),
            path: shown.to_string(),
            fix: kind.path_fix(reason, call),
        },
        format!("The path `{shown}` cannot be written ({detail}); nothing was written there."),
        cause,
    )
}

/// Builds a pre-replacement `file_write_failed` client [`Error`] for either
/// file or folder saving.
fn storage_write_failed_error(
    kind: SaveTargetKind,
    reason: &'static str,
    os_code: Option<&'static str>,
    path: &Path,
    call: &str,
    detail: &str,
    cause: Option<io::Error>,
) -> Error {
    let shown = path.display();
    Error::file_write_failed(
        &FileWriteFailedDetails::before_replacement(
            reason,
            os_code.map(str::to_owned),
            Some(shown.to_string()),
            WriteSide::Program,
        ),
        format!(
            "The {} could not be written at `{shown}` ({detail}); the path holds what it held before.",
            kind.noun()
        ),
        format!("Free space where `{shown}` is, then call `{call}` again."),
        cause,
    )
}

/// Builds a post-replacement `file_write_failed` client [`Error`] carrying
/// `replaced = true` and `durability = uncertain` for either file or folder
/// saving.
fn replaced_durability_uncertain_error(
    kind: SaveTargetKind,
    reason: &'static str,
    os_code: Option<&'static str>,
    path: &Path,
    call: &str,
    detail: &str,
    source: io::Error,
) -> Error {
    let shown = path.display();
    let message = format!(
        "The {} replaced `{shown}`, but synchronizing {} failed ({detail}); survival of a power cut is not confirmed, and a later writer may have changed that path since.",
        kind.noun(),
        kind.sync_folder_label()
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
        Some(source),
    )
}

/// A failure syncing `path`'s folder after the file already replaced `path`:
/// always `file_write_failed` with `side = program`, `replaced = true`, and
/// `durability = uncertain` (never `path_not_writable`, even on `EACCES`).
fn replaced_durability_uncertain(error: io::Error, path: &Path, call: &str) -> Error {
    let reason = reason_of(error.kind());
    let os_code = error.raw_os_error().and_then(os_code);
    let detail = format!("could not sync the folder: {error}");
    replaced_durability_uncertain_error(
        SaveTargetKind::File,
        reason,
        os_code,
        path,
        call,
        &detail,
        error,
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
    if blames_path(reason) {
        path_not_writable_error(
            SaveTargetKind::File,
            reason,
            os_code,
            path,
            call,
            detail,
            cause,
        )
    } else {
        storage_write_failed_error(
            SaveTargetKind::File,
            reason,
            os_code,
            path,
            call,
            detail,
            cause,
        )
    }
}

/// A folder on its way to the program's path: its `GFSE` framed bundle bytes
/// stream directly into a hidden sibling `.<name>.<random>.partial/` staging
/// directory via [`PartialFolder`], which [`FolderSaving::finish`] verifies
/// and switches into place as a unit (ADR 0116; spec #4758). Dropped before
/// then, it removes the staging directory and leaves the destination intact.
#[derive(Debug)]
pub struct FolderSaving {
    folder: PartialFolder,
    decoder: FolderBundleDecoder,
    given: PathBuf,
    call: String,
}

impl FolderSaving {
    /// Starts staging a folder for `path`, resolved against the working
    /// directory when it is relative: refuses bad paths, files, and symbolic
    /// links at `path` before creating a hidden sibling staging folder.
    ///
    /// # Errors
    ///
    /// `path_not_writable` when the path cannot hold a folder, and
    /// `file_write_failed` when storage fails. Either names the path as given.
    pub fn create(path: &Path, call: &str) -> Result<Self, Error> {
        let resolved = absolute(path, call)?;
        Self::create_at(path, &resolved, call)
    }

    /// Starts staging a folder for `given`, which resolves to the absolute
    /// `path`, as [`FolderSaving::create`] does.
    pub(crate) fn create_at(given: &Path, path: &Path, call: &str) -> Result<Self, Error> {
        if let Err(issue) = check_path(given, PathShape::SavePath) {
            return Err(folder_error(
                FolderError::Path {
                    reason: "invalid_filename",
                    os_code: None,
                    message: format!("`{}` cannot be written: {issue}", given.display()),
                    source: None,
                },
                given,
                call,
            ));
        }
        let folder =
            PartialFolder::create(path).map_err(|error| folder_error(error, given, call))?;
        Ok(Self {
            folder,
            decoder: FolderBundleDecoder::new(),
            given: given.to_owned(),
            call: call.to_owned(),
        })
    }

    /// Consumes the next chunk of `GFSE` framed folder bundle bytes.
    ///
    /// # Errors
    ///
    /// `file_write_failed` when storage fails or the bundle framing is
    /// invalid, or `path_not_writable` for an unsafe entry path.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        self.decoder
            .push(bytes, &mut self.folder)
            .map_err(|error| folder_error(error, &self.given, &self.call))
    }

    /// Confirms the framed bundle terminated cleanly, switches the staged
    /// folder into place at `target`, and syncs its parent folder.
    ///
    /// # Errors
    ///
    /// Before replacement, leaves `target` untouched. If opening or syncing
    /// the parent folder fails after replacement, returns non-retryable
    /// `file_write_failed` carrying `side = program`, `replaced = true`, and
    /// `durability = uncertain`, without rolling back or disturbing any
    /// concurrent replacement.
    pub fn finish(self) -> Result<(), Error> {
        self.decoder
            .finish()
            .map_err(|error| folder_error(error, &self.given, &self.call))?;
        self.folder
            .switch()
            .map_err(|error| folder_error(error, &self.given, &self.call))
    }
}

/// Maps a [`FolderError`] onto ADR 0116's typed client [`Error`].
fn folder_error(error: FolderError, path: &Path, call: &str) -> Error {
    match error {
        FolderError::Path {
            reason,
            os_code,
            message,
            source,
        } => path_not_writable_error(
            SaveTargetKind::Folder,
            reason,
            os_code,
            path,
            call,
            &message,
            source,
        ),
        FolderError::Storage {
            reason,
            os_code,
            message,
            source,
        } => storage_write_failed_error(
            SaveTargetKind::Folder,
            reason,
            os_code,
            path,
            call,
            &message,
            source,
        ),
        FolderError::ReplacedDurabilityUncertain {
            reason,
            os_code,
            message,
            source,
        } => replaced_durability_uncertain_error(
            SaveTargetKind::Folder,
            reason,
            os_code,
            path,
            call,
            &message,
            source,
        ),
        FolderError::InvalidBundle { message } => {
            let shown = path.display();
            Error::file_write_failed(
                &FileWriteFailedDetails::before_replacement("other", None, None, WriteSide::Engine),
                format!(
                    "The static folder bundle could not be read ({message}); `{shown}` holds what it held before."
                ),
                format!("Check the engine's storage, then call `{call}` again."),
                None,
            )
        }
        FolderError::Cancelled => Error::cancelled_by_program(),
    }
}
