//! What a failed write of a Saved file reports (ADR 0116): its reason, the
//! OS's own name of the error, and whether the reason blames the path the
//! program chose (`path_not_writable`) or the storage (`file_write_failed`).

use std::io;
use std::path::Path;

use goodfetch_protocol::saved_file;

/// Whether `reason` blames the path the program chose, `path_not_writable`,
/// rather than the storage, `file_write_failed`.
#[must_use]
pub fn blames_path(reason: &str) -> bool {
    saved_file::PATH_REASONS.contains(&reason)
}

/// `name`, the OS's name of an error found before the OS gives one, on the
/// OSes that name it so.
#[must_use]
pub fn unix_code(name: &'static str) -> Option<&'static str> {
    #[cfg(unix)]
    let code = Some(name);
    #[cfg(not(unix))]
    let code = {
        let _ = name;
        None
    };
    code
}

/// `kind`'s name in `snake_case`, as ADR 0116 reports it.
#[must_use]
pub fn reason_of(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::StorageFull => saved_file::REASON_STORAGE_FULL,
        io::ErrorKind::QuotaExceeded => saved_file::REASON_QUOTA_EXCEEDED,
        io::ErrorKind::PermissionDenied => saved_file::REASON_PERMISSION_DENIED,
        io::ErrorKind::ReadOnlyFilesystem => saved_file::REASON_READ_ONLY_FILESYSTEM,
        io::ErrorKind::IsADirectory => saved_file::REASON_IS_A_DIRECTORY,
        io::ErrorKind::NotADirectory => saved_file::REASON_NOT_A_DIRECTORY,
        io::ErrorKind::InvalidFilename => saved_file::REASON_INVALID_FILENAME,
        io::ErrorKind::FileTooLarge => saved_file::REASON_FILE_TOO_LARGE,
        io::ErrorKind::NotFound => saved_file::REASON_NOT_FOUND,
        _ => saved_file::REASON_OTHER,
    }
}

/// Like [`reason_of`], additionally classifying Windows's `ERROR_ACCESS_DENIED`
/// (`PermissionDenied`) on a directory `path` as `"is_a_directory"`.
#[must_use]
pub fn reason_for_path(kind: io::ErrorKind, path: &Path) -> &'static str {
    #[cfg(windows)]
    if kind == io::ErrorKind::PermissionDenied && path.is_dir() {
        return saved_file::REASON_IS_A_DIRECTORY;
    }
    #[cfg(not(windows))]
    let _ = path;
    reason_of(kind)
}

#[cfg(any(unix, windows))]
const OS_CODE_TABLE_LEN: usize = 128;

#[cfg(unix)]
const fn build_unix_os_code_table() -> [Option<&'static str>; OS_CODE_TABLE_LEN] {
    let mut table = [None; OS_CODE_TABLE_LEN];
    let mut i = 0;
    while i < saved_file::POSIX_COMMON_OS_CODES.len() {
        let (code, name) = saved_file::POSIX_COMMON_OS_CODES[i];
        assert!(code >= 0);
        table[code.cast_unsigned() as usize] = Some(name);
        i += 1;
    }
    #[cfg(target_os = "linux")]
    let platform: &[(i32, &'static str)] = &saved_file::LINUX_OS_CODES;
    #[cfg(target_vendor = "apple")]
    let platform: &[(i32, &'static str)] = &saved_file::APPLE_OS_CODES;
    #[cfg(not(any(target_os = "linux", target_vendor = "apple")))]
    let platform: &[(i32, &'static str)] = &[];
    let mut j = 0;
    while j < platform.len() {
        let (code, name) = platform[j];
        assert!(code >= 0);
        table[code.cast_unsigned() as usize] = Some(name);
        j += 1;
    }
    table
}

#[cfg(unix)]
const UNIX_OS_CODE_TABLE: [Option<&'static str>; OS_CODE_TABLE_LEN] = build_unix_os_code_table();

#[cfg(windows)]
const fn build_windows_os_code_table() -> [Option<&'static str>; OS_CODE_TABLE_LEN] {
    let mut table = [None; OS_CODE_TABLE_LEN];
    let mut i = 0;
    while i < saved_file::WINDOWS_ERRORS.len() {
        let entry = saved_file::WINDOWS_ERRORS[i];
        assert!(entry.code >= 0);
        table[entry.code.cast_unsigned() as usize] = Some(entry.os_code);
        i += 1;
    }
    table
}

#[cfg(windows)]
const WINDOWS_OS_CODE_TABLE: [Option<&'static str>; OS_CODE_TABLE_LEN] =
    build_windows_os_code_table();

/// The OS's own name of the error numbered `code`, for the errors a file
/// write meets.
#[must_use]
pub fn os_code(code: i32) -> Option<&'static str> {
    #[cfg(unix)]
    let name = usize::try_from(code)
        .ok()
        .and_then(|idx| UNIX_OS_CODE_TABLE.get(idx).copied().flatten());
    #[cfg(windows)]
    let name = usize::try_from(code)
        .ok()
        .and_then(|idx| WINDOWS_OS_CODE_TABLE.get(idx).copied().flatten());
    #[cfg(not(any(unix, windows)))]
    let name = {
        let _ = code;
        None
    };
    name
}
