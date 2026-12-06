//! Immutable per-`HEAD` on-disk cache for the four test runners' listings
//! (`GE3`, #4381).
//!
//! Entries live outside the working tree under `<CARGO_TARGET_DIR>/listing-cache/<head-sha>/`
//! (when `CARGO_TARGET_DIR` is set and outside `<root>`) or
//! `<git-common-dir>/goodfetch-listing-cache/<head-sha>/<key-sha256>.bin`
//! (with optional pytest marker metadata beside them as `.markers.json`) so
//! synthetic test repositories without `/target` in `.gitignore` are never
//! dirtied. Entries are only read or written when `<root>` is a clean git
//! worktree with no uncommitted or untracked changes. Every runner option,
//! effective collection-affecting environment variable, and generated input
//! file (`target/docs-samples/manifest.json`, optional filter/pages files) is
//! folded into the SHA-256 key so distinct runner invocations never alias.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest as _, Sha256};

use crate::git;

use super::{ListingOptions, Runner};

const CACHE_SCHEMA_VERSION: &str = "goodfetch-listing-cache-v1";
const TARGET_CACHE_SUBDIR: &str = "listing-cache";
const GIT_COMMON_CACHE_SUBDIR: &str = "goodfetch-listing-cache";
const MAX_KEPT_HEADS: usize = 8;

/// Verified clean-worktree `HEAD` cache context for a single workspace root.
#[derive(Clone, Debug)]
pub(crate) struct CleanHeadCache {
    head_sha: String,
    canonical_root: PathBuf,
    cache_dir: PathBuf,
}

impl CleanHeadCache {
    /// Probes `root` for a clean git worktree with a valid `HEAD`. Returns
    /// `None` when `GOODFETCH_GATE_RUNTIME_LISTING_CACHE=0`, when `root` is not
    /// a git worktree, or when any tracked or untracked change is present.
    pub(crate) fn probe(root: &Path) -> Option<Self> {
        if std::env::var_os("GOODFETCH_GATE_RUNTIME_LISTING_CACHE")
            .is_some_and(|v| v == "0" || v.eq_ignore_ascii_case("false"))
        {
            return None;
        }
        let cargo_target_dir = std::env::var_os("CARGO_TARGET_DIR");
        Self::probe_with_target_dir(root, cargo_target_dir.as_deref())
    }

    fn probe_with_target_dir(root: &Path, cargo_target_dir: Option<&OsStr>) -> Option<Self> {
        let head = git::text(root, &["rev-parse", "--verify", "--quiet", "HEAD"]).ok()?;
        let head_sha = head.trim().to_owned();
        if head_sha.len() < 40 || !head_sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let status =
            git::text(root, &["status", "--porcelain", "--untracked-files=normal"]).ok()?;
        if !status.trim().is_empty() {
            return None;
        }
        let canonical_root = std::fs::canonicalize(root).ok()?;
        let cache_root = resolve_cache_root_with_env(root, &canonical_root, cargo_target_dir)?;
        let cache_dir = cache_root.join(&head_sha);
        Some(Self {
            head_sha,
            canonical_root,
            cache_dir,
        })
    }

