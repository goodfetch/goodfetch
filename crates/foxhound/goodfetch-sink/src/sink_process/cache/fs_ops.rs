//! Symlink-free containment checks, private directory creation, `O_NOFOLLOW`
//! file reads, and atomic file persistence for [`super::SinkProcessCache`]
//! (ADRs 0026 and 0067).

use std::fs::{self, File, OpenOptions};
#[cfg(any(windows, test))]
use std::io::Read as _;
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::Ordering;
#[cfg(windows)]
use std::time::Duration;

use super::super::SinkProcessError;

/// Maximum retries when allocating a unique temporary filename or work dir.
const MAX_UNIQUE_ATTEMPTS: usize = 32;

#[expect(
    clippy::disallowed_types,
    reason = "monotonic temp-file and work-dir suffix counter never participates in lock ordering (ADR 0060)"
)]
static UNIQUE_PATH_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub(super) fn invalid_path_error(
    context: impl Into<String>,
    message: &'static str,
) -> SinkProcessError {
    SinkProcessError::Io {
        context: context.into(),
        source: io::Error::new(io::ErrorKind::InvalidInput, message),
    }
}

pub(super) fn validate_no_parent_dir(path: &Path, label: &str) -> Result<(), SinkProcessError> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(invalid_path_error(
            format!("validating {label} `{}`", path.display()),
            "refusing path containing parent-directory (`..`) traversal",
        ));
    }
    Ok(())
}

fn is_safe_segment(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".." && !segment.contains(['/', '\\', '\0'])
}

fn verify_dir_no_symlink(dir: &Path) -> Result<(), SinkProcessError> {
    let meta = fs::symlink_metadata(dir).map_err(|source| SinkProcessError::Io {
        context: format!("inspecting directory `{}`", dir.display()),
        source,
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(invalid_path_error(
            format!("inspecting directory `{}`", dir.display()),
            "refusing symlink or non-directory in sink process cache",
        ));
    }
    Ok(())
}

pub(super) fn verify_existing_cache_ancestors(
    cache_root: &Path,
    target: &Path,
) -> Result<(), SinkProcessError> {
    validate_no_parent_dir(cache_root, "sink process cache root")?;
    validate_no_parent_dir(target, "sink process cache entry")?;
    let rel = target.strip_prefix(cache_root).map_err(|_| {
        invalid_path_error(
            format!(
                "checking cache containment of `{}` under `{}`",
                target.display(),
                cache_root.display()
            ),
            "path escapes sink process cache root",
        )
    })?;

    match fs::symlink_metadata(cache_root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(SinkProcessError::Io {
                context: format!("inspecting cache root `{}`", cache_root.display()),
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(invalid_path_error(
                    format!("inspecting cache root `{}`", cache_root.display()),
                    "refusing symlink or non-directory cache root",
                ));
            }
        }
    }

    let mut cur = cache_root.to_path_buf();
    let Some(rel_parent) = rel.parent() else {
        return Ok(());
    };
    for comp in rel_parent.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("inspecting cache ancestor `{}`", cur.display()),
                    source,
                });
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                    return Err(invalid_path_error(
                        format!("inspecting cache ancestor `{}`", cur.display()),
                        "refusing symlink or non-directory in sink process cache",
                    ));
                }
            }
        }
    }
    Ok(())
}

enum ContainmentError {
    #[cfg(windows)]
    Retryable(SinkProcessError),
    Fatal(SinkProcessError),
}

#[cfg(any(windows, test))]
pub(in crate::sink_process) fn is_windows_ntfs_deleted_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let bytes = raw.as_bytes();
    let has_windows_root = raw.starts_with(r"\\?\")
        || raw.starts_with(r"\\.\")
        || (bytes.len() >= 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && matches!(bytes[2], b'\\' | b'/'));
    if !has_windows_root {
        return false;
    }

    let mut saw_extend = false;
    let mut saw_deleted = false;
    for part in raw.split(['\\', '/']).filter(|part| !part.is_empty()) {
        if saw_deleted {
            return true;
        }
        if saw_extend && part.eq_ignore_ascii_case("$Deleted") {
            saw_deleted = true;
        } else {
            saw_extend = part.eq_ignore_ascii_case("$Extend");
        }
    }
    false
}

#[cfg(any(windows, test))]
pub(in crate::sink_process) fn is_windows_transient_verify_error(error: &io::Error) -> bool {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND)
        || is_windows_transient_rename_error(error)
}

