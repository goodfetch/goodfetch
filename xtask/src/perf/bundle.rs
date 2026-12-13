//! size-limit's reports (`size-limit --json`): an array of entries, each
//! with its `name`, brotli `size` in bytes, and optional `sizeLimit` /
//! `passed` limit-check fields, measured once on the base and once on the
//! head (ADR 0071). Also provides a `NODE_PATH`-based runner helper that
//! invokes `size-limit --json` without creating `node_modules` symlinks.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;

use super::figure::{Figure, HeadValue, Measured};

/// One entry of a `size-limit --json` report.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct BundleEntry {
    pub(crate) name: String,
    pub(crate) size: u64,
    #[serde(default)]
    pub(crate) size_limit: Option<u64>,
    #[serde(default)]
    pub(crate) passed: Option<bool>,
}

impl BundleEntry {
    /// Whether this entry breached its configured absolute `limit`.
    pub(crate) fn failed_limit(&self) -> bool {
        self.passed == Some(false) || self.size_limit.is_some_and(|limit| self.size > limit)
    }
}

/// Outcome of running `size-limit --json` via `NODE_PATH` without symlinks.
#[derive(Debug)]
pub(crate) struct RunReport {
    /// Path where the raw JSON report was written.
    pub(crate) report_path: PathBuf,
    /// Parsed entries from the JSON report.
    pub(crate) entries: Vec<BundleEntry>,
    /// Whether `size-limit` exited with status code 0.
    pub(crate) exited_zero: bool,
}

impl RunReport {
    /// Entries that breached their configured absolute limit.
    pub(crate) fn failed_entries(&self) -> Vec<&BundleEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.failed_limit())
            .collect()
    }
}

/// An entry's subject in the table and in findings.
pub(crate) fn subject(name: &str) -> String {
    format!("size-limit/{name}")
}

/// Parses a `size-limit --json` payload into typed entries including limit pass/fail status.
pub(crate) fn parse_entries(text: &str) -> Result<Vec<BundleEntry>> {
    serde_json::from_str(text).context("parsing size-limit JSON report")
}

/// Reads and parses a `size-limit --json` report from `path`.
pub(crate) fn read_entries(path: &Path) -> Result<Vec<BundleEntry>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    parse_entries(&text).with_context(|| format!("parsing {}", path.display()))
}

/// Returns every entry in the report at `path` that breached its configured limit.
pub(crate) fn failed_entries(path: &Path) -> Result<Vec<BundleEntry>> {
    Ok(read_entries(path)?
        .into_iter()
        .filter(BundleEntry::failed_limit)
        .collect())
}

fn prepend_env_path(first: &Path, existing: Option<OsString>) -> Result<OsString> {
    let mut paths = vec![first.to_path_buf()];
    if let Some(current) = existing {
        paths.extend(std::env::split_paths(&current));
    }
    std::env::join_paths(paths).context("joining NODE_PATH entries")
}

/// Runs `size-limit --json` in `folder` using the `node_modules` installed under
/// `root` via `NODE_PATH` — never creating a `node_modules` symlink inside `folder`
/// — writes the raw JSON report to `report`, and returns the parsed outcome.
pub(crate) fn run_with_node_path(root: &Path, folder: &Path, report: &Path) -> Result<RunReport> {
    let root_abs =
        std::fs::canonicalize(root).with_context(|| format!("resolving {}", root.display()))?;
    let folder_abs =
        std::fs::canonicalize(folder).with_context(|| format!("resolving {}", folder.display()))?;
    let root_modules = root_abs.join("node_modules");
    let bin_dir = root_modules.join(".bin");
    #[cfg(windows)]
    let bin = bin_dir.join("size-limit.cmd");
    #[cfg(not(windows))]
    let bin = bin_dir.join("size-limit");

    let node_path = prepend_env_path(&root_modules, std::env::var_os("NODE_PATH"))?;
    let path_env = prepend_env_path(&bin_dir, std::env::var_os("PATH"))?;

    let output = Command::new(&bin)
        .arg("--json")
        .current_dir(&folder_abs)
        .env("NODE_PATH", &node_path)
        .env("PATH", &path_env)
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("running {}", bin.display()))?;

    let stdout = String::from_utf8(output.stdout).with_context(|| {
        format!(
            "size-limit emitted non-UTF-8 output in {}",
            folder.display()
        )
    })?;
    let entries = parse_entries(&stdout)
        .with_context(|| format!("size-limit wrote no JSON report in {}", folder.display()))?;
    std::fs::write(report, stdout.as_bytes())
        .with_context(|| format!("writing {}", report.display()))?;

    Ok(RunReport {
        report_path: report.to_path_buf(),
        entries,
        exited_zero: output.status.success(),
    })
}

