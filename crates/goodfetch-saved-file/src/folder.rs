//! A folder put at its path whole or not at all (ADR 0116; spec #4758):
//! every file is staged and synced inside a hidden sibling folder
//! `.<name>.<random>.partial/`, each staged subdirectory is synced, and the
//! finished folder is switched into place as a unit — atomically via Linux
//! `renameat2(RENAME_EXCHANGE)` or macOS `renamex_np(RENAME_SWAP)` where
//! supported, or via a sibling `.old` swap fallback — without ever modifying
//! or traversing into prior output.
//!
//! Any failure or drop before the switch removes the staging folder and leaves
//! prior output intact. The instant the switch succeeds, cleanup of the
//! destination is disarmed before syncing the parent folder so a post-switch
//! directory-sync failure (`EACCES`, `EIO`, …) returns
//! [`FolderError::ReplacedDurabilityUncertain`] without rolling back, retrying,
//! or disturbing a concurrent replacement.
//!
//! Also carries the `GFSE` framed-bundle encoder and streaming decoder shared
//! by the engine and Collie's client crate. Its calls block: their callers run
//! them under their owner's blocking policy.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use crate::failure::{blames_path, os_code, reason_of, unix_code};
use crate::partial::sync_folder;
use crate::path::{PathShape, check_path};

/// Magic prefix of a `GFSE` (Goodfetch Static Export) framed folder bundle:
/// 4-byte tag + 2-byte big-endian format version (`0x00, 0x01`).
pub const FOLDER_BUNDLE_MAGIC: &[u8; 6] = b"GFSE\x00\x01";

/// Maximum byte length of a single relative path entry in a `GFSE` bundle.
const MAX_ENTRY_PATH_BYTES: usize = 4096;

/// Why a whole-folder save did not complete cleanly (ADR 0116).
#[derive(Debug)]
pub enum FolderError {
    /// The destination path or an entry path cannot be written:
    /// `path_not_writable`, before any modification of prior output.
    Path {
        /// ADR 0116's reason, such as `permission_denied` or `not_a_directory`.
        reason: &'static str,
        /// The OS's own name of the error, where it gives one.
        os_code: Option<&'static str>,
        /// What failed, for people.
        message: String,
        /// Underlying OS error, when any.
        source: Option<io::Error>,
    },
    /// Storage failed before the switch: `file_write_failed`, prior output
    /// untouched.
    Storage {
        /// ADR 0116's reason, such as `storage_full`.
        reason: &'static str,
        /// The OS's own name of the error, where it gives one.
        os_code: Option<&'static str>,
        /// What failed, for people.
        message: String,
        /// Underlying OS error, when any.
        source: Option<io::Error>,
    },
    /// The new folder already replaced the destination, but opening or syncing
    /// its parent folder failed, so survival of a power cut is unconfirmed:
    /// `file_write_failed` with `replaced: true` and `durability: "uncertain"`.
    ReplacedDurabilityUncertain {
        /// ADR 0116's reason from the underlying folder-open or sync error.
        reason: &'static str,
        /// The OS's own name of the error, where it gives one.
        os_code: Option<&'static str>,
        /// What failed, for people.
        message: String,
        /// Underlying OS error.
        source: io::Error,
    },
    /// The framed folder bundle carried malformed framing or invalid paths.
    InvalidBundle {
        /// What was wrong with the framed bundle.
        message: String,
    },
    /// Cancelled before the switch.
    Cancelled,
}

impl std::fmt::Display for FolderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path { message, .. }
            | Self::Storage { message, .. }
            | Self::ReplacedDurabilityUncertain { message, .. }
            | Self::InvalidBundle { message } => f.write_str(message),
            Self::Cancelled => f.write_str("the folder save was cancelled"),
        }
    }
}

impl std::error::Error for FolderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Path { source, .. } | Self::Storage { source, .. } => source
                .as_ref()
                .map(|e| e as &(dyn std::error::Error + 'static)),
            Self::ReplacedDurabilityUncertain { source, .. } => Some(source),
            Self::InvalidBundle { .. } | Self::Cancelled => None,
        }
    }
}

/// An open file being written inside a [`PartialFolder`].
#[derive(Debug)]
pub struct StagedFile {
    file: File,
}

impl StagedFile {
    /// Appends `bytes` to this staged file.
    pub fn write_all(&mut self, bytes: &[u8]) -> Result<(), FolderError> {
        self.file
            .write_all(bytes)
            .map_err(|error| classify_io(error, "write a staged file"))
    }

