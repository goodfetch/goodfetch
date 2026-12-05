//! Local gate JUnit history store and multi-runner ingestion (ADR 0064;
//! spec #4186, issue 4203 — Pillar 2 of the zero-retry foundation).
//!
//! Ingests passing and failing JUnit XML outputs directly from local `T1` and
//! `T2` gate runs across `nextest`, `vitest`, `playwright`, and `pytest`
//! without calling the GitHub Actions API, persists durable run archives under
//! `GOODFETCH_RESULTS_DIR` (defaulting to `<git-common-dir>/goodfetch-test-results`
//! outside ephemeral worktree cleanups), and maintains an append-only index
//! keyed by `(test_id, tree_hash, config, order_seed)`.
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs ban targets async crates (STYLE.md)"
)]

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::store::{self, Attempt, JobRun, KeptFile, Outcome, RunAttempt, TestRun};
use crate::git;
use crate::junit::{self, Ending};

/// Default folder name inside the repository's shared common directory when
/// `GOODFETCH_RESULTS_DIR` is unset.
pub(crate) const DEFAULT_RESULTS_FOLDER: &str = "goodfetch-test-results";

/// Append-only JSONL index filename inside the results store root.
pub(crate) const INDEX_FILE: &str = "index.jsonl";

/// Strongly typed composite key indexing every ingested test outcome for
/// downstream flake scanning and health reporting (#4203).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutcomeIndexKey {
    pub(crate) test_id: String,
    pub(crate) tree_hash: String,
    pub(crate) config: String,
    pub(crate) order_seed: Option<String>,
}

/// One indexed test outcome row stored in `index.jsonl`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct IndexedOutcome {
    #[serde(flatten)]
    pub(crate) key: OutcomeIndexKey,
    pub(crate) runner: String,
    pub(crate) suite: String,
    pub(crate) tier: String,
    pub(crate) commit: String,
    pub(crate) outcome: Outcome,
    pub(crate) duration_seconds: f64,
    pub(crate) started_at: Timestamp,
    pub(crate) archive: String,
}

/// Validated local gate outcome recorded into `jobs.jsonl` (#4203).
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
#[value(rename_all = "lowercase")]
pub(crate) enum LocalGateStatus {
    Pass,
    Fail,
}

impl LocalGateStatus {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
        }
    }
}

/// Parameters for local gate JUnit ingestion (`xtask results ingest --local`).
pub(crate) struct LocalIngest<'a> {
    pub(crate) root: &'a Path,
    pub(crate) store: PathBuf,
    pub(crate) form: String,
    pub(crate) suite: Option<String>,
    pub(crate) tier: String,
    pub(crate) status: LocalGateStatus,
    pub(crate) commit: Option<String>,
    pub(crate) tree: Option<String>,
    pub(crate) branch: Option<String>,
    pub(crate) order_seed: Option<String>,
    pub(crate) entropy_seed: Option<String>,
    pub(crate) junit_paths: Vec<PathBuf>,
}

/// Result of a local gate ingestion run.
pub(crate) struct LocalIngestReport {
    pub(crate) archive: Option<PathBuf>,
    pub(crate) files_ingested: usize,
    pub(crate) test_runs_ingested: usize,
}

