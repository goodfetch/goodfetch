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
    /// Bisection algorithm (`deterministic` first-parent `git bisect`, or `facf`
    /// Bayesian noisy bisection; Spec `#4666` / `#4724`).
    #[arg(long, value_enum, default_value_t = BisectMode::Deterministic)]
    bisect_mode: BisectMode,
    /// Per-probe noise error rate for FACF noisy bisection in `(0.0, 0.45]`.
    #[arg(long, default_value_t = DEFAULT_FACF_ERROR_RATE)]
    facf_error_rate: f64,
    /// Posterior probability threshold in `(0.5, 1.0)` required for FACF to isolate a culprit.
    #[arg(long, default_value_t = DEFAULT_FACF_CONFIDENCE)]
    facf_confidence: f64,
    /// Posterior probability threshold in `(0.5, 1.0)` for FACF to stop early as noise-dominated.
    #[arg(long, default_value_t = DEFAULT_FACF_NULL_CONFIDENCE)]
    facf_null_confidence: f64,
    /// Maximum probes allowed during FACF noisy bisection.
    #[arg(long, default_value_t = DEFAULT_FACF_MAX_PROBES)]
    facf_max_probes: usize,
    /// Directory where save-only `samply` profile artifacts and sidecar culprit
    /// reports are archived when a culprit commit is isolated.
    #[arg(long)]
    profile_dir: Option<PathBuf>,
    /// Explicit path to the `samply` executable (overrides `GOODFETCH_SAMPLY_BIN` and `PATH`).
    #[arg(long)]
    samply_bin: Option<PathBuf>,
    /// Skip save-only `samply` profile capture when a culprit commit is isolated.
    #[arg(long)]
    no_samply: bool,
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
#[expect(
    clippy::struct_excessive_bools,
    reason = "clap CLI flag struct with independent boolean flags"
)]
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
    /// Bisection algorithm (`deterministic` or `facf`) when bisect is enabled.
    #[arg(long, value_enum, default_value_t = BisectMode::Deterministic)]
    bisect_mode: BisectMode,
    /// Directory where save-only `samply` profile artifacts are archived.
    #[arg(long)]
    profile_dir: Option<PathBuf>,
    /// Explicit path to the `samply` executable (overrides `GOODFETCH_SAMPLY_BIN` and `PATH`).
    #[arg(long)]
    samply_bin: Option<PathBuf>,
    /// Skip save-only `samply` profile capture when a culprit commit is isolated.
    #[arg(long)]
    no_samply: bool,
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

/// Bisection strategy used to locate the offending first-parent commit.
#[derive(clap::ValueEnum, Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum BisectMode {
    /// Deterministic first-parent `git bisect` after the 5x flake filter.
    #[default]
    Deterministic,
    /// Flake-Aware Culprit Finding (FACF; Henderson et al., ICST 2023)
    /// Bayesian noisy binary search over the first-parent commit chain.
    Facf,
}

/// Default symmetric per-probe error rate assumed by FACF noisy bisection.
const DEFAULT_FACF_ERROR_RATE: f64 = 0.15;
/// Default culprit posterior confidence threshold for FACF.
const DEFAULT_FACF_CONFIDENCE: f64 = 0.95;
/// Default stationary-noise null posterior threshold for early inconclusive stop.
const DEFAULT_FACF_NULL_CONFIDENCE: f64 = 0.90;
/// Default probe budget for FACF noisy bisection.
const DEFAULT_FACF_MAX_PROBES: usize = 96;
/// Minimum confirming probes required on each side of the culprit boundary so a
/// single noisy probe never causes a false early stop.
const DEFAULT_FACF_MIN_BOUNDARY_PROBES: usize = 2;
/// Minimum total probes before FACF may stop early on stationary noise.
const DEFAULT_FACF_MIN_NULL_PROBES: usize = 6;
/// Prior mass reserved for stationary-noise (no-step) null hypotheses.
const FACF_NULL_PRIOR: f64 = 0.15;
/// Stationary failure-rate grid spanning all-good, flaky, and all-bad null hypotheses.
const FACF_NULL_RATES: [f64; 5] = [0.05, 0.25, 0.50, 0.75, 0.95];

/// Parameters governing one FACF Bayesian noisy bisection run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FacfConfig {
    pub(crate) error_rate: f64,
    pub(crate) confidence_threshold: f64,
    pub(crate) null_confidence_threshold: f64,
    pub(crate) min_boundary_probes: usize,
    pub(crate) min_null_probes: usize,
    pub(crate) max_probes: usize,
}

impl Default for FacfConfig {
    fn default() -> Self {
        Self {
            error_rate: DEFAULT_FACF_ERROR_RATE,
            confidence_threshold: DEFAULT_FACF_CONFIDENCE,
            null_confidence_threshold: DEFAULT_FACF_NULL_CONFIDENCE,
            min_boundary_probes: DEFAULT_FACF_MIN_BOUNDARY_PROBES,
            min_null_probes: DEFAULT_FACF_MIN_NULL_PROBES,
            max_probes: DEFAULT_FACF_MAX_PROBES,
        }
    }
}

impl FacfConfig {
    fn validate(self) -> Result<Self> {
        if !self.error_rate.is_finite() || self.error_rate <= 0.0 || self.error_rate > 0.45 {
            bail!(
                "invalid --facf-error-rate `{}`: expected finite value in (0.0, 0.45]",
                self.error_rate
            );
        }
        if !self.confidence_threshold.is_finite()
            || self.confidence_threshold <= 0.5
            || self.confidence_threshold >= 1.0
        {
            bail!(
                "invalid --facf-confidence `{}`: expected finite value in (0.5, 1.0)",
                self.confidence_threshold
            );
        }
        if !self.null_confidence_threshold.is_finite()
            || self.null_confidence_threshold <= 0.5
            || self.null_confidence_threshold >= 1.0
        {
            bail!(
                "invalid --facf-null-confidence `{}`: expected finite value in (0.5, 1.0)",
                self.null_confidence_threshold
            );
        }
        if self.max_probes == 0 {
            bail!("invalid --facf-max-probes `0`: must be at least 1");
        }
        Ok(self)
    }
}

/// Outcome of one commit probe during FACF noisy bisection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FacfObservation {
    Good,
    Bad,
    Skip,
}

/// Why a FACF noisy bisection stopped without isolating a single culprit.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FacfInconclusiveReason {
    NoiseDominated,
    ProbeBudgetExhausted,
    EmptyCommitRange,
    AllCommitsSkipped,
}

/// Terminal decision produced by [`run_facf_bisect`].
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FacfDecision {
    Culprit {
        commit_index: usize,
        commit_sha: String,
        posterior: f64,
        null_posterior: f64,
        probes: usize,
        commit_count: usize,
    },
    Inconclusive {
        reason: FacfInconclusiveReason,
        top_commit: Option<String>,
        top_posterior: f64,
        null_posterior: f64,
        probes: usize,
        commit_count: usize,
    },
}

/// Structured FACF posterior summary attached to [`TriageReport`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct FacfSummary {
    pub(crate) commit_count: usize,
    pub(crate) probes: usize,
    pub(crate) posterior: f64,
    pub(crate) null_posterior: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) inconclusive_reason: Option<FacfInconclusiveReason>,
}

/// Result of attempting save-only `samply` profile capture on an isolated
/// culprit commit during `T3` triage (`#4724`).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "kebab-case")]
pub(crate) enum SamplyProfileCapture {
    Captured {
        path: String,
        report_path: String,
        command: Vec<String>,
        bytes: u64,
    },
    Skipped {
        reason: String,
    },
    Unavailable {
        command: Vec<String>,
        reason: String,
    },
}