    /// Syncs the staged file to storage before closing it.
    pub fn finish(self) -> Result<(), FolderError> {
        self.file
            .sync_all()
            .map_err(|error| classify_io(error, "sync a staged file"))
    }
}

/// A folder being staged in a hidden sibling `.<name>.<random>.partial/`
/// directory beside its destination. Dropped before [`PartialFolder::install`]
/// or [`PartialFolder::switch`], the staging directory is removed and the
/// destination holds what it held before.
#[derive(Debug)]
pub struct PartialFolder {
    staging: TempDir,
    parent: PathBuf,
    target: PathBuf,
    staged_dirs: BTreeSet<PathBuf>,
}

impl PartialFolder {
    /// Validates `target` and creates a hidden sibling staging folder beside
    /// it. Refuses unsafe paths, a regular file at `target`, and a symbolic
    /// link at `target` before creating or modifying anything there.
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0140: whole-folder staging runs under its caller's blocking policy"
    )]
    pub fn create(target: &Path) -> Result<Self, FolderError> {
        check_path(target, PathShape::SavePath).map_err(|issue| FolderError::Path {
            reason: "invalid_filename",
            os_code: None,
            message: format!("`{}` cannot be written: {issue}", target.display()),
            source: None,
        })?;
        let Some(name) = target.file_name() else {
            return Err(FolderError::Path {
                reason: "invalid_filename",
                os_code: None,
                message: format!("`{}` names no folder", target.display()),
                source: None,
            });
        };
        reject_non_directory_target(target)?;

        let parent = match target.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        std::fs::create_dir_all(parent).map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                FolderError::Path {
                    reason: "not_a_directory",
                    os_code: unix_code("ENOTDIR"),
                    message: format!(
                        "a file is where the parent folder `{}` should be",
                        parent.display()
                    ),
                    source: Some(error),
                }
            } else {
                classify_io(error, "make the parent folder")
            }
        })?;

        let mut prefix = OsString::from(".");
        prefix.push(name);
        prefix.push(".");
        let staging = tempfile::Builder::new()
            .prefix(&prefix)
            .suffix(".partial")
            .tempdir_in(parent)
            .map_err(|error| classify_io(error, "create the staging folder"))?;

        #[cfg(windows)]
        set_windows_hidden(staging.path(), true)
            .map_err(|error| classify_io(error, "hide the staging folder"))?;

        Ok(Self {
            staging,
            parent: parent.to_owned(),
            target: target.to_owned(),
            staged_dirs: BTreeSet::new(),
        })
    }

    /// Opens a brand-new staged file at `rel_path` inside the staging folder,
    /// validating `rel_path` against [`PathShape::RelativePath`] and creating
    /// any staged subdirectories needed.
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0140: whole-folder staging runs under its caller's blocking policy"
    )]
    pub fn open_staged_file(&mut self, rel_path: &Path) -> Result<StagedFile, FolderError> {
        check_path(rel_path, PathShape::RelativePath).map_err(|issue| FolderError::Path {
            reason: "invalid_filename",
            os_code: None,
            message: format!(
                "`{}` is not a safe relative path: {issue}",
                rel_path.display()
            ),
            source: None,
        })?;
        if let Some(rel_parent) = rel_path.parent()
            && !rel_parent.as_os_str().is_empty()
        {
            let mut prefix = PathBuf::new();
            for component in rel_parent.components() {
                prefix.push(component);
                self.staged_dirs.insert(prefix.clone());
            }
            let full_parent = self.staging.path().join(rel_parent);
            std::fs::create_dir_all(&full_parent)
                .map_err(|error| classify_io(error, "create a staged subfolder"))?;
        }
        let full_path = self.staging.path().join(rel_path);
        let file = File::options()
            .write(true)
            .create_new(true)
            .open(&full_path)
            .map_err(|error| classify_io(error, "create a staged file"))?;
        Ok(StagedFile { file })
    }

    /// Writes `bytes` into `rel_path` inside the staging folder and syncs it.
    pub fn write_file(&mut self, rel_path: &Path, bytes: &[u8]) -> Result<(), FolderError> {
        let mut staged = self.open_staged_file(rel_path)?;
        staged.write_all(bytes)?;
        staged.finish()
    }

    /// Syncs every staged subdirectory and the staging root, then switches the
    /// staged folder into place at `target` without syncing `parent` yet.
    ///
    /// Returns the parent folder path so callers can sync it (or call
    /// [`PartialFolder::switch`], which does both). Once this returns `Ok`,
    /// the new folder is already installed at `target` and no cleanup guard
    /// will touch `target` again.
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0140: whole-folder switch runs under its caller's blocking policy"
    )]
    pub fn install(self) -> Result<PathBuf, FolderError> {
        // Sync staged subdirectories deepest-first, then the staging root.
        let mut dirs: Vec<&PathBuf> = self.staged_dirs.iter().collect();
        dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
        for rel_dir in dirs {
            sync_folder(&self.staging.path().join(rel_dir))
                .map_err(|error| classify_io(error, "sync a staged subfolder"))?;
        }
        sync_folder(self.staging.path())
            .map_err(|error| classify_io(error, "sync the staging folder"))?;

        let target_exists = reject_non_directory_target(&self.target)?;

        let staging_path = self.staging.keep();
        let mut cleanup = StagingCleanup(Some(staging_path.clone()));

        #[cfg(windows)]
        set_windows_hidden(&staging_path, false)
            .map_err(|error| classify_io(error, "show the staging folder"))?;

        if target_exists {
            replace_existing_directory(&staging_path, &self.target, &mut cleanup)?;
        } else {
            match std::fs::rename(&staging_path, &self.target) {
                Ok(()) => cleanup.disarm(),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::DirectoryNotEmpty | io::ErrorKind::AlreadyExists
                    ) =>
                {
                    let _ = reject_non_directory_target(&self.target)?;
                    replace_existing_directory(&staging_path, &self.target, &mut cleanup)?;
                }
                Err(error) => {
                    return Err(classify_io(error, "switch the staged folder into place"));
                }
            }
        }

        Ok(self.parent)
    }

    /// Syncs every staged file and directory, switches the staged folder into
    /// place at `target`, and syncs its parent folder.
    ///
    /// A failure before the switch removes the staging folder and leaves
    /// `target` untouched. A failure opening or syncing the parent folder
    /// after the switch returns [`FolderError::ReplacedDurabilityUncertain`]
    /// without rolling back, retrying, or disturbing any concurrent
    /// replacement.
    pub fn switch(self) -> Result<(), FolderError> {
        let parent = self.install()?;
        sync_folder(&parent).map_err(|error| FolderError::ReplacedDurabilityUncertain {
            reason: reason_of(error.kind()),
            os_code: error.raw_os_error().and_then(os_code),
            message: format!("could not sync the folder: {error}"),
            source: error,
        })
    }
}

