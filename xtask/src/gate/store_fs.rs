//! Shared filesystem, symlink-containment, atomic-write, validation, and wall-clock
//! helpers for Level 1 (`subblock_cache`) and Level 2 (`journal`) gate stores.
//!
//! Size: single cohesive concern — safe, cross-platform (including Windows) store
//! filesystem primitives shared across gate cache and journal modules.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous and reads wall time directly via SystemTime::now (ADR 0059); blocking-fs and Clock-handle bans target async/product crates (STYLE.md)"
)]

use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, bail, ensure};
use tempfile::NamedTempFile;

/// Verifies that `dir` is a real (non-symlink) directory contained strictly
/// inside `root` (with no symlink along any intermediate component relative to
/// `root` when `dir` is lexically beneath `root`), returning its canonical path.
pub(super) fn ensure_real_dir_under(root: &Path, dir: &Path) -> Result<PathBuf> {
    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing store root {}", root.display()))?;
    ensure_no_symlink_components(root, dir)?;
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("reading metadata of directory {}", dir.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlinked directory {} under {}",
        dir.display(),
        canonical_root.display()
    );
    ensure!(
        meta.file_type().is_dir(),
        "expected directory at {}, found non-directory",
        dir.display()
    );
    let canonical_dir = std::fs::canonicalize(dir)
        .with_context(|| format!("canonicalizing directory {}", dir.display()))?;
    ensure!(
        canonical_dir.starts_with(&canonical_root),
        "directory {} escapes store root {}",
        dir.display(),
        canonical_root.display()
    );
    Ok(canonical_dir)
}

/// Verifies that `file` is a real (non-symlink) regular file contained strictly
/// inside `root` (with no symlink along any intermediate component relative to
/// `root` when `file` is lexically beneath `root`), returning its canonical path.
pub(super) fn ensure_real_file_under(root: &Path, file: &Path) -> Result<PathBuf> {
    let canonical_root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing store root {}", root.display()))?;
    ensure_no_symlink_components(root, file)?;
    let meta = std::fs::symlink_metadata(file)
        .with_context(|| format!("reading metadata of file {}", file.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlinked file {} under {}",
        file.display(),
        canonical_root.display()
    );
    ensure!(
        meta.file_type().is_file(),
        "expected regular file at {}, found non-file",
        file.display()
    );
    let canonical_file = std::fs::canonicalize(file)
        .with_context(|| format!("canonicalizing file {}", file.display()))?;
    ensure!(
        canonical_file.starts_with(&canonical_root),
        "file {} escapes store root {}",
        file.display(),
        canonical_root.display()
    );
    Ok(canonical_file)
}

/// Verifies that `dir` itself is a real (non-symlink) directory and returns its
/// canonical path. Use [`ensure_real_dir_under`] whenever an enclosing store root
/// is known.
pub(super) fn ensure_real_dir(dir: &Path) -> Result<PathBuf> {
    let meta = std::fs::symlink_metadata(dir)
        .with_context(|| format!("reading metadata of directory {}", dir.display()))?;
    ensure!(
        !meta.file_type().is_symlink(),
        "refusing symlinked directory {}",
        dir.display()
    );
    ensure!(
        meta.file_type().is_dir(),
        "expected directory at {}, found non-directory",
        dir.display()
    );
    std::fs::canonicalize(dir)
        .with_context(|| format!("canonicalizing directory {}", dir.display()))
}

fn ensure_no_symlink_components(root: &Path, path: &Path) -> Result<()> {
    let Ok(rel) = path.strip_prefix(root) else {
        return Ok(());
    };
    let mut current = root.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                current.push(part);
                let meta = std::fs::symlink_metadata(&current)
                    .with_context(|| format!("reading metadata of {}", current.display()))?;
                ensure!(
                    !meta.file_type().is_symlink(),
                    "refusing symlink component {} under {}",
                    current.display(),
                    root.display()
                );
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                bail!("path {} escapes root {}", path.display(), root.display());
            }
        }
    }
    Ok(())
}