    /// Computes the content-addressed SHA-256 cache key for `runner` with
    /// `options` under this clean `HEAD`.
    pub(crate) fn key(&self, runner: Runner, options: &ListingOptions<'_>) -> String {
        let mut hasher = Sha256::new();
        hash_field(&mut hasher, "schema", CACHE_SCHEMA_VERSION);
        hash_field(&mut hasher, "head", &self.head_sha);
        hash_field(&mut hasher, "root", &self.canonical_root.to_string_lossy());
        hash_field(&mut hasher, "runner", runner.name());

        for arg in options.extra_args {
            hash_field(&mut hasher, "extra_arg", arg);
        }

        match runner {
            Runner::Nextest => {
                hash_opt_field(&mut hasher, "cargo_profile", options.cargo_profile);
                hash_opt_field(&mut hasher, "nextest_profile", options.nextest_profile);
                for var in [
                    "CARGO_BUILD_TARGET",
                    "RUSTFLAGS",
                    "GOODFETCH_LAZYFS",
                    "CARGO_TARGET_DIR",
                ] {
                    let val = resolve_env(options, var);
                    hash_opt_field(&mut hasher, var, val.as_deref());
                }
            }
            Runner::Vitest => {
                hash_field(&mut hasher, "quick", if options.quick { "1" } else { "0" });
                hash_opt_field(&mut hasher, "changed_since", options.changed_since);
                for var in [
                    "GOODFETCH_TEST_SUITE",
                    "GOODFETCH_DOCS_SAMPLES_DIR",
                    "GOODFETCH_DOCS_SAMPLES_FILTER",
                    "GOODFETCH_T2_EXCLUDE_JOURNEYS_AND_DOCS",
                    "GOODFETCH_T2_SKIP_MCP_CONFORMANCE",
                ] {
                    let val = resolve_env(options, var);
                    hash_opt_field(&mut hasher, var, val.as_deref());
                }
                hash_env_prefix(&mut hasher, options, &["VITEST_"]);
                hash_docs_samples_inputs(&mut hasher, &self.canonical_root, options);
            }
            Runner::Playwright => {
                hash_opt_field(&mut hasher, "changed_since", options.changed_since);
                for var in [
                    "GOODFETCH_TEST_SUITE",
                    "GOODFETCH_DOCS_AXE_SEPARATE",
                    "GOODFETCH_DOCS_LINKS_SEPARATE",
                    "GOODFETCH_DOCS_SITE_PREBUILT",
                    "GOODFETCH_DOCS_AXE_SEED",
                    "GOODFETCH_DOCS_AXE_PAGES_FILE",
                ] {
                    let val = resolve_env(options, var);
                    hash_opt_field(&mut hasher, var, val.as_deref());
                }
                hash_env_prefix(&mut hasher, options, &["PWTEST_", "PW_TEST_"]);
                if let Some(pages_file) = resolve_env(options, "GOODFETCH_DOCS_AXE_PAGES_FILE") {
                    let path = resolve_path(&self.canonical_root, Path::new(&pages_file));
                    hash_file_contents(&mut hasher, "docs_axe_pages_file", &path);
                }
            }
            Runner::Pytest => {
                hash_field(&mut hasher, "quick", if options.quick { "1" } else { "0" });
                for var in [
                    "GOODFETCH_TEST_SUITE",
                    "GOODFETCH_DOCS_SAMPLES_DIR",
                    "GOODFETCH_DOCS_SAMPLES_FILTER",
                    "PYTEST_ADDOPTS",
                    "PYTEST_PLUGINS",
                    "PYTEST_DISABLE_PLUGIN_AUTOLOAD",
                ] {
                    let val = resolve_env(options, var);
                    hash_opt_field(&mut hasher, var, val.as_deref());
                }
                hash_docs_samples_inputs(&mut hasher, &self.canonical_root, options);
            }
        }

        let digest = hasher.finalize();
        data_encoding::HEXLOWER.encode(&digest)
    }

    pub(crate) fn read_output(&self, key: &str) -> Option<Vec<u8>> {
        std::fs::read(self.output_path(key)).ok()
    }

    pub(crate) fn read_markers(&self, key: &str) -> Option<Vec<u8>> {
        std::fs::read(self.markers_path(key)).ok()
    }

    pub(crate) fn write_output(&self, key: &str, bytes: &[u8]) {
        self.write_atomic(&self.output_path(key), bytes);
    }

    pub(crate) fn write_markers(&self, key: &str, bytes: &[u8]) {
        self.write_atomic(&self.markers_path(key), bytes);
    }

    fn output_path(&self, key: &str) -> PathBuf {
        self.cache_dir.join(format!("{key}.bin"))
    }

    fn markers_path(&self, key: &str) -> PathBuf {
        self.cache_dir.join(format!("{key}.markers.json"))
    }

    fn write_atomic(&self, path: &Path, bytes: &[u8]) {
        let dir_existed = self.cache_dir.is_dir();
        if std::fs::create_dir_all(&self.cache_dir).is_err() {
            return;
        }
        if let Ok(mut tmp) = tempfile::NamedTempFile::new_in(&self.cache_dir)
            && tmp.write_all(bytes).is_ok()
            && tmp.flush().is_ok()
        {
            let _ = tmp.persist(path);
        }
        if !dir_existed && let Some(parent) = self.cache_dir.parent() {
            prune_old_heads(parent, &self.head_sha);
        }
    }
}

/// Resolves the effective value of `name` for a runner command: `options.extra_env`
/// overrides `options.test_suite` (for `GOODFETCH_TEST_SUITE`), which overrides
/// the current process environment.
pub(crate) fn resolve_env(options: &ListingOptions<'_>, name: &str) -> Option<String> {
    if let Some((_, val)) = options.extra_env.iter().rev().find(|(k, _)| *k == name) {
        return Some((*val).to_owned());
    }
    if name == "GOODFETCH_TEST_SUITE"
        && let Some(suite) = options.test_suite
    {
        return Some(suite.to_owned());
    }
    std::env::var(name).ok()
}