/// Drops the staging directory if the switch did not complete. Disarmed the
/// instant the switch syscall succeeds so post-switch work can never touch
/// the destination.
struct StagingCleanup(Option<PathBuf>);

impl StagingCleanup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingCleanup {
    #[expect(
        clippy::disallowed_methods,
        reason = "ADR 0140: staging cleanup runs under its caller's blocking policy"
    )]
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_dir_all(path);
        }
    }
}

/// Checks `symlink_metadata(target)`. Returns `Ok(true)` if `target` exists as
/// a real directory, `Ok(false)` if `target` does not exist, and refuses
/// symlinks and non-directories without following links.
fn reject_non_directory_target(target: &Path) -> Result<bool, FolderError> {
    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(FolderError::Path {
                    reason: "not_a_directory",
                    os_code: unix_code("ENOTDIR"),
                    message: format!("`{}` is a symbolic link, not a folder", target.display()),
                    source: None,
                });
            }
            if !meta.is_dir() {
                return Err(FolderError::Path {
                    reason: "not_a_directory",
                    os_code: unix_code("ENOTDIR"),
                    message: format!("`{}` is a file, not a folder", target.display()),
                    source: None,
                });
            }
            Ok(true)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(classify_io(error, "inspect the target folder")),
    }
}

/// Atomically exchanges `staging_path` and existing directory `target` where
/// the OS supports it, falling back to a sibling `.old` swap otherwise.
/// Disarms `cleanup` the instant `target` holds the new folder.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140: whole-folder switch runs under its caller's blocking policy"
)]
fn replace_existing_directory(
    staging_path: &Path,
    target: &Path,
    cleanup: &mut StagingCleanup,
) -> Result<(), FolderError> {
    match atomic_exchange_dirs(staging_path, target) {
        ExchangeResult::Swapped => {
            // Publication succeeded: disarm immediately before removing the
            // old directory (now sitting at our private hidden `staging_path`).
            cleanup.disarm();
            let _ = std::fs::remove_dir_all(staging_path);
            Ok(())
        }
        ExchangeResult::TargetMissing => {
            std::fs::rename(staging_path, target)
                .map_err(|error| classify_io(error, "switch the staged folder into place"))?;
            cleanup.disarm();
            Ok(())
        }
        ExchangeResult::Unsupported => swap_via_sibling_old(staging_path, target, cleanup),
        ExchangeResult::Io(error) => Err(classify_io(error, "switch the staged folder into place")),
    }
}

