//! A file put at its path whole or not at all (ADRs 0002 and 0116): the
//! hidden temporary file a save writes beside its path,
//! `.<name>.<random>.partial`, the rename that puts a synced file in the
//! place of another, and the folder sync that keeps its name through a
//! power cut. Its calls block: their callers run them under their owner's
//! blocking policy.

use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

#[cfg(any(unix, test))]
use goodfetch_protocol::saved_file;
use tempfile::NamedTempFile;

/// A file on its way to a path, in a hidden temporary file of its own beside
/// it, so two saves of one path never write into each other's. Dropped
/// before [`PartialSave::install`], it removes the temporary file, and the
/// path holds what it held before.
#[derive(Debug)]
pub struct PartialSave {
    file: NamedTempFile,
    path: PathBuf,
}

impl PartialSave {
    /// Starts the file `name` of `folder`, which must exist. On Unix it has
    /// the mode the umask gives any new file.
    ///
    /// # Errors
    ///
    /// The OS's own, when the temporary file cannot be created.
    pub fn create(folder: &Path, name: &OsStr) -> io::Result<Self> {
        // Bound the hidden sibling name to <= 255 bytes (`NAME_MAX`) so long
        // destination filenames never fail with `ENAMETOOLONG` (#3288).
        // Reserve 22 bytes for `.`, `.`, 6 random chars, `.partial`, and headroom.
        const MAX_TEMP_NAME_BYTES: usize = 255;
        let prefix = if name.as_encoded_bytes().len().saturating_add(22) <= MAX_TEMP_NAME_BYTES {
            let mut prefix = OsString::from(".");
            prefix.push(name);
            prefix.push(".");
            prefix
        } else {
            OsString::from(".gf.")
        };
        let file = tempfile::Builder::new()
            .prefix(&prefix)
            .suffix(".partial")
            .make_in(folder, create_hidden)?;
        Ok(Self {
            file,
            path: folder.join(name),
        })
    }

    /// Writes `bytes` after those written before.
    ///
    /// # Errors
    ///
    /// The OS's own, such as when the storage is full.
    pub fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.file.as_file_mut().write_all(bytes)
    }

    /// Syncs the file, then renames it over the path. The rename survives a
    /// power cut only once the folder is synced too ([`sync_folder`]). That
    /// stays with the caller, since callers differ on whether a folder that
    /// cannot be synced fails the save.
    ///
    /// # Errors
    ///
    /// What `failure` makes of the OS's error and of what the save was
    /// doing, such as `sync the file`. The temporary file is removed and the
    /// path holds what it held before.
    pub fn install<E>(self, failure: impl Fn(io::Error, &'static str) -> E) -> Result<(), E> {
        self.file
            .as_file()
            .sync_all()
            .map_err(|error| failure(error, "sync the file"))?;
        #[cfg(windows)]
        unhide(self.file.path()).map_err(|error| failure(error, "show the file"))?;
        persist(self.file, &self.path).map_err(|error| failure(error, "rename it over the path"))
    }
}

/// Creates the temporary file at `path`, hidden on Windows, where a leading
/// dot hides nothing. A file already at `path` is an error, not reused.
#[expect(
    clippy::disallowed_methods,
    reason = "creates a temporary partial-save file under the caller's blocking policy (ADR 0002)"
)]
fn create_hidden(path: &Path) -> io::Result<File> {
    let mut options = File::options();
    options.read(true).write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        options.attributes(windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_HIDDEN);
    }
    options.open(path)
}