fn hash_field(hasher: &mut Sha256, label: &str, value: &str) {
    hasher.update(label.as_bytes());
    hasher.update([0]);
    hasher.update(value.as_bytes());
    hasher.update([0xff]);
}

fn hash_opt_field(hasher: &mut Sha256, label: &str, value: Option<&str>) {
    hasher.update(label.as_bytes());
    hasher.update([0]);
    match value {
        Some(v) => {
            hasher.update([1]);
            hasher.update(v.as_bytes());
        }
        None => {
            hasher.update([0]);
        }
    }
    hasher.update([0xff]);
}

fn hash_env_prefix(hasher: &mut Sha256, options: &ListingOptions<'_>, prefixes: &[&str]) {
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in std::env::vars() {
        if prefixes.iter().any(|p| k.starts_with(p)) {
            vars.insert(k, v);
        }
    }
    for (k, v) in options.extra_env {
        if prefixes.iter().any(|p| k.starts_with(p)) {
            vars.insert((*k).to_owned(), (*v).to_owned());
        }
    }
    for (k, v) in vars {
        hash_field(hasher, &format!("env:{k}"), &v);
    }
}

fn hash_docs_samples_inputs(hasher: &mut Sha256, root: &Path, options: &ListingOptions<'_>) {
    let docs_dir = resolve_env(options, "GOODFETCH_DOCS_SAMPLES_DIR").map_or_else(
        || root.join("target/docs-samples"),
        |raw| resolve_path(root, Path::new(&raw)),
    );
    hash_file_contents(
        hasher,
        "docs_samples_manifest",
        &docs_dir.join("manifest.json"),
    );
    if let Some(filter) = resolve_env(options, "GOODFETCH_DOCS_SAMPLES_FILTER") {
        let filter_path = resolve_path(root, Path::new(&filter));
        hash_file_contents(hasher, "docs_samples_filter", &filter_path);
    }
}

fn resolve_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn hash_file_contents(hasher: &mut Sha256, label: &str, path: &Path) {
    hasher.update(label.as_bytes());
    hasher.update([0]);
    match std::fs::read(path) {
        Ok(bytes) => {
            hasher.update([1]);
            let file_digest = Sha256::digest(&bytes);
            hasher.update(file_digest);
        }
        Err(_) => {
            hasher.update([0]);
        }
    }
    hasher.update([0xff]);
}

fn prune_old_heads(parent: &Path, keep_head: &str) {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return;
    };
    let mut dirs: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if !entry.file_type().ok()?.is_dir() {
                return None;
            }
            if entry.file_name().to_str() == Some(keep_head) {
                return None;
            }
            let modified = entry
                .metadata()
                .and_then(|m| m.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((modified, path))
        })
        .collect();
    if dirs.len() < MAX_KEPT_HEADS {
        return;
    }
    dirs.sort_by_key(|(time, _)| std::cmp::Reverse(*time));
    for (_, old_dir) in dirs.into_iter().skip(MAX_KEPT_HEADS.saturating_sub(1)) {
        let _ = std::fs::remove_dir_all(old_dir);
    }
}

/// Resolves the root folder for the listing cache outside `root` so writing
/// cache entries never dirties synthetic test repositories lacking `/target`
/// in `.gitignore`.
///
/// Prefers `<CARGO_TARGET_DIR>/listing-cache` when `CARGO_TARGET_DIR` is set
/// and resolves outside `root`, falling back to
/// `<git-common-dir>/goodfetch-listing-cache`.
fn resolve_cache_root_with_env(
    root: &Path,
    canonical_root: &Path,
    cargo_target_dir: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(raw_target) = cargo_target_dir.filter(|v| !v.is_empty()) {
        let target_path = resolve_path(root, Path::new(raw_target));
        let normalized_target = canonicalize_best_effort(&target_path);
        if !target_path.starts_with(root) && !normalized_target.starts_with(canonical_root) {
            return Some(normalized_target.join(TARGET_CACHE_SUBDIR));
        }
    }
    git_common_dir(root).map(|dir| dir.join(GIT_COMMON_CACHE_SUBDIR))
}

