//! Immutable per-invocation evidence folders and structured manifests (`E1`,
//! #4320).
//!
//! Every test-producing step and chunk invocation receives a fresh directory
//! under `target/gate-evidence/<seq>-<label>/` containing its runner JUnit XML
//! files and a `manifest.json` describing the invocation identity, executed
//! runners, exit statuses, produced JUnit paths, and non-test failure markers.
//! Downstream consumers (ratchet evaluation, circuit breaker, per-member
//! attribution, local JUnit history ingestion, and failed-gate archival) read
//! from these immutable directories so later steps (such as `smoke-journeys`)
//! can never overwrite or wipe earlier JUnit reports.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail, ensure};
use serde::{Deserialize, Serialize};

pub(crate) const EVIDENCE_ROOT: &str = "target/gate-evidence";
pub(crate) const MANIFEST_FILE: &str = "manifest.json";
pub(crate) const MANIFEST_SCHEMA_VERSION: u32 = 1;
/// Subdirectory inside a merged Level 2 evidence directory holding verified raw
/// `<runner>-attempt-<n>.xml` files for ADR 0064 dual-attempt flake ingestion.
pub(crate) const RAW_ATTEMPTS_DIR: &str = "raw-attempts";
/// Subdirectory inside a T3 phase JUnit folder holding per-crate passing
/// duplicates of top-level merged XMLs (`SPEC-1`).
pub(crate) const MERGED_DIR: &str = "merged";

/// One test runner's outcome and produced JUnit XML paths within a single
/// step/chunk invocation (`E1`, #4320; also read by `E5` and `E6`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RunnerEvidence {
    pub(crate) runner: String,
    pub(crate) exit_status: i32,
    #[serde(default)]
    pub(crate) junit_paths: Vec<String>,
}

/// Structured manifest written once per test-producing step or chunk
/// invocation into its immutable evidence directory (`E1`, #4320).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EvidenceManifest {
    pub(crate) schema_version: u32,
    pub(crate) invocation_id: String,
    pub(crate) step: String,
    #[serde(default)]
    pub(crate) chunk: Option<String>,
    pub(crate) exit_status: i32,
    #[serde(default)]
    pub(crate) runners: Vec<RunnerEvidence>,
    #[serde(default)]
    pub(crate) non_test_failures: Vec<String>,
}

fn resolve_manifest_junit_path(dir: &Path, raw: &str) -> Result<PathBuf> {
    let rel = Path::new(raw);
    ensure!(
        !rel.is_absolute(),
        "evidence manifest junit path must be relative to its evidence folder, not `{raw}`"
    );
    for component in rel.components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            bail!("evidence manifest junit path escapes its evidence folder: `{raw}`");
        }
    }
    Ok(dir.join(rel))
}

/// Reads and validates `<dir>/manifest.json`. Fails closed if the manifest is
/// missing, unreadable, malformed, has an unsupported schema version, or
/// references a missing/escaping JUnit path.
pub(crate) fn read_manifest(dir: &Path) -> Result<EvidenceManifest> {
    let manifest_path = dir.join(MANIFEST_FILE);
    let raw = std::fs::read_to_string(&manifest_path)
        .with_context(|| format!("reading evidence manifest {}", manifest_path.display()))?;
    let manifest: EvidenceManifest = serde_json::from_str(&raw)
        .with_context(|| format!("parsing evidence manifest {}", manifest_path.display()))?;
    ensure!(
        manifest.schema_version == MANIFEST_SCHEMA_VERSION,
        "unsupported evidence manifest schema_version {} in {} (expected {MANIFEST_SCHEMA_VERSION})",
        manifest.schema_version,
        manifest_path.display()
    );
    ensure!(
        !manifest.invocation_id.trim().is_empty(),
        "evidence manifest {} has empty invocation_id",
        manifest_path.display()
    );
    ensure!(
        !manifest.step.trim().is_empty(),
        "evidence manifest {} has empty step",
        manifest_path.display()
    );
    let canon_dir = std::fs::canonicalize(dir)
        .with_context(|| format!("canonicalizing evidence folder {}", dir.display()))?;
    for runner in &manifest.runners {
        ensure!(
            !runner.runner.trim().is_empty(),
            "evidence manifest {} has empty runner name",
            manifest_path.display()
        );
        for junit_path in &runner.junit_paths {
            let resolved = resolve_manifest_junit_path(dir, junit_path)?;
            ensure!(
                resolved.is_file(),
                "evidence manifest {} references missing JUnit file {}",
                manifest_path.display(),
                resolved.display()
            );
            let canon_file = std::fs::canonicalize(&resolved).with_context(|| {
                format!(
                    "canonicalizing JUnit file {} referenced by {}",
                    resolved.display(),
                    manifest_path.display()
                )
            })?;
            ensure!(
                canon_file.starts_with(&canon_dir),
                "evidence manifest {} references JUnit path escaping its evidence folder via symlink: {}",
                manifest_path.display(),
                junit_path
            );
        }
    }
    Ok(manifest)
}