/// Sibling `.old` fallback swap for filesystems/OSes without atomic directory
/// exchange. Never touches files inside `target`; restores `.old` only if the
/// second rename fails before publication succeeds.
#[expect(
    clippy::disallowed_methods,
    reason = "ADR 0140: whole-folder switch runs under its caller's blocking policy"
)]
fn swap_via_sibling_old(
    staging_path: &Path,
    target: &Path,
    cleanup: &mut StagingCleanup,
) -> Result<(), FolderError> {
    let mut old_name = staging_path.as_os_str().to_os_string();
    old_name.push(".old");
    let old_path = PathBuf::from(old_name);

    match std::fs::rename(target, &old_path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::rename(staging_path, target)
                .map_err(|err| classify_io(err, "switch the staged folder into place"))?;
            cleanup.disarm();
            return Ok(());
        }
        Err(error) => {
            return Err(classify_io(error, "move the previous folder aside"));
        }
    }

    match std::fs::rename(staging_path, target) {
        Ok(()) => {
            // Publication succeeded: disarm immediately, then best-effort remove
            // the previous folder at `old_path`.
            cleanup.disarm();
            let _ = std::fs::remove_dir_all(&old_path);
            Ok(())
        }
        Err(error) => {
            // Pre-publication failure: restore prior output before propagating.
            let _ = std::fs::rename(&old_path, target);
            Err(classify_io(error, "switch the staged folder into place"))
        }
    }
}

enum ExchangeResult {
    Swapped,
    TargetMissing,
    Unsupported,
    Io(io::Error),
}

#[cfg(target_os = "linux")]
fn atomic_exchange_dirs(staging: &Path, target: &Path) -> ExchangeResult {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    const RENAME_EXCHANGE: libc::c_uint = 1 << 1;

    let (Ok(from), Ok(to)) = (
        CString::new(staging.as_os_str().as_bytes()),
        CString::new(target.as_os_str().as_bytes()),
    ) else {
        return ExchangeResult::Unsupported;
    };

    #[expect(
        unsafe_code,
        reason = "Linux offers atomic directory exchange only through SYS_renameat2(RENAME_EXCHANGE), which std does not wrap"
    )]
    // SAFETY: `from` and `to` are valid NUL-terminated C strings that live
    // across the syscall, and all argument types match the Linux renameat2(2)
    // ABI `(int, const char *, int, const char *, unsigned int)`.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            RENAME_EXCHANGE,
        )
    };
    if rc == 0 {
        return ExchangeResult::Swapped;
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOENT) => ExchangeResult::TargetMissing,
        Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP) => ExchangeResult::Unsupported,
        _ => ExchangeResult::Io(error),
    }
}

#[cfg(target_os = "macos")]
fn atomic_exchange_dirs(staging: &Path, target: &Path) -> ExchangeResult {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    let (Ok(from), Ok(to)) = (
        CString::new(staging.as_os_str().as_bytes()),
        CString::new(target.as_os_str().as_bytes()),
    ) else {
        return ExchangeResult::Unsupported;
    };

    #[expect(
        unsafe_code,
        reason = "macOS offers atomic directory exchange only through renamex_np(RENAME_SWAP), which std does not wrap"
    )]
    // SAFETY: `from` and `to` are valid NUL-terminated C strings that live
    // across the call.
    let rc = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_SWAP) };
    if rc == 0 {
        return ExchangeResult::Swapped;
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOENT) => ExchangeResult::TargetMissing,
        Some(libc::ENOSYS | libc::EINVAL | libc::ENOTSUP) => ExchangeResult::Unsupported,
        _ => ExchangeResult::Io(error),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn atomic_exchange_dirs(_staging: &Path, _target: &Path) -> ExchangeResult {
    ExchangeResult::Unsupported
}

#[cfg(windows)]
fn set_windows_hidden(path: &Path, hidden: bool) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let attr = if hidden {
        windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN
    } else {
        windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL
    };
    #[expect(
        unsafe_code,
        reason = "Windows offers the folder hidden attribute only through SetFileAttributesW, which std does not wrap"
    )]
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that lives across the call.
    let ok =
        unsafe { windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(wide.as_ptr(), attr) };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Classifies an `io::Error` into [`FolderError::Path`] or
/// [`FolderError::Storage`] using the canonical ADR 0116 rule.
fn classify_io(error: io::Error, doing: &str) -> FolderError {
    let reason = reason_of(error.kind());
    let os_code = error.raw_os_error().and_then(os_code);
    let message = format!("could not {doing}: {error}");
    if blames_path(reason) {
        FolderError::Path {
            reason,
            os_code,
            message,
            source: Some(error),
        }
    } else {
        FolderError::Storage {
            reason,
            os_code,
            message,
            source: Some(error),
        }
    }
}