/// Walks `directory` collecting regular files while failing closed on any
/// symlink (reporting symlink escapes explicitly when pointing outside
/// `canonical_base` or dangling).
pub(super) fn collect_regular_files_checked(
    canonical_base: &Path,
    directory: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    for entry in std::fs::read_dir(directory)
        .with_context(|| format!("reading directory {}", directory.display()))?
    {
        let entry = entry.with_context(|| format!("reading entry in {}", directory.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("reading file type of {}", path.display()))?;
        if file_type.is_symlink() {
            match std::fs::canonicalize(&path) {
                Ok(target) if !target.starts_with(canonical_base) => {
                    bail!(
                        "cached artifact symlink {} escapes {} -> {}",
                        path.display(),
                        canonical_base.display(),
                        target.display()
                    );
                }
                Ok(_) => {
                    bail!(
                        "cached artifact symlink {} is not permitted inside {}",
                        path.display(),
                        canonical_base.display()
                    );
                }
                Err(error) => {
                    bail!(
                        "cached artifact symlink {} escapes or is dangling in {}: {error}",
                        path.display(),
                        canonical_base.display()
                    );
                }
            }
        }
        if file_type.is_dir() {
            collect_regular_files_checked(canonical_base, &path, out)?;
        } else if file_type.is_file() {
            let canonical_file = std::fs::canonicalize(&path)
                .with_context(|| format!("canonicalizing {}", path.display()))?;
            ensure!(
                canonical_file.starts_with(canonical_base),
                "cached artifact {} escapes {}",
                path.display(),
                canonical_base.display()
            );
            let rel = canonical_file
                .strip_prefix(canonical_base)
                .with_context(|| {
                    format!(
                        "stripping {} from {}",
                        canonical_base.display(),
                        canonical_file.display()
                    )
                })?;
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("/");
            out.push((rel_str, canonical_file));
        } else {
            bail!(
                "unsupported non-regular file {} inside {}",
                path.display(),
                canonical_base.display()
            );
        }
    }
    Ok(())
}

/// Copies all regular files from `src_dir` (rejecting symlinked `src_dir` and
/// any symlink inside it) into `dest_dir`, returning the number of copied files.
pub(super) fn copy_dir_files(src_dir: &Path, dest_dir: &Path) -> Result<usize> {
    let canonical_src = ensure_real_dir(src_dir)?;
    copy_checked_dir_files(&canonical_src, dest_dir)
}

/// Copies all regular files from `src_dir`, verifying `src_dir` is a real
/// non-symlink directory contained under `root`, into `dest_dir`.
pub(super) fn copy_dir_files_under(root: &Path, src_dir: &Path, dest_dir: &Path) -> Result<usize> {
    let canonical_src = ensure_real_dir_under(root, src_dir)?;
    copy_checked_dir_files(&canonical_src, dest_dir)
}

fn copy_checked_dir_files(canonical_src: &Path, dest_dir: &Path) -> Result<usize> {
    let mut files = Vec::new();
    collect_regular_files_checked(canonical_src, canonical_src, &mut files)?;
    files.sort_by(|(a, _), (b, _)| a.cmp(b));
    if !files.is_empty() {
        std::fs::create_dir_all(dest_dir)
            .with_context(|| format!("creating {}", dest_dir.display()))?;
    }
    for (rel, full) in &files {
        let dst = dest_dir.join(rel);
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::copy(full, &dst)
            .with_context(|| format!("copying {} -> {}", full.display(), dst.display()))?;
    }
    Ok(files.len())
}

/// Atomically writes `bytes` to `dest` via `NamedTempFile::persist`, which
/// safely replaces existing files on both Unix and Windows.
pub(super) fn atomic_write_file(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .context("atomic write target must have a parent directory")?;
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    let mut tmp = NamedTempFile::new_in(parent)
        .with_context(|| format!("creating temporary file in {}", parent.display()))?;
    tmp.write_all(bytes)
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("writing temporary file for {}", dest.display()))?;
    tmp.persist(dest)
        .map_err(|error| error.error)
        .with_context(|| format!("persisting temporary file to {}", dest.display()))?;
    Ok(())
}

/// Validates a gate step name across both Level 1 cache and Level 2 journal
/// stores (non-empty, `<= 64` bytes, no control/whitespace/slashes/`..`).
pub(super) fn validate_step(step: &str) -> Result<()> {
    ensure!(
        !step.is_empty()
            && step.len() <= 64
            && !step.contains("..")
            && !step.bytes().any(|b| b.is_ascii_control()
                || b.is_ascii_whitespace()
                || b == b'/'
                || b == b'\\'),
        "invalid gate step name {step:?}"
    );
    Ok(())
}

/// Current Unix timestamp in seconds, falling back to `0` if the system clock
/// precedes `UNIX_EPOCH` (never `u64::MAX`, which would trigger mass GC eviction).
pub(super) fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}
