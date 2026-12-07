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
/// Per-phase exit status receipt written under `<t3_junit_dir>/<phase>/` so
/// canonical `manifest.json` derives per-runner exits from each owning phase
/// instead of stamping the aggregate T3 verdict onto every runner (`X-07`).
pub(crate) const PHASE_EXIT_FILE: &str = "phase-exit.json";

/// One executed T3 phase's authoritative exit status (`X-07`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PhaseEvidence {
    pub(crate) phase: String,
    pub(crate) exit_status: i32,
}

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) phases: Vec<PhaseEvidence>,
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
    for phase in &manifest.phases {
        ensure!(
            !phase.phase.trim().is_empty(),
            "evidence manifest {} has empty phase name",
            manifest_path.display()
        );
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

/// Atomically records `<phase_junit_dir>/phase-exit.json` for a non-skipped T3
/// phase (`X-07`).
pub(crate) fn write_phase_exit(
    phase_junit_dir: &Path,
    phase: &str,
    exit_status: i32,
) -> Result<()> {
    ensure!(
        !phase.trim().is_empty(),
        "phase exit receipt requires a non-empty phase name"
    );
    std::fs::create_dir_all(phase_junit_dir).with_context(|| {
        format!(
            "creating T3 phase JUnit directory {}",
            phase_junit_dir.display()
        )
    })?;
    let receipt = PhaseEvidence {
        phase: phase.to_owned(),
        exit_status,
    };
    let json = serde_json::to_string_pretty(&receipt)
        .with_context(|| format!("serializing phase exit receipt for `{phase}`"))?;
    let dest = phase_junit_dir.join(PHASE_EXIT_FILE);
    let mut tmp = tempfile::NamedTempFile::new_in(phase_junit_dir).with_context(|| {
        format!(
            "creating temporary phase exit receipt in {}",
            phase_junit_dir.display()
        )
    })?;
    tmp.write_all(format!("{json}\n").as_bytes())
        .with_context(|| {
            format!(
                "writing temporary phase exit receipt {}",
                tmp.path().display()
            )
        })?;
    tmp.as_file().sync_all().with_context(|| {
        format!(
            "syncing temporary phase exit receipt {}",
            tmp.path().display()
        )
    })?;
    tmp.persist(&dest)
        .with_context(|| format!("persisting phase exit receipt to {}", dest.display()))?;
    Ok(())
}

/// Loads every `<t3_junit_dir>/<phase>/phase-exit.json` receipt present on
/// disk, failing closed if an existing receipt is unreadable or malformed.
pub(crate) fn read_phase_exits_in(t3_junit_dir: &Path) -> Result<BTreeMap<String, i32>> {
    let mut exits = BTreeMap::new();
    if !t3_junit_dir.is_dir() {
        return Ok(exits);
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(t3_junit_dir)
        .with_context(|| format!("reading T3 JUnit directory {}", t3_junit_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("iterating T3 JUnit directory {}", t3_junit_dir.display()))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for entry in entries {
        if !entry.is_dir() {
            continue;
        }
        let receipt_path = entry.join(PHASE_EXIT_FILE);
        if !receipt_path.exists() {
            continue;
        }
        let raw = std::fs::read_to_string(&receipt_path)
            .with_context(|| format!("reading phase exit receipt {}", receipt_path.display()))?;
        let receipt: PhaseEvidence = serde_json::from_str(&raw)
            .with_context(|| format!("parsing phase exit receipt {}", receipt_path.display()))?;
        ensure!(
            !receipt.phase.trim().is_empty(),
            "phase exit receipt {} has empty phase name",
            receipt_path.display()
        );
        exits.insert(receipt.phase, receipt.exit_status);
    }
    Ok(exits)
}

/// Combines per-phase exit statuses contributing to one runner in canonical
/// `manifest.json`: returns `0` iff all contributing phases exited `0`, else
/// prioritizes abnormal/fatal exits over normal test failures (`100` for
/// `nextest`, `1` for other runners; `X-07`).
pub(crate) fn combine_phase_runner_exit(runner: &str, exits: &[i32]) -> i32 {
    let normal_fail = if runner == "nextest" { 100 } else { 1 };
    let mut combined = 0;
    for &code in exits {
        if code == 0 {
            continue;
        }
        if combined == 0 || (combined == normal_fail && code != normal_fail) {
            combined = code;
        }
    }
    combined
}

/// Emits a canonical `manifest.json` in `t3_junit_dir` (for example
/// `target/t3-junit/manifest.json`) listing every canonical merged JUnit XML
/// while excluding `raw-attempts/` and `merged/` archive directories (`F-06`,
/// `X-07`).
#[cfg(test)]
pub(crate) fn write_canonical_t3_manifest(
    t3_junit_dir: &Path,
    exit_status: i32,
) -> Result<EvidenceManifest> {
    write_canonical_t3_manifest_with_phases(t3_junit_dir, exit_status, &BTreeMap::new())
}

/// Emits a canonical `manifest.json` in `t3_junit_dir` with explicit per-phase
/// exit statuses merged over any on-disk `<phase>/phase-exit.json` receipts
/// (`X-07`). Each runner's `exit_status` is derived solely from its owning
/// phase(s) when recorded, falling back to `exit_status` only when no owning
/// phase exit is recorded.
pub(crate) fn write_canonical_t3_manifest_with_phases(
    t3_junit_dir: &Path,
    exit_status: i32,
    explicit_phase_exits: &BTreeMap<String, i32>,
) -> Result<EvidenceManifest> {
    std::fs::create_dir_all(t3_junit_dir)
        .with_context(|| format!("creating T3 JUnit directory {}", t3_junit_dir.display()))?;
    let mut merged_phase_exits = read_phase_exits_in(t3_junit_dir)?;
    for (phase, &code) in explicit_phase_exits {
        ensure!(
            !phase.trim().is_empty(),
            "explicit phase exit entry has empty phase name"
        );
        merged_phase_exits.insert(phase.clone(), code);
    }

    let mut canonical_files = Vec::new();
    collect_canonical_xml_files(t3_junit_dir, t3_junit_dir, &mut canonical_files)?;
    canonical_files.sort_by(|(a, _), (b, _)| a.cmp(b));

    let mut by_runner: BTreeMap<String, (Vec<String>, BTreeSet<String>)> = BTreeMap::new();
    for (rel, full) in canonical_files {
        let file_name = full
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&rel);
        let runner_name = super::infer_runner_strict(Path::new(&rel))
            .unwrap_or_else(|| super::runner(file_name))
            .to_owned();
        let owning_phase = {
            let mut comps = Path::new(&rel).components();
            let first = comps.next();
            let has_second = comps.next().is_some();
            if has_second {
                first.and_then(|c| match c {
                    Component::Normal(s) => s.to_str().map(str::to_owned),
                    _ => None,
                })
            } else {
                None
            }
        };
        let entry = by_runner.entry(runner_name).or_default();
        entry.0.push(rel);
        if let Some(phase) = owning_phase {
            entry.1.insert(phase);
        }
    }

    let runners = by_runner
        .into_iter()
        .map(|(runner, (mut junit_paths, owning_phases))| {
            junit_paths.sort();
            junit_paths.dedup();
            let phase_codes: Vec<i32> = owning_phases
                .iter()
                .filter_map(|phase| merged_phase_exits.get(phase).copied())
                .collect();
            let runner_exit = if phase_codes.is_empty() {
                exit_status
            } else {
                combine_phase_runner_exit(&runner, &phase_codes)
            };
            RunnerEvidence {
                runner,
                exit_status: runner_exit,
                junit_paths,
            }
        })
        .collect();
    let phases: Vec<PhaseEvidence> = merged_phase_exits
        .into_iter()
        .map(|(phase, code)| PhaseEvidence {
            phase,
            exit_status: code,
        })
        .collect();
    let manifest = EvidenceManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        invocation_id: "t3-junit".to_owned(),
        step: "t3-run".to_owned(),
        chunk: None,
        exit_status,
        runners,
        phases,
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

    #[test]
    fn write_canonical_t3_manifest_derives_per_runner_exits_from_owning_phases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let counts_dir = root.join("counts-deep");
        let nextest_dir = root.join("nextest-t3");
        let stress_dir = root.join("heavy-stress");
        std::fs::create_dir_all(&counts_dir).unwrap();
        std::fs::create_dir_all(&nextest_dir).unwrap();
        std::fs::create_dir_all(&stress_dir).unwrap();
        std::fs::write(
            counts_dir.join("metrology-counts-deep.xml"),
            "<testsuites/>",
        )
        .unwrap();
        std::fs::write(nextest_dir.join("nextest-t3.xml"), "<testsuites/>").unwrap();
        std::fs::write(stress_dir.join("nextest-ci.xml"), "<testsuites/>").unwrap();

        // Simulate per-phase receipts on disk: metrology green (0), nextest-t3 red (100).
        write_phase_exit(&counts_dir, "counts-deep", 0).unwrap();
        write_phase_exit(&nextest_dir, "nextest-t3", 100).unwrap();
        write_phase_exit(&stress_dir, "heavy-stress", 0).unwrap();

        let written = write_canonical_t3_manifest(root, 100).unwrap();
        let loaded = validate_dir(root).unwrap();
        assert_eq!(written, loaded);
        assert_eq!(loaded.schema_version, 1);
        assert_eq!(loaded.exit_status, 100);

        let metrology = loaded
            .runners
            .iter()
            .find(|r| r.runner == "metrology")
            .expect("metrology runner present");
        assert_eq!(
            metrology.exit_status, 0,
            "passing metrology phase must keep exit_status=0 even when overall T3 verdict=100"
        );
        let nextest = loaded
            .runners
            .iter()
            .find(|r| r.runner == "nextest")
            .expect("nextest runner present");
        assert_eq!(nextest.exit_status, 100);
        assert_eq!(
            loaded.phases,
            vec![
                PhaseEvidence {
                    phase: "counts-deep".to_owned(),
                    exit_status: 0,
                },
                PhaseEvidence {
                    phase: "heavy-stress".to_owned(),
                    exit_status: 0,
                },
                PhaseEvidence {
                    phase: "nextest-t3".to_owned(),
                    exit_status: 100,
                },
            ]
        );

        // Abnormal exit (124 timeout) on a contributing phase overrides normal
        // test failure (100) for that runner.
        let explicit = BTreeMap::from([("heavy-stress".to_owned(), 124)]);
        let combined = write_canonical_t3_manifest_with_phases(root, 100, &explicit).unwrap();
        let nextest_combined = combined
            .runners
            .iter()
            .find(|r| r.runner == "nextest")
            .expect("nextest runner present");
        assert_eq!(nextest_combined.exit_status, 124);
    }

    #[test]
    fn rejects_corrupt_phase_exit_receipt_and_preserves_v1_omitted_phases() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("vitest.xml"), "<testsuites/>").unwrap();
        // Shell-emitted v1 manifest without `phases` validates cleanly.
        let v1_json = r#"{"schema_version":1,"invocation_id":"shell-v1","step":"quick","exit_status":0,"runners":[{"runner":"vitest","exit_status":0,"junit_paths":["vitest.xml"]}],"non_test_failures":[]}"#;
        std::fs::write(root.join(MANIFEST_FILE), v1_json).unwrap();
        let parsed = validate_dir(root).unwrap();
        assert_eq!(parsed.phases, Vec::new());

        // Corrupt phase-exit.json fails closed instead of being silently ignored.
        let bad_phase = root.join("nextest-t3");
        std::fs::create_dir_all(&bad_phase).unwrap();
        std::fs::write(bad_phase.join(PHASE_EXIT_FILE), "{not valid json").unwrap();
        let err = write_canonical_t3_manifest(root, 1).unwrap_err();
        assert!(
            format!("{err:#}").contains("phase-exit.json"),
            "expected corrupt phase-exit.json error, got: {err:#}"
        );
    }
}