// ---------------------------------------------------------------------------
// `GFSE` framed folder bundle encoder & streaming decoder
// ---------------------------------------------------------------------------

/// Writes the `GFSE` bundle header (`b"GFSE\x00\x01"`).
pub fn write_bundle_header(writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(FOLDER_BUNDLE_MAGIC)
}

/// Writes one entry (`[u32_be path_len][utf8 rel_path][u64_be body_len][body]`)
/// into a `GFSE` bundle.
pub fn write_bundle_entry(writer: &mut impl Write, rel_path: &str, body: &[u8]) -> io::Result<()> {
    let path_bytes = rel_path.as_bytes();
    let path_len = u32::try_from(path_bytes.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "bundle entry path exceeds u32 length",
        )
    })?;
    let body_len = u64::try_from(body.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "bundle entry body exceeds u64 length",
        )
    })?;
    writer.write_all(&path_len.to_be_bytes())?;
    writer.write_all(path_bytes)?;
    writer.write_all(&body_len.to_be_bytes())?;
    writer.write_all(body)
}

/// Writes the `GFSE` bundle end sentinel (`[u32_be 0]`).
pub fn write_bundle_trailer(writer: &mut impl Write) -> io::Result<()> {
    writer.write_all(&0_u32.to_be_bytes())
}

/// Streaming decoder for a `GFSE` framed folder bundle that writes entries
/// directly into a [`PartialFolder`] with O(chunk) memory.
#[derive(Debug)]
pub struct FolderBundleDecoder {
    state: DecodeState,
}

#[derive(Debug)]
enum DecodeState {
    Magic {
        buf: [u8; 6],
        filled: usize,
    },
    PathLen {
        buf: [u8; 4],
        filled: usize,
    },
    Path {
        buf: Vec<u8>,
        remaining: usize,
    },
    BodyLen {
        rel_path: String,
        buf: [u8; 8],
        filled: usize,
    },
    Body {
        file: StagedFile,
        remaining: u64,
    },
    Finished,
}