#[cfg(windows)]
fn windows_retry_backoff(attempt: usize) -> Duration {
    let delay_ms = 5_u64
        .saturating_add(u64::try_from(attempt).unwrap_or(0) * 5)
        .min(25);
    Duration::from_millis(delay_ms)
}

fn classify_windows_verify_io_error(context: String, source: io::Error) -> ContainmentError {
    #[cfg(windows)]
    if is_windows_transient_verify_error(&source) {
        return ContainmentError::Retryable(SinkProcessError::Io { context, source });
    }
    ContainmentError::Fatal(SinkProcessError::Io { context, source })
}

fn verify_contained_file_once(cache_root: &Path, path: &Path) -> Result<(), ContainmentError> {
    validate_no_parent_dir(cache_root, "sink process cache root")
        .map_err(ContainmentError::Fatal)?;
    validate_no_parent_dir(path, "cached sink process path").map_err(ContainmentError::Fatal)?;
    verify_dir_no_symlink(cache_root).map_err(ContainmentError::Fatal)?;

    let rel = path.strip_prefix(cache_root).map_err(|_| {
        ContainmentError::Fatal(invalid_path_error(
            format!(
                "checking cache containment of `{}` under `{}`",
                path.display(),
                cache_root.display()
            ),
            "cached sink process path escapes cache root",
        ))
    })?;

    let mut cur = cache_root.to_path_buf();
    if let Some(rel_parent) = rel.parent() {
        for comp in rel_parent.components() {
            cur.push(comp);
            verify_dir_no_symlink(&cur).map_err(ContainmentError::Fatal)?;
        }
    }

    let meta = fs::symlink_metadata(path).map_err(|source| {
        classify_windows_verify_io_error(
            format!("inspecting cached file `{}`", path.display()),
            source,
        )
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(ContainmentError::Fatal(invalid_path_error(
            format!("inspecting cached file `{}`", path.display()),
            "refusing symlink or non-regular file in sink process cache",
        )));
    }

    let canon_root = fs::canonicalize(cache_root).map_err(|source| {
        ContainmentError::Fatal(SinkProcessError::Io {
            context: format!("canonicalizing cache root `{}`", cache_root.display()),
            source,
        })
    })?;
    let canon_path = fs::canonicalize(path).map_err(|source| {
        classify_windows_verify_io_error(
            format!("canonicalizing cached file `{}`", path.display()),
            source,
        )
    })?;
    if !canon_path.starts_with(&canon_root) {
        let err = invalid_path_error(
            format!(
                "checking canonical containment of `{}` under `{}`",
                canon_path.display(),
                canon_root.display()
            ),
            "canonical cached file path escapes cache root",
        );
        #[cfg(windows)]
        if is_windows_ntfs_deleted_path(&canon_path) {
            return Err(ContainmentError::Retryable(err));
        }
        return Err(ContainmentError::Fatal(err));
    }
    Ok(())
}

#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "bounded retry for Windows NTFS POSIX-rename verification race runs on blocking threads"
)]
pub(super) fn verify_contained_file(
    cache_root: &Path,
    path: &Path,
) -> Result<(), SinkProcessError> {
    const MAX_VERIFY_ATTEMPTS: usize = 20;

    let mut attempt = 0usize;
    loop {
        match verify_contained_file_once(cache_root, path) {
            Ok(()) => return Ok(()),
            Err(ContainmentError::Retryable(err)) => {
                if attempt + 1 >= MAX_VERIFY_ATTEMPTS {
                    return Err(err);
                }
                std::thread::sleep(windows_retry_backoff(attempt));
                attempt += 1;
            }
            Err(ContainmentError::Fatal(err)) => return Err(err),
        }
    }
}

