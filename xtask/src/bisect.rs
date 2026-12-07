//! Automated `T3` red-run triage (`just t3-triage <runner> <test-id>`;
//! ADR 0064 & ADR 0135, spec `#4188` / `#4217`, `D1`/`D3`).
//!
//! 1. Runs 5 isolated targeted replays of **only** the failing test (reusing
//!    `flake_check::run_once` under locked `retries = 0`).
//! 2. If all replays pass (`not-reproduced`), warns about possible environment
//!    mismatch, skips bisect and automatic quarantine, and emits an actionable
//!    manual `quarantine-triage` command hint (plus a mandatory manual-triage
//!    action when the local results store already holds same-tree pass+fail
//!    history; `X-23`, `#4527`).
//! 3. If some replays pass and some fail (`flaky`), files or updates a
//!    `flaky-test` issue for same-day `quarantine.toml` entry and skips bisect.
//! 4. If all 5 replays fail deterministically (`0/5` passed), runs
//!    `git bisect --first-parent` between the last green `T3` commit and `HEAD`
//!    in a temporary detached worktree executing **only** that single test
//!    (never the full gate), and emits a structured culprit report naming the
//!    introducing spec PR and mandatory action (priority fix-forward ticket
//!    blocking the next merge in that area, or full PR revert on
//!    compile/safety/durability break).
//!
//! Size: one self-contained `t3-triage` / `triage-from-junit` workflow (JUnit
//! intake, 5x flake filter, detached-worktree bisect, report rendering, and
//! inline unit tests).
#![expect(
    clippy::disallowed_methods,
    reason = "xtask is synchronous; the blocking-fs and blocking-process bans target async crates (STYLE.md)"
)]

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context as _, Result, bail};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::environment::Environment;
use crate::flake_check::{self, ReplayOutcome};
use crate::gate::t3;
use crate::git;
use crate::github;
use crate::issues::{Issues, Label};
use crate::junit::{self, Ending, manifest};
use crate::junit_summary;
use crate::output;
use crate::owners::Owners;
use crate::phase_env::{self, PhaseEnv};
use crate::runners::{Runner, TestId};
use crate::scan;

/// CLI arguments for `xtask t3-triage`.
#[derive(clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flag struct with independent boolean flags"
)]
pub(crate) struct T3TriageArguments {
    /// Runner owning the failing test (`nextest`, `vitest`, `playwright`, `pytest`).
    #[arg(long, value_enum)]
    runner: Runner,
    /// Failing test ID as its runner names it.
    #[arg(long = "test")]
    test_id: String,
    /// Known-good baseline commit; defaults to `last_green_commit` in `<records>/t3-state.json`.
    #[arg(long)]
    good: Option<String>,
    /// Bad commit to bisect from (defaults to `HEAD`).
    #[arg(long, default_value = "HEAD")]
    bad: String,
    /// Shared gate records directory holding `t3-state.json`.
    #[arg(long)]
    records: Option<PathBuf>,
    /// Number of isolated flake-filter replays before bisecting (default 5).
    #[arg(
        long,
        default_value_t = NonZeroU32::new(flake_check::DEFAULT_REPETITIONS)
            .expect("invariant: DEFAULT_REPETITIONS is 5")
    )]
    count: NonZeroU32,
    /// Optional Cargo profile forwarded to `cargo nextest run`.
    #[arg(long)]
    cargo_profile: Option<String>,
    /// Optional single-test shell command executed via `sh -c` in place of the
    /// default runner command (used by synthetic Git repo tests and custom probes).
    #[arg(long)]
    test_command: Option<String>,
    /// Optional `phase-env.json` path recording the failing phase's cgroup
    /// (`allowed_cpus`, `memory_high`) and `order_seed` for matching replays.
    #[arg(long)]
    phase_env: Option<PathBuf>,
    /// Optional fixed `GOODFETCH_TEST_SEED` captured from a failing simulation
    /// JUnit report (`nextest-simulation-seed-<SEED>.xml`) for deterministic replay.
    #[arg(long)]
    simulation_seed: Option<u64>,
    /// Optional `GOODFETCH_TEST_SEED` extracted from JUnit failure/output
    /// (`goodfetch-test-seed=<SEED>`) and replayed on iteration 1 (`F-04`).
    #[arg(long)]
    test_seed: Option<u64>,
    /// Set `GOODFETCH_SWARM_T3=1` during replay/bisect (automatically enabled
    /// by `triage-from-junit` for `swarm-dst-proptest` simulation JUnit files).
    #[arg(long)]
    swarm_t3: bool,
    /// Skip `git bisect --first-parent` even when all targeted replays fail (`N-16a`).
    #[arg(long)]
    no_bisect: bool,
    /// Require fresh JUnit positive proof even when `--test-command` is used (`F-12`).
    #[arg(long, hide = true)]
    require_replay_junit: bool,
    /// Optional failure severity override (`normal`, `compile`, `safety`, `durability`).
    #[arg(long, value_enum, default_value = "normal")]
    severity: FailureSeverity,
    /// Skip filing or updating a GitHub `flaky-test` issue when flaky.
    #[arg(long)]
    local_only: bool,
    /// Emit machine-readable JSON report instead of plain text.
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    github: github::Arguments,
}

/// CLI arguments for `xtask triage-from-junit` (wired at the end of a red `T3`).
#[derive(clap::Args)]
pub(crate) struct TriageFromJunitArguments {
    /// JUnit XML file(s) produced by the failed `T3` run.
    #[arg(long = "junit", required = true)]
    junit: Vec<PathBuf>,
    /// Shared gate records directory holding `t3-state.json`.
    #[arg(long)]
    records: Option<PathBuf>,
    /// Maximum number of failing tests to triage automatically (default 5).
    #[arg(long, default_value_t = 5)]
    max_failures: usize,
    /// Skip `git bisect --first-parent` during automated triage (`N-16a`).
    #[arg(long)]
    no_bisect: bool,
    /// Skip filing GitHub issues when offline.
    #[arg(long)]
    local_only: bool,
    /// Optional single-test shell command override for deterministic fixture tests.
    #[arg(long, hide = true)]
    test_command: Option<String>,
    /// Require fresh JUnit positive proof even when `--test-command` is used.
    #[arg(long, hide = true)]
    require_replay_junit: bool,
    #[command(flatten)]
    github: github::Arguments,
}

/// Explicit severity classification informing the mandatory red-action policy.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FailureSeverity {
    Normal,
    Compile,
    Safety,
    Durability,
}

/// Classification produced by `just t3-triage`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum TriageOutcome {
    Flaky,
    NotReproduced,
    DeterministicRegression,
    BisectUnavailable,
    NonReplayable,
    Inconclusive,
}

/// Mandatory action for a deterministic `T3` regression (`D1`/`D3`, `#4217`).
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum MandatoryAction {
    /// Open a priority fix-forward ticket blocking the next merge in that area.
    PriorityFixForward,
    /// Full PR revert on compile, safety, security, or durability break.
    FullRevert,
    /// Review or file a flaky-test issue and run the manual quarantine-triage
    /// command when a `NotReproduced` test already has same-tree pass+fail
    /// history in the local results store (`X-23`, `#4527`).
    ManualQuarantineTriage,
}

impl MandatoryAction {
    const fn description(self) -> &'static str {
        match self {
            Self::PriorityFixForward => {
                "priority fix-forward ticket blocking the next merge in this area"
            }
            Self::FullRevert => "full PR revert (compile, safety, security, or durability break)",
            Self::ManualQuarantineTriage => {
                "review or file a flaky-test issue and run the manual quarantine-triage command (same-tree pass+fail history recorded in local results store)"
            }
        }
    }
}

/// Structured culprit or flake report emitted by `just t3-triage`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct TriageReport {
    pub(crate) runner: String,
    pub(crate) test_id: String,
    pub(crate) outcome: TriageOutcome,
    pub(crate) count: u32,
    pub(crate) passed: u32,
    pub(crate) failed: u32,
    #[serde(default)]
    pub(crate) inconclusive: u32,
    pub(crate) bisect_skipped: bool,
    pub(crate) flaky_issue_action: Option<String>,
    pub(crate) quarantine_command: Option<String>,
    pub(crate) good_commit: Option<String>,
    pub(crate) bad_commit: Option<String>,
    pub(crate) culprit_commit: Option<String>,
    pub(crate) culprit_subject: Option<String>,
    pub(crate) introducing_pr: Option<u64>,
    pub(crate) mandatory_action: Option<MandatoryAction>,
    pub(crate) bisect_steps: usize,
    pub(crate) note: Option<String>,
}