/// Runs `size-limit --json` in `folder` via `NODE_PATH` (using `root`'s
/// `node_modules` with zero symlinks), writes the JSON report to `report`,
/// and returns its path.
///
/// Limit breaches (`passed: false` or `size > sizeLimit`) are preserved in the
/// JSON report rather than aborting measurement, so a pre-existing base or
/// reference breach never poisons a fix PR and a head breach still runs
/// worktree cleanup and reporting before `perf::compare` fails closed. A
/// non-zero exit with no breached entries (or without valid JSON) still fails
/// closed immediately.
pub(crate) fn measure_with_node_path(root: &Path, folder: &Path, report: &Path) -> Result<PathBuf> {
    let run = run_with_node_path(root, folder, report)?;
    if !run.exited_zero && run.failed_entries().is_empty() {
        bail!(
            "size-limit exited non-zero for {} with no breached entries",
            run.report_path.display()
        );
    }
    Ok(run.report_path)
}

fn entries(path: &Path) -> Result<BTreeMap<String, u64>> {
    Ok(read_entries(path)?
        .into_iter()
        .map(|entry| (entry.name, entry.size))
        .collect())
}

/// The subjects of the entries of the report at `path`.
pub(crate) fn entry_subjects(path: &Path) -> Result<BTreeSet<String>> {
    Ok(entries(path)?.keys().map(|name| subject(name)).collect())
}

