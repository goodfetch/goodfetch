//! Canonical declarative tables for Saved-file safety and failure reporting
//! (ADRs 0067 and 0116).
//!
//! Defined once here as pure-data Collie-scoped Rust constants so
//! `goodfetch-saved-file`, Rust `path_fix` callers, and the TypeScript and
//! Python client packages (via `xtask codegen`) share one authoritative source
//! of truth while keeping OS-level staging pure-language per ADRs 0024 and
//! 0116.

/// Storage is full (`ENOSPC`, `ERROR_DISK_FULL`, `ERROR_HANDLE_DISK_FULL`).
pub const REASON_STORAGE_FULL: &str = "storage_full";

/// User or filesystem quota exceeded (`EDQUOT`).
pub const REASON_QUOTA_EXCEEDED: &str = "quota_exceeded";

/// Caller lacks permission to write the path (`EACCES`, `EPERM`, `ERROR_ACCESS_DENIED`).
pub const REASON_PERMISSION_DENIED: &str = "permission_denied";

/// Filesystem is mounted read-only or write-protected (`EROFS`, `ERROR_WRITE_PROTECT`).
pub const REASON_READ_ONLY_FILESYSTEM: &str = "read_only_filesystem";

/// Target path is a directory where a file was requested (`EISDIR`).
pub const REASON_IS_A_DIRECTORY: &str = "is_a_directory";

/// Target or parent path component is not a directory (`ENOTDIR`).
pub const REASON_NOT_A_DIRECTORY: &str = "not_a_directory";

/// Target path violates portable path rules or filesystem name limits (`ENAMETOOLONG`).
pub const REASON_INVALID_FILENAME: &str = "invalid_filename";

/// File exceeds the filesystem's maximum file size (`EFBIG`).
pub const REASON_FILE_TOO_LARGE: &str = "file_too_large";

/// Parent or target path component was not found (`ENOENT`, `ERROR_FILE_NOT_FOUND`, `ERROR_PATH_NOT_FOUND`).
pub const REASON_NOT_FOUND: &str = "not_found";

/// Fallback ADR 0116 failure reason when an OS error does not match a specific category.
pub const REASON_OTHER: &str = "other";

/// The seven reasons ADR 0116 blames on the path (`path_not_writable`); every
/// other reason blames the storage (`file_write_failed`).
pub const PATH_REASONS: [&str; 7] = [
    REASON_PERMISSION_DENIED,
    REASON_READ_ONLY_FILESYSTEM,
    REASON_IS_A_DIRECTORY,
    REASON_NOT_A_DIRECTORY,
    REASON_INVALID_FILENAME,
    REASON_FILE_TOO_LARGE,
    REASON_NOT_FOUND,
];

/// ADR 0116's reason for each POSIX error name a file write meets; any other
/// error maps to [`REASON_OTHER`].
pub const POSIX_ERROR_REASONS: [(&str, &str); 10] = [
    ("ENOSPC", REASON_STORAGE_FULL),
    ("EDQUOT", REASON_QUOTA_EXCEEDED),
    ("EACCES", REASON_PERMISSION_DENIED),
    ("EPERM", REASON_PERMISSION_DENIED),
    ("EROFS", REASON_READ_ONLY_FILESYSTEM),
    ("EISDIR", REASON_IS_A_DIRECTORY),
    ("ENOTDIR", REASON_NOT_A_DIRECTORY),
    ("ENAMETOOLONG", REASON_INVALID_FILENAME),
    ("EFBIG", REASON_FILE_TOO_LARGE),
    ("ENOENT", REASON_NOT_FOUND),
];

/// Common POSIX errno numbers mapped to their symbolic OS error names across
/// Unix platforms.
pub const POSIX_COMMON_OS_CODES: [(i32, &str); 12] = [
    (1, "EPERM"),
    (2, "ENOENT"),
    (5, "EIO"),
    (9, "EBADF"),
    (13, "EACCES"),
    (20, "ENOTDIR"),
    (21, "EISDIR"),
    (23, "ENFILE"),
    (24, "EMFILE"),
    (27, "EFBIG"),
    (28, "ENOSPC"),
    (30, "EROFS"),
];