/// Temporary detached Git worktree used for isolated `git bisect --first-parent`.
struct BisectWorktree<'a> {
    repo_root: &'a Path,
    _tempdir: tempfile::TempDir,
    path: PathBuf,
}

impl<'a> BisectWorktree<'a> {
    fn create(repo_root: &'a Path, bad_commit: &str) -> Result<Self> {
        let tempdir = tempfile::tempdir().context("creating temporary bisect worktree folder")?;
        let path = tempdir.path().join("bisect");
        let output = Command::new("git")
            .current_dir(repo_root)
            .args(["worktree", "add", "--quiet", "--detach"])
            .arg(&path)
            .arg(bad_commit)
            .output()
            .context("starting `git worktree add` for bisect")?;
        if !output.status.success() {
            bail!(
                "`git worktree add --detach` failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(Self {
            repo_root,
            _tempdir: tempdir,
            path,
        })
    }
}

impl Drop for BisectWorktree<'_> {
    fn drop(&mut self) {
        let _ = Command::new("git")
            .current_dir(&self.path)
            .args(["bisect", "reset"])
            .output();
        let _ = Command::new("git")
            .current_dir(self.repo_root)
            .args(["worktree", "remove", "--force"])
            .arg(&self.path)
            .output();
    }
}

pub(crate) fn run(arguments: &T3TriageArguments, environment: &Environment) -> Result<ExitCode> {
    let report = triage_one(arguments, environment)?;
    if arguments.json {
        output::line(&serde_json::to_string_pretty(&report)?);
    } else {
        output::line(&render_report(&report));
    }
    Ok(ExitCode::SUCCESS)
}

/// One canonical JUnit XML input for `triage-from-junit`, with optional
/// explicit runner name from `manifest.json` (`F-06`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct JunitInput {
    path: PathBuf,
    manifest_runner: Option<String>,
}

fn collect_manifest_inputs(dir: &Path, out: &mut Vec<JunitInput>) -> Result<()> {
    let manifest = manifest::read_manifest(dir)?;
    for runner_ev in manifest.runners {
        for rel in runner_ev.junit_paths {
            let rel_path = Path::new(&rel);
            if manifest::is_non_canonical_t3_path(rel_path) {
                continue;
            }
            let full = dir.join(rel_path);
            if full
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
            {
                out.push(JunitInput {
                    path: full,
                    manifest_runner: Some(runner_ev.runner.clone()),
                });
            }
        }
    }
    Ok(())
}