fn git_common_dir(root: &Path) -> Option<PathBuf> {
    if let Ok(abs) = git::text(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    ) {
        let trimmed = abs.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    let rel = git::text(root, &["rev-parse", "--git-common-dir"]).ok()?;
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(resolve_path(root, Path::new(trimmed)))
}

fn canonicalize_best_effort(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut tail = Vec::new();
    let mut cursor = path;
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            tail.push(name.to_os_string());
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            return base;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn init_repo_without_gitignore(root: &Path) {
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(root)
                .output()
                .expect("running git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.email", "test@goodfetch.dev"]);
        run_git(&["config", "user.name", "Test User"]);
        std::fs::write(root.join("README.md"), b"synthetic\n").unwrap();
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "initial"]);
    }

    #[test]
    fn listing_cache_stays_outside_working_tree_and_never_dirties_repo_without_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_repo_without_gitignore(root);
        let canonical_root = std::fs::canonicalize(root).unwrap();

        // No CARGO_TARGET_DIR -> uses <git-common-dir>/goodfetch-listing-cache.
        let cache_root = resolve_cache_root_with_env(root, &canonical_root, None)
            .expect("git common dir fallback must succeed");
        assert!(
            cache_root.ends_with(GIT_COMMON_CACHE_SUBDIR),
            "unexpected cache root: {}",
            cache_root.display()
        );

        // CARGO_TARGET_DIR inside root -> falls back to git-common-dir instead of dirtying root.
        let inside_target = root.join("target");
        let inside_resolved =
            resolve_cache_root_with_env(root, &canonical_root, Some(inside_target.as_os_str()))
                .expect("inside target must fall back to git-common-dir");
        assert_eq!(inside_resolved, cache_root);

        // CARGO_TARGET_DIR outside root -> uses <CARGO_TARGET_DIR>/listing-cache.
        let external = tempfile::tempdir().unwrap();
        let external_resolved =
            resolve_cache_root_with_env(root, &canonical_root, Some(external.path().as_os_str()))
                .expect("external CARGO_TARGET_DIR must be used");
        assert_eq!(
            external_resolved,
            std::fs::canonicalize(external.path())
                .unwrap()
                .join(TARGET_CACHE_SUBDIR)
        );

        // Writing through CleanHeadCache::probe_with_target_dir must leave git status completely clean
        // and stay inside the synthetic repo without touching any ambient CARGO_TARGET_DIR.
        let cache =
            CleanHeadCache::probe_with_target_dir(root, None).expect("clean repo probes cache");
        cache.write_output("sample-key", b"payload");
        assert_eq!(
            cache.read_output("sample-key").as_deref(),
            Some(b"payload".as_slice())
        );
        let status = git::text(root, &["status", "--porcelain"]).unwrap();
        assert!(
            status.trim().is_empty(),
            "writing listing cache must never dirty a synthetic repo without .gitignore:\n{status}"
        );
    }

    #[test]
    fn vitest_cache_key_separates_t2_exclusion_env_vars() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        init_repo_without_gitignore(root);
        let cache =
            CleanHeadCache::probe_with_target_dir(root, None).expect("clean repo probes cache");

        let base_opts = ListingOptions {
            test_suite: Some("pre-merge"),
            ..ListingOptions::default()
        };
        let t2_excl_opts = ListingOptions {
            test_suite: Some("pre-merge"),
            extra_env: &[("GOODFETCH_T2_EXCLUDE_JOURNEYS_AND_DOCS", "1")],
            ..ListingOptions::default()
        };
        let t2_skip_mcp_opts = ListingOptions {
            test_suite: Some("pre-merge"),
            extra_env: &[
                ("GOODFETCH_T2_EXCLUDE_JOURNEYS_AND_DOCS", "1"),
                ("GOODFETCH_T2_SKIP_MCP_CONFORMANCE", "1"),
            ],
            ..ListingOptions::default()
        };

        let k_base = cache.key(Runner::Vitest, &base_opts);
        let k_excl = cache.key(Runner::Vitest, &t2_excl_opts);
        let k_skip_mcp = cache.key(Runner::Vitest, &t2_skip_mcp_opts);

        assert_ne!(
            k_base, k_excl,
            "GOODFETCH_T2_EXCLUDE_JOURNEYS_AND_DOCS must separate Vitest cache keys"
        );
        assert_ne!(
            k_excl, k_skip_mcp,
            "GOODFETCH_T2_SKIP_MCP_CONFORMANCE must separate Vitest cache keys"
        );
        assert_ne!(k_base, k_skip_mcp);
    }
}