/// Linux-specific errno numbers mapped to their symbolic OS error names.
pub const LINUX_OS_CODES: [(i32, &str); 2] = [(36, "ENAMETOOLONG"), (122, "EDQUOT")];

/// Apple (macOS/Darwin)-specific errno numbers mapped to their symbolic OS error names.
pub const APPLE_OS_CODES: [(i32, &str); 2] = [(63, "ENAMETOOLONG"), (69, "EDQUOT")];

/// One Windows system error number mapped to its OS error name and ADR 0116 reason.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowsErrorEntry {
    /// Windows system error number (`GetLastError()` / `OSError.winerror`).
    pub code: i32,
    /// Windows symbolic constant name (e.g. `"ERROR_DISK_FULL"`).
    pub os_code: &'static str,
    /// ADR 0116 `snake_case` failure reason.
    pub reason: &'static str,
}

/// Windows system errors a file write meets, mapped to their OS names and reasons.
pub const WINDOWS_ERRORS: [WindowsErrorEntry; 6] = [
    WindowsErrorEntry {
        code: 2,
        os_code: "ERROR_FILE_NOT_FOUND",
        reason: REASON_NOT_FOUND,
    },
    WindowsErrorEntry {
        code: 3,
        os_code: "ERROR_PATH_NOT_FOUND",
        reason: REASON_NOT_FOUND,
    },
    WindowsErrorEntry {
        code: 5,
        os_code: "ERROR_ACCESS_DENIED",
        reason: REASON_PERMISSION_DENIED,
    },
    WindowsErrorEntry {
        code: 19,
        os_code: "ERROR_WRITE_PROTECT",
        reason: REASON_READ_ONLY_FILESYSTEM,
    },
    WindowsErrorEntry {
        code: 39,
        os_code: "ERROR_HANDLE_DISK_FULL",
        reason: REASON_STORAGE_FULL,
    },
    WindowsErrorEntry {
        code: 112,
        os_code: "ERROR_DISK_FULL",
        reason: REASON_STORAGE_FULL,
    },
];

/// Maximum UTF-8 byte length of one path segment across filesystems (ADRs 0067 and 0116).
pub const NAME_MAX_BYTES: usize = 255;

/// ASCII characters Windows forbids in a file or folder name, beside separators
/// and `:`, which path checks report individually.
pub const FORBIDDEN_CHARS: &str = "<>\"|?*";

/// ASCII bytes matching [`FORBIDDEN_CHARS`].
pub const FORBIDDEN_BYTES: [u8; 6] = *b"<>\"|?*";

/// The 32 device names Windows reserves (uppercase, alone or before an extension):
/// console, serial/parallel ports (including superscript digits 1–3), and console
/// input/output handles.
pub const WINDOWS_RESERVED_DEVICE_NAMES: [&str; 32] = [
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM0",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "COM\u{b9}",
    "COM\u{b2}",
    "COM\u{b3}",
    "LPT0",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "LPT\u{b9}",
    "LPT\u{b2}",
    "LPT\u{b3}",
    "CONIN$",
    "CONOUT$",
];

/// Portable POSIX error names meaning directory `fsync(2)` is unsupported on
/// this filesystem (ADR 0116).
pub const UNSUPPORTED_DIR_SYNC_POSIX_CODES: [&str; 4] =
    ["EINVAL", "ENOTSUP", "EOPNOTSUPP", "ENOSYS"];

/// Apple-only POSIX error names meaning directory `fsync(2)` is unsupported
/// (such as `F_FULLFSYNC`/`fsync(2)` on special files like `/dev/null`
/// returning `ENODEV`, ADR 0116's 2026-12-21 amendment).
pub const UNSUPPORTED_DIR_SYNC_APPLE_CODES: [&str; 1] = ["ENODEV"];