/// Every head entry, with the base's size of the entry of the same name;
/// with no base report, no entry has a base. Base entries absent from head
/// are emitted with [`HeadValue::Removed`].
pub(crate) fn read(base: Option<&Path>, head: &Path) -> Result<Vec<Measured>> {
    let base = base.map(entries).transpose()?.unwrap_or_default();
    let head = entries(head)?;
    let mut measured: Vec<Measured> = head
        .iter()
        .map(|(name, &size)| Measured {
            subject: subject(name),
            figure: Figure::Brotli,
            base: base.get(name).copied(),
            head: HeadValue::Measured(size),
        })
        .collect();
    for (name, base_size) in base {
        if !head.contains_key(&name) {
            measured.push(Measured {
                subject: subject(&name),
                figure: Figure::Brotli,
                base: Some(base_size),
                head: HeadValue::Removed,
            });
        }
    }
    Ok(measured)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_entries_reads_pass_fail_and_limit_fields() {
        let json = r#"[
            {"name": "collie-client", "passed": true, "size": 42000, "sizeLimit": 100000},
            {"name": "website-route-js", "passed": false, "size": 90000, "sizeLimit": 83968},
            {"name": "implicit-over-limit", "size": 5000, "sizeLimit": 4000},
            {"name": "legacy-no-limit", "size": 1200}
        ]"#;

        let parsed = parse_entries(json).expect("valid JSON report should parse");
        assert_eq!(parsed.len(), 4);
        assert!(!parsed[0].failed_limit());
        assert!(parsed[1].failed_limit());
        assert!(parsed[2].failed_limit());
        assert!(!parsed[3].failed_limit());
    }

    #[test]
    fn failed_entries_returns_only_breached_entries() {
        let temp = tempfile::tempdir().expect("invariant: tempdir");
        let report = temp.path().join("size.json");
        std::fs::write(
            &report,
            r#"[
                {"name": "ok-bundle", "passed": true, "size": 100, "sizeLimit": 200},
                {"name": "too-big", "passed": false, "size": 300, "sizeLimit": 200}
            ]"#,
        )
        .expect("invariant: write report");

        let failed = failed_entries(&report).expect("read failed entries");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "too-big");
        assert_eq!(failed[0].size, 300);
        assert_eq!(failed[0].size_limit, Some(200));
    }

    #[cfg(unix)]
    #[test]
    fn run_with_node_path_invokes_without_creating_node_modules_symlink() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().expect("invariant: tempdir");
        let root = temp.path().join("head");
        let base = temp.path().join("base");
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("invariant: create bin dir");
        std::fs::create_dir_all(&base).expect("invariant: create base dir");

        let script = bin_dir.join("size-limit");
        std::fs::write(
            &script,
            "#!/bin/sh\nset -e\ntest -n \"$NODE_PATH\"\ntest ! -e ./node_modules\nprintf '[{\"name\":\"collie-client\",\"passed\":true,\"size\":1234,\"sizeLimit\":5000}]\\n'\n",
        )
        .expect("invariant: write fake size-limit");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("invariant: chmod fake size-limit");

        let report_path = temp.path().join("report.json");
        let run = run_with_node_path(&root, &base, &report_path)
            .expect("run_with_node_path should succeed");

        assert!(run.exited_zero);
        assert_eq!(run.failed_entries().len(), 0);
        assert_eq!(run.entries.len(), 1);
        assert_eq!(run.entries[0].name, "collie-client");
        assert_eq!(run.entries[0].size, 1234);
        assert!(
            std::fs::symlink_metadata(base.join("node_modules")).is_err(),
            "run_with_node_path must never create a node_modules symlink in the target directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn run_with_node_path_reports_nonzero_limit_breach_and_fails_closed() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().expect("invariant: tempdir");
        let root = temp.path().join("head");
        let base = temp.path().join("base");
        let bin_dir = root.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("invariant: create bin dir");
        std::fs::create_dir_all(&base).expect("invariant: create base dir");

        let script = bin_dir.join("size-limit");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '[{\"name\":\"website-route-js\",\"passed\":false,\"size\":90000,\"sizeLimit\":83968}]\\n'\nexit 1\n",
        )
        .expect("invariant: write failing fake size-limit");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("invariant: chmod fake size-limit");

        let report_path = temp.path().join("fail-report.json");
        let run = run_with_node_path(&root, &base, &report_path)
            .expect("run_with_node_path should still parse JSON on exit 1");

        assert!(!run.exited_zero);
        assert_eq!(run.failed_entries().len(), 1);
        let collected = measure_with_node_path(&root, &base, &report_path)
            .expect("measure_with_node_path collects JSON on ceiling breach so compare() can enforce head ceilings after cleanup");
        assert_eq!(collected, report_path);
        let failed = failed_entries(&collected).expect("read failed entries from collected report");
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "website-route-js");
        assert_eq!(failed[0].size, 90_000);
        assert!(
            std::fs::symlink_metadata(base.join("node_modules")).is_err(),
            "zero symlinks created even on failure"
        );

        // Non-zero exit with zero breached entries is a tool failure and must fail closed immediately.
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '[{\"name\":\"website-route-js\",\"passed\":true,\"size\":40000,\"sizeLimit\":83968}]\\n'\nexit 1\n",
        )
        .expect("invariant: write broken fake size-limit");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("invariant: chmod broken fake size-limit");
        let err = measure_with_node_path(&root, &base, &report_path)
            .expect_err("non-zero exit with no breached entries must fail closed");
        assert!(
            err.to_string().contains("exited non-zero"),
            "unexpected error: {err}"
        );
    }
}