impl Default for FolderBundleDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl FolderBundleDecoder {
    /// Starts decoding a `GFSE` bundle from byte 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: DecodeState::Magic {
                buf: [0; 6],
                filled: 0,
            },
        }
    }

    /// Consumes `chunk` bytes of the framed bundle, writing staged files into
    /// `folder`.
    pub fn push(
        &mut self,
        mut chunk: &[u8],
        folder: &mut PartialFolder,
    ) -> Result<(), FolderError> {
        while !chunk.is_empty() {
            chunk = self.step(chunk, folder)?;
        }
        Ok(())
    }

    /// Advances the decoder by one state transition, returning unconsumed bytes.
    fn step<'a>(
        &mut self,
        chunk: &'a [u8],
        folder: &mut PartialFolder,
    ) -> Result<&'a [u8], FolderError> {
        let state = std::mem::replace(&mut self.state, DecodeState::Finished);
        match state {
            DecodeState::Magic { mut buf, filled } => {
                let (filled, rest) = fill_fixed(&mut buf, filled, chunk);
                if filled == buf.len() {
                    if &buf != FOLDER_BUNDLE_MAGIC {
                        return Err(FolderError::InvalidBundle {
                            message: "static export bundle has invalid magic header".to_owned(),
                        });
                    }
                    self.state = DecodeState::PathLen {
                        buf: [0; 4],
                        filled: 0,
                    };
                } else {
                    self.state = DecodeState::Magic { buf, filled };
                }
                Ok(rest)
            }
            DecodeState::PathLen { mut buf, filled } => self.step_path_len(&mut buf, filled, chunk),
            DecodeState::Path {
                mut buf,
                mut remaining,
            } => {
                let take = remaining.min(chunk.len());
                buf.extend_from_slice(&chunk[..take]);
                remaining -= take;
                if remaining == 0 {
                    let rel_path =
                        String::from_utf8(buf).map_err(|_| FolderError::InvalidBundle {
                            message: "static export bundle entry path is not valid UTF-8"
                                .to_owned(),
                        })?;
                    self.state = DecodeState::BodyLen {
                        rel_path,
                        buf: [0; 8],
                        filled: 0,
                    };
                } else {
                    self.state = DecodeState::Path { buf, remaining };
                }
                Ok(&chunk[take..])
            }
            DecodeState::BodyLen {
                rel_path,
                mut buf,
                filled,
            } => self.step_body_len(rel_path, &mut buf, filled, chunk, folder),
            DecodeState::Body {
                mut file,
                mut remaining,
            } => {
                let take = usize::try_from(remaining)
                    .unwrap_or(usize::MAX)
                    .min(chunk.len());
                file.write_all(&chunk[..take])?;
                remaining -= u64::try_from(take).unwrap_or(u64::MAX);
                if remaining == 0 {
                    file.finish()?;
                    self.state = DecodeState::PathLen {
                        buf: [0; 4],
                        filled: 0,
                    };
                } else {
                    self.state = DecodeState::Body { file, remaining };
                }
                Ok(&chunk[take..])
            }
            DecodeState::Finished => Err(FolderError::InvalidBundle {
                message: "static export bundle has unexpected trailing bytes".to_owned(),
            }),
        }
    }

    fn step_path_len<'a>(
        &mut self,
        buf: &mut [u8; 4],
        filled: usize,
        chunk: &'a [u8],
    ) -> Result<&'a [u8], FolderError> {
        let (filled, rest) = fill_fixed(buf, filled, chunk);
        if filled == buf.len() {
            let path_len = usize::try_from(u32::from_be_bytes(*buf)).unwrap_or(usize::MAX);
            if path_len == 0 {
                self.state = DecodeState::Finished;
            } else if path_len > MAX_ENTRY_PATH_BYTES {
                return Err(FolderError::InvalidBundle {
                    message: format!(
                        "static export bundle entry path length {path_len} exceeds limit"
                    ),
                });
            } else {
                self.state = DecodeState::Path {
                    buf: Vec::with_capacity(path_len),
                    remaining: path_len,
                };
            }
        } else {
            self.state = DecodeState::PathLen { buf: *buf, filled };
        }
        Ok(rest)
    }

    fn step_body_len<'a>(
        &mut self,
        rel_path: String,
        buf: &mut [u8; 8],
        filled: usize,
        chunk: &'a [u8],
        folder: &mut PartialFolder,
    ) -> Result<&'a [u8], FolderError> {
        let (filled, rest) = fill_fixed(buf, filled, chunk);
        if filled == buf.len() {
            let body_len = u64::from_be_bytes(*buf);
            let file = folder.open_staged_file(Path::new(&rel_path))?;
            if body_len == 0 {
                file.finish()?;
                self.state = DecodeState::PathLen {
                    buf: [0; 4],
                    filled: 0,
                };
            } else {
                self.state = DecodeState::Body {
                    file,
                    remaining: body_len,
                };
            }
        } else {
            self.state = DecodeState::BodyLen {
                rel_path,
                buf: *buf,
                filled,
            };
        }
        Ok(rest)
    }

    /// Confirms the bundle reached its `0`-length end sentinel.
    pub fn finish(self) -> Result<(), FolderError> {
        if matches!(self.state, DecodeState::Finished) {
            Ok(())
        } else {
            Err(FolderError::InvalidBundle {
                message: "static export bundle ended before its terminator".to_owned(),
            })
        }
    }
}

/// Fills `buf[filled..]` from `chunk`, returning the updated filled count and
/// the unconsumed remainder of `chunk`.
fn fill_fixed<'a>(buf: &mut [u8], filled: usize, chunk: &'a [u8]) -> (usize, &'a [u8]) {
    let take = (buf.len() - filled).min(chunk.len());
    buf[filled..filled + take].copy_from_slice(&chunk[..take]);
    (filled + take, &chunk[take..])
}

/// Unpacks a `GFSE` framed bundle from `reader` into a [`PartialFolder`] for
/// `target` and switches it atomically, cancelling cleanly before the switch
/// if `cancelled()` becomes true.
pub fn unpack_bundle_to_folder(
    reader: &mut impl Read,
    target: &Path,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), FolderError> {
    if cancelled() {
        return Err(FolderError::Cancelled);
    }
    let mut folder = PartialFolder::create(target)?;
    let mut decoder = FolderBundleDecoder::new();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        if cancelled() {
            return Err(FolderError::Cancelled);
        }
        let read = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => {
                return Err(FolderError::Storage {
                    reason: reason_of(error.kind()),
                    os_code: error.raw_os_error().and_then(os_code),
                    message: format!("could not read the kept bundle: {error}"),
                    source: Some(error),
                });
            }
        };
        decoder.push(&buffer[..read], &mut folder)?;
    }
    if cancelled() {
        return Err(FolderError::Cancelled);
    }
    decoder.finish()?;
    folder.switch()
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests inspect temporary filesystem fixtures synchronously"
)]
mod tests {
    use super::*;