/// Placeholder token replaced by the client or CLI call name in call-parameterized
/// `path_fix` templates.
pub const CALL_PLACEHOLDER: &str = "{call}";

/// What kind of saved filesystem target a `path_fix` message guides the caller on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaveTargetKind {
    /// A single saved file (`saveAs`, `screenshot`, `run export --out`).
    File,
    /// A whole saved folder (`static_export.save_as`, `run export-static --out`).
    Folder,
}

/// One reason-specific `path_fix` guidance template.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathFixRule {
    /// ADR 0116 failure reason this template applies to.
    pub reason: &'static str,
    /// Guidance text (or template carrying [`CALL_PLACEHOLDER`]).
    pub template: &'static str,
}

/// Call-parameterized `path_fix` templates for file targets (`{call}` is
/// replaced with the client or CLI call name).
pub const FILE_CALL_PATH_FIX_RULES: [PathFixRule; 4] = [
    PathFixRule {
        reason: REASON_IS_A_DIRECTORY,
        template: "Give `{call}` a file name, not a folder.",
    },
    PathFixRule {
        reason: REASON_NOT_A_DIRECTORY,
        template: "Give `{call}` a path whose parent folders are folders, not files.",
    },
    PathFixRule {
        reason: REASON_INVALID_FILENAME,
        template: "Give `{call}` a file name this filesystem accepts.",
    },
    PathFixRule {
        reason: REASON_FILE_TOO_LARGE,
        template: "Give `{call}` a path on a filesystem that holds a file this size.",
    },
];

/// Default call-parameterized `path_fix` template for file targets.
pub const FILE_CALL_PATH_FIX_DEFAULT: &str =
    "Give `{call}` a path in a folder this user can write.";

/// Call-parameterized `path_fix` templates for folder targets (`{call}` is
/// replaced with the client or CLI call name).
pub const FOLDER_CALL_PATH_FIX_RULES: [PathFixRule; 3] = [
    PathFixRule {
        reason: REASON_NOT_A_DIRECTORY,
        template: "Give `{call}` a folder path whose target and parent folders are folders, not files or links.",
    },
    PathFixRule {
        reason: REASON_INVALID_FILENAME,
        template: "Give `{call}` a folder name this filesystem accepts.",
    },
    PathFixRule {
        reason: REASON_FILE_TOO_LARGE,
        template: "Give `{call}` a path on a filesystem that holds a folder this size.",
    },
];

/// Default call-parameterized `path_fix` template for folder targets.
pub const FOLDER_CALL_PATH_FIX_DEFAULT: &str =
    "Give `{call}` a folder path in a parent folder this user can write.";

/// Call-free engine `path_fix` guidance messages for file targets.
pub const FILE_PATH_FIX_RULES: [PathFixRule; 4] = [
    PathFixRule {
        reason: REASON_IS_A_DIRECTORY,
        template: "Give a file name, not a folder.",
    },
    PathFixRule {
        reason: REASON_NOT_A_DIRECTORY,
        template: "Give a path whose parent folders are folders, not files.",
    },
    PathFixRule {
        reason: REASON_INVALID_FILENAME,
        template: "Give a file name this filesystem accepts.",
    },
    PathFixRule {
        reason: REASON_FILE_TOO_LARGE,
        template: "Give a path on a filesystem that holds a file this size.",
    },
];

/// Default call-free engine `path_fix` guidance message for file targets.
pub const FILE_PATH_FIX_DEFAULT: &str = "Give a path in a folder this user can write.";

/// Call-free engine `path_fix` guidance messages for folder targets.
pub const FOLDER_PATH_FIX_RULES: [PathFixRule; 3] = [
    PathFixRule {
        reason: REASON_NOT_A_DIRECTORY,
        template: "Give a folder path whose target and parent folders are folders, not files or links.",
    },
    PathFixRule {
        reason: REASON_INVALID_FILENAME,
        template: "Give a folder path this filesystem accepts.",
    },
    PathFixRule {
        reason: REASON_FILE_TOO_LARGE,
        template: "Give a path on a filesystem that holds a folder this size.",
    },
];