/// Clears the hidden attribute of the temporary file at `path` before it
/// becomes the program's file. Elsewhere its name alone hides it.
#[cfg(windows)]
fn unhide(path: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt as _;
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    #[expect(
        unsafe_code,
        reason = "Windows offers the file attribute only through this call, and the standard library doesn't wrap it"
    )]
    // SAFETY: `wide` is a NUL-terminated UTF-16 path that lives across
    // the call.
    let set = unsafe {
        windows_sys::Win32::Storage::FileSystem::SetFileAttributesW(
            wide.as_ptr(),
            windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_NORMAL,
        )
    };
    if set == 0 {
        return Err(io::Error::last_os_error());
    }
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
#[expect(
    clippy::disallowed_methods,
    reason = "atomically renames the synced temporary file into place under the caller's blocking policy (#3515)"
)]
pub fn persist(file: NamedTempFile, target: &Path) -> io::Result<()> {
    let kept = file.into_temp_path().keep().map_err(|error| error.error)?;
    if let Err(error) = std::fs::rename(&kept, target) {
        // The rename's error is the one to report; remove the kept temporary
        // file so a failed replace never leaves an orphan beside `target`.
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
/// `EINVAL` (`ErrorKind::InvalidInput`), `ENOTSUP`/`EOPNOTSUPP`/`ENOSYS`
/// (`ErrorKind::Unsupported`), or on Apple platforms `ENODEV` (returned by
/// `F_FULLFSYNC`/`fsync(2)` on special files such as `/dev/null`) on directory
/// `fsync(2)` are treated as unsupported no-ops; `File::open` failures and
/// real durability failures (`EIO`, `ENOSPC`, `EDQUOT`, `EROFS`, `EACCES`,
/// `EBADF`, …) always propagate.
#[cfg_attr(
    unix,
    expect(
        clippy::disallowed_methods,
        reason = "opens the parent folder to fsync its directory entry under the caller's blocking policy (ADR 0002)"
    )
)]
pub fn sync_folder(folder: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        ignore_unsupported_dir_sync(File::open(folder)?.sync_all())
    }
    #[cfg(not(unix))]
    {
        let _ = folder;
        Ok(())
    }
}

/// Filters `fsync(2)` results on a directory descriptor, accepting only the
/// documented unsupported-filesystem error kinds (`EINVAL`,
/// `ENOTSUP`/`EOPNOTSUPP`/`ENOSYS`, and `ENODEV` on Apple platforms where
/// `F_FULLFSYNC`/`fsync(2)` on special files such as `/dev/null` reports
/// "Operation not supported by device") and propagating every real durability
/// error.
#[cfg(any(unix, test))]
fn ignore_unsupported_dir_sync(result: io::Result<()>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(error) if is_unsupported_dir_sync(&error) => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(any(unix, test))]
fn is_unsupported_dir_sync(error: &io::Error) -> bool {
    is_unsupported_dir_sync_for(error, cfg!(target_vendor = "apple"))
}

#[cfg(any(unix, test))]
fn is_unsupported_dir_sync_for(error: &io::Error, is_apple: bool) -> bool {
    #[cfg(unix)]
    if let Some(code) = error.raw_os_error().and_then(dir_sync_errno_name) {
        return saved_file::is_unsupported_dir_sync_code(code, is_apple);
    }
    let kind_code = match error.kind() {
        io::ErrorKind::InvalidInput => Some("EINVAL"),
        io::ErrorKind::Unsupported => Some("ENOTSUP"),
        _ => None,
    };
    kind_code.is_some_and(|code| saved_file::is_unsupported_dir_sync_code(code, is_apple))
}