/// Resolves the persistent local results store directory: explicit `--store`,
/// else `env_dir` (from `Environment.results_dir` / `GOODFETCH_RESULTS_DIR`),
/// else `<git-common-dir>/goodfetch-test-results` (strictly outside ephemeral
/// worktrees and `target/`).
pub(crate) fn resolve_store_dir(
    root: &Path,
    explicit: Option<&Path>,
    env_dir: Option<&Path>,
) -> PathBuf {
    if let Some(path) = explicit.or(env_dir) {
        return if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
    }
    let common = git::line(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map_or_else(|_| root.join(".git"), PathBuf::from);
    common.join(DEFAULT_RESULTS_FOLDER)
}

/// Reads all [`IndexedOutcome`] entries persisted in `<store>/index.jsonl`.
pub(crate) fn read_index(store: &Path) -> Result<Vec<IndexedOutcome>> {
    let path = store.join(INDEX_FILE);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let mut rows = Vec::new();
    for (line_no, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let row: IndexedOutcome = serde_json::from_str(trimmed)
            .with_context(|| format!("parsing {} line {}", path.display(), line_no + 1))?;
        rows.push(row);
    }
    Ok(rows)
}

/// Ingests local JUnit XML files from a `T1`/`T2` gate run into `local.store`.
pub(crate) fn ingest_local(local: &LocalIngest<'_>) -> Result<LocalIngestReport> {
    let files = collect_local_junit_files(local.root, &local.junit_paths)?;
    if files.is_empty() {
        return Ok(LocalIngestReport {
            archive: None,
            files_ingested: 0,
            test_runs_ingested: 0,
        });
    }

    let now = Timestamp::now();
    let meta = resolve_local_metadata(local);
    let os = host_os_name().to_owned();
    let arch = host_arch_name().to_owned();
    let run = RunAttempt {
        repository: "goodfetch/goodfetch".to_owned(),
        workflow: format!("local-gate/{}", local.form),
        run: next_local_run_id(&now),
        attempt: 1,
        event: "local-gate".to_owned(),
        branch: meta.branch,
        commit: meta.commit,
        tree: meta.tree,
        started_at: now,
    };
    let archive_rel = store::path_of(&run);
    let ctx = LocalFileContext {
        root: local.root,
        run: &run,
        suite: &meta.suite,
        tier: &local.tier,
        job: format!("local-gate-{}", local.form),
        os: &os,
        arch: &arch,
        order_seed: meta.order_seed.as_deref(),
        entropy_seed: meta.entropy_seed.as_deref(),
        archive_rel: &archive_rel,
    };

    let mut test_runs = Vec::new();
    let mut kept = Vec::new();
    let mut index_rows = Vec::new();
    for path in &files {
        ingest_local_file(path, &ctx, &mut test_runs, &mut kept, &mut index_rows)?;
    }

    let jobs = vec![JobRun {
        job: ctx.job,
        labels: vec!["local-gate".to_owned(), os, arch],
        runner_os: host_os_name().to_owned(),
        self_hosted: true,
        started_at: Some(now),
        completed_at: Some(Timestamp::now()),
        duration_seconds: 0,
        conclusion: Some(local.status.as_str().to_owned()),
    }];

    let test_runs_ingested = test_runs.len();
    let attempt = Attempt {
        run,
        test_runs,
        jobs,
    };
    let written = store::write(&local.store, &attempt, &kept)?;
    append_index(&local.store, &index_rows)?;

    Ok(LocalIngestReport {
        archive: Some(written),
        files_ingested: files.len(),
        test_runs_ingested,
    })
}

struct LocalMetadata {
    commit: String,
    tree: String,
    branch: Option<String>,
    order_seed: Option<String>,
    entropy_seed: Option<String>,
    suite: String,
}

fn resolve_local_metadata(local: &LocalIngest<'_>) -> LocalMetadata {
    let commit = local
        .commit
        .clone()
        .or_else(|| git::commit(local.root, "HEAD").ok())
        .unwrap_or_else(|| "unknown".to_owned());
    let tree = local
        .tree
        .clone()
        .or_else(|| git::line(local.root, &["rev-parse", "--verify", "HEAD^{tree}"]).ok())
        .unwrap_or_else(|| "unknown".to_owned());
    let branch = local
        .branch
        .clone()
        .or_else(|| git::line(local.root, &["rev-parse", "--abbrev-ref", "HEAD"]).ok())
        .filter(|name| !name.is_empty() && name != "HEAD");
    let order_seed = local
        .order_seed
        .clone()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            tree.get(..16)
                .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                .map(|seed| seed.to_string())
        });
    let entropy_seed = local
        .entropy_seed
        .clone()
        .filter(|value| !value.trim().is_empty());
    let suite = local.suite.clone().unwrap_or_else(|| {
        if local.form == "quick" {
            "quick".to_owned()
        } else {
            "pre-merge".to_owned()
        }
    });
    LocalMetadata {
        commit,
        tree,
        branch,
        order_seed,
        entropy_seed,
        suite,
    }
}

