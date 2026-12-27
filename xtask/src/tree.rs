//! The repository's own files, and which folders a walk of the repository
//! never enters: version control, build outputs, installed packages and
//! caches wherever they are, and the frozen `rnd/` archive (ADR 0032) and
//! agents' `.claude/` folder at the root. Every check that walks the
//! repository skips them through [`never_entered`] or [`generated`], and
//! decides alone whether it enters hidden folders, fixtures (samples the
//! checks run on purpose) and the proofs. [`files`] enters none of those.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

/// Strips Windows' `\\?\` verbatim prefix (`\\?\C:\...` -> `C:\...`,
/// `\\?\UNC\server\share` -> `\\server\share`) so canonicalized paths match
/// ordinary paths from `cargo metadata`, `git`, and `tempfile`.
pub(crate) fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = text.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path
    }
}

/// Canonicalizes `path` (resolving symlinks and Windows 8.3 short paths such as
/// `RUNNER~1`) and strips Windows' `\\?\` verbatim prefix. When `path` does not
/// exist yet, canonicalizes its nearest existing ancestor and resolves the tail
/// (including `.` and `..` components).
pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return strip_verbatim_prefix(canonical);
    }
    let mut missing = Vec::new();
    let mut current = path;
    while let Some(parent) = current.parent() {
        if let Some(component) = current.components().next_back() {
            missing.push(component.as_os_str().to_os_string());
        }
        if let Ok(canonical) = std::fs::canonicalize(parent) {
            let mut base = strip_verbatim_prefix(canonical);
            for part in missing.into_iter().rev() {
                if part == "." {
                    continue;
                }
                if part == ".." {
                    base.pop();
                } else {
                    base.push(part);
                }
            }
            return base;
        }
        current = parent;
    }
    strip_verbatim_prefix(path.to_path_buf())
}

/// Strips `root` from `path`, trying direct `strip_prefix` first and falling
/// back to comparing both sides after [`normalize_path`] so Windows 8.3 short
/// paths (`RUNNER~1`) and `\\?\` verbatim prefixes never break prefix checks.
pub(crate) fn strip_normalized_prefix(root: &Path, path: &Path) -> Option<PathBuf> {
    if let Ok(rel) = path.strip_prefix(root) {
        return Some(rel.to_path_buf());
    }
    let norm_root = normalize_path(root);
    let norm_path = normalize_path(path);
    norm_path
        .strip_prefix(&norm_root)
        .ok()
        .map(Path::to_path_buf)
}

/// Renders `path` with forward slashes `/` on every OS.
pub(crate) fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Folders no walk enters, wherever they are: version control, build
/// outputs, installed packages and caches.
const GENERATED: [&str; 6] = [
    ".git",
    "target",
    "node_modules",
    ".venv",
    "__pycache__",
    "dist",
];

/// Folders under the root no walk enters: the frozen R&D archive (ADR
/// 0032), and agents' worktrees and notes.
const FROM_ROOT: [&str; 2] = ["rnd", ".claude"];

/// The name of the folders of samples the checks run on purpose.
pub(crate) const FIXTURES: &str = "fixtures";

/// The static checks' proofs (`just proofs`), from the root: every file in
/// it is a fixture.
pub(crate) const PROOFS: &str = "ci/proofs";

/// Internal `docs/` directories excluded from Docusaurus publishing: the
/// decisions, the agents' configuration, and `TESTING.md`'s sections (#4387).
pub(crate) const UNPUBLISHED_DOCS_FOLDERS: [&str; 3] =
    ["docs/adr/", "docs/agents/", "docs/testing/"];

/// The protocol crate's folder of the files `xtask codegen` writes, from
/// the root, as a literal `concat!` extends into a file's path.
macro_rules! protocol_generated {
    () => {
        "crates/goodfetch-protocol/generated"
    };
}

/// The protocol crate's folder of the files `xtask codegen` writes, from
/// the root.
pub(crate) const PROTOCOL_GENERATED: &str = protocol_generated!();

/// The committed JSON Schema bundle, from the root, which `xtask codegen`
/// writes and the checks read (ADR 0038).
pub(crate) const BUNDLE: &str = concat!(protocol_generated!(), "/bundle.json");

/// The committed catalog file, from the root, which `xtask codegen` writes
/// and the checks read (ADR 0038).
pub(crate) const CATALOG: &str = concat!(protocol_generated!(), "/catalog.json");

/// The committed published Operation catalog file, from the root, which
/// `xtask codegen` writes and every release attaches to its GitHub Release
/// (ADRs 0030, 0032 and 0095; issue 1662).
pub(crate) const PUBLISHED_CATALOG: &str =
    concat!(protocol_generated!(), "/goodfetch-catalog.json");

/// The plugin protocol's types on their own, from the bundle's `plugin`, for
/// Plugin authors (ADR 0033), from the root.
pub(crate) const PLUGIN_PROTOCOL_SCHEMA: &str =
    concat!(protocol_generated!(), "/plugin-protocol.schema.json");

/// The schema of a Plugin's manifest, `goodfetch-plugin.json`, on its own,
/// from the root.
pub(crate) const PLUGIN_MANIFEST_SCHEMA: &str =
    concat!(protocol_generated!(), "/plugin-manifest.schema.json");

