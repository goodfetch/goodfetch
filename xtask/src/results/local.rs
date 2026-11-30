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

/// Environment variable selecting the persistent local JUnit history store.
pub(crate) const RESULTS_DIR_ENV: &str = "GOODFETCH_RESULTS_DIR";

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

/// Parameters for local gate JUnit ingestion (`xtask results ingest --local`).
pub(crate) struct LocalIngest<'a> {
    pub(crate) root: &'a Path,
    pub(crate) store: PathBuf,
    pub(crate) form: String,
    pub(crate) suite: Option<String>,
    pub(crate) tier: String,
    pub(crate) status: String,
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
/// else `GOODFETCH_RESULTS_DIR`, else `<git-common-dir>/goodfetch-test-results`
/// (strictly outside ephemeral worktrees and `target/`).
pub(crate) fn resolve_store_dir(root: &Path, explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return if path.is_absolute() {
            path.to_path_buf()
        } else {
            root.join(path)
        };
    }
    if let Ok(env_dir) = std::env::var(RESULTS_DIR_ENV) {
        let trimmed = env_dir.trim();
        if !trimmed.is_empty() {
            let path = PathBuf::from(trimmed);
            return if path.is_absolute() {
                path
            } else {
                root.join(path)
            };
        }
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
    let meta = resolve_local_metadata(local, now);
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
        conclusion: Some(local.status.clone()),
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

fn resolve_local_metadata(local: &LocalIngest<'_>, _now: Timestamp) -> LocalMetadata {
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
        .or_else(|| std::env::var("GOODFETCH_ORDER_SEED").ok())
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            tree.get(..16)
                .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                .map(|seed| seed.to_string())
        });
    let entropy_seed = local
        .entropy_seed
        .clone()
        .or_else(|| std::env::var("GOODFETCH_TEST_SEED").ok())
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
    let runner = infer_local_runner(path);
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
    let candidates: Vec<PathBuf> = if explicit.is_empty() {
        vec![
            root.join("target/nextest/quick/junit.xml"),
            root.join("target/nextest/ci/junit.xml"),
            root.join("target/nextest/default/junit.xml"),
            root.join("target/junit"),
            root.join("target/t2-junit"),
            root.join("target/red-steps"),
        ]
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
            walk_xml(&candidate, &mut seen)?;
        } else if !explicit.is_empty() {
            bail!("JUnit input `{}` does not exist", candidate.display());
        }
    }

    Ok(seen.into_iter().collect())
}

fn walk_xml(dir: &Path, out: &mut BTreeSet<PathBuf>) -> Result<()> {
    for entry in std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            walk_xml(&path, out)?;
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

fn infer_local_runner(path: &Path) -> &'static str {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    match junit::runner(file_name) {
        "nextest" => "nextest",
        "vitest" => "vitest",
        "playwright" => "playwright",
        "pytest" => "pytest",
        _ => {
            let full = path.to_string_lossy();
            if full.contains("nextest") || full.contains("t2-junit") {
                "nextest"
            } else if full.contains("vitest") {
                "vitest"
            } else if full.contains("playwright") {
                "playwright"
            } else if full.contains("pytest") {
                "pytest"
            } else {
                "nextest"
            }
        }
    }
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