struct LocalFileContext<'a> {
    root: &'a Path,
    run: &'a RunAttempt,
    suite: &'a str,
    tier: &'a str,
    job: String,
    os: &'a str,
    arch: &'a str,
    order_seed: Option<&'a str>,
    entropy_seed: Option<&'a str>,
    archive_rel: &'a str,
}

fn ingest_local_file(
    path: &Path,
    ctx: &LocalFileContext<'_>,
    test_runs: &mut Vec<TestRun>,
    kept: &mut Vec<KeptFile>,
    index_rows: &mut Vec<IndexedOutcome>,
) -> Result<()> {
    let contents = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = std::str::from_utf8(&contents)
        .with_context(|| format!("{} is not UTF-8", path.display()))?;
    let runner = junit::infer_runner(path);
    let runtime = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(junit::file_runtime)
        .map(str::to_owned);
    let config = format_config(ctx.os, ctx.arch, runtime.as_deref());
    let cases = junit::test_cases(runner, text)
        .with_context(|| format!("parsing {} ({runner})", path.display()))?;

    for case in cases {
        let outcome = match case.ending {
            Ending::Passed => Outcome::Passed,
            Ending::Failed => Outcome::Failed,
            Ending::Skipped => Outcome::Skipped,
        };
        index_rows.push(IndexedOutcome {
            key: OutcomeIndexKey {
                test_id: case.test.clone(),
                tree_hash: ctx.run.tree.clone(),
                config: config.clone(),
                order_seed: ctx.order_seed.map(str::to_owned),
            },
            runner: runner.to_owned(),
            suite: ctx.suite.to_owned(),
            tier: ctx.tier.to_owned(),
            commit: ctx.run.commit.clone(),
            outcome,
            duration_seconds: case.duration_seconds,
            started_at: ctx.run.started_at,
            archive: ctx.archive_rel.to_owned(),
        });
        test_runs.push(TestRun {
            test: case.test,
            runner: runner.to_owned(),
            suite: ctx.suite.to_owned(),
            tier: ctx.tier.to_owned(),
            job: ctx.job.clone(),
            os: ctx.os.to_owned(),
            arch: ctx.arch.to_owned(),
            runtime: runtime.clone(),
            shard: "local".to_owned(),
            commit: ctx.run.commit.clone(),
            tree: ctx.run.tree.clone(),
            workflow: ctx.run.workflow.clone(),
            run: ctx.run.run,
            attempt: ctx.run.attempt,
            started_at: ctx.run.started_at,
            outcome,
            duration_seconds: case.duration_seconds,
            order_seed: ctx.order_seed.map(str::to_owned),
            entropy_seed: ctx.entropy_seed.map(str::to_owned),
        });
    }

    let rel = path
        .strip_prefix(ctx.root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    kept.push(KeptFile {
        path: format!("local-{runner}/{}", rel.trim_start_matches('/')),
        contents,
    });
    Ok(())
}

fn append_index(store: &Path, rows: &[IndexedOutcome]) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(store)
        .with_context(|| format!("creating results store {}", store.display()))?;
    let path = store.join(INDEX_FILE);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    for row in rows {
        serde_json::to_writer(&mut file, row)?;
        file.write_all(b"\n")?;
    }
    Ok(())
}

fn next_local_run_id(now: &Timestamp) -> u64 {
    let micros = u64::try_from(now.as_microsecond()).unwrap_or(0);
    let pid_part = u64::from(std::process::id() % 1000);
    micros.saturating_mul(1000).saturating_add(pid_part)
}