/// Whether no walk enters a folder named `name`, wherever it lies: for a
/// walk of a folder whose path from the root it does not follow.
pub(crate) fn generated(name: &str) -> bool {
    GENERATED.contains(&name)
}

/// Whether no walk of the repository enters the folder at `relative`, its
/// `/`-separated path from the root.
pub(crate) fn never_entered(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    generated(name) || FROM_ROOT.contains(&relative)
}

/// Whether a folder named `name` is hidden: a dot-folder.
pub(crate) fn hidden(name: &str) -> bool {
    name.starts_with('.')
}

/// Every file under `folder` (relative to `root`), as sorted `/`-separated
/// paths relative to `root`; nothing when `folder` does not exist.
pub(crate) fn files(root: &Path, folder: &str) -> Result<Vec<String>> {
    walked(root, folder, None, false)
}

/// Whether `path` is a hand-written `.rs` source file outside generated and
/// fixture trees, suitable for workspace AST policy scans.
pub(crate) fn is_scannable_rust(path: &str) -> bool {
    Path::new(path).extension().is_some_and(|ext| ext == "rs")
        && !path.contains("/generated/")
        && !path.contains("/tests/it/fixtures/")
        && !path.contains("/tests/fixtures/")
}

/// Walks every existing folder in `scan_roots` under `root`, reads each file
/// accepted by `should_scan`, and invokes `visit(path, source)`.
pub(crate) fn visit_sources(
    root: &Path,
    scan_roots: &[&str],
    should_scan: impl Fn(&str) -> bool,
    mut visit: impl FnMut(&str, &str) -> Result<()>,
) -> Result<()> {
    for &scan_root in scan_roots {
        if !root.join(scan_root).is_dir() {
            continue;
        }
        for path in files(root, scan_root)? {
            if !should_scan(&path) {
                continue;
            }
            let source = std::fs::read_to_string(root.join(&path))
                .with_context(|| format!("reading {path}"))?;
            visit(&path, &source)?;
        }
    }
    Ok(())
}

/// Every file of the repository at `root` that a walk may enter: in hidden
/// folders (`.cargo/`, `.config/`, `.github/`) and fixtures folders too, for
/// a search of what may name a file, which must miss no reader.
pub(crate) fn every_file(root: &Path) -> Result<Vec<String>> {
    walked(root, "", Some(&[]), true)
}

/// Every file under `folder` as [`files`] gives them, fixtures folders
/// included but those at the paths `except` names, such as a check's own
/// case files: a check of what a test may import reads a fixture module too.
pub(crate) fn files_with_fixtures(
    root: &Path,
    folder: &str,
    except: &[&str],
) -> Result<Vec<String>> {
    walked(root, folder, Some(except), false)
}

fn walked(
    root: &Path,
    folder: &str,
    fixtures: Option<&[&str]>,
    hidden_too: bool,
) -> Result<Vec<String>> {
    let mut files = Vec::new();
    let start = root.join(folder);
    if start.is_dir() {
        walk(root, &start, (fixtures, hidden_too), &mut files)?;
    }
    files.sort();
    Ok(files)
}

/// Walks `folder`; `fixtures` enters fixtures folders but those it names
/// (paths from `root`), and `None` enters none; `hidden_too` enters hidden
/// folders, those no walk enters still left out.
fn walk(
    root: &Path,
    folder: &Path,
    (fixtures, hidden_too): (Option<&[&str]>, bool),
    files: &mut Vec<String>,
) -> Result<()> {
    for entry in
        std::fs::read_dir(folder).with_context(|| format!("reading {}", folder.display()))?
    {
        let entry = entry.with_context(|| format!("reading {}", folder.display()))?;
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let kind = entry
            .file_type()
            .with_context(|| format!("reading {}", path.display()))?;
        if kind.is_dir() {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let skipped_fixtures = name == FIXTURES
                && fixtures.is_none_or(|except| except.contains(&relative.as_str()));
            let skipped_hidden = hidden(&name) && !hidden_too;
            if !(skipped_hidden || never_entered(&relative) || skipped_fixtures) {
                walk(root, &path, (fixtures, hidden_too), files)?;
            }
        } else if kind.is_file() {
            let relative = path.strip_prefix(root).unwrap_or(&path);
            files.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_verbatim_prefix_removes_windows_extended_and_unc_prefixes() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\runneradmin\repo")),
            PathBuf::from(r"C:\Users\runneradmin\repo")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\UNC\server\share\repo")),
            PathBuf::from(r"\\server\share\repo")
        );
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from("/tmp/repo")),
            PathBuf::from("/tmp/repo")
        );
    }

    #[test]
    fn strip_normalized_prefix_handles_nonexistent_leaf_and_slashes() {
        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("crates/demo/Cargo.toml");
        let rel = strip_normalized_prefix(dir.path(), &nested).unwrap();
        assert_eq!(slashed(&rel), "crates/demo/Cargo.toml");
    }

    #[test]
    fn normalize_path_resolves_parent_dir_in_nonexistent_tail() {
        let dir = tempfile::tempdir().unwrap();
        let base = normalize_path(dir.path());
        let nested = dir.path().join("missing_a/../missing_b/file.rs");
        assert_eq!(normalize_path(&nested), base.join("missing_b/file.rs"));
        let escaped = dir.path().join("missing_a/../../outside.rs");
        assert_eq!(
            normalize_path(&escaped),
            base.parent().unwrap().join("outside.rs")
        );
    }
}
