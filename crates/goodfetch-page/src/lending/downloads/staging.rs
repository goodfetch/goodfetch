//! Contained staging filesystem operations and cleanup for a Lent page's
//! Run-owned downloads (ADRs 0089 and 0116; #806).

use std::io;
use std::path::{Component, Path, PathBuf};

pub(super) fn sanitize_dir_segment(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "lend".to_owned()
    } else {
        cleaned
    }
}

pub(super) fn is_safe_staging_filename(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\', '\0']) {
        return false;
    }
    let mut components = Path::new(name).components();
    matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(segment)), None) if segment == name
    )
}

#[expect(
    clippy::disallowed_methods,
    reason = "called inside RunIdentity's blocking policy"
)]
pub(super) fn create_staging_dir(dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dir)
}

#[expect(
    clippy::disallowed_methods,
    reason = "called inside RunIdentity's blocking policy"
)]
pub(super) fn open_contained_staging_file(
    staging_dir: &Path,
    guid: &str,
    reported_file_path: Option<&str>,
) -> io::Result<(PathBuf, std::fs::File)> {
    if !is_safe_staging_filename(guid) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "download guid is not a single filename",
        ));
    }
    let canonical_root = std::fs::canonicalize(staging_dir)?;
    let primary = staging_dir.join(guid);
    let candidate = if std::fs::symlink_metadata(&primary).is_ok() {
        primary
    } else if let Some(reported) = reported_file_path {
        PathBuf::from(reported)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "staged download file was not found",
        ));
    };

    let meta = std::fs::symlink_metadata(&candidate)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "staged download path must be a regular file inside the staging directory",
        ));
    }
    let canonical_file = std::fs::canonicalize(&candidate)?;
    if !canonical_file.starts_with(&canonical_root) || canonical_file == canonical_root {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "staged download path escapes the Run staging directory",
        ));
    }
    let file = std::fs::File::open(&canonical_file)?;
    Ok((canonical_file, file))
}

pub(super) fn remove_contained_regular_file(staging_dir: &Path, candidate: &Path) {
    let Ok(canonical_root) = std::fs::canonicalize(staging_dir) else {
        return;
    };
    let Ok(meta) = std::fs::symlink_metadata(candidate) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return;
    }
    let Ok(canonical_file) = std::fs::canonicalize(candidate) else {
        return;
    };
    if !canonical_file.starts_with(&canonical_root) || canonical_file == canonical_root {
        return;
    }
    remove_if_present(&canonical_file);
}

pub(super) fn cleanup_staged_download(
    staging_dir: &Path,
    guid: &str,
    reported_path: Option<&str>,
    last_path: Option<&str>,
) {
    if is_safe_staging_filename(guid) {
        remove_contained_regular_file(staging_dir, &staging_dir.join(guid));
        remove_contained_regular_file(staging_dir, &staging_dir.join(format!("{guid}.crdownload")));
    }
    for path_str in [reported_path, last_path].into_iter().flatten() {
        let path = Path::new(path_str);
        remove_contained_regular_file(staging_dir, path);
        if !path_str.ends_with(".crdownload") {
            remove_contained_regular_file(
                staging_dir,
                Path::new(&format!("{path_str}.crdownload")),
            );
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "called inside RunIdentity's blocking policy"
)]
pub(super) fn cleanup_staging_dir(
    staging_dir: &Path,
    remaining_in_flight: &[(String, Option<String>)],
) {
    for (guid, last_path) in remaining_in_flight {
        cleanup_staged_download(staging_dir, guid, None, last_path.as_deref());
    }
    if let Ok(canonical_root) = std::fs::canonicalize(staging_dir)
        && let Ok(entries) = std::fs::read_dir(&canonical_root)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = std::fs::symlink_metadata(&path)
                && (meta.file_type().is_file() || meta.file_type().is_symlink())
            {
                // `remove_file` unlinks a symlink entry itself without ever
                // following or modifying its target outside `staging_dir`.
                remove_if_present(&path);
            }
        }
    }
    remove_empty_dir(staging_dir);
    if let Some(parent) = staging_dir.parent() {
        remove_empty_dir(parent);
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "called inside RunIdentity's blocking policy"
)]
pub(super) fn remove_if_present(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::debug!(path = %path.display(), %error, "could not remove lent download staging file");
        }
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "called inside RunIdentity's blocking policy"
)]
fn remove_empty_dir(dir: &Path) {
    let _ = std::fs::remove_dir(dir);
}