    fn list_entries(dir: &Path) -> Vec<OsString> {
        let mut names: Vec<OsString> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn switch_into_absent_destination_leaves_only_target() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("site");

        let mut folder = PartialFolder::create(&target).unwrap();
        folder
            .write_file(Path::new("index.html"), b"<html>ok</html>")
            .unwrap();
        folder
            .write_file(Path::new("assets/app.css"), b"body{}")
            .unwrap();
        folder.switch().unwrap();

        assert_eq!(list_entries(root.path()), vec![OsString::from("site")]);
        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"<html>ok</html>"
        );
        assert_eq!(
            std::fs::read(target.join("assets/app.css")).unwrap(),
            b"body{}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn switch_over_cross_linked_prior_output_preserves_external_targets() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let external_dir = root.path().join("outside");
        std::fs::create_dir(&external_dir).unwrap();
        let external_file = external_dir.join("precious.txt");
        std::fs::write(&external_file, b"keep-me").unwrap();
        let shared_hardlink = external_dir.join("shared.txt");
        std::fs::write(&shared_hardlink, b"original-hardlink").unwrap();

        let target = root.path().join("export");
        std::fs::create_dir(&target).unwrap();
        symlink(&external_dir, target.join("linked-dir")).unwrap();
        std::fs::hard_link(&shared_hardlink, target.join("shared.txt")).unwrap();
        std::fs::write(target.join("index.html"), b"old-index").unwrap();

        let mut folder = PartialFolder::create(&target).unwrap();
        folder
            .write_file(Path::new("index.html"), b"new-index")
            .unwrap();
        folder
            .write_file(Path::new("shared.txt"), b"new-shared")
            .unwrap();
        folder.switch().unwrap();

        // Destination holds only new files; zero leftover `.partial` siblings.
        assert_eq!(
            list_entries(root.path()),
            vec![OsString::from("export"), OsString::from("outside")]
        );
        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"new-index"
        );
        assert_eq!(
            std::fs::read(target.join("shared.txt")).unwrap(),
            b"new-shared"
        );
        assert!(!target.join("linked-dir").exists());
        // External symlink target and external hardlink are 100% untouched.
        assert_eq!(std::fs::read(&external_file).unwrap(), b"keep-me");
        assert_eq!(
            std::fs::read(&shared_hardlink).unwrap(),
            b"original-hardlink"
        );
    }

    #[test]
    fn bad_target_and_bad_entry_paths_refuse_before_modifying_anything() {
        let root = tempfile::tempdir().unwrap();

        // File where directory expected.
        let file_target = root.path().join("not-a-dir");
        std::fs::write(&file_target, b"existing-file").unwrap();
        let err = PartialFolder::create(&file_target).expect_err("file at target must fail");
        assert!(matches!(
            err,
            FolderError::Path {
                reason: "not_a_directory",
                ..
            }
        ));
        assert_eq!(std::fs::read(&file_target).unwrap(), b"existing-file");

        // Unsafe target path (parent traversal).
        let err =
            PartialFolder::create(&root.path().join("../escape")).expect_err("traversal must fail");
        assert!(matches!(
            err,
            FolderError::Path {
                reason: "invalid_filename",
                ..
            }
        ));

        // Unsafe relative entry path leaves prior output intact.
        let existing = root.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        std::fs::write(existing.join("index.html"), b"prior").unwrap();
        let mut folder = PartialFolder::create(&existing).unwrap();
        let err = folder
            .write_file(Path::new("../escape.html"), b"bad")
            .expect_err("parent traversal entry must fail");
        assert!(matches!(
            err,
            FolderError::Path {
                reason: "invalid_filename",
                ..
            }
        ));
        drop(folder);
        assert_eq!(
            std::fs::read(existing.join("index.html")).unwrap(),
            b"prior"
        );
        assert_eq!(
            list_entries(root.path()),
            vec![OsString::from("existing"), OsString::from("not-a-dir")]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symlink_at_destination_is_refused_before_switch() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let real_dir = root.path().join("real");
        std::fs::create_dir(&real_dir).unwrap();
        std::fs::write(real_dir.join("index.html"), b"real-content").unwrap();
        let link = root.path().join("link-dest");
        symlink(&real_dir, &link).unwrap();

        let err = PartialFolder::create(&link).expect_err("symlink at dest must be refused");
        assert!(matches!(
            err,
            FolderError::Path {
                reason: "not_a_directory",
                ..
            }
        ));
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read(real_dir.join("index.html")).unwrap(),
            b"real-content"
        );
    }

    #[test]
    fn drop_before_switch_cleans_staging_and_preserves_prior_output() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("out");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("index.html"), b"v1").unwrap();

        {
            let mut folder = PartialFolder::create(&target).unwrap();
            folder.write_file(Path::new("index.html"), b"v2").unwrap();
            // Drop without switch (simulates cancellation / disk error).
        }

        assert_eq!(list_entries(root.path()), vec![OsString::from("out")]);
        assert_eq!(std::fs::read(target.join("index.html")).unwrap(), b"v1");
    }

    #[cfg(unix)]
    fn setup_write_only_export_target() -> Option<(tempfile::TempDir, PathBuf, PathBuf)> {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let root = tempfile::tempdir().unwrap();
        if std::fs::metadata(root.path()).unwrap().uid() == 0 {
            return None;
        }
        let parent = root.path().join("write-only");
        std::fs::create_dir(&parent).unwrap();
        let target = parent.join("export");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("index.html"), b"v1").unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o300)).unwrap();
        Some((root, parent, target))
    }

    #[cfg(unix)]
    #[test]
    fn post_switch_parent_sync_eacces_reports_uncertain_durability_without_rollback() {
        use std::os::unix::fs::PermissionsExt as _;

        let Some((_root, parent, target)) = setup_write_only_export_target() else {
            return;
        };

        let mut folder = PartialFolder::create(&target).unwrap();
        folder.write_file(Path::new("index.html"), b"v2").unwrap();
        let err = folder
            .switch()
            .expect_err("0o300 parent open EACCES must propagate after switch");

        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();

        match err {
            FolderError::ReplacedDurabilityUncertain {
                reason, os_code, ..
            } => {
                assert_eq!(reason, "permission_denied");
                assert_eq!(os_code, Some("EACCES"));
            }
            other => panic!("expected ReplacedDurabilityUncertain, got {other:?}"),
        }
        assert_eq!(std::fs::read(target.join("index.html")).unwrap(), b"v2");
        assert_eq!(list_entries(&parent), vec![OsString::from("export")]);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_replacement_is_left_untouched_when_parent_sync_fails() {
        use std::os::unix::fs::PermissionsExt as _;

        let Some((_root, parent, target)) = setup_write_only_export_target() else {
            return;
        };

        let mut first = PartialFolder::create(&target).unwrap();
        first.write_file(Path::new("index.html"), b"v2").unwrap();
        let synced_parent = first.install().unwrap();

        // A concurrent writer installs v3 before the first writer runs parent sync.
        let mut concurrent = PartialFolder::create(&target).unwrap();
        concurrent
            .write_file(Path::new("index.html"), b"v3-concurrent")
            .unwrap();
        let _ = concurrent.install().unwrap();

        let sync_err = sync_folder(&synced_parent)
            .expect_err("parent sync on 0o300 directory must fail with EACCES");
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(sync_err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"v3-concurrent"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_platform_sync_control_accepts_dev_null_einval() {
        sync_folder(Path::new("/dev/null"))
            .expect("/dev/null fsync returns EINVAL and is accepted as unsupported");
    }

    #[test]
    fn bundle_round_trip_at_one_byte_chunks_and_refuses_truncation() {
        let mut encoded = Vec::new();
        write_bundle_header(&mut encoded).unwrap();
        write_bundle_entry(&mut encoded, "index.html", b"<h1>hi</h1>").unwrap();
        write_bundle_entry(&mut encoded, "assets/empty.bin", b"").unwrap();
        write_bundle_entry(&mut encoded, "assets/style.css", b"body{color:red}").unwrap();
        write_bundle_trailer(&mut encoded).unwrap();

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("unpacked");
        let mut folder = PartialFolder::create(&target).unwrap();
        let mut decoder = FolderBundleDecoder::new();
        for byte in &encoded {
            decoder
                .push(std::slice::from_ref(byte), &mut folder)
                .unwrap();
        }
        decoder.finish().unwrap();
        folder.switch().unwrap();

        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"<h1>hi</h1>"
        );
        assert_eq!(std::fs::read(target.join("assets/empty.bin")).unwrap(), b"");
        assert_eq!(
            std::fs::read(target.join("assets/style.css")).unwrap(),
            b"body{color:red}"
        );

        // Truncated bundle fails before switch and leaves prior output untouched.
        let mut truncated = &encoded[..encoded.len() - 2];
        let err = unpack_bundle_to_folder(&mut truncated, &target, &|| false)
            .expect_err("truncated bundle must fail");
        assert!(matches!(err, FolderError::InvalidBundle { .. }));
        assert_eq!(
            std::fs::read(target.join("index.html")).unwrap(),
            b"<h1>hi</h1>"
        );
    }
}