/// Validates that `<dir>/manifest.json` exists and passes schema and file
/// integrity checks.
pub(crate) fn validate_dir(dir: &Path) -> Result<EvidenceManifest> {
    read_manifest(dir)
}

/// Returns every resolved JUnit XML file referenced by `manifest` under `dir`,
/// in deterministic sorted order.
pub(crate) fn resolved_junit_paths(
    dir: &Path,
    manifest: &EvidenceManifest,
) -> Result<Vec<PathBuf>> {
    let mut paths = BTreeSet::new();
    for runner in &manifest.runners {
        for junit_path in &runner.junit_paths {
            paths.insert(resolve_manifest_junit_path(dir, junit_path)?);
        }
    }
    Ok(paths.into_iter().collect())
}

/// Returns resolved JUnit XML files referenced by `manifest` under `dir` for
/// the `nextest` runner only, in deterministic sorted order.
pub(crate) fn resolved_nextest_junit_paths(
    dir: &Path,
    manifest: &EvidenceManifest,
) -> Result<Vec<PathBuf>> {
    let mut paths = BTreeSet::new();
    for runner in &manifest.runners {
        if runner.runner == "nextest" {
            for junit_path in &runner.junit_paths {
                paths.insert(resolve_manifest_junit_path(dir, junit_path)?);
            }
        }
    }
    Ok(paths.into_iter().collect())
}

/// Scans `<root>/target/gate-evidence/*/manifest.json` in deterministic folder
/// order. Returns an empty `Vec` if `target/gate-evidence` does not exist or
/// holds no invocation directories.
pub(crate) fn collect_evidence_manifests(root: &Path) -> Result<Vec<(PathBuf, EvidenceManifest)>> {
    let evidence_root = root.join(EVIDENCE_ROOT);
    if !evidence_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(&evidence_root)
        .with_context(|| format!("reading {}", evidence_root.display()))?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    let mut out = Vec::new();
    for dir in dirs {
        if dir.join(MANIFEST_FILE).is_file() {
            let manifest = read_manifest(&dir)?;
            out.push((dir, manifest));
        }
    }
    Ok(out)
}

/// Returns `true` when any path component is a non-canonical T3 archive
/// directory (`raw-attempts` or `merged`).
pub(crate) fn is_non_canonical_t3_path(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(
            component,
            Component::Normal(name) if name == RAW_ATTEMPTS_DIR || name == MERGED_DIR
        )
    })
}

fn collect_canonical_xml_files(
    base: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| format!("reading JUnit directory {}", dir.display()))?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for entry in entries {
        if entry
            .file_name()
            .is_some_and(|name| name == RAW_ATTEMPTS_DIR || name == MERGED_DIR)
        {
            continue;
        }
        if entry.is_dir() {
            collect_canonical_xml_files(base, &entry, out)?;
        } else if entry.is_file()
            && entry
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
        {
            let rel = entry
                .strip_prefix(base)
                .with_context(|| {
                    format!(
                        "computing relative JUnit path for {} under {}",
                        entry.display(),
                        base.display()
                    )
                })?
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, entry));
        }
    }
    Ok(())
}