/// Default call-free engine `path_fix` guidance message for folder targets.
pub const FOLDER_PATH_FIX_DEFAULT: &str =
    "Give a folder path in a parent folder this user can write.";

/// Whether POSIX error name `code` reports that directory `fsync(2)` is
/// unsupported on a platform where `is_apple` indicates Apple/Darwin.
#[must_use]
pub fn is_unsupported_dir_sync_code(code: &str, is_apple: bool) -> bool {
    UNSUPPORTED_DIR_SYNC_POSIX_CODES.contains(&code)
        || (is_apple && UNSUPPORTED_DIR_SYNC_APPLE_CODES.contains(&code))
}

/// Looks up the call-free engine `path_fix` guidance for `kind` and `reason`.
#[must_use]
pub fn path_fix(kind: SaveTargetKind, reason: &str) -> &'static str {
    let (rules, default): (&[PathFixRule], &'static str) = match kind {
        SaveTargetKind::File => (&FILE_PATH_FIX_RULES, FILE_PATH_FIX_DEFAULT),
        SaveTargetKind::Folder => (&FOLDER_PATH_FIX_RULES, FOLDER_PATH_FIX_DEFAULT),
    };
    rules
        .iter()
        .find(|rule| rule.reason == reason)
        .map_or(default, |rule| rule.template)
}

/// Looks up the call-parameterized `path_fix` template for `kind` and `reason`.
#[must_use]
pub fn call_path_fix_template(kind: SaveTargetKind, reason: &str) -> &'static str {
    let (rules, default): (&[PathFixRule], &'static str) = match kind {
        SaveTargetKind::File => (&FILE_CALL_PATH_FIX_RULES, FILE_CALL_PATH_FIX_DEFAULT),
        SaveTargetKind::Folder => (&FOLDER_CALL_PATH_FIX_RULES, FOLDER_CALL_PATH_FIX_DEFAULT),
    };
    rules
        .iter()
        .find(|rule| rule.reason == reason)
        .map_or(default, |rule| rule.template)
}