/// Structured culprit or flake report emitted by `just t3-triage`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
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
    #[serde(default)]
    pub(crate) bisect_mode: BisectMode,
    pub(crate) flaky_issue_action: Option<String>,
    pub(crate) quarantine_command: Option<String>,
    pub(crate) good_commit: Option<String>,
    pub(crate) bad_commit: Option<String>,
    pub(crate) culprit_commit: Option<String>,
    pub(crate) culprit_subject: Option<String>,
    pub(crate) introducing_pr: Option<u64>,
    pub(crate) mandatory_action: Option<MandatoryAction>,
    pub(crate) bisect_steps: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) facf: Option<FacfSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) samply_profile: Option<SamplyProfileCapture>,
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
        bisect_mode: BisectMode::Deterministic,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: 0,
        facf: None,
        samply_profile: None,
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
            bisect_mode: arguments.bisect_mode,
            facf_error_rate: DEFAULT_FACF_ERROR_RATE,
            facf_confidence: DEFAULT_FACF_CONFIDENCE,
            facf_null_confidence: DEFAULT_FACF_NULL_CONFIDENCE,
            facf_max_probes: DEFAULT_FACF_MAX_PROBES,
            profile_dir: arguments.profile_dir.clone(),
            samply_bin: arguments.samply_bin.clone(),
            no_samply: arguments.no_samply,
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
        bisect_mode: BisectMode::Deterministic,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: 0,
        facf: None,
        samply_profile: None,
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
        bisect_mode: BisectMode::Deterministic,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: 0,
        facf: None,
        samply_profile: None,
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
        bisect_mode: arguments.bisect_mode,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: Some(classify_action(arguments.severity, test.as_str(), "")),
        bisect_steps: 0,
        facf: None,
        samply_profile: None,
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
        bisect_mode: arguments.bisect_mode,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: None,
        bad_commit: Some(bad_commit),
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: Some(classify_action(arguments.severity, test.as_str(), "")),
        bisect_steps: 0,
        facf: None,
        samply_profile: None,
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
        bisect_mode: BisectMode::Deterministic,
        flaky_issue_action: None,
        quarantine_command: Some(quarantine_cmd),
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action,
        bisect_steps: 0,
        facf: None,
        samply_profile: None,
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
        bisect_mode: arguments.bisect_mode,
        flaky_issue_action,
        quarantine_command: Some(quarantine_cmd),
        good_commit: None,
        bad_commit: None,
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: 0,
        facf: None,
        samply_profile: None,
        note: Some("classified as flaky on 5x targeted replay; bisect skipped".to_owned()),
    })
}

struct FlakeFilterSummary {
    passed: u32,
    failed: u32,
    inconclusive: u32,
    inconclusive_reason: Option<String>,
}

enum FlakeFilterOutcome {
    Early(Box<TriageReport>),
    Proceed(FlakeFilterSummary),
}

fn evaluate_flake_filter(
    arguments: &T3TriageArguments,
    test: &TestId,
    count: u32,
    root: &Path,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
) -> Result<FlakeFilterOutcome> {
    let summary = run_flake_filter(arguments, test, root, environment, phase_env)?;
    if summary.inconclusive > 0 {
        return Ok(FlakeFilterOutcome::Early(Box::new(inconclusive_report(
            arguments.runner,
            test,
            count,
            summary.passed,
            summary.failed,
            summary.inconclusive,
            summary.inconclusive_reason,
        ))));
    }
    if summary.passed == count {
        let has_flake_history =
            has_same_tree_flake_history(root, arguments.runner, test, environment);
        return Ok(FlakeFilterOutcome::Early(Box::new(not_reproduced_report(
            arguments.runner,
            test,
            count,
            summary.passed,
            summary.failed,
            has_flake_history,
        ))));
    }
    if summary.passed > 0 {
        return Ok(FlakeFilterOutcome::Early(Box::new(flaky_report(
            arguments,
            test,
            count,
            summary.passed,
            summary.failed,
            environment,
        )?)));
    }
    if arguments.no_bisect {
        return Ok(FlakeFilterOutcome::Early(Box::new(no_bisect_report(
            arguments,
            test,
            count,
            summary.passed,
            summary.failed,
        ))));
    }
    Ok(FlakeFilterOutcome::Proceed(summary))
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

    let state_path = resolve_t3_state_path(root, arguments, environment);
    let facf_good_commit = if arguments.bisect_mode == BisectMode::Facf && !arguments.no_bisect {
        resolve_good_commit(root, arguments, &state_path)?
    } else {
        None
    };

    let summary = if facf_good_commit.is_some() {
        // In FACF mode with a known-good anchor, the Bayesian noisy bisector
        // itself evaluates noise across `good..=bad` rather than
        // short-circuiting on a 5x HEAD filter.
        FlakeFilterSummary {
            passed: 0,
            failed: 0,
            inconclusive: 0,
            inconclusive_reason: None,
        }
    } else {
        match evaluate_flake_filter(
            arguments,
            &test,
            count,
            root,
            environment,
            phase_env.as_ref(),
        )? {
            FlakeFilterOutcome::Early(report) => return Ok(*report),
            FlakeFilterOutcome::Proceed(summary) => summary,
        }
    };

    let bad_commit = git::commit(root, &arguments.bad)?;
    let good_commit = match facf_good_commit {
        Some(commit) => Some(commit),
        None if arguments.bisect_mode == BisectMode::Facf => None,
        None => resolve_good_commit(root, arguments, &state_path)?,
    };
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
        &state_path,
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
    reason = "inconclusive FACF report builder takes distinct resolved triage inputs"
)]
fn facf_inconclusive_report(
    arguments: &T3TriageArguments,
    test: &TestId,
    count: u32,
    summary: &FlakeFilterSummary,
    good_commit: &str,
    bad_commit: &str,
    reason: FacfInconclusiveReason,
    top_commit: Option<&str>,
    top_posterior: f64,
    null_posterior: f64,
    probes: usize,
    commit_count: usize,
) -> TriageReport {
    let top_note = top_commit
        .map(|sha| format!("; top candidate {sha} posterior={top_posterior:.3}"))
        .unwrap_or_default();
    TriageReport {
        runner: arguments.runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::Inconclusive,
        count,
        passed: summary.passed,
        failed: summary.failed,
        inconclusive: 0,
        bisect_skipped: false,
        bisect_mode: BisectMode::Facf,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: Some(good_commit.to_owned()),
        bad_commit: Some(bad_commit.to_owned()),
        culprit_commit: None,
        culprit_subject: None,
        introducing_pr: None,
        mandatory_action: None,
        bisect_steps: probes,
        facf: Some(FacfSummary {
            commit_count,
            probes,
            posterior: top_posterior,
            null_posterior,
            inconclusive_reason: Some(reason),
        }),
        samply_profile: None,
        note: Some(format!(
            "FACF noisy bisection inconclusive ({reason:?} after {probes} probes over {commit_count} commits; null_posterior={null_posterior:.3}{top_note})"
        )),
    }
}

enum BisectExecution {
    Isolated {
        culprit_commit: String,
        bisect_steps: usize,
        facf_summary: Option<FacfSummary>,
    },
    Inconclusive(Box<TriageReport>),
}