#[cfg(not(windows))]
pub(super) fn verify_contained_file(
    cache_root: &Path,
    path: &Path,
) -> Result<(), SinkProcessError> {
    verify_contained_file_once(cache_root, path).map_err(|ContainmentError::Fatal(err)| err)
}

#[expect(
    clippy::disallowed_methods,
    reason = "creating private cache directories runs on blocking threads"
)]
pub(super) fn create_private_cache_dirs(
    root: &Path,
    segments: &[&str],
) -> Result<PathBuf, SinkProcessError> {
    validate_no_parent_dir(root, "sink process cache root")?;
    match fs::symlink_metadata(root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(root).map_err(|source| SinkProcessError::Io {
                context: format!("creating sink process cache root `{}`", root.display()),
                source,
            })?;
            set_mode(root, 0o700)?;
        }
        Err(source) => {
            return Err(SinkProcessError::Io {
                context: format!("inspecting sink process cache root `{}`", root.display()),
                source,
            });
        }
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                return Err(invalid_path_error(
                    format!("inspecting sink process cache root `{}`", root.display()),
                    "refusing symlink or non-directory cache root",
                ));
            }
            set_mode(root, 0o700)?;
        }
    }

    let mut cur = root.to_path_buf();
    for seg in segments {
        if !is_safe_segment(seg) {
            return Err(invalid_path_error(
                format!("creating cache segment `{seg}`"),
                "unsafe path segment in sink process cache",
            ));
        }
        cur.push(seg);
        create_private_dir_step(&cur)?;
    }
    Ok(cur)
}

#[cfg_attr(
    not(unix),
    expect(
        clippy::disallowed_methods,
        reason = "creating private directory runs on blocking threads"
    )
)]
fn create_private_dir_step(dir: &Path) -> Result<(), SinkProcessError> {
    #[cfg(unix)]
    let res = {
        use std::os::unix::fs::DirBuilderExt as _;
        fs::DirBuilder::new().mode(0o700).create(dir)
    };
    #[cfg(not(unix))]
    let res = fs::create_dir(dir);

    match res {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(source) => {
            return Err(SinkProcessError::Io {
                context: format!("creating sink process cache dir `{}`", dir.display()),
                source,
            });
        }
    }
    verify_dir_no_symlink(dir)?;
    set_mode(dir, 0o700)
}