fn collect_local_junit_files(root: &Path, explicit: &[PathBuf]) -> Result<Vec<PathBuf>> {
    let mut seen = BTreeSet::new();
    if explicit.is_empty() {
        let manifests = crate::junit::manifest::collect_evidence_manifests(root)?;
        if !manifests.is_empty() {
            for (dir, manifest) in manifests {
                collect_manifest_junit_files(&dir, &manifest, &mut seen)?;
            }
            return Ok(seen.into_iter().collect());
        }
    }
    let candidates: Vec<PathBuf> = if explicit.is_empty() {
        let t2_junit_dir = root.join("target/t2-junit");
        let has_chunk_xmls = t2_junit_dir.is_dir()
            && std::fs::read_dir(&t2_junit_dir).is_ok_and(|entries| {
                entries
                    .filter_map(std::result::Result::ok)
                    .any(|entry| is_xml(&entry.path()))
            });
        let mut defaults = vec![
            root.join("target/nextest/quick/junit.xml"),
            root.join("target/nextest/default/junit.xml"),
            root.join("target/smoke-junit"),
            root.join("target/junit"),
        ];
        if has_chunk_xmls {
            defaults.push(t2_junit_dir);
        } else {
            defaults.push(root.join("target/nextest/ci/junit.xml"));
            defaults.push(root.join("target/nextest/t2/junit.xml"));
        }
        defaults
    } else {
        explicit
            .iter()
            .map(|p| {
                if p.is_absolute() {
                    p.clone()
                } else {
                    root.join(p)
                }
            })
            .collect()
    };

    for candidate in candidates {
        if candidate.is_file() {
            if is_xml(&candidate) {
                seen.insert(candidate);
            }
        } else if candidate.is_dir() {
            let manifest_path = candidate.join(crate::junit::manifest::MANIFEST_FILE);
            if manifest_path.is_file() {
                let manifest = crate::junit::manifest::read_manifest(&candidate)?;
                collect_manifest_junit_files(&candidate, &manifest, &mut seen)?;
            } else {
                walk_xml(&candidate, &mut seen, true)?;
            }
        } else if !explicit.is_empty() {
            bail!("JUnit input `{}` does not exist", candidate.display());
        }
    }

    Ok(seen.into_iter().collect())
}

fn collect_manifest_junit_files(
    dir: &Path,
    manifest: &crate::junit::manifest::EvidenceManifest,
    seen: &mut BTreeSet<PathBuf>,
) -> Result<()> {
    let raw_dir = dir.join(crate::junit::manifest::RAW_ATTEMPTS_DIR);
    let mut raw_xmls = BTreeSet::new();
    if raw_dir.is_dir() {
        walk_xml(&raw_dir, &mut raw_xmls, false)?;
    }
    if raw_xmls.is_empty() {
        for junit in crate::junit::manifest::resolved_junit_paths(dir, manifest)? {
            if is_xml(&junit) {
                seen.insert(junit);
            }
        }
        return Ok(());
    }
    let raw_runners: BTreeSet<&'static str> = raw_xmls
        .iter()
        .map(|path| junit::infer_runner(path))
        .collect();
    seen.extend(raw_xmls);
    for junit in crate::junit::manifest::resolved_junit_paths(dir, manifest)? {
        if is_xml(&junit) && !raw_runners.contains(junit::infer_runner(&junit)) {
            seen.insert(junit);
        }
    }
    Ok(())
}

fn walk_xml(dir: &Path, out: &mut BTreeSet<PathBuf>, skip_merged: bool) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            if skip_merged
                && path
                    .file_name()
                    .is_some_and(|name| name == crate::junit::manifest::MERGED_DIR)
            {
                continue;
            }
            walk_xml(&path, out, skip_merged)?;
        } else if is_xml(&path) {
            out.insert(path);
        }
    }
    Ok(())
}

fn is_xml(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
}

fn format_config(os: &str, arch: &str, runtime: Option<&str>) -> String {
    match runtime {
        Some(rt) => format!("{os}-{arch}-{rt}"),
        None => format!("{os}-{arch}"),
    }
}