fn collect_junit_files_fallback(path: &Path, out: &mut Vec<JunitInput>) -> Result<()> {
    if path.is_file() {
        if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
        {
            out.push(JunitInput {
                path: path.to_path_buf(),
                manifest_runner: None,
            });
        }
        return Ok(());
    }
    if !path.is_dir() {
        return Ok(());
    }
    if path.join(manifest::MANIFEST_FILE).is_file() {
        return collect_manifest_inputs(path, out);
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
        .with_context(|| format!("reading JUnit directory `{}`", path.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for entry in entries {
        if entry
            .file_name()
            .is_some_and(|name| name == manifest::RAW_ATTEMPTS_DIR || name == manifest::MERGED_DIR)
        {
            continue;
        }
        collect_junit_files_fallback(&entry, out)?;
    }
    Ok(())
}

fn collect_triage_junit_inputs(root_path: &Path) -> Result<Vec<JunitInput>> {
    let mut inputs = Vec::new();
    collect_junit_files_fallback(root_path, &mut inputs)?;
    inputs.sort();
    inputs.dedup_by(|a, b| a.path == b.path);
    Ok(inputs)
}

/// One failing test discovered from a phase's canonical JUnit XML snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
struct PhaseFailure {
    phase_key: String,
    runner: Runner,
    test_id: String,
    phase_env_path: Option<PathBuf>,
    simulation_seed: Option<u64>,
    test_seed: Option<u64>,
    swarm_t3: bool,
    non_replayable_reason: Option<String>,
}

/// Balanced failure selection across `(phase, runner)` buckets (`F-05`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct FailureSelection {
    all: Vec<PhaseFailure>,
    selected: Vec<PhaseFailure>,
    omitted: Vec<PhaseFailure>,
}

fn vitest_unhandled_error_reason(runner: Runner, classname: &str) -> Option<String> {
    flake_check::is_vitest_unhandled_error(runner, classname).then(|| {
        format!(
            "non-replayable synthetic Vitest unhandled error (classname == {:?}); inspect phase log instead of replaying",
            flake_check::VITEST_UNHANDLED_ERRORS_CLASSNAME
        )
    })
}

/// Extracts `<SEED>` from a simulation JUnit path of the form
/// `nextest-simulation-seed-<SEED>.xml` or
/// `.../simulation-seed-<SEED>/junit.xml`.
fn parse_simulation_seed_from_junit(path: &Path) -> Option<u64> {
    let name = path.file_name()?.to_str()?;
    if let Some(seed) = name
        .strip_prefix("nextest-simulation-seed-")
        .and_then(|rest| rest.strip_suffix(".xml"))
    {
        return seed.parse::<u64>().ok();
    }
    if name == "junit.xml" {
        let parent_seed = path
            .parent()?
            .file_name()?
            .to_str()?
            .strip_prefix("simulation-seed-")?;
        return parent_seed.parse::<u64>().ok();
    }
    None
}

/// Whether a JUnit failure originated from the `swarm-dst-proptest` T3 phase
/// with a captured simulation seed and therefore needs `GOODFETCH_SWARM_T3=1`.
fn is_swarm_t3_simulation(phase_key: &str, simulation_seed: Option<u64>) -> bool {
    phase_key == "swarm-dst-proptest" && simulation_seed.is_some()
}

/// Orders every unique `(runner, test_id)` failure by round-robin across sorted
/// `(phase, runner)` buckets (`F-05`) and splits into `selected` (up to
/// `max_failures`) and `omitted` so no phase or runner can starve another.
fn select_balanced_failures(
    by_bucket: BTreeMap<(String, Runner), VecDeque<PhaseFailure>>,
    max_failures: usize,
) -> FailureSelection {
    let mut queues: Vec<VecDeque<PhaseFailure>> = by_bucket.into_values().collect();
    let mut seen: BTreeSet<(Runner, String)> = BTreeSet::new();
    let mut all = Vec::new();
    loop {
        let mut progressed = false;
        for queue in &mut queues {
            while let Some(candidate) = queue.pop_front() {
                if seen.insert((candidate.runner, candidate.test_id.clone())) {
                    all.push(candidate);
                    progressed = true;
                    break;
                }
            }
        }
        if !progressed {
            break;
        }
    }
    let split_at = max_failures.min(all.len());
    let selected = all[..split_at].to_vec();
    let omitted = all[split_at..].to_vec();
    FailureSelection {
        all,
        selected,
        omitted,
    }
}

fn phase_dir_for_junit(root: &Path, file: &Path) -> (String, Option<PathBuf>) {
    if root.is_dir()
        && let Ok(rel) = file.strip_prefix(root)
        && let Some(first) = rel.components().next()
    {
        let first_str = first.as_os_str().to_string_lossy().into_owned();
        if rel.components().count() > 1 {
            return (first_str.clone(), Some(root.join(first_str)));
        }
    }
    let parent = file.parent().map(Path::to_path_buf);
    let key = parent.as_ref().and_then(|p| p.file_name()).map_or_else(
        || "default".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    (key, parent)
}

fn collect_phase_failures(
    arguments: &TriageFromJunitArguments,
    environment: &Environment,
) -> Result<BTreeMap<(String, Runner), VecDeque<PhaseFailure>>> {
    let mut by_bucket: BTreeMap<(String, Runner), VecDeque<PhaseFailure>> = BTreeMap::new();
    for raw_path in &arguments.junit {
        let root_path = environment.path(raw_path);
        for input in collect_triage_junit_inputs(&root_path)? {
            let path = input.path;
            let (phase_key, phase_dir) = phase_dir_for_junit(&root_path, &path);
            let raw_runner = input
                .manifest_runner
                .as_deref()
                .or_else(|| junit::infer_runner_strict(&path));
            if matches!(phase_key.as_str(), "counts-deep" | "perf")
                || raw_runner == Some("metrology")
                || path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("metrology-"))
            {
                continue;
            }
            let Some(runner) = raw_runner.and_then(Runner::from_name) else {
                let label = raw_runner.unwrap_or_else(|| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .map_or("<unknown>", junit::runner)
                });
                output::error(&format!(
                    "warning: rejecting JUnit `{}` with unknown runner `{label}` (expected nextest, vitest, playwright, or pytest); not falling back to nextest",
                    path.display()
                ));
                continue;
            };
            let xml = std::fs::read_to_string(&path)
                .with_context(|| format!("reading JUnit `{}`", path.display()))?;
            let phase_env_path = phase_dir
                .map(|dir| dir.join("phase-env.json"))
                .filter(|p| p.is_file());
            let simulation_seed = parse_simulation_seed_from_junit(&path);
            let swarm_t3 = is_swarm_t3_simulation(&phase_key, simulation_seed);
            let queue = by_bucket.entry((phase_key.clone(), runner)).or_default();
            for case in junit::test_cases(runner.name(), &xml)? {
                if case.ending == Ending::Failed {
                    let test_seed = junit_summary::extract_test_seed(&case);
                    let non_replayable_reason =
                        vitest_unhandled_error_reason(runner, &case.classname);
                    queue.push_back(PhaseFailure {
                        phase_key: phase_key.clone(),
                        runner,
                        test_id: case.test,
                        phase_env_path: phase_env_path.clone(),
                        simulation_seed,
                        test_seed,
                        swarm_t3,
                        non_replayable_reason,
                    });
                }
            }
        }
    }
    Ok(by_bucket)
}

const FUZZ_RECEIPT_FILE: &str = "fuzz-receipt.json";
const FUZZ_RECEIPT_SCHEMA_VERSION: u32 = 1;

/// Structured fuzz phase receipt emitted by `ci/fuzz-nightly.sh` (`T03`, `X-40`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct FuzzReceipt {
    schema_version: u32,
    #[serde(rename = "commit")]
    _commit: String,
    #[serde(rename = "mode")]
    _mode: String,
    #[serde(rename = "stage")]
    _stage: String,
    status: String,
    targets_expected: usize,
    targets_with_receipt: usize,
    #[serde(default)]
    failures: Vec<FuzzReceiptFailure>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct FuzzReceiptFailure {
    target_key: String,
    #[serde(rename = "crate_dir")]
    _crate_dir: String,
    #[serde(rename = "target_name")]
    _target_name: String,
    failure_class: String,
    exit_status: Option<i32>,
    artifact_path: Option<String>,
    replay_command: String,
    log_path: String,
}

/// One fuzz target failure ingested from a `fuzz-receipt.json` under the T3
/// evidence directory (`X-40`).
#[derive(Clone, Debug, PartialEq, Eq)]
struct FuzzPhaseFailure {
    phase_key: String,
    target_key: String,
    failure_class: String,
    exit_status: Option<i32>,
    artifact_path: Option<String>,
    replay_command: String,
    log_path: String,
}

fn collect_fuzz_receipt_paths(path: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    if path.is_file() {
        if path
            .file_name()
            .is_some_and(|name| name == FUZZ_RECEIPT_FILE)
        {
            out.push(path.to_path_buf());
        }
        return Ok(());
    }
    if !path.is_dir() {
        return Ok(());
    }
    let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
        .with_context(|| format!("reading fuzz receipt directory `{}`", path.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for entry in entries {
        if entry
            .file_name()
            .is_some_and(|name| name == manifest::RAW_ATTEMPTS_DIR || name == manifest::MERGED_DIR)
        {
            continue;
        }
        collect_fuzz_receipt_paths(&entry, out)?;
    }
    Ok(())
}

fn collect_fuzz_receipt_failures(
    arguments: &TriageFromJunitArguments,
    environment: &Environment,
) -> Result<Vec<FuzzPhaseFailure>> {
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut failures = Vec::new();
    for raw_path in &arguments.junit {
        let root_path = environment.path(raw_path);
        let mut receipt_paths = Vec::new();
        collect_fuzz_receipt_paths(&root_path, &mut receipt_paths)?;
        receipt_paths.sort();
        receipt_paths.dedup();
        for receipt_path in receipt_paths {
            let raw = std::fs::read_to_string(&receipt_path)
                .with_context(|| format!("reading fuzz receipt `{}`", receipt_path.display()))?;
            let receipt: FuzzReceipt = serde_json::from_str(&raw)
                .with_context(|| format!("parsing fuzz receipt `{}`", receipt_path.display()))?;
            if receipt.schema_version != FUZZ_RECEIPT_SCHEMA_VERSION {
                bail!(
                    "unsupported fuzz receipt schema_version {} in `{}` (expected {FUZZ_RECEIPT_SCHEMA_VERSION})",
                    receipt.schema_version,
                    receipt_path.display()
                );
            }
            let (phase_key, _) = phase_dir_for_junit(&root_path, &receipt_path);
            let receipt_has_items = !receipt.failures.is_empty();
            for item in receipt.failures {
                if seen.insert((phase_key.clone(), item.target_key.clone())) {
                    failures.push(FuzzPhaseFailure {
                        phase_key: phase_key.clone(),
                        target_key: item.target_key,
                        failure_class: item.failure_class,
                        exit_status: item.exit_status,
                        artifact_path: item.artifact_path,
                        replay_command: item.replay_command,
                        log_path: item.log_path,
                    });
                }
            }
            if !receipt_has_items
                && (receipt.status != "pass"
                    || receipt.targets_with_receipt != receipt.targets_expected)
            {
                let target_key = format!("fuzz-receipt:{phase_key}");
                if seen.insert((phase_key.clone(), target_key.clone())) {
                    let failure_class = if receipt.targets_with_receipt == receipt.targets_expected
                    {
                        "phase-failed".to_owned()
                    } else {
                        "receipt-count-mismatch".to_owned()
                    };
                    failures.push(FuzzPhaseFailure {
                        phase_key: phase_key.clone(),
                        target_key,
                        failure_class,
                        exit_status: None,
                        artifact_path: None,
                        replay_command: format!(
                            "inspect {} (status={}, targets_with_receipt={}/{})",
                            receipt_path.display(),
                            receipt.status,
                            receipt.targets_with_receipt,
                            receipt.targets_expected
                        ),
                        log_path: receipt_path.display().to_string(),
                    });
                }
            }
        }
    }
    Ok(failures)
}

fn render_failure_inventory(
    selection: &FailureSelection,
    fuzz_failures: &[FuzzPhaseFailure],
    max_failures: usize,
) -> String {
    let mut out = String::new();
    let total = selection.all.len();
    if fuzz_failures.is_empty() {
        let _ = writeln!(
            out,
            "t3-triage: failure inventory ({total} canonical failing test(s)):"
        );
    } else {
        let _ = writeln!(
            out,
            "t3-triage: failure inventory ({total} canonical failing test(s), {} fuzz failure(s)):",
            fuzz_failures.len()
        );
    }
    for (idx, failure) in selection.all.iter().enumerate() {
        let status = if idx < selection.selected.len() {
            if failure.non_replayable_reason.is_some() {
                "selected, non-replayable"
            } else {
                "selected"
            }
        } else {
            "omitted"
        };
        let seed_note = failure
            .test_seed
            .map(|seed| format!(" [goodfetch-test-seed={seed}]"))
            .unwrap_or_default();
        let _ = writeln!(
            out,
            "  {}. [{}] ({}) {}{} ({})",
            idx + 1,
            failure.phase_key,
            failure.runner.name(),
            failure.test_id,
            seed_note,
            status
        );
    }
    for (idx, fuzz) in fuzz_failures.iter().enumerate() {
        let exit_str = fuzz
            .exit_status
            .map_or_else(|| "none".to_owned(), |code| code.to_string());
        let artifact_str = fuzz.artifact_path.as_deref().unwrap_or("none");
        let _ = writeln!(
            out,
            "  F{}. [{}] (fuzz) {} [class={}, exit={}, artifact={}] (non-replayable)",
            idx + 1,
            fuzz.phase_key,
            fuzz.target_key,
            fuzz.failure_class,
            exit_str,
            artifact_str
        );
        let _ = writeln!(out, "      replay: {}", fuzz.replay_command);
        if !fuzz.log_path.is_empty() {
            let _ = writeln!(out, "      log: {}", fuzz.log_path);
        }
    }
    if !selection.omitted.is_empty() {
        let _ = writeln!(
            out,
            "t3-triage: capped at {max_failures}: {} omitted of {total} failure(s):",
            selection.omitted.len()
        );
        for failure in &selection.omitted {
            let _ = writeln!(
                out,
                "  - [{}] ({}) {}",
                failure.phase_key,
                failure.runner.name(),
                failure.test_id
            );
        }
    }
    out.trim_end().to_owned()
}

fn fuzz_failure_report(failure: &FuzzPhaseFailure) -> TriageReport {
    let exit_str = failure
        .exit_status
        .map_or_else(|| "none".to_owned(), |code| code.to_string());
    let artifact_str = failure.artifact_path.as_deref().unwrap_or("none");
    let mut note = format!(
        "fuzz {} failure (phase={}, exit={exit_str}); artifact={artifact_str}; replay: {}",
        failure.failure_class, failure.phase_key, failure.replay_command
    );
    if !failure.log_path.is_empty() {
        let _ = write!(note, "; log: {}", failure.log_path);
    }
    TriageReport {
        runner: "fuzz".to_owned(),
        test_id: failure.target_key.clone(),
        outcome: TriageOutcome::NonReplayable,
        count: 0,
        passed: 0,
        failed: 0,
        inconclusive: 0,
        bisect_skipped: true,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: 0,
        note: Some(note),
    }
}

pub(crate) fn run_from_junit(
    arguments: &TriageFromJunitArguments,
    environment: &Environment,
) -> Result<ExitCode> {
    let by_bucket = collect_phase_failures(arguments, environment)?;
    let selection = select_balanced_failures(by_bucket, arguments.max_failures);
    let fuzz_failures = collect_fuzz_receipt_failures(arguments, environment)?;
    if selection.all.is_empty() && fuzz_failures.is_empty() {
        output::line("t3-triage: no failing test cases found in provided JUnit file(s)");
        return Ok(ExitCode::SUCCESS);
    }
    output::line(&render_failure_inventory(
        &selection,
        &fuzz_failures,
        arguments.max_failures,
    ));
    for fuzz in &fuzz_failures {
        let report = fuzz_failure_report(fuzz);
        output::line(&render_report(&report));
    }
    for failure in selection.selected {
        if let Some(reason) = &failure.non_replayable_reason {
            let report = non_replayable_report(failure.runner, &failure.test_id, reason);
            output::line(&render_report(&report));
            continue;
        }
        let single = T3TriageArguments {
            runner: failure.runner,
            test_id: failure.test_id,
            good: None,
            bad: "HEAD".to_owned(),
            records: arguments.records.clone(),
            count: NonZeroU32::new(flake_check::DEFAULT_REPETITIONS)
                .expect("invariant: DEFAULT_REPETITIONS is 5"),
            cargo_profile: None,
            test_command: arguments.test_command.clone(),
            phase_env: failure.phase_env_path,
            simulation_seed: failure.simulation_seed,
            test_seed: failure.test_seed,
            swarm_t3: failure.swarm_t3,
            no_bisect: arguments.no_bisect,
            require_replay_junit: arguments.require_replay_junit,
            severity: FailureSeverity::Normal,
            local_only: arguments.local_only,
            json: false,
            github: github::Arguments {
                repository: arguments.github.repository.clone(),
                api_url: arguments.github.api_url.clone(),
            },
        };
        let report = triage_one(&single, environment)?;
        output::line(&render_report(&report));
    }
    Ok(ExitCode::SUCCESS)
}

fn non_replayable_report(runner: Runner, test_id: &str, reason: &str) -> TriageReport {
    TriageReport {
        runner: runner.name().to_owned(),
        test_id: test_id.to_owned(),
        outcome: TriageOutcome::NonReplayable,
        count: 0,
        passed: 0,
        failed: 0,
        inconclusive: 0,
        bisect_skipped: true,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: 0,
        note: Some(reason.to_owned()),
    }
}

fn inconclusive_report(
    runner: Runner,
    test: &TestId,
    count: u32,
    passed: u32,
    failed: u32,
    inconclusive: u32,
    reason: Option<String>,
) -> TriageReport {
    let detail = reason.unwrap_or_else(|| {
        "replay could not positively prove the intended test case executed in fresh JUnit XML"
            .to_owned()
    });
    TriageReport {
        runner: runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::Inconclusive,
        count,
        passed,
        failed,
        inconclusive,
        bisect_skipped: true,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: 0,
        note: Some(format!(
            "inconclusive replay ({inconclusive}/{count} iteration(s) lacked fresh JUnit positive proof; never classified as passed or flaky): {detail}"
        )),
    }
}

fn no_bisect_report(
    arguments: &T3TriageArguments,
    test: &TestId,
    count: u32,
    passed: u32,
    failed: u32,
) -> TriageReport {
    TriageReport {
        runner: arguments.runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::DeterministicRegression,
        count,
        passed,
        failed,
        inconclusive: 0,
        bisect_skipped: true,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: Some(classify_action(arguments.severity, test.as_str(), "")),
        bisect_steps: 0,
        note: Some(format!(
            "deterministic failure reproduced ({failed}/{count} failed); bisect skipped (--no-bisect) — run `just t3-triage {} {:?}` to bisect",
            arguments.runner.name(),
            test.as_str()
        )),
    }
}

fn bisect_unavailable_report(
    arguments: &T3TriageArguments,
    test: &TestId,
    count: u32,
    passed: u32,
    failed: u32,
    bad_commit: String,
    state_path: &Path,
) -> TriageReport {
    TriageReport {
        runner: arguments.runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::BisectUnavailable,
        count,
        passed,
        failed,
        inconclusive: 0,
        bisect_skipped: true,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: Some(bad_commit),
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: Some(classify_action(arguments.severity, test.as_str(), "")),
        bisect_steps: 0,
        note: Some(format!(
            "BisectUnavailable: `last_green_commit` is null in {}; pass `--good <sha>` (for example `just t3-triage {} {:?} --good <sha>`) to run `git bisect --first-parent`, or complete a canonical green `quiet-window` `just t3-run` to anchor `last_green_commit`",
            state_path.display(),
            arguments.runner.name(),
            test.as_str(),
        )),
    }
}

fn not_reproduced_report(
    runner: Runner,
    test: &TestId,
    count: u32,
    passed: u32,
    failed: u32,
    has_same_tree_flake_history: bool,
) -> TriageReport {
    let quarantine_cmd = format!(
        "just quarantine-triage {} {:?} <flaky-test-issue-number> --evidence \"failed in T3, {passed}/{count} passed in isolated replay\" --write",
        runner.name(),
        test.as_str()
    );
    let (mandatory_action, note) = if has_same_tree_flake_history {
        (
            Some(MandatoryAction::ManualQuarantineTriage),
            format!(
                "warning: all {count} targeted replays passed (not reproduced); possible environment mismatch (cgroup CPU/memory pressure or order seed) — bisect and automatic quarantine skipped, but the local results store already holds same-tree pass+fail history for this test; run the manual quarantine-triage command after reviewing or filing a flaky-test issue"
            ),
        )
    } else {
        (
            None,
            format!(
                "warning: all {count} targeted replays passed (not reproduced); possible environment mismatch (cgroup CPU/memory pressure or order seed) — bisect and automatic quarantine skipped; if this test recurs, run the manual quarantine-triage command after reviewing or filing a flaky-test issue"
            ),
        )
    };
    TriageReport {
        runner: runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::NotReproduced,
        count,
        passed,
        failed,
        inconclusive: 0,
        bisect_skipped: true,
        flaky_issue_action: None,
        quarantine_command: Some(quarantine_cmd),
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action,
        bisect_steps: 0,
        note: Some(note),
    }
}

fn has_same_tree_flake_history(
    root: &Path,
    runner: Runner,
    test: &TestId,
    environment: &Environment,
) -> bool {
    let store = if let Some(dir) = &environment.results_dir {
        environment.path(dir)
    } else {
        let common = git::line(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map_or_else(|_| root.join(".git"), PathBuf::from);
        common.join("goodfetch-test-results")
    };
    if !store.join("runs").is_dir() {
        return false;
    }
    match scan::scan_local(&store, None, scan::ScanWindow::current_two_months()) {
        Ok(report) => report.flaky.iter().any(|candidate| {
            candidate.runner == runner.name() && candidate.test_id == test.as_str()
        }),
        Err(_) => false,
    }
}

fn flaky_report(
    arguments: &T3TriageArguments,
    test: &TestId,
    count: u32,
    passed: u32,
    failed: u32,
    environment: &Environment,
) -> Result<TriageReport> {
    let quarantine_cmd = format!(
        "just quarantine-triage {} {:?} <flaky-test-issue-number> --evidence \"{passed}/{count} passed, {failed}/{count} failed\" --write",
        arguments.runner.name(),
        test.as_str()
    );
    let flaky_issue_action = maybe_file_flaky_issue(arguments, test, passed, failed, environment)?;
    Ok(TriageReport {
        runner: arguments.runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::Flaky,
        count,
        passed,
        failed,
        inconclusive: 0,
        bisect_skipped: true,
        flaky_issue_action,
        quarantine_command: Some(quarantine_cmd),
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: 0,
        note: Some("classified as flaky on 5x targeted replay; bisect skipped".to_owned()),
    })
}

struct FlakeFilterSummary {
    passed: u32,
    failed: u32,
    inconclusive: u32,
    inconclusive_reason: Option<String>,
}

fn triage_one(arguments: &T3TriageArguments, environment: &Environment) -> Result<TriageReport> {
    if let Some(reason) = vitest_unhandled_error_reason(arguments.runner, &arguments.test_id) {
        return Ok(non_replayable_report(
            arguments.runner,
            &arguments.test_id,
            &reason,
        ));
    }
    let root = environment.root.as_path();
    let test = TestId::parse(arguments.runner, &arguments.test_id)?;
    let count = arguments.count.get();
    let phase_env = match &arguments.phase_env {
        Some(path) => PhaseEnv::load(&environment.path(path))?,
        None => None,
    };

    let summary = run_flake_filter(arguments, &test, root, environment, phase_env.as_ref())?;
    if summary.inconclusive > 0 {
        return Ok(inconclusive_report(
            arguments.runner,
            &test,
            count,
            summary.passed,
            summary.failed,
            summary.inconclusive,
            summary.inconclusive_reason,
        ));
    }
    if summary.passed == count {
        let has_flake_history =
            has_same_tree_flake_history(root, arguments.runner, &test, environment);
        return Ok(not_reproduced_report(
            arguments.runner,
            &test,
            count,
            summary.passed,
            summary.failed,
            has_flake_history,
        ));
    }
    if summary.passed > 0 {
        return flaky_report(
            arguments,
            &test,
            count,
            summary.passed,
            summary.failed,
            environment,
        );
    }
    if arguments.no_bisect {
        return Ok(no_bisect_report(
            arguments,
            &test,
            count,
            summary.passed,
            summary.failed,
        ));
    }

    let bad_commit = git::commit(root, &arguments.bad)?;
    let state_path = resolve_t3_state_path(root, arguments, environment);
    let good_commit = resolve_good_commit(root, arguments, &state_path)?;
    let Some(good_commit) = good_commit else {
        return Ok(bisect_unavailable_report(
            arguments,
            &test,
            count,
            summary.passed,
            summary.failed,
            bad_commit,
            &state_path,
        ));
    };

    bisect_and_build_report(
        root,
        &good_commit,
        &bad_commit,
        arguments,
        &test,
        count,
        &summary,
        environment,
        phase_env.as_ref(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "bisect report builder takes distinct resolved triage inputs"
)]
fn bisect_and_build_report(
    root: &Path,
    good_commit: &str,
    bad_commit: &str,
    arguments: &T3TriageArguments,
    test: &TestId,
    count: u32,
    summary: &FlakeFilterSummary,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
) -> Result<TriageReport> {
    let (culprit_commit, bisect_steps) = bisect_first_parent(
        root,
        good_commit,
        bad_commit,
        arguments,
        test,
        environment,
        phase_env,
    )?;
    let subject = git::line(root, &["show", "-s", "--format=%s", &culprit_commit])
        .unwrap_or_else(|_| String::new());
    let body = git::text(root, &["show", "-s", "--format=%B", &culprit_commit])
        .unwrap_or_else(|_| String::new());
    let introducing_pr = extract_pr_number(&subject).or_else(|| extract_pr_number(&body));
    let action = classify_action(arguments.severity, test.as_str(), &subject);

    Ok(TriageReport {
        runner: arguments.runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::DeterministicRegression,
        count,
        passed: summary.passed,
        failed: summary.failed,
        inconclusive: 0,
        bisect_skipped: false,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: Some(good_commit.to_owned()),
        bad_commit: Some(bad_commit.to_owned()),
        culprit_commit: Some(culprit_commit),
        culprit_subject: Some(subject),
        introducing_pr,
        mandatory_action: Some(action),
        bisect_steps,
        note: None,
    })
}

fn run_flake_filter(
    arguments: &T3TriageArguments,
    test: &TestId,
    work_dir: &Path,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
) -> Result<FlakeFilterSummary> {
    let count = arguments.count.get();
    // When `phase-env.json` captured an `order_seed`, align iteration 1 with
    // that exact seed (`base_seed = seed - 1`, since `iteration_seeds` adds
    // `iteration`), and vary subsequent iterations around it.
    let base_seed = phase_env.and_then(|env| env.order_seed).map_or_else(
        || u64::try_from(Timestamp::now().as_millisecond()).unwrap_or(1),
        |seed| seed.wrapping_sub(1),
    );
    let mut passed = 0_u32;
    let mut failed = 0_u32;
    let mut inconclusive = 0_u32;
    let mut inconclusive_reason = None;
    for iteration in 1..=count {
        let flake_check::IterationSeeds {
            order_seed,
            entropy_seed,
        } = flake_check::iteration_seeds_with_captured_test_seed(
            base_seed,
            iteration,
            arguments.test_seed,
        );
        let entropy_seed = arguments.simulation_seed.unwrap_or(entropy_seed);
        match execute_single_test(
            arguments,
            test,
            work_dir,
            environment,
            order_seed,
            entropy_seed,
            iteration,
            None,
            phase_env,
        )? {
            ReplayOutcome::Passed => passed += 1,
            ReplayOutcome::Failed { .. } => failed += 1,
            ReplayOutcome::Inconclusive { reason, .. } => {
                inconclusive += 1;
                if inconclusive_reason.is_none() {
                    inconclusive_reason = Some(reason);
                }
            }
        }
    }
    Ok(FlakeFilterSummary {
        passed,
        failed,
        inconclusive,
        inconclusive_reason,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "single-iteration runner inputs are distinct values from triage/bisect"
)]
fn execute_single_test(
    arguments: &T3TriageArguments,
    test: &TestId,
    work_dir: &Path,
    environment: &Environment,
    order_seed: u64,
    entropy_seed: u64,
    iteration: u32,
    test_tools: Option<&Path>,
    phase_env: Option<&PhaseEnv>,
) -> Result<ReplayOutcome> {
    if let Some(cmd_text) = &arguments.test_command {
        let junit_dir = tempfile::tempdir().context("creating temporary probe JUnit folder")?;
        let replay_junit = junit_dir
            .path()
            .join(format!("{}.xml", arguments.runner.name()));
        let mut cmd = Command::new("sh");
        cmd.args(["-c", cmd_text])
            .current_dir(work_dir)
            .env("GOODFETCH_ORDER_SEED", order_seed.to_string())
            .env("GOODFETCH_TEST_SEED", entropy_seed.to_string())
            .env("GOODFETCH_FLAKE_CHECK_ITERATION", iteration.to_string())
            .env("GOODFETCH_TRIAGE_RUNNER", arguments.runner.name())
            .env("GOODFETCH_TRIAGE_TEST_ID", test.as_str())
            .env("GOODFETCH_TRIAGE_REPLAY_JUNIT", &replay_junit);
        if arguments.swarm_t3 {
            cmd.env("GOODFETCH_SWARM_T3", "1");
        }
        let mut cmd = phase_env::wrap_command_for_phase_env(
            cmd,
            phase_env,
            phase_env::probe_systemd_scope_for_phase_env(phase_env),
        );
        let status = cmd
            .status()
            .with_context(|| format!("running custom triage probe `{cmd_text}`"))?;
        let exit_code = status.code().unwrap_or(1);
        if arguments.require_replay_junit || replay_junit.is_file() {
            return Ok(flake_check::verify_replay_junit(
                arguments.runner,
                test,
                &replay_junit,
                exit_code,
            ));
        }
        return Ok(if exit_code == 0 {
            ReplayOutcome::Passed
        } else {
            ReplayOutcome::Failed {
                exit_code,
                junit_failed: false,
            }
        });
    }
    flake_check::run_once_verified(
        arguments.runner,
        test,
        work_dir,
        &environment.cargo,
        arguments.cargo_profile.as_deref(),
        order_seed,
        entropy_seed,
        iteration,
        test_tools,
        phase_env,
        arguments.swarm_t3,
    )
}

fn maybe_file_flaky_issue(
    arguments: &T3TriageArguments,
    test: &TestId,
    passed: u32,
    failed: u32,
    environment: &Environment,
) -> Result<Option<String>> {
    if arguments.local_only {
        return Ok(None);
    }
    if environment.token().is_none() && arguments.github.api_url == github::API_URL {
        return Ok(None);
    }
    let api = arguments.github.api(environment.token());
    let mut issues = Issues::new(&api, &arguments.github.repository);
    let owners = Owners::new(&api, &arguments.github.repository);
    let title = format!(
        "Flaky test: {} ({})",
        test.as_str(),
        arguments.runner.name()
    );
    let key = format!("{} {}", arguments.runner.name(), test.as_str());
    let count = arguments.count.get();
    let body = format!(
        "`{}` ({}) failed in `T3` and flaked on 5x targeted replay ({passed}/{count} passed, {failed}/{count} failed; ADR 0064).\n\n\
         Quarantine it the same day via `just quarantine-triage {} {:?} <issue> --write`.",
        test.as_str(),
        arguments.runner.name(),
        arguments.runner.name(),
        test.as_str(),
    );
    issues.keep(
        Label::FlakyTest,
        &key,
        &title,
        &body,
        Timestamp::now(),
        || {
            scan::added_test_for(arguments.runner.name(), test.as_str()).map_or(Ok(None), |added| {
                owners.of_added(environment.root.as_path(), &added)
            })
        },
    )?;
    Ok(issues.actions().first().cloned())
}

fn resolve_t3_state_path(
    root: &Path,
    arguments: &T3TriageArguments,
    environment: &Environment,
) -> PathBuf {
    if let Some(dir) = &arguments.records {
        environment.path(dir).join(t3::STATE_FILE_NAME)
    } else if let Some(path) = &environment.t3_state {
        environment.path(path)
    } else if let Some(dir) = &environment.gate_records {
        environment.path(dir).join(t3::STATE_FILE_NAME)
    } else {
        let common = git::line(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .map_or_else(|_| root.join(".git"), PathBuf::from);
        common.join("goodfetch-gate-runs").join(t3::STATE_FILE_NAME)
    }
}

fn resolve_good_commit(
    root: &Path,
    arguments: &T3TriageArguments,
    state_path: &Path,
) -> Result<Option<String>> {
    if let Some(explicit) = &arguments.good {
        return Ok(Some(git::commit(root, explicit)?));
    }
    let state = t3::load_state(state_path)?;
    match state.last_green_commit {
        Some(commit) => Ok(Some(git::commit(root, &commit)?)),
        None => Ok(None),
    }
}

/// Tracks lockfile state across bisect steps so `pnpm` / `uv` only reinstall
/// when the worktree lacks dependencies or the lockfile changed.
#[derive(Default)]
struct WorktreeDeps {
    pnpm_lock: Option<Vec<u8>>,
    uv_lock: Option<Vec<u8>>,
}

/// Prepares the detached bisect worktree for one real-runner step.
/// Returns `Ok(Some(manifest))` for `Runner::Nextest` (pointing at the
/// per-commit `target/test-tools.json`), `Ok(None)` for other runners, or
/// `Err(_)` when setup/compilation fails (mapped to `git bisect skip` / 125).
fn prepare_bisect_worktree(
    runner: Runner,
    work_dir: &Path,
    environment: &Environment,
    cargo_profile: Option<&str>,
    deps: &mut WorktreeDeps,
) -> Result<Option<PathBuf>> {
    match runner {
        Runner::Nextest => {
            let manifest = work_dir.join("target/test-tools.json");
            let mut cmd = crate::child_cargo::command(&environment.cargo);
            cmd.current_dir(work_dir)
                .args([
                    "run",
                    "--quiet",
                    "--bin",
                    "xtask",
                    "--",
                    "test-tools",
                    "build",
                    "--out",
                ])
                .arg(&manifest);
            if let Some(profile) = cargo_profile {
                cmd.args(["--cargo-profile", profile]);
            }
            let status = cmd
                .status()
                .context("building per-commit test-tools in bisect worktree")?;
            if !status.success() {
                bail!("per-commit test-tools build failed with status {status}");
            }
            Ok(Some(manifest))
        }
        Runner::Vitest | Runner::Playwright => {
            let lock = std::fs::read(work_dir.join("pnpm-lock.yaml")).ok();
            let needs_install = !work_dir.join("node_modules").is_dir() || deps.pnpm_lock != lock;
            if needs_install {
                let offline = Command::new("pnpm")
                    .current_dir(work_dir)
                    .args(["install", "--frozen-lockfile", "--offline"])
                    .status()
                    .is_ok_and(|status| status.success());
                if !offline {
                    let online = Command::new("pnpm")
                        .current_dir(work_dir)
                        .args(["install", "--frozen-lockfile"])
                        .status()
                        .context("running `pnpm install --frozen-lockfile` in bisect worktree")?;
                    if !online.success() {
                        bail!("`pnpm install --frozen-lockfile` failed with status {online}");
                    }
                }
                deps.pnpm_lock = lock;
            }
            Ok(None)
        }
        Runner::Pytest => {
            let lock = std::fs::read(work_dir.join("uv.lock")).ok();
            let needs_sync = !work_dir.join(".venv").is_dir() || deps.uv_lock != lock;
            if needs_sync {
                let status = Command::new("uv")
                    .current_dir(work_dir)
                    .args(["sync", "--frozen", "--all-extras"])
                    .status()
                    .context("running `uv sync --frozen --all-extras` in bisect worktree")?;
                if !status.success() {
                    bail!("`uv sync --frozen --all-extras` failed with status {status}");
                }
                deps.uv_lock = lock;
            }
            Ok(None)
        }
    }
}

/// Maps one bisect step's [`ReplayOutcome`] directly to a `git bisect` verdict
/// (`"good"`, `"skip"`, or `"bad"`). A JUnit-proven failure (`junit_failed:
/// true`) always maps to `"bad"` and can never invert to `"good"` or `"skip"`
/// even when the wrapper exited `0` or `125` (`STD-3`).
fn bisect_verdict(
    outcome: &ReplayOutcome,
    runner: Runner,
    custom_test_command: bool,
) -> &'static str {
    match outcome {
        ReplayOutcome::Passed => "good",
        ReplayOutcome::Inconclusive { .. } => "skip",
        ReplayOutcome::Failed {
            junit_failed: true, ..
        } => "bad",
        ReplayOutcome::Failed {
            exit_code,
            junit_failed: false,
        } => {
            if custom_test_command {
                if *exit_code == 125 { "skip" } else { "bad" }
            } else if runner == Runner::Nextest && *exit_code != 100 {
                // cargo-nextest exits 100 on test failure and 101/other on
                // compilation or harness errors; skip unbuildable commits.
                "skip"
            } else {
                "bad"
            }
        }
    }
}

fn bisect_first_parent(
    repo_root: &Path,
    good_commit: &str,
    bad_commit: &str,
    arguments: &T3TriageArguments,
    test: &TestId,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
) -> Result<(String, usize)> {
    let worktree = BisectWorktree::create(repo_root, bad_commit)?;
    let start = Command::new("git")
        .current_dir(&worktree.path)
        .args(["bisect", "start", "--first-parent", bad_commit, good_commit])
        .output()
        .context("running `git bisect start --first-parent`")?;
    if !start.status.success() {
        bail!(
            "`git bisect start --first-parent` failed: {}",
            String::from_utf8_lossy(&start.stderr).trim()
        );
    }
    let start_out = String::from_utf8_lossy(&start.stdout);
    if let Some(culprit) = parse_first_bad_commit(&start_out) {
        return Ok((culprit, 0));
    }

    let mut deps = WorktreeDeps::default();
    let mut steps = 0_usize;
    loop {
        steps += 1;
        let bisect_order_seed = phase_env.and_then(|env| env.order_seed).unwrap_or(1);
        let bisect_entropy_seed = arguments
            .simulation_seed
            .or(arguments.test_seed)
            .unwrap_or(1);
        let verdict = if arguments.test_command.is_some() {
            let outcome = execute_single_test(
                arguments,
                test,
                &worktree.path,
                environment,
                bisect_order_seed,
                bisect_entropy_seed,
                1,
                None,
                phase_env,
            )?;
            bisect_verdict(&outcome, arguments.runner, true)
        } else {
            match prepare_bisect_worktree(
                arguments.runner,
                &worktree.path,
                environment,
                arguments.cargo_profile.as_deref(),
                &mut deps,
            ) {
                Ok(test_tools) => {
                    let outcome = execute_single_test(
                        arguments,
                        test,
                        &worktree.path,
                        environment,
                        bisect_order_seed,
                        bisect_entropy_seed,
                        1,
                        test_tools.as_deref(),
                        phase_env,
                    )?;
                    bisect_verdict(&outcome, arguments.runner, false)
                }
                Err(_) => "skip",
            }
        };
        let step_out = Command::new("git")
            .current_dir(&worktree.path)
            .args(["bisect", verdict])
            .output()
            .with_context(|| format!("running `git bisect {verdict}`"))?;
        if !step_out.status.success() {
            bail!(
                "`git bisect {verdict}` failed: {}",
                String::from_utf8_lossy(&step_out.stderr).trim()
            );
        }
        let stdout = String::from_utf8_lossy(&step_out.stdout);
        if let Some(culprit) = parse_first_bad_commit(&stdout) {
            return Ok((culprit, steps));
        }
        if steps > 64 {
            bail!("git bisect exceeded 64 iterations without converging");
        }
    }
}

fn parse_first_bad_commit(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        line.strip_suffix(" is the first bad commit")
            .map(|sha| sha.trim().to_owned())
            .filter(|sha| sha.len() >= 7 && sha.chars().all(|c| c.is_ascii_hexdigit()))
    })
}

fn extract_pr_number(text: &str) -> Option<u64> {
    // Matches `(#1234)` in merge commit subjects or `Merge pull request #1234`.
    if let Some(start) = text.rfind("(#") {
        let rest = &text[start + 2..];
        if let Some(end) = rest.find(')')
            && let Ok(num) = rest[..end].parse::<u64>()
        {
            return Some(num);
        }
    }
    if let Some(start) = text.find("Merge pull request #") {
        let rest = &text[start + "Merge pull request #".len()..];
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        if let Ok(num) = digits.parse::<u64>() {
            return Some(num);
        }
    }
    None
}

fn classify_action(severity: FailureSeverity, test_id: &str, subject: &str) -> MandatoryAction {
    if matches!(
        severity,
        FailureSeverity::Compile | FailureSeverity::Safety | FailureSeverity::Durability
    ) {
        return MandatoryAction::FullRevert;
    }
    let combined = format!("{test_id} {subject}").to_ascii_lowercase();
    for needle in [
        "compile_fail",
        "confinement",
        "egress",
        "security",
        "secret",
        "audit_chain",
        "lazyfs",
        "durability",
        "checkpoint",
        "writer_lock",
        "crash",
    ] {
        if combined.contains(needle) {
            return MandatoryAction::FullRevert;
        }
    }
    MandatoryAction::PriorityFixForward
}

fn render_report(report: &TriageReport) -> String {
    let mut out = String::new();
    if report.inconclusive > 0 {
        let _ = writeln!(
            out,
            "T3 triage ({}) {}: {}/{} passed, {}/{} failed, {}/{} inconclusive [outcome={:?}]",
            report.runner,
            report.test_id,
            report.passed,
            report.count,
            report.failed,
            report.count,
            report.inconclusive,
            report.count,
            report.outcome
        );
    } else {
        let _ = writeln!(
            out,
            "T3 triage ({}) {}: {}/{} passed, {}/{} failed [outcome={:?}]",
            report.runner,
            report.test_id,
            report.passed,
            report.count,
            report.failed,
            report.count,
            report.outcome
        );
    }
    if report.bisect_skipped {
        let _ = writeln!(out, "  bisect: skipped");
    }
    if let Some(action) = &report.flaky_issue_action {
        let _ = writeln!(out, "  flaky_issue: {action}");
    }
    if let Some(cmd) = &report.quarantine_command {
        let _ = writeln!(out, "  same_day_quarantine: {cmd}");
    }
    if let Some(culprit) = &report.culprit_commit {
        let _ = writeln!(
            out,
            "  culprit_commit: {culprit} (bisect_steps={})",
            report.bisect_steps
        );
    }
    if let Some(subject) = &report.culprit_subject {
        let _ = writeln!(out, "  culprit_subject: {subject}");
    }
    if let Some(pr) = report.introducing_pr {
        let _ = writeln!(out, "  introducing_pr: #{pr}");
    }
    if let Some(action) = report.mandatory_action {
        let _ = writeln!(out, "  mandatory_action: {}", action.description());
    }
    if let Some(note) = &report.note {
        let _ = writeln!(out, "  note: {note}");
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::path::Path;

    use rstest::rstest;

    use super::{
        PhaseFailure, TriageFromJunitArguments, TriageOutcome, collect_fuzz_receipt_failures,
        fuzz_failure_report, is_swarm_t3_simulation, parse_simulation_seed_from_junit,
        select_balanced_failures,
    };
    use crate::Environment;
    use crate::runners::Runner;

    fn failure_for(phase: &str, runner: Runner, test_id: &str) -> PhaseFailure {
        PhaseFailure {
            phase_key: phase.to_owned(),
            runner,
            test_id: test_id.to_owned(),
            phase_env_path: None,
            simulation_seed: None,
            test_seed: None,
            swarm_t3: false,
            non_replayable_reason: None,
        }
    }

    fn failure(phase: &str, test_id: &str) -> PhaseFailure {
        failure_for(phase, Runner::Nextest, test_id)
    }

    #[test]
    fn parse_simulation_seed_from_junit_extracts_seed_from_simulation_xml() {
        assert_eq!(
            parse_simulation_seed_from_junit(Path::new(
                "/tmp/t3-junit/swarm-dst-proptest/nextest-simulation-seed-42.xml"
            )),
            Some(42)
        );
        assert_eq!(
            parse_simulation_seed_from_junit(Path::new(
                "nextest-simulation-seed-9007199254740991.xml"
            )),
            Some(9_007_199_254_740_991)
        );
        assert_eq!(
            parse_simulation_seed_from_junit(Path::new(
                "target/nextest/simulation-seed-77/junit.xml"
            )),
            Some(77)
        );
        assert_eq!(
            parse_simulation_seed_from_junit(Path::new("target/nextest/quick/junit.xml")),
            None
        );
        assert_eq!(
            parse_simulation_seed_from_junit(Path::new("nextest-t3.xml")),
            None
        );
        assert_eq!(
            parse_simulation_seed_from_junit(Path::new("nextest-simulation-seed-notanumber.xml")),
            None
        );
    }

    #[test]
    fn is_swarm_t3_simulation_requires_swarm_phase_and_seed() {
        assert!(is_swarm_t3_simulation("swarm-dst-proptest", Some(42)));
        assert!(!is_swarm_t3_simulation("swarm-dst-proptest", None));
        assert!(!is_swarm_t3_simulation("nextest-t3", Some(42)));
    }

    #[test]
    fn select_balanced_failures_round_robins_across_phases_without_alphabetical_starvation() {
        let mut by_bucket = BTreeMap::new();
        by_bucket.insert(
            ("constrained-shuffled".to_owned(), Runner::Nextest),
            VecDeque::from([
                failure("constrained-shuffled", "pkg::it c1"),
                failure("constrained-shuffled", "pkg::it c2"),
                failure("constrained-shuffled", "pkg::it c3"),
                failure("constrained-shuffled", "pkg::it c4"),
                failure("constrained-shuffled", "pkg::it c5"),
            ]),
        );
        by_bucket.insert(
            ("nextest-t3".to_owned(), Runner::Nextest),
            VecDeque::from([
                failure("nextest-t3", "pkg::it n1"),
                failure("nextest-t3", "pkg::it n2"),
                failure("nextest-t3", "pkg::it n3"),
            ]),
        );
        by_bucket.insert(
            ("ts-python".to_owned(), Runner::Nextest),
            VecDeque::from([failure("ts-python", "pkg::it t1")]),
        );

        let selection = select_balanced_failures(by_bucket, 5);
        let ids: Vec<(&str, &str)> = selection
            .selected
            .iter()
            .map(|f| (f.phase_key.as_str(), f.test_id.as_str()))
            .collect();
        assert_eq!(
            ids,
            vec![
                ("constrained-shuffled", "pkg::it c1"),
                ("nextest-t3", "pkg::it n1"),
                ("ts-python", "pkg::it t1"),
                ("constrained-shuffled", "pkg::it c2"),
                ("nextest-t3", "pkg::it n2"),
            ]
        );
        assert_eq!(selection.all.len(), 9);
        assert_eq!(selection.omitted.len(), 4);
    }

    #[test]
    fn select_balanced_failures_round_robins_across_runners_within_same_phase() {
        let mut by_bucket = BTreeMap::new();
        by_bucket.insert(
            ("ts-python".to_owned(), Runner::Vitest),
            VecDeque::from([
                failure_for("ts-python", Runner::Vitest, "suite > v1"),
                failure_for("ts-python", Runner::Vitest, "suite > v2"),
                failure_for("ts-python", Runner::Vitest, "suite > v3"),
            ]),
        );
        by_bucket.insert(
            ("ts-python".to_owned(), Runner::Pytest),
            VecDeque::from([
                failure_for("ts-python", Runner::Pytest, "tests/test_a.py::test_1"),
                failure_for("ts-python", Runner::Pytest, "tests/test_a.py::test_2"),
            ]),
        );

        let selection = select_balanced_failures(by_bucket, 3);
        let picked: Vec<(Runner, &str)> = selection
            .selected
            .iter()
            .map(|f| (f.runner, f.test_id.as_str()))
            .collect();
        assert_eq!(
            picked,
            vec![
                (Runner::Vitest, "suite > v1"),
                (Runner::Pytest, "tests/test_a.py::test_1"),
                (Runner::Vitest, "suite > v2"),
            ]
        );
        assert_eq!(selection.omitted.len(), 2);
        let inventory = super::render_failure_inventory(&selection, &[], 3);
        assert!(inventory.contains("2 omitted of 5"), "{inventory}");
    }

    #[test]
    fn select_balanced_failures_deduplicates_across_phases() {
        let mut by_bucket = BTreeMap::new();
        by_bucket.insert(
            ("constrained-shuffled".to_owned(), Runner::Nextest),
            VecDeque::from([
                failure("constrained-shuffled", "pkg::it shared"),
                failure("constrained-shuffled", "pkg::it only_c"),
            ]),
        );
        by_bucket.insert(
            ("nextest-t3".to_owned(), Runner::Nextest),
            VecDeque::from([
                failure("nextest-t3", "pkg::it shared"),
                failure("nextest-t3", "pkg::it only_n"),
            ]),
        );

        let selection = select_balanced_failures(by_bucket, 5);
        let ids: Vec<&str> = selection
            .selected
            .iter()
            .map(|f| f.test_id.as_str())
            .collect();
        assert_eq!(
            ids,
            vec!["pkg::it shared", "pkg::it only_n", "pkg::it only_c"]
        );
        assert_eq!(selection.omitted.len(), 0);
    }

    #[test]
    fn bisect_verdict_never_inverts_junit_proven_failure_to_good_or_skip() {
        use super::{ReplayOutcome, bisect_verdict};

        let junit_exit0 = ReplayOutcome::Failed {
            exit_code: 0,
            junit_failed: true,
        };
        assert_eq!(bisect_verdict(&junit_exit0, Runner::Nextest, false), "bad");
        assert_eq!(bisect_verdict(&junit_exit0, Runner::Vitest, true), "bad");

        let junit_exit125 = ReplayOutcome::Failed {
            exit_code: 125,
            junit_failed: true,
        };
        assert_eq!(
            bisect_verdict(&junit_exit125, Runner::Nextest, false),
            "bad"
        );
        assert_eq!(bisect_verdict(&junit_exit125, Runner::Pytest, true), "bad");

        let custom_skip = ReplayOutcome::Failed {
            exit_code: 125,
            junit_failed: false,
        };
        assert_eq!(bisect_verdict(&custom_skip, Runner::Nextest, true), "skip");
        assert_eq!(
            bisect_verdict(
                &ReplayOutcome::Failed {
                    exit_code: 1,
                    junit_failed: false,
                },
                Runner::Nextest,
                true,
            ),
            "bad"
        );

        let nextest_compile_err = ReplayOutcome::Failed {
            exit_code: 101,
            junit_failed: false,
        };
        assert_eq!(
            bisect_verdict(&nextest_compile_err, Runner::Nextest, false),
            "skip"
        );
        let nextest_test_fail = ReplayOutcome::Failed {
            exit_code: 100,
            junit_failed: false,
        };
        assert_eq!(
            bisect_verdict(&nextest_test_fail, Runner::Nextest, false),
            "bad"
        );
        assert_eq!(
            bisect_verdict(&ReplayOutcome::Passed, Runner::Nextest, false),
            "good"
        );
        assert_eq!(
            bisect_verdict(
                &ReplayOutcome::Inconclusive {
                    exit_code: 0,
                    reason: "zero matching cases".to_owned(),
                },
                Runner::Nextest,
                false,
            ),
            "skip"
        );
    }

    #[rstest]
    #[case::status_fail_empty_failures("fail", 10, 10)]
    #[case::receipt_count_mismatch_with_fail("fail", 10, 8)]
    #[case::receipt_count_mismatch_with_pass("pass", 10, 8)]
    fn collect_fuzz_receipt_failures_surfaces_non_replayable_finding_when_failed_or_incomplete_without_items(
        #[case] status: &str,
        #[case] targets_expected: usize,
        #[case] targets_with_receipt: usize,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let fuzz_dir = dir.path().join("fuzz-run");
        std::fs::create_dir_all(&fuzz_dir).expect("create fuzz-run dir");
        std::fs::write(
            fuzz_dir.join("fuzz-receipt.json"),
            format!(
                r#"{{
  "schema_version": 1,
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "mode": "deep",
  "stage": "run",
  "status": "{status}",
  "targets_expected": {targets_expected},
  "targets_with_receipt": {targets_with_receipt},
  "failures": []
}}"#
            ),
        )
        .expect("write fuzz-receipt.json");

        let args = TriageFromJunitArguments {
            junit: vec![dir.path().to_path_buf()],
            records: Some(dir.path().join("records")),
            max_failures: 5,
            no_bisect: true,
            local_only: true,
            test_command: None,
            require_replay_junit: false,
            github: crate::github::Arguments {
                repository: "goodfetch/goodfetch".to_owned(),
                api_url: crate::github::API_URL.to_owned(),
            },
        };
        let mut env = Environment::of(&[]);
        env.root = dir.path().to_path_buf();

        let failures =
            collect_fuzz_receipt_failures(&args, &env).expect("collect_fuzz_receipt_failures");
        assert_eq!(
            failures.len(),
            1,
            "failed or incomplete fuzz receipt with empty failures[] must surface 1 finding"
        );
        let report = fuzz_failure_report(&failures[0]);
        assert_eq!(report.outcome, TriageOutcome::NonReplayable);
        assert_eq!(report.runner, "fuzz");
    }

    #[test]
    fn collect_fuzz_receipt_failures_ignores_passing_complete_receipt_without_items() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fuzz_dir = dir.path().join("fuzz-run");
        std::fs::create_dir_all(&fuzz_dir).expect("create fuzz-run dir");
        std::fs::write(
            fuzz_dir.join("fuzz-receipt.json"),
            r#"{
  "schema_version": 1,
  "commit": "0123456789abcdef0123456789abcdef01234567",
  "mode": "deep",
  "stage": "run",
  "status": "pass",
  "targets_expected": 10,
  "targets_with_receipt": 10,
  "failures": []
}"#,
        )
        .expect("write fuzz-receipt.json");

        let args = TriageFromJunitArguments {
            junit: vec![dir.path().to_path_buf()],
            records: Some(dir.path().join("records")),
            max_failures: 5,
            no_bisect: true,
            local_only: true,
            test_command: None,
            require_replay_junit: false,
            github: crate::github::Arguments {
                repository: "goodfetch/goodfetch".to_owned(),
                api_url: crate::github::API_URL.to_owned(),
            },
        };
        let mut env = Environment::of(&[]);
        env.root = dir.path().to_path_buf();

        let failures =
            collect_fuzz_receipt_failures(&args, &env).expect("collect_fuzz_receipt_failures");
        assert!(
            failures.is_empty(),
            "clean passing fuzz receipt with matching counts must emit 0 failures"
        );
    }
}