#[cfg_attr(
    not(unix),
    expect(
        clippy::disallowed_methods,
        reason = "creating private work directory runs on blocking threads"
    )
)]
pub(in crate::sink_process) fn create_private_work_dir(
    cache_root: &Path,
) -> Result<PathBuf, SinkProcessError> {
    let work_base = create_private_cache_dirs(cache_root, &[".work"])?;
    for _ in 0..MAX_UNIQUE_ATTEMPTS {
        let seq = UNIQUE_PATH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = work_base.join(format!("proc-{}-{seq}", std::process::id()));
        #[cfg(unix)]
        let res = {
            use std::os::unix::fs::DirBuilderExt as _;
            fs::DirBuilder::new().mode(0o700).create(&dir)
        };
        #[cfg(not(unix))]
        let res = fs::create_dir(&dir);

        match res {
            Ok(()) => {
                set_mode(&dir, 0o700)?;
                return Ok(dir);
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("creating sink process work dir `{}`", dir.display()),
                    source,
                });
            }
        }
    }
    Err(SinkProcessError::Io {
        context: format!(
            "allocating unique sink process work dir under `{}`",
            work_base.display()
        ),
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted unique work directory attempts",
        ),
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "O_NOFOLLOW binary read runs on blocking threads"
)]
pub(super) fn open_regular_nofollow(path: &Path, context: &str) -> Result<File, SinkProcessError> {
    let meta = fs::symlink_metadata(path).map_err(|source| SinkProcessError::Io {
        context: context.to_owned(),
        source,
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(invalid_path_error(
            context,
            "refusing symlink or non-regular file",
        ));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).map_err(|source| SinkProcessError::Io {
        context: context.to_owned(),
        source,
    })?;
    let opened_meta = file.metadata().map_err(|source| SinkProcessError::Io {
        context: context.to_owned(),
        source,
    })?;
    if !opened_meta.is_file() {
        return Err(invalid_path_error(
            context,
            "opened descriptor is not a regular file",
        ));
    }
    Ok(file)
}

#[expect(
    clippy::disallowed_methods,
    reason = "atomic cache file write runs on blocking threads"
)]
pub(super) fn write_atomic_file(
    parent: &Path,
    target: &Path,
    prefix: &str,
    bytes: &[u8],
    mode: u32,
) -> Result<(), SinkProcessError> {
    #[cfg(not(unix))]
    let _ = mode;
    if let Ok(meta) = fs::symlink_metadata(target)
        && (meta.file_type().is_symlink() || !meta.file_type().is_file())
    {
        return Err(invalid_path_error(
            format!("writing `{}`", target.display()),
            "refusing to overwrite symlink or non-regular file in cache",
        ));
    }

    let mut created: Option<(PathBuf, File)> = None;
    for _ in 0..MAX_UNIQUE_ATTEMPTS {
        let seq = UNIQUE_PATH_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp = parent.join(format!(".{prefix}.tmp.{}.{seq}", std::process::id()));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(mode);
        }
        match opts.open(&tmp) {
            Ok(file) => {
                created = Some((tmp, file));
                break;
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("creating temporary cache file `{}`", tmp.display()),
                    source,
                });
            }
        }
    }

    let Some((tmp, mut file)) = created else {
        return Err(SinkProcessError::Io {
            context: format!("creating temporary cache file in `{}`", parent.display()),
            source: io::Error::new(
                io::ErrorKind::AlreadyExists,
                "exhausted unique temporary cache filename attempts",
            ),
        });
    };

    let write_res = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    })();
    drop(file);

    if let Err(source) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(SinkProcessError::Io {
            context: format!("writing temporary cache file `{}`", tmp.display()),
            source,
        });
    }

    rename_atomic_file(&tmp, target, bytes)?;
    goodfetch_saved_file::sync_folder(parent).map_err(|source| SinkProcessError::Io {
        context: format!("syncing cache directory `{}`", parent.display()),
        source,
    })
}

#[cfg(any(windows, test))]
pub(in crate::sink_process) fn is_windows_transient_rename_error(error: &io::Error) -> bool {
    const ERROR_ACCESS_DENIED: i32 = 5;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    error.kind() == io::ErrorKind::PermissionDenied
        || matches!(
            error.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        )
}

#[cfg(any(windows, test))]
pub(in crate::sink_process) fn target_matches_regular_bytes(
    target: &Path,
    expected: &[u8],
) -> Result<bool, SinkProcessError> {
    let context = format!("verifying existing cache file `{}`", target.display());
    let meta = match fs::symlink_metadata(target) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) if is_windows_transient_rename_error(&err) => return Ok(false),
        Err(source) => return Err(SinkProcessError::Io { context, source }),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(invalid_path_error(
            format!("writing `{}`", target.display()),
            "refusing to overwrite symlink or non-regular file in cache",
        ));
    }
    let expected_len = u64::try_from(expected.len()).unwrap_or(u64::MAX);
    if meta.len() != expected_len {
        return Ok(false);
    }
    let file = match open_regular_nofollow(target, &context) {
        Ok(file) => file,
        Err(SinkProcessError::Io { source, .. })
            if source.kind() == io::ErrorKind::NotFound
                || is_windows_transient_rename_error(&source) =>
        {
            return Ok(false);
        }
        Err(err) => return Err(err),
    };
    let mut existing = Vec::with_capacity(expected.len());
    match file
        .take(expected_len.saturating_add(1))
        .read_to_end(&mut existing)
    {
        Ok(_) => Ok(existing.as_slice() == expected),
        Err(err) if is_windows_transient_rename_error(&err) => Ok(false),
        Err(source) => Err(SinkProcessError::Io { context, source }),
    }
}