/// Renders the call-parameterized `path_fix` guidance for `kind`, `call`, and `reason`.
#[must_use]
pub fn render_call_path_fix(kind: SaveTargetKind, call: &str, reason: &str) -> String {
    call_path_fix_template(kind, reason).replace(CALL_PLACEHOLDER, call)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use rstest::rstest;

    use super::*;

    #[test]
    fn tables_hold_expected_canonical_invariants() {
        assert_eq!(PATH_REASONS.len(), 7);
        assert_eq!(
            PATH_REASONS.iter().copied().collect::<BTreeSet<_>>().len(),
            PATH_REASONS.len()
        );
        assert_eq!(FORBIDDEN_CHARS.as_bytes(), FORBIDDEN_BYTES);
        assert_eq!(NAME_MAX_BYTES, 255);

        assert_eq!(WINDOWS_RESERVED_DEVICE_NAMES.len(), 32);
        let unique_reserved: BTreeSet<&str> =
            WINDOWS_RESERVED_DEVICE_NAMES.iter().copied().collect();
        assert_eq!(unique_reserved.len(), 32);
        for name in WINDOWS_RESERVED_DEVICE_NAMES {
            assert_eq!(name, name.to_uppercase(), "{name} must be uppercase");
        }

        // POSIX error-to-reason keys and Windows error codes are unique.
        let posix_keys: BTreeSet<&str> = POSIX_ERROR_REASONS.iter().map(|(k, _)| *k).collect();
        assert_eq!(posix_keys.len(), POSIX_ERROR_REASONS.len());
        let win_codes: BTreeSet<i32> = WINDOWS_ERRORS.iter().map(|e| e.code).collect();
        assert_eq!(win_codes.len(), WINDOWS_ERRORS.len());
    }

    #[rstest]
    #[case::einval_non_apple("EINVAL", false, true)]
    #[case::einval_apple("EINVAL", true, true)]
    #[case::enotsup_non_apple("ENOTSUP", false, true)]
    #[case::enotsup_apple("ENOTSUP", true, true)]
    #[case::eopnotsupp_non_apple("EOPNOTSUPP", false, true)]
    #[case::eopnotsupp_apple("EOPNOTSUPP", true, true)]
    #[case::enosys_non_apple("ENOSYS", false, true)]
    #[case::enosys_apple("ENOSYS", true, true)]
    #[case::enodev_apple("ENODEV", true, true)]
    #[case::enodev_non_apple("ENODEV", false, false)]
    #[case::eio_non_apple("EIO", false, false)]
    #[case::eio_apple("EIO", true, false)]
    #[case::enospc_non_apple("ENOSPC", false, false)]
    #[case::enospc_apple("ENOSPC", true, false)]
    #[case::eacces_non_apple("EACCES", false, false)]
    #[case::eacces_apple("EACCES", true, false)]
    #[case::ebadf_non_apple("EBADF", false, false)]
    #[case::ebadf_apple("EBADF", true, false)]
    #[case::erofs_non_apple("EROFS", false, false)]
    #[case::erofs_apple("EROFS", true, false)]
    #[case::enoent_non_apple("ENOENT", false, false)]
    #[case::enoent_apple("ENOENT", true, false)]
    fn unsupported_dir_sync_separates_portable_posix_and_apple_enodev(
        #[case] code: &str,
        #[case] is_apple: bool,
        #[case] expected: bool,
    ) {
        assert_eq!(is_unsupported_dir_sync_code(code, is_apple), expected);
    }

    #[test]
    fn path_fix_templates_match_adr_0116_wording() {
        assert_eq!(
            render_call_path_fix(SaveTargetKind::File, "saveAs", "is_a_directory"),
            "Give `saveAs` a file name, not a folder."
        );
        assert_eq!(
            render_call_path_fix(SaveTargetKind::File, "saveAs", "not_a_directory"),
            "Give `saveAs` a path whose parent folders are folders, not files."
        );
        assert_eq!(
            render_call_path_fix(SaveTargetKind::File, "saveAs", "invalid_filename"),
            "Give `saveAs` a file name this filesystem accepts."
        );
        assert_eq!(
            render_call_path_fix(SaveTargetKind::File, "saveAs", "file_too_large"),
            "Give `saveAs` a path on a filesystem that holds a file this size."
        );
        assert_eq!(
            render_call_path_fix(SaveTargetKind::File, "saveAs", "permission_denied"),
            "Give `saveAs` a path in a folder this user can write."
        );
        assert_eq!(
            render_call_path_fix(SaveTargetKind::Folder, "--out", "not_a_directory"),
            "Give `--out` a folder path whose target and parent folders are folders, not files or links."
        );
        assert_eq!(
            render_call_path_fix(SaveTargetKind::Folder, "--out", "invalid_filename"),
            "Give `--out` a folder name this filesystem accepts."
        );
        assert_eq!(
            render_call_path_fix(SaveTargetKind::Folder, "--out", "file_too_large"),
            "Give `--out` a path on a filesystem that holds a folder this size."
        );
        assert_eq!(
            render_call_path_fix(SaveTargetKind::Folder, "--out", "permission_denied"),
            "Give `--out` a folder path in a parent folder this user can write."
        );

        assert_eq!(
            path_fix(SaveTargetKind::File, "is_a_directory"),
            "Give a file name, not a folder."
        );
        assert_eq!(
            path_fix(SaveTargetKind::File, "invalid_filename"),
            "Give a file name this filesystem accepts."
        );
        assert_eq!(
            path_fix(SaveTargetKind::Folder, "invalid_filename"),
            "Give a folder path this filesystem accepts."
        );
        assert_eq!(
            path_fix(SaveTargetKind::Folder, "permission_denied"),
            "Give a folder path in a parent folder this user can write."
        );
    }
}