/// Emits a canonical `manifest.json` in `t3_junit_dir` (for example
/// `target/t3-junit/manifest.json`) listing every canonical merged JUnit XML
/// while excluding `raw-attempts/` and `merged/` archive directories (`F-06`).
pub(crate) fn write_canonical_t3_manifest(
    t3_junit_dir: &Path,
    exit_status: i32,
) -> Result<EvidenceManifest> {
    std::fs::create_dir_all(t3_junit_dir)
        .with_context(|| format!("creating T3 JUnit directory {}", t3_junit_dir.display()))?;
    let mut canonical_files = Vec::new();
    collect_canonical_xml_files(t3_junit_dir, t3_junit_dir, &mut canonical_files)?;
    canonical_files.sort_by(|(a, _), (b, _)| a.cmp(b));

    let mut by_runner: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rel, full) in canonical_files {
        let file_name = full
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&rel);
        let runner_name = super::infer_runner_strict(Path::new(&rel))
            .unwrap_or_else(|| super::runner(file_name))
            .to_owned();
        by_runner.entry(runner_name).or_default().push(rel);
    }

    let runners = by_runner
        .into_iter()
        .map(|(runner, mut junit_paths)| {
            junit_paths.sort();
            junit_paths.dedup();
            RunnerEvidence {
                runner,
                exit_status,
                junit_paths,
            }
        })
        .collect();
    let manifest = EvidenceManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        invocation_id: "t3-junit".to_owned(),
        step: "t3-run".to_owned(),
        chunk: None,
        exit_status,
        runners,
        non_test_failures: Vec::new(),
    };
    let manifest_path = t3_junit_dir.join(MANIFEST_FILE);
    let json = serde_json::to_string_pretty(&manifest)
        .context("serializing canonical T3 JUnit manifest")?;
    let mut tmp = tempfile::NamedTempFile::new_in(t3_junit_dir).with_context(|| {
        format!(
            "creating temporary canonical T3 JUnit manifest in {}",
            t3_junit_dir.display()
        )
    })?;
    tmp.write_all(format!("{json}\n").as_bytes())
        .with_context(|| format!("writing temporary manifest {}", tmp.path().display()))?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("syncing temporary manifest {}", tmp.path().display()))?;
    tmp.persist(&manifest_path).with_context(|| {
        format!(
            "persisting canonical T3 JUnit manifest to {}",
            manifest_path.display()
        )
    })?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_well_formed_manifest_and_resolves_junit_paths() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("vitest.xml"), "<testsuites/>").unwrap();
        std::fs::write(dir.path().join("playwright.xml"), "<testsuites/>").unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            r#"{"schema_version":1,"invocation_id":"001-t2-suite-non-rust","step":"t2-suite","chunk":"non-rust","exit_status":0,"runners":[{"runner":"vitest","exit_status":0,"junit_paths":["vitest.xml"]},{"runner":"playwright","exit_status":0,"junit_paths":["playwright.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();

        let manifest = validate_dir(dir.path()).unwrap();
        assert_eq!(manifest.invocation_id, "001-t2-suite-non-rust");
        assert_eq!(manifest.runners.len(), 2);
        let paths = resolved_junit_paths(dir.path(), &manifest).unwrap();
        assert_eq!(
            paths,
            vec![
                dir.path().join("playwright.xml"),
                dir.path().join("vitest.xml"),
            ]
        );
    }

    #[test]
    fn rejects_missing_or_corrupt_or_escaping_manifest() {
        let missing = tempfile::tempdir().unwrap();
        assert!(validate_dir(missing.path()).is_err());

        let escaping = tempfile::tempdir().unwrap();
        std::fs::write(
            escaping.path().join(MANIFEST_FILE),
            r#"{"schema_version":1,"invocation_id":"001-bad","step":"t2-suite","exit_status":0,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["../escape.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();
        assert!(validate_dir(escaping.path()).is_err());

        let dangling = tempfile::tempdir().unwrap();
        std::fs::write(
            dangling.path().join(MANIFEST_FILE),
            r#"{"schema_version":1,"invocation_id":"002-bad","step":"t2-suite","exit_status":0,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["missing.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();
        assert!(validate_dir(dangling.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escaping_evidence_folder() {
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("outside.xml");
        std::fs::write(&secret, "<testsuites/>").unwrap();

        let ev = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&secret, ev.path().join("nextest.xml")).unwrap();
        std::fs::write(
            ev.path().join(MANIFEST_FILE),
            r#"{"schema_version":1,"invocation_id":"003-sym","step":"t2-suite","exit_status":0,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();
        let err = validate_dir(ev.path()).unwrap_err();
        assert!(
            format!("{err:#}").contains("symlink"),
            "expected symlink escape error, got: {err:#}"
        );
    }

    #[test]
    fn resolved_nextest_junit_paths_excludes_other_runners() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("nextest.xml"), "<testsuites/>").unwrap();
        std::fs::write(dir.path().join("vitest.xml"), "<testsuites/>").unwrap();
        std::fs::write(dir.path().join("pytest.xml"), "<testsuites/>").unwrap();
        std::fs::write(
            dir.path().join(MANIFEST_FILE),
            r#"{"schema_version":1,"invocation_id":"004-mix","step":"t2-suite","exit_status":100,"runners":[{"runner":"nextest","exit_status":100,"junit_paths":["nextest.xml"]},{"runner":"vitest","exit_status":0,"junit_paths":["vitest.xml"]},{"runner":"pytest","exit_status":0,"junit_paths":["pytest.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();
        let manifest = validate_dir(dir.path()).unwrap();
        assert_eq!(
            resolved_nextest_junit_paths(dir.path(), &manifest).unwrap(),
            vec![dir.path().join("nextest.xml")]
        );
    }

    #[test]
    fn write_canonical_t3_manifest_excludes_raw_attempts_and_merged_and_uses_relative_runner() {
        let outer = tempfile::tempdir().unwrap();
        let dir = outer.path().join("vitest-parent-dir/t3-junit");
        let nextest_dir = dir.join("nextest-t3");
        let raw_dir = nextest_dir.join("raw-attempts/goodfetch_engine");
        let merged_dir = nextest_dir.join("merged/t3-nextest_goodfetch-engine-deadbeef");
        let reused_dir = nextest_dir.join("reused/t3-nextest_goodfetch-protocol-cafebabe");
        let ts_dir = dir.join("ts-python");
        std::fs::create_dir_all(&raw_dir).unwrap();
        std::fs::create_dir_all(&merged_dir).unwrap();
        std::fs::create_dir_all(&reused_dir).unwrap();
        std::fs::create_dir_all(&ts_dir).unwrap();
        std::fs::write(nextest_dir.join("nextest-t3.xml"), "<testsuites/>").unwrap();
        std::fs::write(raw_dir.join("nextest-attempt-1.xml"), "<testsuites/>").unwrap();
        std::fs::write(merged_dir.join("nextest.xml"), "<testsuites/>").unwrap();
        std::fs::write(reused_dir.join("nextest.xml"), "<testsuites/>").unwrap();
        std::fs::write(ts_dir.join("vitest.xml"), "<testsuites/>").unwrap();
        std::fs::write(ts_dir.join("mystery-custom.xml"), "<testsuites/>").unwrap();

        let written = write_canonical_t3_manifest(&dir, 1).unwrap();
        let loaded = validate_dir(&dir).unwrap();
        assert_eq!(written, loaded);

        let all_paths: Vec<String> = loaded
            .runners
            .iter()
            .flat_map(|r| r.junit_paths.iter().cloned())
            .collect();
        assert!(
            all_paths.iter().all(|p| !p.contains("raw-attempts")),
            "manifest must never include raw-attempts XMLs: {all_paths:?}"
        );
        assert!(
            all_paths.iter().all(|p| !p.contains("/merged/")),
            "manifest must never include merged/ duplicate XMLs: {all_paths:?}"
        );
        assert!(all_paths.contains(&"nextest-t3/nextest-t3.xml".to_owned()));
        assert!(all_paths.contains(
            &"nextest-t3/reused/t3-nextest_goodfetch-protocol-cafebabe/nextest.xml".to_owned()
        ));
        assert!(all_paths.contains(&"ts-python/vitest.xml".to_owned()));
        let mystery_runner = loaded
            .runners
            .iter()
            .find(|r| {
                r.junit_paths
                    .iter()
                    .any(|p| p.ends_with("mystery-custom.xml"))
            })
            .expect("mystery-custom.xml recorded under its own stem");
        assert_eq!(mystery_runner.runner, "mystery");
        assert!(is_non_canonical_t3_path(Path::new(
            "nextest-t3/raw-attempts/crate/nextest-attempt-1.xml"
        )));
        assert!(is_non_canonical_t3_path(Path::new(
            "nextest-t3/merged/crate/nextest.xml"
        )));
        assert!(!is_non_canonical_t3_path(Path::new(
            "nextest-t3/reused/crate/nextest.xml"
        )));
    }
}