#[cfg(windows)]
#[expect(
    clippy::disallowed_methods,
    reason = "bounded retry for Windows NTFS sharing/rename contention runs on blocking threads"
)]
fn rename_atomic_file(tmp: &Path, target: &Path, bytes: &[u8]) -> Result<(), SinkProcessError> {
    const MAX_RENAME_ATTEMPTS: usize = 20;

    let mut last_error = None;
    for attempt in 0..MAX_RENAME_ATTEMPTS {
        // Avoid unnecessary NTFS POSIX-semantics unlinks when another thread
        // already installed identical regular-file bytes at `target`.
        match target_matches_regular_bytes(target, bytes) {
            Ok(true) => {
                let _ = fs::remove_file(tmp);
                return Ok(());
            }
            Ok(false) => {}
            Err(err) => {
                let _ = fs::remove_file(tmp);
                return Err(err);
            }
        }
        match fs::rename(tmp, target) {
            Ok(()) => return Ok(()),
            Err(source) if is_windows_transient_rename_error(&source) => {
                last_error = Some(source);
                if attempt + 1 < MAX_RENAME_ATTEMPTS {
                    std::thread::sleep(windows_retry_backoff(attempt));
                }
            }
            Err(source) => {
                let _ = fs::remove_file(tmp);
                return Err(SinkProcessError::Io {
                    context: format!(
                        "atomically moving `{}` into `{}`",
                        tmp.display(),
                        target.display()
                    ),
                    source,
                });
            }
        }
    }

    match target_matches_regular_bytes(target, bytes) {
        Ok(true) => {
            let _ = fs::remove_file(tmp);
            return Ok(());
        }
        Ok(false) => {}
        Err(err) => {
            let _ = fs::remove_file(tmp);
            return Err(err);
        }
    }

    let _ = fs::remove_file(tmp);
    let source = last_error.unwrap_or_else(|| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "exhausted atomic rename retry attempts",
        )
    });
    Err(SinkProcessError::Io {
        context: format!(
            "atomically moving `{}` into `{}`",
            tmp.display(),
            target.display()
        ),
        source,
    })
}

#[cfg(not(windows))]
#[expect(
    clippy::disallowed_methods,
    reason = "atomic cache file rename runs on blocking threads"
)]
fn rename_atomic_file(tmp: &Path, target: &Path, _bytes: &[u8]) -> Result<(), SinkProcessError> {
    if let Err(source) = fs::rename(tmp, target) {
        let _ = fs::remove_file(tmp);
        return Err(SinkProcessError::Io {
            context: format!(
                "atomically moving `{}` into `{}`",
                tmp.display(),
                target.display()
            ),
            source,
        });
    }
    Ok(())
}

pub(super) fn find_search_candidate(
    search_dirs: &[PathBuf],
    filename: &str,
) -> Result<Option<PathBuf>, SinkProcessError> {
    for dir in search_dirs {
        let candidate = dir.join(filename);
        match fs::symlink_metadata(&candidate) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(source) => {
                return Err(SinkProcessError::Io {
                    context: format!("inspecting search candidate `{}`", candidate.display()),
                    source,
                });
            }
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(invalid_path_error(
                        format!("inspecting search candidate `{}`", candidate.display()),
                        "refusing symlink or non-regular sink process candidate",
                    ));
                }
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> Result<(), SinkProcessError> {
    use std::os::unix::fs::PermissionsExt as _;
    let perms = fs::Permissions::from_mode(mode);
    fs::set_permissions(path, perms).map_err(|source| SinkProcessError::Io {
        context: format!("chmod 0{mode:o} on `{}`", path.display()),
        source,
    })
}

#[cfg(not(unix))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the fallible `#[cfg(unix)] set_mode` signature"
)]
fn set_mode(_path: &Path, _mode: u32) -> Result<(), SinkProcessError> {
    Ok(())
}