const fn host_os_name() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        std::env::consts::OS
    }
}

fn host_arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_local_junit_excludes_red_steps_and_deduplicates_chunked_ci_xml() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            "target/nextest/ci/junit.xml",
            "target/t2-junit/chunk-1.xml",
            "target/t2-junit/chunk-2.xml",
            "target/red-steps/pre-merge/nextest/ci/junit.xml",
            "target/junit/vitest.xml",
        ] {
            let full = root.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, "<testsuites/>").unwrap();
        }

        let files = collect_local_junit_files(root, &[]).unwrap();
        let rels: Vec<String> = files
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rels,
            vec![
                "target/junit/vitest.xml",
                "target/t2-junit/chunk-1.xml",
                "target/t2-junit/chunk-2.xml",
            ]
        );
    }

    #[test]
    fn collect_local_junit_includes_unchunked_t2_and_smoke_junit_xml() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            "target/nextest/t2/junit.xml",
            "target/smoke-junit/nextest.xml",
            "target/junit/vitest.xml",
        ] {
            let full = root.join(rel);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(&full, "<testsuites/>").unwrap();
        }

        let files = collect_local_junit_files(root, &[]).unwrap();
        let rels: Vec<String> = files
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rels,
            vec![
                "target/junit/vitest.xml",
                "target/nextest/t2/junit.xml",
                "target/smoke-junit/nextest.xml",
            ]
        );
    }

    #[test]
    fn collect_local_junit_prefers_immutable_evidence_manifests_across_all_runners() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let non_rust = root.join("target/gate-evidence/001-t2-suite-non-rust");
        let smoke = root.join("target/gate-evidence/002-smoke-journeys");
        std::fs::create_dir_all(&non_rust).unwrap();
        std::fs::create_dir_all(&smoke).unwrap();
        for name in ["vitest.xml", "playwright.xml", "pytest.xml"] {
            std::fs::write(non_rust.join(name), "<testsuites/>").unwrap();
        }
        std::fs::write(
            non_rust.join("manifest.json"),
            r#"{"schema_version":1,"invocation_id":"001-t2-suite-non-rust","step":"t2-suite","chunk":"non-rust","exit_status":0,"runners":[{"runner":"vitest","exit_status":0,"junit_paths":["vitest.xml"]},{"runner":"playwright","exit_status":0,"junit_paths":["playwright.xml"]},{"runner":"pytest","exit_status":0,"junit_paths":["pytest.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();
        std::fs::write(smoke.join("nextest.xml"), "<testsuites/>").unwrap();
        std::fs::write(
            smoke.join("manifest.json"),
            r#"{"schema_version":1,"invocation_id":"002-smoke-journeys","step":"smoke-journeys","exit_status":0,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();

        let files = collect_local_junit_files(root, &[]).unwrap();
        let rels: Vec<String> = files
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            rels,
            vec![
                "target/gate-evidence/001-t2-suite-non-rust/playwright.xml",
                "target/gate-evidence/001-t2-suite-non-rust/pytest.xml",
                "target/gate-evidence/001-t2-suite-non-rust/vitest.xml",
                "target/gate-evidence/002-smoke-journeys/nextest.xml",
            ]
        );
    }

    #[test]
    fn collect_and_ingest_raw_attempts_flags_fail_to_pass_as_flaky_in_scan() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let ev_dir = root.join("target/gate-evidence/001-t2-suite-resumed");
        let raw_dir = ev_dir.join(crate::junit::manifest::RAW_ATTEMPTS_DIR);
        std::fs::create_dir_all(&raw_dir).unwrap();

        let merged_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="0" errors="0">
  <testsuite name="crate-a::unit" tests="2" failures="0" errors="0">
    <testcase classname="crate-a::unit" name="steady" time="0.01"/>
    <testcase classname="crate-a::unit" name="flaky" time="0.01"/>
  </testsuite>