#[expect(
    clippy::too_many_arguments,
    reason = "bisect dispatcher takes distinct resolved triage inputs"
)]
fn run_selected_bisect(
    root: &Path,
    worktree_path: &Path,
    good_commit: &str,
    bad_commit: &str,
    arguments: &T3TriageArguments,
    test: &TestId,
    count: u32,
    summary: &FlakeFilterSummary,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
    deps: &mut WorktreeDeps,
) -> Result<BisectExecution> {
    match arguments.bisect_mode {
        BisectMode::Deterministic => {
            let (culprit_commit, bisect_steps) = bisect_first_parent(
                worktree_path,
                good_commit,
                bad_commit,
                arguments,
                test,
                environment,
                phase_env,
                deps,
            )?;
            Ok(BisectExecution::Isolated {
                culprit_commit,
                bisect_steps,
                facf_summary: None,
            })
        }
        BisectMode::Facf => {
            let config = FacfConfig {
                error_rate: arguments.facf_error_rate,
                confidence_threshold: arguments.facf_confidence,
                null_confidence_threshold: arguments.facf_null_confidence,
                min_boundary_probes: DEFAULT_FACF_MIN_BOUNDARY_PROBES,
                min_null_probes: DEFAULT_FACF_MIN_NULL_PROBES,
                max_probes: arguments.facf_max_probes,
            }
            .validate()?;
            match bisect_facf_first_parent(
                root,
                worktree_path,
                good_commit,
                bad_commit,
                config,
                arguments,
                test,
                environment,
                phase_env,
                deps,
            )? {
                FacfDecision::Culprit {
                    commit_sha,
                    posterior,
                    null_posterior,
                    probes,
                    commit_count,
                    ..
                } => Ok(BisectExecution::Isolated {
                    culprit_commit: commit_sha,
                    bisect_steps: probes,
                    facf_summary: Some(FacfSummary {
                        commit_count,
                        probes,
                        posterior,
                        null_posterior,
                        inconclusive_reason: None,
                    }),
                }),
                FacfDecision::Inconclusive {
                    reason,
                    top_commit,
                    top_posterior,
                    null_posterior,
                    probes,
                    commit_count,
                } => Ok(BisectExecution::Inconclusive(Box::new(
                    facf_inconclusive_report(
                        arguments,
                        test,
                        count,
                        summary,
                        good_commit,
                        bad_commit,
                        reason,
                        top_commit.as_deref(),
                        top_posterior,
                        null_posterior,
                        probes,
                        commit_count,
                    ),
                ))),
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "bisect report builder takes distinct resolved triage inputs"
)]
fn bisect_and_build_report(
    root: &Path,
    good_commit: &str,
    bad_commit: &str,
    state_path: &Path,
    arguments: &T3TriageArguments,
    test: &TestId,
    count: u32,
    summary: &FlakeFilterSummary,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
) -> Result<TriageReport> {
    let worktree = BisectWorktree::create(root, bad_commit)?;
    let mut deps = WorktreeDeps::default();

    let (culprit_commit, bisect_steps, facf_summary) = match run_selected_bisect(
        root,
        &worktree.path,
        good_commit,
        bad_commit,
        arguments,
        test,
        count,
        summary,
        environment,
        phase_env,
        &mut deps,
    )? {
        BisectExecution::Isolated {
            culprit_commit,
            bisect_steps,
            facf_summary,
        } => (culprit_commit, bisect_steps, facf_summary),
        BisectExecution::Inconclusive(report) => return Ok(*report),
    };

    let subject = git::line(root, &["show", "-s", "--format=%s", &culprit_commit])
        .unwrap_or_else(|_| String::new());
    let body = git::text(root, &["show", "-s", "--format=%B", &culprit_commit])
        .unwrap_or_else(|_| String::new());
    let introducing_pr = extract_pr_number(&subject).or_else(|| extract_pr_number(&body));
    let action = classify_action(arguments.severity, test.as_str(), &subject);

    let samply_profile = capture_samply_profile(
        &worktree.path,
        &culprit_commit,
        state_path,
        arguments,
        test,
        environment,
        phase_env,
        &mut deps,
    )?;

    let report = TriageReport {
        runner: arguments.runner.name().to_owned(),
        test_id: test.to_string(),
        outcome: TriageOutcome::DeterministicRegression,
        count,
        passed: summary.passed,
        failed: summary.failed,
        inconclusive: 0,
        bisect_skipped: false,
        bisect_mode: arguments.bisect_mode,
        flaky_issue_action: None,
        quarantine_command: None,
        good_commit: Some(good_commit.to_owned()),
        bad_commit: Some(bad_commit.to_owned()),
        culprit_commit: Some(culprit_commit),
        culprit_subject: Some(subject),
        introducing_pr,
        mandatory_action: Some(action),
        bisect_steps,
        facf: facf_summary,
        samply_profile,
        note: None,
    };

    if let Some(SamplyProfileCapture::Captured { report_path, .. }) = &report.samply_profile {
        let json = serde_json::to_string_pretty(&report)?;
        std::fs::write(report_path, json)
            .with_context(|| format!("archiving triage report at `{report_path}`"))?;
    }

    Ok(report)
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

#[expect(
    clippy::too_many_arguments,
    reason = "bisect loop operates on distinct resolved triage inputs and shared worktree state"
)]
fn bisect_first_parent(
    worktree_path: &Path,
    good_commit: &str,
    bad_commit: &str,
    arguments: &T3TriageArguments,
    test: &TestId,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
    deps: &mut WorktreeDeps,
) -> Result<(String, usize)> {
    let start = Command::new("git")
        .current_dir(worktree_path)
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
                worktree_path,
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
                worktree_path,
                environment,
                arguments.cargo_profile.as_deref(),
                deps,
            ) {
                Ok(test_tools) => {
                    let outcome = execute_single_test(
                        arguments,
                        test,
                        worktree_path,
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
            .current_dir(worktree_path)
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

/// Lists the first-parent commit chain `[good_commit, c_1, ..., bad_commit]`.
fn first_parent_commit_chain(
    repo_root: &Path,
    good_commit: &str,
    bad_commit: &str,
) -> Result<Vec<String>> {
    let range = format!("{good_commit}..{bad_commit}");
    let text = git::text(
        repo_root,
        &["rev-list", "--first-parent", "--reverse", &range],
    )?;
    let mut commits = Vec::new();
    commits.push(good_commit.to_owned());
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        commits.push(line.to_owned());
    }
    Ok(commits)
}

fn log_sum_exp(values: &[f64]) -> f64 {
    let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if !max.is_finite() {
        return f64::NEG_INFINITY;
    }
    let sum: f64 = values.iter().map(|&v| (v - max).exp()).sum();
    max + sum.ln()
}

fn shannon_entropy(probs: &[f64]) -> f64 {
    probs
        .iter()
        .copied()
        .filter(|&p| p > 0.0)
        .map(|p| -p * p.ln())
        .sum()
}

fn facf_posteriors(
    step_log: &[f64],
    null_log: &[f64; FACF_NULL_RATES.len()],
) -> (Vec<f64>, [f64; FACF_NULL_RATES.len()], f64) {
    let step_lse = log_sum_exp(step_log);
    let null_lse = log_sum_exp(null_log);
    let total_lse = log_sum_exp(&[step_lse, null_lse]);
    let step_probs: Vec<f64> = step_log.iter().map(|&v| (v - total_lse).exp()).collect();
    let mut null_probs = [0.0_f64; FACF_NULL_RATES.len()];
    let mut null_total = 0.0_f64;
    for (slot, &v) in null_probs.iter_mut().zip(null_log.iter()) {
        let p = (v - total_lse).exp();
        *slot = p;
        null_total += p;
    }
    (step_probs, null_probs, null_total)
}

fn select_next_facf_commit(
    step_probs: &[f64],
    null_probs: &[f64; FACF_NULL_RATES.len()],
    null_total: f64,
    evidence: &[FacfEvidence],
    p0: f64,
    p1: f64,
) -> Option<usize> {
    let step_count = step_probs.len();
    let mut decision_probs = Vec::with_capacity(step_count + 1);
    decision_probs.push(null_total);
    decision_probs.extend_from_slice(step_probs);
    let current_entropy = shannon_entropy(&decision_probs);
    let null_bad_rate = if null_total > 0.0 {
        null_probs
            .iter()
            .zip(FACF_NULL_RATES.iter())
            .map(|(&p, &r)| p * r)
            .sum::<f64>()
            / null_total
    } else {
        0.5
    };

    let midpoint = evidence.len() / 2;
    let mut best_choice: Option<(usize, f64)> = None;
    let mut post_bad = vec![0.0_f64; step_count + 1];
    let mut post_good = vec![0.0_f64; step_count + 1];

    for (j, entry) in evidence.iter().enumerate() {
        if entry.skipped() {
            continue;
        }
        let p_bad_null = null_total * null_bad_rate;
        let p_good_null = null_total * (1.0 - null_bad_rate);
        post_bad[0] = p_bad_null;
        post_good[0] = p_good_null;
        let mut p_bad = p_bad_null;
        let mut p_good = p_good_null;
        for (step_idx, &sp) in step_probs.iter().enumerate() {
            let culprit_idx = step_idx + 1;
            let fail_prob = if j >= culprit_idx { p1 } else { p0 };
            let b = sp * fail_prob;
            let g = sp * (1.0 - fail_prob);
            post_bad[step_idx + 1] = b;
            post_good[step_idx + 1] = g;
            p_bad += b;
            p_good += g;
        }
        if p_bad > 0.0 {
            for slot in &mut post_bad {
                *slot /= p_bad;
            }
        }
        if p_good > 0.0 {
            for slot in &mut post_good {
                *slot /= p_good;
            }
        }
        let expected_entropy =
            p_bad * shannon_entropy(&post_bad) + p_good * shannon_entropy(&post_good);
        let info_gain = (current_entropy - expected_entropy).max(0.0);

        let better = match best_choice {
            None => true,
            Some((prev_j, prev_gain)) => {
                if (info_gain - prev_gain).abs() > 1e-12 {
                    info_gain > prev_gain
                } else if entry.count != evidence[prev_j].count {
                    entry.count < evidence[prev_j].count
                } else {
                    j.abs_diff(midpoint) < prev_j.abs_diff(midpoint)
                }
            }
        };
        if better {
            best_choice = Some((j, info_gain));
        }
    }
    best_choice.map(|(chosen, _)| chosen)
}

fn update_facf_log_weights(
    step_log_w: &mut [f64],
    null_log_w: &mut [f64; FACF_NULL_RATES.len()],
    commit_idx: usize,
    observed_bad: bool,
    p0: f64,
    p1: f64,
) {
    let (ln_good_commit, ln_bad_commit) = if observed_bad {
        (p0.ln(), p1.ln())
    } else {
        ((1.0 - p0).ln(), (1.0 - p1).ln())
    };
    for (step_idx, log_w) in step_log_w.iter_mut().enumerate() {
        let culprit_idx = step_idx + 1;
        *log_w += if commit_idx >= culprit_idx {
            ln_bad_commit
        } else {
            ln_good_commit
        };
    }
    for (log_w, &r) in null_log_w.iter_mut().zip(FACF_NULL_RATES.iter()) {
        *log_w += if observed_bad { r.ln() } else { (1.0 - r).ln() };
    }
}

/// Support for one checkout survives unrelated probes. A contradiction
/// invalidates that checkout's evidence without discarding its probe count.
#[derive(Clone, Copy, Default)]
struct FacfEvidence {
    count: usize,
    last_probe: usize,
    outcome: Option<FacfObservation>,
    paired: bool,
    returned_via: Option<usize>,
}

impl FacfEvidence {
    fn skipped(self) -> bool {
        self.outcome == Some(FacfObservation::Skip)
    }

    fn confirms(self, outcome: FacfObservation) -> bool {
        self.paired && self.outcome == Some(outcome)
    }
}

struct FacfProbes {
    evidence: Vec<FacfEvidence>,
    total: usize,
    last: Option<(usize, FacfObservation)>,
}

impl FacfProbes {
    fn new(commit_count: usize) -> Self {
        Self {
            evidence: vec![FacfEvidence::default(); commit_count],
            total: 0,
            last: None,
        }
    }

    fn record(&mut self, index: usize, observation: FacfObservation) {
        self.total += 1;
        let evidence = &mut self.evidence[index];
        let interval = self.total - evidence.last_probe;
        if evidence.outcome != Some(observation) || observation == FacfObservation::Skip {
            evidence.paired = false;
            evidence.returned_via = None;
        } else if interval == 1 {
            evidence.paired = true;
        } else if interval == 2
            && let Some((via, other)) = self.last
            && other != FacfObservation::Skip
            && other != observation
        {
            evidence.returned_via = Some(via);
        }
        evidence.last_probe = self.total;
        evidence.outcome = Some(observation);
        evidence.count += usize::from(observation != FacfObservation::Skip);
        self.last = Some((index, observation));
    }

    /// Consecutive agreement rules out strict alternation. Require a return
    /// to each checkout through the other one so a short streak on either
    /// side cannot stand in for repeated evidence across the boundary.
    fn supports(&self, left: usize, right: usize, minimum: usize) -> bool {
        let good = self.evidence[left];
        let bad = self.evidence[right];
        good.count >= minimum
            && bad.count >= minimum
            && good.confirms(FacfObservation::Good)
            && bad.confirms(FacfObservation::Bad)
            && good.returned_via == Some(right)
            && bad.returned_via == Some(left)
    }

    /// Re-evaluate the current boundary after every observation. Before
    /// reaching confidence, only spend one extra probe to test a supporting
    /// observation on the same checkout. A contradiction ends that sequence.
    fn boundary_probe(
        &self,
        left: usize,
        right: usize,
        minimum: usize,
        confident: bool,
    ) -> Option<usize> {
        let good = self.evidence[left];
        let bad = self.evidence[right];
        if bad.count < minimum {
            return confident.then_some(right);
        }
        if good.count < minimum {
            return confident.then_some(left);
        }
        if !confident {
            return match self.last {
                Some((idx, FacfObservation::Good)) if idx == left && !good.paired => Some(left),
                Some((idx, FacfObservation::Bad)) if idx == right && !bad.paired => Some(right),
                _ => None,
            };
        }

        if !bad.confirms(FacfObservation::Bad) {
            Some(right)
        } else if !good.confirms(FacfObservation::Good)
            || self.last == Some((right, FacfObservation::Bad))
        {
            Some(left)
        } else {
            Some(right)
        }
    }
}

enum FacfStepAction {
    Done(FacfDecision),
    Probe(usize),
}

fn next_facf_step(
    commits: &[String],
    config: FacfConfig,
    step_probs: &[f64],
    null_probs: &[f64; FACF_NULL_RATES.len()],
    null_total: f64,
    probes: &FacfProbes,
) -> FacfStepAction {
    let total_probes = probes.total;
    let commit_count = commits.len();
    let (best_step_idx, best_step_prob) =
        step_probs
            .iter()
            .copied()
            .enumerate()
            .fold(
                (0_usize, -1.0_f64),
                |(bi, bp), (i, p)| {
                    if p > bp { (i, p) } else { (bi, bp) }
                },
            );
    let best_commit_idx = best_step_idx + 1;
    let left_boundary_idx = (0..best_commit_idx)
        .rev()
        .find(|&idx| !probes.evidence[idx].skipped());
    let confident = best_step_prob >= config.confidence_threshold;
    let available = !probes.evidence[best_commit_idx].skipped();

    if confident
        && available
        && left_boundary_idx
            .is_some_and(|left| probes.supports(left, best_commit_idx, config.min_boundary_probes))
    {
        return FacfStepAction::Done(FacfDecision::Culprit {
            commit_index: best_commit_idx,
            commit_sha: commits[best_commit_idx].clone(),
            posterior: best_step_prob,
            null_posterior: null_total,
            probes: total_probes,
            commit_count,
        });
    }

    if total_probes >= config.min_null_probes && null_total >= config.null_confidence_threshold {
        return FacfStepAction::Done(FacfDecision::Inconclusive {
            reason: FacfInconclusiveReason::NoiseDominated,
            top_commit: Some(commits[best_commit_idx].clone()),
            top_posterior: best_step_prob,
            null_posterior: null_total,
            probes: total_probes,
            commit_count,
        });
    }

    if total_probes >= config.max_probes {
        return FacfStepAction::Done(FacfDecision::Inconclusive {
            reason: FacfInconclusiveReason::ProbeBudgetExhausted,
            top_commit: Some(commits[best_commit_idx].clone()),
            top_posterior: best_step_prob,
            null_posterior: null_total,
            probes: total_probes,
            commit_count,
        });
    }

    if available
        && let Some(left) = left_boundary_idx
        && let Some(next) =
            probes.boundary_probe(left, best_commit_idx, config.min_boundary_probes, confident)
    {
        return FacfStepAction::Probe(next);
    }

    if let Some(chosen) = select_next_facf_commit(
        step_probs,
        null_probs,
        null_total,
        &probes.evidence,
        config.error_rate,
        1.0 - config.error_rate,
    ) {
        FacfStepAction::Probe(chosen)
    } else {
        FacfStepAction::Done(FacfDecision::Inconclusive {
            reason: FacfInconclusiveReason::AllCommitsSkipped,
            top_commit: Some(commits[best_commit_idx].clone()),
            top_posterior: best_step_prob,
            null_posterior: null_total,
            probes: total_probes,
            commit_count,
        })
    }
}

/// Runs Flake-Aware Culprit Finding (FACF; Henderson et al., ICST 2023)
/// Bayesian noisy binary search over `commits = [good, c_1, ..., bad]`.
pub(crate) fn run_facf_bisect<F>(
    commits: &[String],
    config: FacfConfig,
    mut probe: F,
) -> Result<FacfDecision>
where
    F: FnMut(usize, &str, u32) -> Result<FacfObservation>,
{
    let config = config.validate()?;
    let commit_count = commits.len();
    if commit_count < 2 {
        return Ok(FacfDecision::Inconclusive {
            reason: FacfInconclusiveReason::EmptyCommitRange,
            top_commit: None,
            top_posterior: 0.0,
            null_posterior: 1.0,
            probes: 0,
            commit_count,
        });
    }

    let step_count = commit_count - 1;
    let step_count_f64 = f64::from(u32::try_from(step_count).unwrap_or(u32::MAX));
    let null_count_f64 = f64::from(u32::try_from(FACF_NULL_RATES.len()).unwrap_or(1));
    let p0 = config.error_rate;
    let p1 = 1.0 - config.error_rate;

    let mut step_log_w = vec![((1.0 - FACF_NULL_PRIOR) / step_count_f64).ln(); step_count];
    let mut null_log_w = [(FACF_NULL_PRIOR / null_count_f64).ln(); FACF_NULL_RATES.len()];
    let mut probes = FacfProbes::new(commit_count);

    loop {
        let (step_probs, null_probs, null_total) = facf_posteriors(&step_log_w, &null_log_w);
        let next_commit = match next_facf_step(
            commits,
            config,
            &step_probs,
            &null_probs,
            null_total,
            &probes,
        ) {
            FacfStepAction::Done(decision) => return Ok(decision),
            FacfStepAction::Probe(idx) => idx,
        };

        let probe_num = u32::try_from(probes.total + 1).unwrap_or(u32::MAX);
        let observation = probe(next_commit, &commits[next_commit], probe_num)?;
        probes.record(next_commit, observation);
        let observed_bad = match observation {
            FacfObservation::Skip => continue,
            FacfObservation::Good => false,
            FacfObservation::Bad => true,
        };
        update_facf_log_weights(
            &mut step_log_w,
            &mut null_log_w,
            next_commit,
            observed_bad,
            p0,
            p1,
        );
    }
}

fn checkout_detached(worktree_path: &Path, commit: &str) -> Result<()> {
    let out = Command::new("git")
        .current_dir(worktree_path)
        .args(["checkout", "--quiet", "--detach", commit])
        .output()
        .with_context(|| format!("checking out `{commit}` in bisect worktree"))?;
    if !out.status.success() {
        bail!(
            "`git checkout --detach {commit}` failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "FACF bisect runner wires resolved Git history, config, and test runner inputs"
)]
fn bisect_facf_first_parent(
    repo_root: &Path,
    worktree_path: &Path,
    good_commit: &str,
    bad_commit: &str,
    config: FacfConfig,
    arguments: &T3TriageArguments,
    test: &TestId,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
    deps: &mut WorktreeDeps,
) -> Result<FacfDecision> {
    let commits = first_parent_commit_chain(repo_root, good_commit, bad_commit)?;
    let base_seed = phase_env.and_then(|env| env.order_seed).unwrap_or(1);
    let mut current_checkout: Option<String> = None;

    run_facf_bisect(&commits, config, |_idx, sha, probe_num| {
        if current_checkout.as_deref() != Some(sha) {
            checkout_detached(worktree_path, sha)?;
            current_checkout = Some(sha.to_owned());
        }
        let flake_check::IterationSeeds {
            order_seed,
            entropy_seed,
        } = flake_check::iteration_seeds_with_captured_test_seed(
            base_seed,
            probe_num,
            arguments.test_seed,
        );
        let entropy_seed = arguments.simulation_seed.unwrap_or(entropy_seed);
        let verdict = if arguments.test_command.is_some() {
            let outcome = execute_single_test(
                arguments,
                test,
                worktree_path,
                environment,
                order_seed,
                entropy_seed,
                probe_num,
                None,
                phase_env,
            )?;
            bisect_verdict(&outcome, arguments.runner, true)
        } else {
            match prepare_bisect_worktree(
                arguments.runner,
                worktree_path,
                environment,
                arguments.cargo_profile.as_deref(),
                deps,
            ) {
                Ok(test_tools) => {
                    let outcome = execute_single_test(
                        arguments,
                        test,
                        worktree_path,
                        environment,
                        order_seed,
                        entropy_seed,
                        probe_num,
                        test_tools.as_deref(),
                        phase_env,
                    )?;
                    bisect_verdict(&outcome, arguments.runner, false)
                }
                Err(_) => "skip",
            }
        };
        Ok(match verdict {
            "good" => FacfObservation::Good,
            "bad" => FacfObservation::Bad,
            _ => FacfObservation::Skip,
        })
    })
}

fn resolve_samply_bin(arguments: &T3TriageArguments, environment: &Environment) -> PathBuf {
    if let Some(explicit) = &arguments.samply_bin {
        return environment.path(explicit);
    }
    if let Ok(env_bin) = std::env::var("GOODFETCH_SAMPLY_BIN")
        && !env_bin.trim().is_empty()
    {
        return PathBuf::from(env_bin);
    }
    if let Ok(home) = std::env::var("HOME") {
        let cargo_samply = PathBuf::from(home).join(".cargo/bin/samply");
        if cargo_samply.is_file() {
            return cargo_samply;
        }
    }
    PathBuf::from("samply")
}

fn resolve_profile_dir(
    arguments: &T3TriageArguments,
    state_path: &Path,
    environment: &Environment,
) -> PathBuf {
    if let Some(dir) = &arguments.profile_dir {
        return environment.path(dir);
    }
    if let Ok(env_dir) = std::env::var("GOODFETCH_T3_PROFILES_DIR")
        && !env_dir.trim().is_empty()
    {
        return PathBuf::from(env_dir);
    }
    state_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("profiles")
}

fn sanitize_profile_slug(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len().min(64));
    let mut last_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
        if slug.len() >= 64 {
            break;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "t3-test".to_owned()
    } else {
        slug
    }
}

fn wrap_command_with_samply(
    samply_bin: &Path,
    output_path: &Path,
    profile_name: &str,
    target: &Command,
) -> (Command, Vec<String>) {
    let mut cmd = Command::new(samply_bin);
    cmd.args(["record", "--save-only", "--output"])
        .arg(output_path)
        .args(["--profile-name", profile_name, "--"])
        .arg(target.get_program());
    for arg in target.get_args() {
        cmd.arg(arg);
    }
    if let Some(dir) = target.get_current_dir() {
        cmd.current_dir(dir);
    }
    for (key, value) in target.get_envs() {
        if let Some(val) = value {
            cmd.env(key, val);
        } else {
            cmd.env_remove(key);
        }
    }
    let mut rendered = vec![
        samply_bin.display().to_string(),
        "record".to_owned(),
        "--save-only".to_owned(),
        "--output".to_owned(),
        output_path.display().to_string(),
        "--profile-name".to_owned(),
        profile_name.to_owned(),
        "--".to_owned(),
        target.get_program().to_string_lossy().into_owned(),
    ];
    for arg in target.get_args() {
        rendered.push(arg.to_string_lossy().into_owned());
    }
    (cmd, rendered)
}

fn build_samply_target_command(
    worktree_path: &Path,
    arguments: &T3TriageArguments,
    test: &TestId,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
    deps: &mut WorktreeDeps,
) -> std::result::Result<Command, String> {
    let order_seed = phase_env.and_then(|env| env.order_seed).unwrap_or(1);
    let entropy_seed = arguments
        .simulation_seed
        .or(arguments.test_seed)
        .unwrap_or(1);
    if let Some(cmd_text) = &arguments.test_command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", cmd_text])
            .current_dir(worktree_path)
            .env("GOODFETCH_ORDER_SEED", order_seed.to_string())
            .env("GOODFETCH_TEST_SEED", entropy_seed.to_string())
            .env("GOODFETCH_FLAKE_CHECK_ITERATION", "1")
            .env("GOODFETCH_TRIAGE_RUNNER", arguments.runner.name())
            .env("GOODFETCH_TRIAGE_TEST_ID", test.as_str());
        if arguments.swarm_t3 {
            cmd.env("GOODFETCH_SWARM_T3", "1");
        }
        return Ok(phase_env::wrap_command_for_phase_env(
            cmd,
            phase_env,
            phase_env::probe_systemd_scope_for_phase_env(phase_env),
        ));
    }
    let test_tools = prepare_bisect_worktree(
        arguments.runner,
        worktree_path,
        environment,
        arguments.cargo_profile.as_deref(),
        deps,
    )
    .map_err(|err| format!("culprit worktree preparation failed before profiling: {err:#}"))?;
    Ok(flake_check::build_replay_command(
        arguments.runner,
        test,
        worktree_path,
        &environment.cargo,
        arguments.cargo_profile.as_deref(),
        order_seed,
        entropy_seed,
        1,
        test_tools.as_deref(),
        phase_env,
        arguments.swarm_t3,
    ))
}

#[expect(
    clippy::too_many_arguments,
    reason = "samply profile capture needs culprit commit, worktree, archive path, and runner inputs"
)]
fn capture_samply_profile(
    worktree_path: &Path,
    culprit_commit: &str,
    state_path: &Path,
    arguments: &T3TriageArguments,
    test: &TestId,
    environment: &Environment,
    phase_env: Option<&PhaseEnv>,
    deps: &mut WorktreeDeps,
) -> Result<Option<SamplyProfileCapture>> {
    if arguments.no_samply {
        return Ok(Some(SamplyProfileCapture::Skipped {
            reason: "--no-samply requested".to_owned(),
        }));
    }

    let _ = Command::new("git")
        .current_dir(worktree_path)
        .args(["bisect", "reset"])
        .output();
    checkout_detached(worktree_path, culprit_commit)?;

    let archive_dir = resolve_profile_dir(arguments, state_path, environment);
    std::fs::create_dir_all(&archive_dir).with_context(|| {
        format!(
            "creating samply profile directory `{}`",
            archive_dir.display()
        )
    })?;

    let short_sha: String = culprit_commit.chars().take(12).collect();
    let slug = sanitize_profile_slug(test.as_str());
    let base_name = format!("t3-culprit-{short_sha}-{slug}");
    let profile_path = archive_dir.join(format!("{base_name}.profile.json.gz"));
    let report_path = archive_dir.join(format!("{base_name}.report.json"));
    let _ = std::fs::remove_file(&profile_path);

    let target_cmd = match build_samply_target_command(
        worktree_path,
        arguments,
        test,
        environment,
        phase_env,
        deps,
    ) {
        Ok(cmd) => cmd,
        Err(reason) => {
            return Ok(Some(SamplyProfileCapture::Unavailable {
                command: Vec::new(),
                reason,
            }));
        }
    };

    let samply_bin = resolve_samply_bin(arguments, environment);
    let (mut samply_cmd, rendered_cmd) =
        wrap_command_with_samply(&samply_bin, &profile_path, &base_name, &target_cmd);

    let output = match samply_cmd.output() {
        Ok(out) => out,
        Err(err) => {
            return Ok(Some(SamplyProfileCapture::Unavailable {
                command: rendered_cmd,
                reason: format!("failed to launch `{}`: {err}", samply_bin.display()),
            }));
        }
    };

    if let Ok(meta) = std::fs::metadata(&profile_path)
        && meta.is_file()
        && meta.len() > 0
    {
        return Ok(Some(SamplyProfileCapture::Captured {
            path: profile_path.display().to_string(),
            report_path: report_path.display().to_string(),
            command: rendered_cmd,
            bytes: meta.len(),
        }));
    }

    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let detail = if !stderr.is_empty() {
        stderr
    } else if !stdout.is_empty() {
        stdout
    } else {
        format!(
            "samply exited with {} without writing `{}`",
            output.status,
            profile_path.display()
        )
    };
    Ok(Some(SamplyProfileCapture::Unavailable {
        command: rendered_cmd,
        reason: detail,
    }))
}