#[cfg(unix)]
fn dir_sync_errno_name(raw: i32) -> Option<&'static str> {
    if raw == libc::EINVAL {
        Some("EINVAL")
    } else if raw == libc::ENOTSUP {
        Some("ENOTSUP")
    } else if raw == libc::EOPNOTSUPP {
        Some("EOPNOTSUPP")
    } else if raw == libc::ENOSYS {
        Some("ENOSYS")
    } else if raw == libc::ENODEV {
        Some("ENODEV")
    } else {
        None
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "synchronous unit tests inspect temporary saved-file fixtures"
)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[test]
    fn a_save_never_writes_into_another_unfinished_save_of_its_path() {
        let folder = tempfile::tempdir().unwrap();
        let name = OsStr::new("report.csv");
        let mut unfinished = PartialSave::create(folder.path(), name).unwrap();
        unfinished.write(b"half").unwrap();

        let mut finishing = PartialSave::create(folder.path(), name).unwrap();
        finishing.write(b"whole").unwrap();
        finishing.install(|error, _| error).unwrap();
        unfinished.write(b" of it").unwrap();
        drop(unfinished);

        let left: Vec<OsString> = std::fs::read_dir(folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(left, ["report.csv"]);
        assert_eq!(std::fs::read(folder.path().join(name)).unwrap(), b"whole");
    }

    #[rstest]
    #[case::ok(Ok(()))]
    #[case::einval(Err(io::Error::new(io::ErrorKind::InvalidInput, "EINVAL")))]
    #[case::enotsup(Err(io::Error::new(io::ErrorKind::Unsupported, "ENOTSUP")))]
    fn dir_sync_filter_accepts_ok_and_unsupported_kinds(#[case] input: io::Result<()>) {
        ignore_unsupported_dir_sync(input).unwrap();
    }

    #[rstest]
    #[case::permission_denied(io::ErrorKind::PermissionDenied)]
    #[case::storage_full(io::ErrorKind::StorageFull)]
    #[case::read_only_filesystem(io::ErrorKind::ReadOnlyFilesystem)]
    #[case::other(io::ErrorKind::Other)]
    fn dir_sync_filter_propagates_real_io_errors(#[case] kind: io::ErrorKind) {
        let error = ignore_unsupported_dir_sync(Err(io::Error::new(kind, "real durability error")))
            .expect_err("real durability error must propagate");
        assert_eq!(error.kind(), kind);
    }

    #[cfg(target_vendor = "apple")]
    #[test]
    fn dir_sync_filter_accepts_apple_enodev() {
        ignore_unsupported_dir_sync(Err(io::Error::from_raw_os_error(libc::ENODEV))).unwrap();
    }

    #[cfg(all(unix, not(target_vendor = "apple")))]
    #[test]
    fn dir_sync_filter_propagates_non_apple_enodev() {
        let error = ignore_unsupported_dir_sync(Err(io::Error::from_raw_os_error(libc::ENODEV)))
            .expect_err("non-Apple ENODEV must propagate");
        assert_eq!(error.raw_os_error(), Some(libc::ENODEV));
    }

    #[cfg(unix)]
    #[rstest]
    #[case::enodev_apple(libc::ENODEV, true, true)]
    #[case::enodev_non_apple(libc::ENODEV, false, false)]
    #[case::einval_apple(libc::EINVAL, true, true)]
    #[case::einval_non_apple(libc::EINVAL, false, true)]
    #[case::enotsup_apple(libc::ENOTSUP, true, true)]
    #[case::enotsup_non_apple(libc::ENOTSUP, false, true)]
    #[case::eopnotsupp_apple(libc::EOPNOTSUPP, true, true)]
    #[case::eopnotsupp_non_apple(libc::EOPNOTSUPP, false, true)]
    #[case::enosys_apple(libc::ENOSYS, true, true)]
    #[case::enosys_non_apple(libc::ENOSYS, false, true)]
    #[case::eio_apple(libc::EIO, true, false)]
    #[case::eio_non_apple(libc::EIO, false, false)]
    #[case::enospc_apple(libc::ENOSPC, true, false)]
    #[case::enospc_non_apple(libc::ENOSPC, false, false)]
    #[case::eacces_apple(libc::EACCES, true, false)]
    #[case::eacces_non_apple(libc::EACCES, false, false)]
    #[case::ebadf_apple(libc::EBADF, true, false)]
    #[case::ebadf_non_apple(libc::EBADF, false, false)]
    fn dir_sync_classifier_handles_apple_and_non_apple_enodev_deterministically(
        #[case] raw: i32,
        #[case] is_apple: bool,
        #[case] expected: bool,
    ) {
        let err = io::Error::from_raw_os_error(raw);
        assert_eq!(is_unsupported_dir_sync_for(&err, is_apple), expected);
    }

    #[cfg(unix)]
    #[test]
    fn dir_sync_errno_name_covers_every_protocol_unsupported_code() {
        let map_name = |name: &str| match name {
            "EINVAL" => libc::EINVAL,
            "ENOTSUP" => libc::ENOTSUP,
            "EOPNOTSUPP" => libc::EOPNOTSUPP,
            "ENOSYS" => libc::ENOSYS,
            "ENODEV" => libc::ENODEV,
            other => panic!(
                "protocol unsupported dir-sync code `{other}` is missing from Rust `dir_sync_errno_name`"
            ),
        };
        for name in saved_file::UNSUPPORTED_DIR_SYNC_POSIX_CODES {
            let raw = map_name(name);
            assert!(
                dir_sync_errno_name(raw).is_some(),
                "portable code `{name}` (errno {raw}) must map in `dir_sync_errno_name`"
            );
            let err = io::Error::from_raw_os_error(raw);
            assert!(is_unsupported_dir_sync_for(&err, false));
            assert!(is_unsupported_dir_sync_for(&err, true));
        }
        for name in saved_file::UNSUPPORTED_DIR_SYNC_APPLE_CODES {
            let raw = map_name(name);
            assert_eq!(dir_sync_errno_name(raw), Some(name));
            let err = io::Error::from_raw_os_error(raw);
            assert!(is_unsupported_dir_sync_for(&err, true));
            assert!(!is_unsupported_dir_sync_for(&err, false));
        }
    }

    #[cfg(unix)]
    #[test]
    fn sync_folder_propagates_directory_open_access_denial() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let folder = tempfile::tempdir().unwrap();
        if std::fs::metadata(folder.path()).unwrap().uid() == 0 {
            return;
        }
        let write_only = folder.path().join("write-only");
        std::fs::create_dir(&write_only).unwrap();
        std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o300)).unwrap();

        let mut partial = PartialSave::create(&write_only, OsStr::new("report.csv")).unwrap();
        partial.write(b"installed").unwrap();
        partial.install(|error, _| error).unwrap();

        let error = sync_folder(&write_only)
            .expect_err("directory open EACCES must propagate after install");
        std::fs::set_permissions(&write_only, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            error.raw_os_error().and_then(crate::os_code),
            Some("EACCES")
        );
        assert_eq!(
            std::fs::read(write_only.join("report.csv")).unwrap(),
            b"installed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sync_folder_accepts_unsupported_special_file_as_platform_control() {
        sync_folder(Path::new("/dev/null"))
            .expect("/dev/null fsync returns EINVAL and must be treated as unsupported");
    }

    #[cfg(unix)]
    #[test]
    fn a_name_near_name_max_bounds_its_partial_sibling_and_installs_whole() {
        let folder = tempfile::tempdir().unwrap();
        let long_name = format!("{}.bin", "a".repeat(245));
        let name = OsStr::new(&long_name);
        let mut partial = PartialSave::create(folder.path(), name).unwrap();
        partial.write(b"long-name-bytes").unwrap();
        partial.install(|error, _| error).unwrap();

        assert_eq!(
            std::fs::read(folder.path().join(name)).unwrap(),
            b"long-name-bytes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn os_code_maps_sync_and_descriptor_error_numbers() {
        assert_eq!(crate::os_code(9), Some("EBADF"));
        assert_eq!(crate::os_code(23), Some("ENFILE"));
        assert_eq!(crate::os_code(24), Some("EMFILE"));
        #[cfg(target_os = "linux")]
        assert_eq!(crate::os_code(36), Some("ENAMETOOLONG"));
        #[cfg(target_vendor = "apple")]
        assert_eq!(crate::os_code(63), Some("ENAMETOOLONG"));
    }
}