</testsuites>"#;
        let attempt_1_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1" errors="0">
  <testsuite name="crate-a::unit" tests="2" failures="1" errors="0">
    <testcase classname="crate-a::unit" name="steady" time="0.01"/>
    <testcase classname="crate-a::unit" name="flaky" time="0.01">
      <failure message="boom">failed on attempt 1</failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let attempt_2_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="1" failures="0" errors="0">
  <testsuite name="crate-a::unit" tests="1" failures="0" errors="0">
    <testcase classname="crate-a::unit" name="flaky" time="0.01"/>
  </testsuite>
</testsuites>"#;

        std::fs::write(ev_dir.join("nextest.xml"), merged_xml).unwrap();
        std::fs::write(raw_dir.join("nextest-attempt-1.xml"), attempt_1_xml).unwrap();
        std::fs::write(raw_dir.join("nextest-attempt-2.xml"), attempt_2_xml).unwrap();
        std::fs::write(
            ev_dir.join("manifest.json"),
            r#"{"schema_version":1,"invocation_id":"001-t2-suite-resumed","step":"t2-suite","chunk":"resumed","exit_status":0,"runners":[{"runner":"nextest","exit_status":0,"junit_paths":["nextest.xml"]}],"non_test_failures":[]}"#,
        )
        .unwrap();

        let auto_files = collect_local_junit_files(root, &[]).unwrap();
        let auto_rels: Vec<String> = auto_files
            .iter()
            .map(|p| p.strip_prefix(root).unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            auto_rels,
            vec![
                "target/gate-evidence/001-t2-suite-resumed/raw-attempts/nextest-attempt-1.xml",
                "target/gate-evidence/001-t2-suite-resumed/raw-attempts/nextest-attempt-2.xml",
            ]
        );

        let explicit_files =
            collect_local_junit_files(root, std::slice::from_ref(&ev_dir)).unwrap();
        assert_eq!(explicit_files, auto_files);
        assert_eq!(crate::junit::file_runtime("nextest-attempt-1.xml"), None);
        assert_eq!(crate::junit::file_runtime("vitest-attempt-2.xml"), None);

        let store_dir = dir.path().join("results-store");
        let report = ingest_local(&LocalIngest {
            root,
            store: store_dir.clone(),
            form: "t2".to_owned(),
            suite: Some("t2".to_owned()),
            tier: "t2".to_owned(),
            status: LocalGateStatus::Pass,
            commit: Some("1111111111111111111111111111111111111111".to_owned()),
            tree: Some("2222222222222222222222222222222222222222".to_owned()),
            branch: Some("spec/test".to_owned()),
            order_seed: Some("seed123".to_owned()),
            entropy_seed: None,
            junit_paths: Vec::new(),
        })
        .unwrap();
        assert_eq!(report.files_ingested, 2);
        assert_eq!(report.test_runs_ingested, 3);

        let scan = crate::scan::scan_local(
            &store_dir,
            None,
            crate::scan::ScanWindow::current_two_months(),
        )
        .unwrap();
        assert_eq!(scan.flaky.len(), 1, "expected flaky test: {:?}", scan.flaky);
        assert_eq!(scan.flaky[0].runner, "nextest");
        assert!(scan.flaky[0].test_id.ends_with("flaky"));
        assert_eq!(scan.flaky[0].passes, 1);
        assert_eq!(scan.flaky[0].failures, 1);
    }

    #[test]
    fn collect_local_junit_fallback_skips_merged_directory_when_manifest_absent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let junit_dir = root.join("target/t3-junit/nextest-t3");
        let merged_dir = junit_dir.join("merged");
        std::fs::create_dir_all(&merged_dir).unwrap();
        let kept = junit_dir.join("nextest.xml");
        let skipped = merged_dir.join("nextest-merged.xml");
        std::fs::write(&kept, "<testsuite name=\"a\"/>").unwrap();
        std::fs::write(&skipped, "<testsuite name=\"merged\"/>").unwrap();

        let files = collect_local_junit_files(root, &[junit_dir]).unwrap();
        assert_eq!(files, vec![kept]);
    }
}