fn parse_first_bad_commit(stdout: &str) -> Option<String> {
    stdout.lines().find_map(|line| {
        line.strip_suffix(" is the first bad commit")
            .or_else(|| line.strip_suffix(" is the first 'bad' commit"))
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
    if let Some(facf) = &report.facf {
        let _ = writeln!(
            out,
            "  facf: probes={} commits={} posterior={:.3} null_posterior={:.3}",
            facf.probes, facf.commit_count, facf.posterior, facf.null_posterior
        );
    }
    if let Some(profile) = &report.samply_profile {
        match profile {
            SamplyProfileCapture::Captured {
                path,
                report_path,
                bytes,
                ..
            } => {
                let _ = writeln!(
                    out,
                    "  samply_profile: {path} ({bytes} bytes; report={report_path})"
                );
            }
            SamplyProfileCapture::Skipped { reason } => {
                let _ = writeln!(out, "  samply_profile: skipped ({reason})");
            }
            SamplyProfileCapture::Unavailable { reason, .. } => {
                let _ = writeln!(out, "  samply_profile: unavailable ({reason})");
            }
        }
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
        DEFAULT_FACF_MAX_PROBES, FacfInconclusiveReason, PhaseFailure, TriageFromJunitArguments,
        TriageOutcome, collect_fuzz_receipt_failures, fuzz_failure_report, is_swarm_t3_simulation,
        parse_simulation_seed_from_junit, select_balanced_failures,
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
            bisect_mode: super::BisectMode::Deterministic,
            profile_dir: None,
            samply_bin: None,
            no_samply: true,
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
            bisect_mode: super::BisectMode::Deterministic,
            profile_dir: None,
            samply_bin: None,
            no_samply: true,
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

    fn synthetic_commits(count: usize) -> Vec<String> {
        (0..=count).map(|idx| format!("{idx:040x}")).collect()
    }

    /// Deterministic splitmix64 PRNG for reproducible synthetic noise tests.
    fn next_unit_f64(state: &mut u64) -> f64 {
        *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = *state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let hi = u32::try_from(z >> 32).expect("invariant: top 32 bits fit u32");
        f64::from(hi) / (f64::from(u32::MAX) + 1.0)
    }

    #[rstest]
    #[case::early_culprit(16, 1, 0.15, 0x1111_2222_3333_4444)]
    #[case::middle_culprit(16, 9, 0.18, 0x5555_6666_7777_8888)]
    #[case::late_culprit(16, 16, 0.15, 0x9999_aaaa_bbbb_cccc)]
    #[case::longer_history(32, 23, 0.15, 0xdead_beef_cafe_babe)]
    // The same early noise makes the wrong boundary look convincing in
    // either direction. A return across just one side would implicate it.
    #[case::false_passes_at_the_first_bad_commit(2, 1, 0.15, 1_191)]
    #[case::false_failures_at_the_last_good_commit(2, 2, 0.15, 1_191)]
    fn facf_isolates_planted_noisy_step_regression_without_false_early_stop(
        #[case] commit_count: usize,
        #[case] planted_culprit: usize,
        #[case] true_noise_rate: f64,
        #[case] seed: u64,
    ) {
        let commits = synthetic_commits(commit_count);
        let config = super::FacfConfig::default();
        let mut rng = seed;
        let decision = super::run_facf_bisect(&commits, config, |idx, _sha, _probe| {
            let truly_bad = idx >= planted_culprit;
            let flipped = next_unit_f64(&mut rng) < true_noise_rate;
            let observed_bad = truly_bad ^ flipped;
            Ok(if observed_bad {
                super::FacfObservation::Bad
            } else {
                super::FacfObservation::Good
            })
        })
        .expect("run_facf_bisect");

        match decision {
            super::FacfDecision::Culprit {
                commit_index,
                commit_sha,
                posterior,
                probes,
                ..
            } => {
                assert_eq!(commit_index, planted_culprit);
                assert_eq!(commit_sha, commits[planted_culprit]);
                assert!(posterior >= config.confidence_threshold);
                assert!(
                    probes >= 4,
                    "must confirm boundary rather than stopping early"
                );
            }
            other @ super::FacfDecision::Inconclusive { .. } => {
                panic!("expected FACF to isolate planted culprit {planted_culprit}, got {other:?}")
            }
        }
    }

    #[test]
    fn facf_recovers_from_deliberate_early_midpoint_noise_flip() {
        let commits = synthetic_commits(16);
        let planted_culprit = 11;
        let config = super::FacfConfig::default();
        let decision = super::run_facf_bisect(&commits, config, |idx, _sha, probe| {
            let truly_bad = idx >= planted_culprit;
            // Deliberately invert the first two probes so naive git bisect would
            // permanently discard the true culprit half.
            let observed_bad = if probe <= 2 { !truly_bad } else { truly_bad };
            Ok(if observed_bad {
                super::FacfObservation::Bad
            } else {
                super::FacfObservation::Good
            })
        })
        .expect("run_facf_bisect");

        match decision {
            super::FacfDecision::Culprit {
                commit_index,
                commit_sha,
                posterior,
                ..
            } => {
                assert_eq!(commit_index, planted_culprit);
                assert_eq!(commit_sha, commits[planted_culprit]);
                assert!(posterior >= config.confidence_threshold);
            }
            other @ super::FacfDecision::Inconclusive { .. } => {
                panic!("expected recovery from early noise flips, got {other:?}")
            }
        }
    }

    #[rstest]
    #[case::stationary_half_noise(0.50, 0x1234_5678_9abc_def0)]
    #[case::stationary_all_bad(0.95, 0x2222_3333_4444_5555)]
    #[case::stationary_all_good(0.05, 0x6666_7777_8888_9999)]
    fn facf_returns_inconclusive_when_stationary_noise_dominates(
        #[case] stationary_fail_rate: f64,
        #[case] seed: u64,
    ) {
        let commits = synthetic_commits(16);
        let config = super::FacfConfig::default();
        let mut rng = seed;
        let decision = super::run_facf_bisect(&commits, config, |_idx, _sha, _probe| {
            let observed_bad = next_unit_f64(&mut rng) < stationary_fail_rate;
            Ok(if observed_bad {
                super::FacfObservation::Bad
            } else {
                super::FacfObservation::Good
            })
        })
        .expect("run_facf_bisect");

        assert!(
            matches!(
                decision,
                super::FacfDecision::Inconclusive {
                    reason: super::FacfInconclusiveReason::NoiseDominated
                        | super::FacfInconclusiveReason::ProbeBudgetExhausted,
                    ..
                }
            ),
            "expected inconclusive when noise dominates (rate={stationary_fail_rate}), got {decision:?}"
        );
    }

    #[rstest]
    #[case::stationary_noise(DEFAULT_FACF_MAX_PROBES, FacfInconclusiveReason::NoiseDominated)]
    #[case::budget_during_confirmation(8, FacfInconclusiveReason::ProbeBudgetExhausted)]
    fn facf_does_not_blame_a_commit_for_alternating_failures(
        #[case] max_probes: usize,
        #[case] expected: FacfInconclusiveReason,
    ) {
        let commits = synthetic_commits(8);
        let config = super::FacfConfig {
            max_probes,
            ..super::FacfConfig::default()
        };
        let mut calls = 0;
        let decision = super::run_facf_bisect(&commits, config, |_, _, probe| {
            calls += 1;
            Ok(alternating_outcome(probe))
        })
        .expect("run_facf_bisect");

        let super::FacfDecision::Inconclusive { reason, probes, .. } = decision else {
            panic!("alternation unrelated to the checkout implicated a commit: {decision:?}");
        };
        assert_eq!(reason, expected);
        assert_eq!(probes, calls);
        assert!(calls <= max_probes);
        if reason == FacfInconclusiveReason::ProbeBudgetExhausted {
            assert_eq!(calls, max_probes);
        }
    }

    #[test]
    fn facf_leaves_a_refuted_boundary_and_finds_the_earlier_regression() {
        let commits = synthetic_commits(8);
        let config = super::FacfConfig::default();
        let mut visits = vec![0_u32; commits.len()];
        let decision = super::run_facf_bisect(&commits, config, |idx, _, _| {
            visits[idx] += 1;
            // Early passes at 2 suggest a boundary at 3. That checkout
            // subsequently alternates, so holding it can never confirm it.
            let passes = match idx {
                0 => true,
                2 => visits[idx] <= 3,
                3 => visits[idx] > 3 && visits[idx].is_multiple_of(2),
                _ => false,
            };
            Ok(if passes {
                super::FacfObservation::Good
            } else {
                super::FacfObservation::Bad
            })
        })
        .expect("run_facf_bisect");

        assert!(
            matches!(decision, super::FacfDecision::Culprit { commit_index: 1, posterior, .. }
                if posterior >= config.confidence_threshold),
            "{decision:?}, visits {visits:?}"
        );
    }

    #[rstest]
    #[case::pairs_offset_0(2, 2, 0)]
    #[case::pairs_offset_1(2, 2, 1)]
    #[case::pairs_offset_2(2, 2, 2)]
    #[case::pairs_offset_3(2, 2, 3)]
    #[case::isolated_failure_offset_0(3, 1, 0)]
    #[case::isolated_failure_offset_1(3, 1, 1)]
    #[case::isolated_failure_offset_2(3, 1, 2)]
    #[case::isolated_failure_offset_3(3, 1, 3)]
    #[case::isolated_pass_offset_0(1, 3, 0)]
    #[case::isolated_pass_offset_1(1, 3, 1)]
    #[case::isolated_pass_offset_2(1, 3, 2)]
    #[case::isolated_pass_offset_3(1, 3, 3)]
    #[case::unequal_runs_offset_0(2, 3, 0)]
    #[case::unequal_runs_offset_1(2, 3, 1)]
    #[case::unequal_runs_offset_2(2, 3, 2)]
    #[case::unequal_runs_offset_3(2, 3, 3)]
    #[case::unequal_runs_offset_4(2, 3, 4)]
    #[case::long_runs_offset_0(5, 5, 0)]
    #[case::long_runs_offset_1(5, 5, 1)]
    #[case::long_runs_offset_2(5, 5, 2)]
    #[case::long_runs_offset_3(5, 5, 3)]
    #[case::long_runs_offset_4(5, 5, 4)]
    #[case::long_runs_offset_5(5, 5, 5)]
    #[case::long_runs_offset_6(5, 5, 6)]
    #[case::long_runs_offset_7(5, 5, 7)]
    #[case::long_runs_offset_8(5, 5, 8)]
    #[case::long_runs_offset_9(5, 5, 9)]
    fn facf_rejects_periodic_outcomes_independent_of_the_checkout(
        #[case] passing: u32,
        #[case] failing: u32,
        #[case] offset: u32,
        #[values(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16)] changes: usize,
    ) {
        let config = super::FacfConfig::default();
        let period = passing + failing;
        let commits = synthetic_commits(changes);
        let mut calls = 0;
        let decision = super::run_facf_bisect(&commits, config, |_, _, probe| {
            calls += 1;
            Ok(if (probe - 1 + offset) % period < passing {
                super::FacfObservation::Good
            } else {
                super::FacfObservation::Bad
            })
        })
        .expect("run_facf_bisect");

        assert!(
            matches!(decision, super::FacfDecision::Inconclusive { probes, .. }
                if probes == calls && probes <= config.max_probes),
            "{changes} changes, offset {offset}, {calls} probes: {decision:?}"
        );
    }

    fn alternating_outcome(probe: u32) -> super::FacfObservation {
        if probe.is_multiple_of(2) {
            super::FacfObservation::Good
        } else {
            super::FacfObservation::Bad
        }
    }

    #[test]
    fn facf_can_confirm_a_real_regression_on_the_last_allowed_probe() {
        let commits = synthetic_commits(8);
        let config = super::FacfConfig {
            max_probes: 8,
            ..super::FacfConfig::default()
        };
        // A clean step at 3 must still fit in the eight-probe budget.
        let decision = super::run_facf_bisect(&commits, config, |idx, _, _| {
            Ok(if idx >= 3 {
                super::FacfObservation::Bad
            } else {
                super::FacfObservation::Good
            })
        })
        .expect("run_facf_bisect");

        assert!(matches!(
            decision,
            super::FacfDecision::Culprit {
                commit_index: 3,
                probes,
                ..
            } if probes <= config.max_probes
        ));
    }

    #[test]
    fn facf_does_not_revisit_a_boundary_that_fails_to_build_during_confirmation() {
        let commits = synthetic_commits(8);
        let mut skipped = None;
        let decision =
            super::run_facf_bisect(&commits, super::FacfConfig::default(), |idx, _, probe| {
                assert_ne!(skipped, Some(idx));
                // A failed checkout cannot confirm a boundary or be selected again.
                Ok(if probe == 8 {
                    skipped = Some(idx);
                    super::FacfObservation::Skip
                } else {
                    alternating_outcome(probe)
                })
            })
            .expect("run_facf_bisect");

        assert!(skipped.is_some());
        assert!(matches!(decision, super::FacfDecision::Inconclusive { .. }));
    }

    #[test]
    fn facf_skips_unbuildable_commits_and_isolates_planted_culprit() {
        let commits = synthetic_commits(12);
        let planted_culprit = 8;
        let config = super::FacfConfig::default();
        let decision = super::run_facf_bisect(&commits, config, |idx, _sha, _probe| {
            if idx == 5 || idx == 6 {
                return Ok(super::FacfObservation::Skip);
            }
            Ok(if idx >= planted_culprit {
                super::FacfObservation::Bad
            } else {
                super::FacfObservation::Good
            })
        })
        .expect("run_facf_bisect");

        match decision {
            super::FacfDecision::Culprit {
                commit_index,
                commit_sha,
                ..
            } => {
                assert_eq!(commit_index, planted_culprit);
                assert_eq!(commit_sha, commits[planted_culprit]);
            }
            other @ super::FacfDecision::Inconclusive { .. } => {
                panic!("expected culprit 8 after skipping 5..=6, got {other:?}")
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn facf_mode_runs_flake_filter_when_good_commit_is_absent() {
        let repo = tempfile::tempdir().expect("invariant: tempdir");
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(repo.path())
                .status()
                .expect("invariant: git");
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);
        std::fs::write(repo.path().join("README.md"), "init\n").expect("invariant: write");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);

        let records = repo.path().join("records");
        std::fs::create_dir_all(&records).expect("invariant: records dir");
        std::fs::write(
            records.join("t3-state.json"),
            r#"{"last_green_commit": null}"#,
        )
        .expect("invariant: write t3-state.json");

        let mut env = Environment::of(&[]);
        env.root = repo.path().to_path_buf();

        let make_args = |cmd: &str| super::T3TriageArguments {
            runner: Runner::Nextest,
            test_id: "xtask::unit example::test_case".to_owned(),
            good: None,
            bad: "HEAD".to_owned(),
            records: Some(records.clone()),
            count: std::num::NonZeroU32::new(3).expect("invariant: 3 > 0"),
            cargo_profile: None,
            test_command: Some(cmd.to_owned()),
            phase_env: None,
            simulation_seed: None,
            test_seed: None,
            swarm_t3: false,
            no_bisect: false,
            bisect_mode: super::BisectMode::Facf,
            facf_error_rate: super::DEFAULT_FACF_ERROR_RATE,
            facf_confidence: super::DEFAULT_FACF_CONFIDENCE,
            facf_null_confidence: super::DEFAULT_FACF_NULL_CONFIDENCE,
            facf_max_probes: super::DEFAULT_FACF_MAX_PROBES,
            profile_dir: None,
            samply_bin: None,
            no_samply: true,
            require_replay_junit: false,
            severity: super::FailureSeverity::Normal,
            local_only: true,
            json: false,
            github: crate::github::Arguments {
                repository: "goodfetch/goodfetch".to_owned(),
                api_url: crate::github::API_URL.to_owned(),
            },
        };

        // Case 1: Passing test with null last_green_commit classifies as NotReproduced, not BisectUnavailable.
        let passed = super::triage_one(&make_args("true"), &env).expect("triage_one pass");
        assert_eq!(passed.outcome, TriageOutcome::NotReproduced);
        assert_eq!(passed.passed, 3);
        assert_eq!(passed.failed, 0);

        // Case 2: Consistently failing test with null last_green_commit records real replay counts before BisectUnavailable.
        let failed = super::triage_one(&make_args("false"), &env).expect("triage_one fail");
        assert_eq!(failed.outcome, TriageOutcome::BisectUnavailable);
        assert_eq!(failed.passed, 0);
        assert_eq!(failed.failed, 3);
    }

    #[test]
    fn parse_first_bad_commit_accepts_unquoted_and_git_2_55_single_quoted_output() {
        let legacy = "Bisecting: 0 revisions left to test after this (roughly 0 steps)\n\
                      0123456789abcdef0123456789abcdef01234567 is the first bad commit\n\
                      commit 0123456789abcdef0123456789abcdef01234567\n";
        assert_eq!(
            super::parse_first_bad_commit(legacy).as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );

        let git_2_55 = "Bisecting: 0 revisions left to test after this (roughly 0 steps)\n\
                        fedcba9876543210fedcba9876543210fedcba98 is the first 'bad' commit\n\
                        commit fedcba9876543210fedcba9876543210fedcba98\n";
        assert_eq!(
            super::parse_first_bad_commit(git_2_55).as_deref(),
            Some("fedcba9876543210fedcba9876543210fedcba98")
        );

        assert_eq!(
            super::parse_first_bad_commit("not-a-sha is the first 'bad' commit\n"),
            None
        );
        assert_eq!(
            super::parse_first_bad_commit("abc123 is the first bad commit\n"),
            None
        );
    }
}
